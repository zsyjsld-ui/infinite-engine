//! A fresh private host calls back with its own short-lived invitation.
//! The resource service receives only a request for a pinned public binary.
use super::*;

pub(super) struct Provision {
    pub id:u32, pub key:Secret, pub expires:Instant,
}

// Only a deployment hint. The overlay's local identity and route must be checked
// on the machine itself. Never authorize a connection by IP prefix.
pub(super) fn overlay(addr:SocketAddr)->bool {
    matches!(addr.ip(),std::net::IpAddr::V6(ip) if ip.segments()[..3]==[0xfd7a,0x115c,0xa1e0])
}

fn release(body:&str)->Result<(&str,String,u32),u16>{
    let mut fields=body.lines();
    let (Some(url),Some(hash),Some(rate),None)=(fields.next(),fields.next(),fields.next(),fields.next()) else {return Err(400)};
    let rate=rate.parse::<u32>().map_err(|_|400u16)?;
    let host=url.strip_prefix("https://").and_then(|u|u.split_once('/')).ok_or(400u16)?;
    if host.0.is_empty() || host.1.is_empty() || url.len()>1024 || url.contains(['@','?','#','\\']) ||
        !url.bytes().all(|b|b.is_ascii_graphic()) || hash.len()!=64 || !hash.bytes().all(|b|b.is_ascii_hexdigit())
        || !(1..=100000).contains(&rate) {return Err(400)}
    Ok((url,hash.to_ascii_lowercase(),rate))
}

fn script(spec:&str)->String {
    include_str!("install.py").replace("__PARCEL__",&encode(spec.as_bytes()))
}

// Generates a standalone, unpaired machine, without granting membership.
// No overlay credential is ever requested by the HTTP API.
pub(in crate::owner) fn seed(body:&str)->Result<String,u16>{
    let (id,rest)=body.split_once('\n').ok_or(400u16)?;
    let (mode,data)=rest.split_once('\n').ok_or(400u16)?;
    if !matches!(id,"1"|"2"|"3") || !matches!(mode,"0"|"1") {return Err(400)}
    let (url,hash,rate)=release(data)?;
    Ok(script(&format!("{url}\n{hash}\n{id}\nseed\n{mode}\n{rate}\n-")))
}

impl Pairing {
    pub(super) fn provision(&self,body:&str)->Result<String,u16>{
        let (url,hash,rate)=release(body)?;
        if !self.expandable() {return Err(CONFLICT)}
        let state=self.site.state.lock().unwrap();
        let m=state.mounted.as_ref().ok_or(CONFLICT)?;
        let mut ids=m.plan.ids.clone();
        if overlay(self.addr) && !m.plan.addresses.iter().all(|a|overlay(*a)) {return Err(422)}
        drop(state);
        let workers=self.site.workers.lock().unwrap();
        if workers.len()>=workers::MAX {return Err(CONFLICT)}
        ids.extend(workers.iter().copied());
        let id=(1..=12).find(|v|!ids.contains(v)).ok_or(CONFLICT)?;
        let key=random()?;
        let addr=self.addr;
        let token=format!("IEA1-{}@{addr}/{}",self.site.id(),encode(&key));
        let spec=format!("{url}\n{hash}\n{id}\n{}\n{}\n{rate}\n{token}",addr.ip(),self.site.split as u8);
        let script=script(&spec);
        *self.provision.lock().unwrap()=Some(Provision{id,key,expires:Instant::now()+Duration::from_secs(1800)});
        Ok(script)
    }

    pub(super) fn provision_key(&self)->Result<Secret,u16>{
        self.provision.lock().unwrap().as_ref().filter(|p|p.expires>Instant::now()).map(|p|p.key).ok_or(410)
    }

    pub(super) async fn redeem_host(self:&Arc<Self>,secret:Secret,source:std::net::IpAddr,body:&str)->Result<String,u16> {
        let code=body.strip_prefix("IEH1-").ok_or(400u16)?;
        let target=invite(&format!("IE1-{code}"))?;
        {
            let mut ticket=self.provision.lock().unwrap();
            let p=ticket.as_ref().filter(|p|p.key==secret && p.expires>Instant::now()).ok_or(410u16)?;
            if target.id!=p.id || target.addr.ip()!=source {return Err(422)}
            // Only one caller can exchange this authorization. No general
            // forwarding, no credentials returned over the bootstrap link.
            *ticket=None;
        }
        self.extend(body).await
    }

    pub(in crate::owner) async fn enroll_from(self:&Arc<Self>,code:&str)->Result<(),u16> {
        if workers::worker_key(&self.site).map_err(|_|500u16)?.is_some() {return Ok(())}
        let token=code.trim().strip_prefix("IEA1-").ok_or(400u16)?;
        let hub=invite(&format!("IE1-{token}"))?;
        if !self.site.fresh() || self.site.binding.get().is_some() {return Err(CONFLICT)}
        let reply=self.change("issue-host","").await?;
        let (stamp,invitation)=reply.split_once('\n').ok_or(500u16)?;
        let result=hub.portal(7,invitation,Duration::from_secs(23)).await;
        let _=self.change("cancel",stamp).await;
        if result? !="accepted" {return Err(503)}
        let _finished=tokio::time::timeout(Duration::from_secs(30),self.site.changes.lock()).await.map_err(|_|504u16)?;
        let state=self.site.state.lock().unwrap();
        if !state.mounted.as_ref().is_some_and(|m|m.extra() && m.phase==Phase::Running) {return Err(503)}
        Ok(())
    }
}
