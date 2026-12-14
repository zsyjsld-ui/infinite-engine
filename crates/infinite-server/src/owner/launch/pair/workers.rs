//! Optional game supervisors. Promotion only relocates existing storage votes.
//! Only a trusted machine may receive the three per-replica client keys.
//! A dedicated one-use invitation is separate from initial group pairing.
use super::*;
use crate::quorum::{Layout,Member};
pub(super) const MAX:usize=8;

pub(in crate::owner::launch) fn read_mark(site:&Station)->io::Result<Option<String>> {
    Ok(disk::read(site,"participation")?.filter(|v|v!="off"))
}

pub(in crate::owner::launch) fn write_mark(site:&Station,value:&str)->io::Result<()> {
    disk::save(site,"participation",value)
}

pub(super) fn worker_key(site:&Station)->io::Result<Option<Secret>> {
    match disk::read(site,"game-host")?.as_deref() {
        None=>Ok(None),
        Some(value) if value.starts_with("off/")=>Ok(None),
        Some(text)=>decode(text.split_once('/').ok_or_else(invalid)?.0).map(Some),
    }
}

// A dropped reply cannot strand a revoked link. A receipt proves only
// removal of this exact key. It cannot authorize a new management RPC.
fn receipt(key:&Secret)->Secret { plan::derive(key,b"host-detached-v1","receipt") }

pub(super) fn receipt_key(site:&Station)->Result<Secret,u16> {
    let record=disk::read(site,"game-host").map_err(|_|500u16)?.ok_or(403u16)?;
    decode(record.strip_prefix("off/").ok_or(403u16)?).map_err(|_|403)
}

// A previously parked target proves the same group before a hub
// discloses any group keys. Bind the proof to this transport challenge.
pub(super) fn proof(data:&str,challenge:&str)->Result<String,u16> {
    let (_,roster)=data.rsplit_once('/').ok_or(CONFLICT)?;
    let (_,raw)=roster.split(';').next().unwrap().split_once(',').ok_or(CONFLICT)?;
    let key=decode(raw).map_err(|_|CONFLICT)?;
    Ok(encode(&plan::derive(&key,b"host-resume",challenge)))
}

fn parse(site:&Station,data:&str)->io::Result<Mounted> {
    let data=data.split_once('#').map_or(data,|s|s.0);
    let fields=data.split('/').collect::<Vec<_>>();
    let [label,history,roster]=fields[..] else {return Err(invalid())};
    if label.len()!=12 || !label.bytes().all(|b|b.is_ascii_hexdigit()) {return Err(invalid())}
    let history=Base64UrlUnpadded::decode_vec(history).map_err(|_|invalid())?;
    let mut ids=Vec::new();
    let mut members=Vec::new();
    let mut addresses=Vec::new();
    for row in roster.split(';') {
        let (name,key)=row.split_once(',').ok_or_else(invalid)?;
        let (id,address)=endpoint(name)?;
        if id==site.id() || address==site.address || ids.last().is_some_and(|&n|n>id)
            || addresses.contains(&address) {return Err(invalid())}
        ids.push(id);
        addresses.push(address);
        members.push(Member {address,key:decode(key)?});
    }
    if ids.len()==3 && ids[0]==ids[2] {
        if !site.split || (1..3).any(|n|addresses[n].ip()!=addresses[0].ip()
            || addresses[n].port().checked_sub(addresses[0].port())!=Some(n as u16*8)) {
            return Err(invalid())
        }
        ids.truncate(1);
    } else if ids.windows(2).any(|p|p[0]==p[1]) {return Err(invalid())}
    let group=Group::new(history.try_into().map_err(|_|invalid())?,Layout::World,
        members.try_into().map_err(|_|invalid())?).map_err(|_|invalid())?;
    group.set_node_capacity(site.config.edge.capacity);
    let plan=Plan {text:String::new(),label:label.into(),index:3,ids,addresses};
    let groups=site.partition_groups(&group).map_err(|_|invalid())?;
    Ok(Mounted {plan,group,groups,_voters:Vec::new(),service:None,phase:Phase::Parked})
}

pub(in crate::owner::launch) fn restore_worker(site:&Station)->io::Result<Option<Mounted>> {
    let Some(raw)=disk::read(site,"game-host")? else {return Ok(None)};
    if let Some(value)=raw.strip_prefix("off/") {decode(value)?;return Ok(None)}
    let (key,data)=raw.split_once('/').ok_or_else(invalid)?;
    decode(key)?;
    let m=parse(site,data)?;
    if let Some(r)=spread::Storage::joining(site,&m,data).map_err(|_|invalid())? {
        site.spread.load(site)?;
        site.spread.save(site,&r).map_err(|_|invalid())?;
    }
    Ok(Some(m))
}

pub(super) fn load(site:&Station)->io::Result<Vec<Peer>> {
    let Some(text)=disk::read(site,"game-links")? else {return Ok(Vec::new())};
    let state=site.state.lock().unwrap();
    let m=state.mounted.as_ref().filter(|m|!m.extra() && m.plan.addresses.len()==3).ok_or_else(invalid)?;
    if !m.plan.starter() && site.binding.get().is_none_or(|b|b.hub!=site.id()) {return Err(invalid())}
    let mut list=Vec::new();
    for line in text.lines() {
        let (name,k)=line.split_once('/').ok_or_else(invalid)?;
        let (id,addr)=endpoint(name)?;
        if m.plan.ids.contains(&id) || list.len()>=MAX || list.iter().any(|p:&Peer|p.id==id || p.addr==addr) {
            return Err(invalid());
        }
        list.push(Peer {id,addr,key:decode(k)?});
    }
    *site.workers.lock().unwrap()=list.iter().map(|p|p.id).collect();
    Ok(list)
}

impl Pairing {
    pub(super) fn expandable(&self)->bool {
        self.site.state.lock().unwrap().mounted.as_ref().is_some_and(|m|
            !m.extra() && (m.plan.starter() || m.plan.ids.len()==3 &&
                self.site.binding.get().is_some_and(|b|b.hub==self.site.id())) &&
            matches!(m.phase,Phase::Running|Phase::Parked))
    }

    fn material(&self)->Result<String,u16> {
        if !self.expandable() {return Err(CONFLICT)}
        let s=&self.site;
        let state=s.state.lock().unwrap();
        let plan=&state.mounted.as_ref().ok_or(CONFLICT)?.plan;
        let history=state.mounted.as_ref().unwrap().group.history_id();
        let members=plan.addresses.iter().enumerate().map(|(i,addr)|{
            let id=plan.ids[i%plan.ids.len()];
            format!("{id}@{addr},{}",encode(&plan::derive(s.authority(),&[i as u8],&plan.text)))
        }).collect::<Vec<_>>().join(";");
        Ok(format!("{}/{}/{members}{}",plan.label,encode(&history[..16]),s.spread.suffix()))
    }

    fn store_workers(&self,list:Vec<Peer>)->Result<(),u16> {
        let text=list.iter().map(|p|format!("{}@{}/{}",p.id,p.addr,encode(&p.key))).collect::<Vec<_>>().join("\n");
        disk::save(&self.site,"game-links",&text).map_err(|_|500u16)?;
        *self.site.workers.lock().unwrap()=list.iter().map(|p|p.id).collect();
        self.access.lock().unwrap().workers=list;
        Ok(())
    }

    pub(super) async fn extend(self:&Arc<Self>,input:&str)->Result<String,u16> {
        let _edit=self.edit.clone().try_lock_owned().map_err(|_|CONFLICT)?;
        let (proof,input)=input.split_once('\n').unwrap_or(("",input));
        if self.site.spread.pending() {return Err(CONFLICT)}
        let code=input.trim().strip_prefix("IEH1-").ok_or(400u16)?;
        let invitation=invite(&format!("IE1-{code}"))?;
        let material=self.material()?;
        let mut workers=self.access.lock().unwrap().workers.clone();
        let id=invitation.id;
        if self.addr==invitation.addr || workers.iter().any(|p|p.id==id || p.addr==invitation.addr)
            || self.access.lock().unwrap().links.iter().any(|p|p.id==id || p.addr==invitation.addr) {
            return Err(CONFLICT)
        }
        if workers.len()>=MAX {return Err(CONFLICT)}
        let key=random()?;
        // The target stays parked until the hub has persisted its return link.
        let starter=self.site.state.lock().unwrap().mounted.as_ref().is_some_and(|m|m.plan.starter());
        let approval=if starter && self.site.ticketed.get().is_some() {
            let (group,tag)=proof.split_once('/').ok_or(422u16)?;
            if material.split_once('/').unwrap().0!=group || tag.len()!=64 || !tag.bytes().all(|b|b.is_ascii_hexdigit()) {
                return Err(422)
            }
            tag
        } else {""};
        let revision=invitation.enroll_host(&self.site,starter,approval,&format!("{}/{material}",encode(&key))).await?;
        let revision=revision.parse::<u64>().map_err(|_|502u16)?;
        let peer=Peer {key,..invitation};
        workers.push(peer.clone());
        workers.sort_by_key(|p|p.id);
        self.store_workers(workers)?;
        peer.call("live",&format!("host/{id}/{revision}/0/join")).await
    }

    pub(super) async fn receive_worker(self:&Arc<Self>,credential:Secret,input:&str)->Result<String,u16> {
        let _edit=self.edit.clone().try_lock_owned().map_err(|_|CONFLICT)?;
        let _change=self.site.changes.clone().try_lock_owned().map_err(|_|CONFLICT)?;
        let mut saved=self.local().saved.clone().try_lock_owned().map_err(|_|CONFLICT)?;
        let (key,material)=input.split_once('/').ok_or(400u16)?;
        let key=decode(key).map_err(|_|400u16)?;
        let s=&self.site;
        if s.binding.get().is_some() {return Err(CONFLICT)}
        let old=disk::read(s,"game-host").map_err(|_|500u16)?;
        if old.as_deref().is_some_and(|v|!v.starts_with("off/") && v.split_once('/').map(|v|v.1)!=Some(material)) {
            return Err(CONFLICT)
        }
        let m=parse(s,material).map_err(|_|422u16)?;
        let distributed=spread::Storage::joining(s,&m,material)?;
        let mut config=s.config.clone();
        saved.launch(&mut config.edge,false)?;
        config.check().map_err(|_|422u16)?;
        s.check_ports(config.edge.bind_addr).await?;
        Station::verify_replicas(m.groups.clone(),3).await?;
        if self.credential(5)?!=credential {return Err(410)}
        self.access.lock().unwrap().code=None;
        let mut state=s.state.lock().unwrap();
        if state.mounted.as_ref().is_some_and(|m|!m.extra() || m.phase!=Phase::Parked)
            || (state.socket.is_none() && state.mounted.is_none()) {return Err(CONFLICT)}
        // A worker without an explicit run marker always starts parked.
        write_mark(s,"off").map_err(|_|500u16)?;
        disk::save(s,"game-host",input).map_err(|_|500u16)?;
        if let Some(r)=distributed {s.spread.save(s,&r)?;}
        state.error=0;
        state.socket.take();
        state.reserved.clear();
        state.mounted=Some(m);
        saved.revision=saved.revision.wrapping_add(1);
        state.revision=state.revision.wrapping_add(1);
        let revision=state.revision;
        drop(state);
        self.access.lock().unwrap().remote=Some(key);
        Ok(revision.to_string())
    }

    pub(super) async fn unlink(self:&Arc<Self>,input:&str)->Result<String,u16> {
        let _edit=self.edit.clone().try_lock_owned().map_err(|_|CONFLICT)?;
        let (id,rev)=input.split_once('/').ok_or(400u16)?;
        let id=id.parse::<u32>().map_err(|_|400u16)?;
        let mut workers=self.access.lock().unwrap().workers.clone();
        if self.site.spread.holds(id) || self.site.spread.pending() {return Err(CONFLICT)}
        let index=workers.iter().position(|p|p.id==id).ok_or(CONFLICT)?;
        if rev=="receipt" {
            let mut peer=workers[index].clone();
            peer.key=receipt(&peer.key);
            if peer.portal(6,"receipt",Duration::from_secs(6)).await?!="removed" {return Err(CONFLICT)}
        } else {
            workers[index].call("unlink-host",rev).await?;
        }
        workers.remove(index);
        self.store_workers(workers)?;
        Ok("ok".into())
    }

    pub(super) async fn detach_worker(self:&Arc<Self>,credential:Secret,input:&str)->Result<String,u16> {
        let _edit=self.edit.clone().try_lock_owned().map_err(|_|CONFLICT)?;
        let _change=self.site.changes.clone().try_lock_owned().map_err(|_|CONFLICT)?;
        let _saved=self.local().saved.clone().try_lock_owned().map_err(|_|CONFLICT)?;
        if self.credential(0)?!=credential {return Err(403)}
        if self.site.spread.holds(self.site.id()) || self.site.spread.pending() {return Err(CONFLICT)}
        {
            let mut state=self.site.state.lock().unwrap();
            if input!=state.revision.to_string() || !state.mounted.as_ref().is_some_and(|m|m.extra() && m.phase==Phase::Parked) {
                return Err(CONFLICT)
            }
            self.site.spread.clear(&self.site)?;
            write_mark(&self.site,"off").map_err(|_|500u16)?;
            disk::save(&self.site,"game-host",&format!("off/{}",encode(&receipt(&credential)))).map_err(|_|500u16)?;
            state.error=0;
            state.detached=true;
            state.mounted=None;
            state.revision=state.revision.wrapping_add(1);
        }
        let mut access=self.access.lock().unwrap();
        access.remote=None;
        access.code=None;
        Ok("ok".into())
    }
}
