//! Two one-way seat moves. A coordinator can retry, never unseal a vote.
//! The encrypted roster fixes the order and exact enrolled destinations.
//! The durable authority for each handoff is the corresponding voter journal.
use super::*;
use sha2::{Digest,Sha256};
use tokio::time::timeout;

mod coordinator;
type ResultCode<T>=Result<T,u16>;

#[derive(Clone,Debug,PartialEq,Eq)]
struct Target {
    id:u32,
    address:SocketAddr,
    identity:String,
}

impl Target {
    fn site(site:&Station)->Self {
        Self {id:site.id(),address:site.address,identity:plan::hex(&Sha256::digest(site.offer.as_bytes()))}
    }

    fn text(&self)->String {format!("{}@{}~{}",self.id,self.address,self.identity)}

    fn parse(s:&str)->io::Result<Self> {
        let (name,identity)=s.split_once('~').ok_or_else(invalid)?;
        let (id,address)=endpoint(name)?;
        if identity.len()!=64 || !identity.bytes().all(|b|b.is_ascii_hexdigit()){return Err(invalid())}
        Ok(Self {id,address,identity:identity.into()})
    }
}

#[derive(Clone,Debug)]
pub(in crate::owner::launch) struct Record {
    label:String,
    targets:[Target;2],
    done:usize,
}

impl Record {
    fn text(&self)->String {
        format!("{};{};{}",self.label,self.targets[0].text(),self.targets[1].text())
    }

    fn parse(s:&str,done:usize)->io::Result<Self>{
        let parts=s.split(';').collect::<Vec<_>>();
        let [label,a,b]=parts[..] else {return Err(invalid())};
        let targets=[Target::parse(a)?,Target::parse(b)?];
        if done>2 || label.len()!=12 || !label.bytes().all(|v|v.is_ascii_hexdigit()) ||
            targets[0].id==targets[1].id || targets[0].address.ip()==targets[1].address.ip() ||
            targets[0].identity==targets[1].identity {return Err(invalid())}
        Ok(Self{label:label.into(),targets,done})
    }

    fn seat(&self,id:u32)->Option<usize>{self.targets.iter().position(|t|t.id==id).map(|i|i+1)}

    fn validate(&self,site:&Station,m:&Mounted)->ResultCode<()> {
        if !m.plan.starter() || self.label!=m.plan.label || !site.split {return Err(CONFLICT)}
        for t in &self.targets {
            if t.id==m.plan.ids[0] || t.address.ip()==m.plan.addresses[0].ip() ||
                t.address.port().checked_add(m.groups.len() as u16-1).is_none() ||
                (t.id==site.id() && *t!=Target::site(site)) {return Err(CONFLICT)}
        }
        Ok(())
    }

    fn tag(&self,index:usize,lane:usize)->Secret {
        Sha256::digest(format!("seat-v1/{}/{index}/{lane}",self.text())).into()
    }

    fn apply(&self,groups:&[Group])->ResultCode<()>{
        for (lane,g) in groups.iter().enumerate() {
            for (n,t) in self.targets[..self.done].iter().enumerate() {
                let mut addr=t.address;
                addr.set_port(addr.port().checked_add(lane as u16).ok_or(422u16)?);
                g.route_vote(n+1,addr).map_err(|_|CONFLICT)?;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(in crate::owner::launch) struct Storage {
    roster:Mutex<Option<Record>>,
    ports:Mutex<Vec<ready::Ready>>,
    // Serialize background copies even after a lost management reply.
    transfer:Arc<AsyncMutex<()>>,
    warm:Mutex<Option<usize>>,
    status:Mutex<&'static str>,
}

impl Storage {
    pub(in crate::owner::launch) fn record(&self)->Option<Record>{self.roster.lock().unwrap().clone()}
    pub(in crate::owner::launch) fn pending(&self)->bool {self.record().is_some_and(|r|r.done<2)}
    pub(in crate::owner::launch) fn moved(&self,index:usize)->bool {index>0 && self.record().is_some_and(|r|r.done>=index)}
    pub(super) fn holds(&self,id:u32)->bool {self.record().is_some_and(|r|r.seat(id).is_some())}

    pub(in crate::owner::launch) fn routes(&self,ids:&[u32],addrs:&[SocketAddr])->(Vec<u32>,Vec<SocketAddr>) {
        let mut nodes=ids.to_vec();
        let mut endpoints=addrs.to_vec();
        if let Some(r)=self.record(){
            for (n,t) in r.targets[..r.done].iter().enumerate(){
                nodes.push(t.id);
                endpoints[n+1]=t.address;
            }
        }
        (nodes,endpoints)
    }

    pub(in crate::owner::launch) fn json(&self,ids:&[u32])->String {
        let r=self.record();
        let mut seats=ids.to_vec();
        let mut pending=false;
        if let Some(plan)=&r {
            pending=plan.done<2;
            seats.extend(plan.targets[..plan.done].iter().map(|t|t.id));
        }
        let status=*self.status.lock().unwrap();
        format!(r#"{{"hosts":{seats:?},"pending":{pending},"status":"{status}"}}"#)
    }

    pub(in crate::owner::launch) fn load(&self,site:&Station)->io::Result<()> {
        if let Some(text)=disk::read(site,"seat-routes")?.filter(|v|v!="off") {
            let (done,body)=text.split_once('/').ok_or_else(invalid)?;
            *self.roster.lock().unwrap()=Some(Record::parse(body,done.parse().map_err(|_|invalid())?)?);
        } else if site.seat_file(1,0).try_exists()? || site.seat_file(2,0).try_exists()? {
            // Losing the routing record must never turn a voter back into a blank worker.
            return Err(invalid())
        }
        Ok(())
    }

    pub(super) fn save(&self,site:&Station,r:&Record)->ResultCode<()> {
        let mut stored=self.roster.lock().unwrap();
        if let Some(prev)=stored.as_ref() {
            if prev.text()!=r.text() || prev.done>r.done {return Err(CONFLICT)}
            if prev.done==r.done {return Ok(())}
        }
        disk::save(site,"seat-routes",&format!("{}/{}",r.done,r.text())).map_err(|_|500u16)?;
        *stored=Some(r.clone());
        Ok(())
    }

    pub(super) fn clear(&self,site:&Station)->ResultCode<()> {
        if self.record().is_some(){
            disk::save(site,"seat-routes","off").map_err(|_|500u16)?;
            *self.roster.lock().unwrap()=None;
        }
        Ok(())
    }

    pub(super) fn suffix(&self)->String {
        self.record().filter(|r|r.done==2).map_or_else(String::new,|r|format!("#{}",r.text()))
    }

    pub(super) fn joining(site:&Station,m:&Mounted,data:&str)->ResultCode<Option<Record>> {
        let Some((_,text))=data.split_once('#') else {return Ok(None)};
        let r=Record::parse(text,2).map_err(|_|422u16)?;
        r.validate(site,m)?;
        if r.seat(site.id()).is_some(){return Err(CONFLICT)}
        r.apply(&m.groups)?;
        Ok(Some(r))
    }
}


impl Station {
    fn seat_file(&self,index:usize,lane:usize)->PathBuf {
        self.dir.join(format!("received-{index}-lane-{lane}"))
    }

    fn checked(&self,r:&Record)->ResultCode<Vec<Group>>{
        let state=self.state.lock().unwrap();
        let m=state.mounted.as_ref().ok_or(CONFLICT)?;
        r.validate(self,m)?;
        Ok(m.groups.clone())
    }

    pub(in crate::owner::launch) async fn restore_spread(&self)->ResultCode<()> {
        let Some(r)=self.spread.record() else {
            let state=self.state.lock().unwrap();
            if state.mounted.as_ref().is_some_and(|m|m.groups.iter().any(|g|
                (1..=2).any(|i|g.seal_state(i).is_some()))) {return Err(CONFLICT)}
            return Ok(())
        };
        let groups=self.checked(&r)?;
        for (lane,g) in groups.iter().enumerate(){
            for i in 1..=2 {
                if g.seal_state(i).is_some_and(|tag|tag!=r.tag(i,lane)) {return Err(CONFLICT)}
            }
        }
        r.apply(&groups)?;
        if let Some(index)=r.seat(self.id()).filter(|&i|i<=r.done) {
            self.open_seat(index,&groups).await?;
        }
        Ok(())
    }

    async fn reserve_seat(&self,groups:&[Group])->ResultCode<()> {
        if !self.spread.ports.lock().unwrap().is_empty(){return Ok(())}
        let (first,rest)=partitions::reserve(self.address,groups.len(),true).await.map_err(|_|423u16)?;
        let ports=std::iter::once(first).chain(rest).map(|s|ready::Ready::listen(s,&self.offer)).collect();
        *self.spread.ports.lock().unwrap()=ports;
        Ok(())
    }

    async fn open_seat(&self,index:usize,groups:&[Group])->ResultCode<()>{
        if self.state.lock().unwrap().mounted.as_ref().is_some_and(|m|m._voters.len()==groups.len()){return Ok(())}
        self.reserve_seat(groups).await?;
        let pending=std::mem::take(&mut *self.spread.ports.lock().unwrap());
        if pending.len()!=groups.len(){return Err(CONFLICT)}
        let mut voters=Vec::new();
        for (lane,p) in pending.into_iter().enumerate(){
            let path=self.seat_file(index,lane);
            if !path.is_dir(){return Err(500)}
            voters.push(groups[lane].open_replica(index,path,p.take().await?).await.map_err(|_|500u16)?);
        }
        self.state.lock().unwrap().mounted.as_mut().ok_or(CONFLICT)?._voters=voters;
        Ok(())
    }

    async fn copy_seat(&self,mut r:Record,index:usize,finalize:bool)->ResultCode<()> {
        let groups=self.checked(&r)?;
        if r.seat(self.id())!=Some(index) || r.done+1!=index {return Err(CONFLICT)}
        self.reserve_seat(&groups).await?;
        for (lane,g) in groups.iter().enumerate(){
            let proof=finalize.then(||r.tag(index,lane));
            g.learn_vote(index,self.seat_file(index,lane),proof).await.map_err(|_|503u16)?;
        }
        if finalize {
            // A crash after this point must always reopen the exact journal.
            // Never reseed a previously enabled vote from a frozen source.
            r.done=index;
            self.spread.save(self,&r)?;
            r.apply(&groups)?;
            self.open_seat(index,&groups).await?;
        } else {*self.spread.warm.lock().unwrap()=Some(index)}
        Ok(())
    }
}

impl Pairing {
    pub(super) async fn storage_request(self:&Arc<Self>,key:Secret,input:&str)->ResultCode<String>{
        let _edit=self.edit.clone().try_lock_owned().map_err(|_|CONFLICT)?;
        let s=&self.site;
        if self.credential(0)?!=key {return Err(403)}
        let label={
            let state=s.state.lock().unwrap();
            let m=state.mounted.as_ref().ok_or(CONFLICT)?;
            if !m.extra() || !m.plan.starter() || !s.split {return Err(CONFLICT)}
            m.plan.label.clone()
        };
        let (op,value)=input.split_once('/').ok_or(400u16)?;
        if op=="info" && value==label && s.storage_ready() {
            return Ok(Target::site(s).text())
        }
        let (n,text)=value.split_once('/').ok_or(400u16)?;
        let index=n.parse::<usize>().ok().filter(|v|matches!(v,1|2)).ok_or(400u16)?;
        let mut r=Record::parse(text,index-1).map_err(|_|400u16)?;
        let groups=s.checked(&r)?;
        let own=r.seat(s.id());
        let prev=s.spread.record();
        if prev.as_ref().is_some_and(|p|p.text()!=text) {return Err(CONFLICT)}
        let done=prev.as_ref().map_or(0,|p|p.done);
        if op=="probe" {
            probe(&r,index,groups.len()).await?;
            return Ok("ok".into())
        }
        let Ok(transfer)=s.spread.transfer.clone().try_lock_owned() else {return Ok("busy".into())};
        if done>=index {
            if own==Some(index) {s.open_seat(index,&groups).await?}
            return Ok("ok".into())
        }
        if done!=index-1 {return Err(CONFLICT)}
        if op=="route" {
            if own==Some(index) {return Err(CONFLICT)}
            r.done=index;
            s.spread.save(s,&r)?;
            r.apply(&groups)?;
            return Ok("ok".into())
        }
        if own!=Some(index) || !matches!(op,"warm"|"take") {return Err(CONFLICT)}
        let change=s.changes.clone().try_lock_owned().map_err(|_|CONFLICT)?;
        if op=="warm" {
            if !s.storage_ready(){return Err(503)}
            if *s.spread.warm.lock().unwrap()==Some(index) {return Ok("ok".into())}
        }
        s.spread.save(s,&r)?;
        let station=s.clone();
        let finalize=op=="take";
        tokio::spawn(async move {
            let _guards=(transfer,change);
            if station.copy_seat(r,index,finalize).await.is_err(){
                eprintln!("投票副本 {index} 同步尚未完成，将使用原记录重试。");
            }
        });
        Ok("busy".into())
    }
}

async fn probe(r:&Record,index:usize,count:usize)->ResultCode<()> {
    let t=&r.targets[index-1];
    let mut jobs=JoinSet::new();
    for lane in 0..count {
        let mut addr=t.address;
        addr.set_port(addr.port().checked_add(lane as u16).ok_or(422u16)?);
        jobs.spawn(ready::fingerprint(addr));
    }
    timeout(Duration::from_secs(3),async {
        while let Some(reply)=jobs.join_next().await {
            if !matches!(reply,Ok(Ok(tag)) if plan::hex(&tag)==t.identity){return Err(503u16)}
        }
        Ok(())
    }).await.map_err(|_|504u16)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seat_identity_binds_order_lanes_and_both_distinct_targets() {
        let first=format!("2@127.0.0.2:9100~{}","a".repeat(64));
        let next=format!("3@127.0.0.3:9100~{}","b".repeat(64));
        let text=format!("012345abcdef;{first};{next}");
        let r=Record::parse(&text,1).unwrap();
        assert_eq!(r.text(),text);
        assert_eq!(r.seat(3),Some(2));
        assert_eq!(r.tag(2,3),Record::parse(&text,2).unwrap().tag(2,3));
        assert_ne!(r.tag(2,3),r.tag(1,3));
        assert_ne!(r.tag(2,3),r.tag(2,2));
        assert_ne!(r.tag(1,0),Record::parse(&text.replace("3@","4@"),1).unwrap().tag(1,0));
        assert!(Record::parse(&text,3).is_err());
        for bad in [text.replace("3@","2@"),text.replace(".3:",".2:"),text.replace(&"b".repeat(64),&"a".repeat(64))] {
            assert!(Record::parse(&bad,0).is_err());
        }
    }
}
