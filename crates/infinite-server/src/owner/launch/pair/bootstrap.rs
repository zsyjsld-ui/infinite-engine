//! A fresh private host calls back with its own short-lived invitation.
//! The resource service receives only a request for a pinned public binary.
use super::*;

pub(super) struct Provision {
    pub id:u32, pub key:Secret, pub expires:Instant,
}

impl Pairing {
    pub(super) fn provision(&self,body:&str)->Result<String,u16>{
        let mut fields=body.lines();
        let (Some(url),Some(hash),Some(rate),None)=(fields.next(),fields.next(),fields.next(),fields.next()) else {return Err(400)};
        let rate=rate.parse::<u32>().map_err(|_|400u16)?;
        if !url.starts_with("https://") || url.len()>1024 || url.contains(['@','?','#','\\']) ||
            !url.bytes().all(|b|b.is_ascii_graphic()) || hash.len()!=64 || !hash.bytes().all(|b|b.is_ascii_hexdigit())
            || !(1..=100000).contains(&rate) {return Err(400)}
        if !self.expandable() {return Err(CONFLICT)}
        let state=self.site.state.lock().unwrap();
        let m=state.mounted.as_ref().ok_or(CONFLICT)?;
        let mut ids=m.plan.ids.clone();
        drop(state);
        let workers=self.site.workers.lock().unwrap();
        if workers.len()>=workers::MAX {return Err(CONFLICT)}
        ids.extend(workers.iter().copied());
        let id=(1..=12).find(|v|!ids.contains(v)).ok_or(CONFLICT)?;
        let key=random()?;
        let addr=self.addr;
        let token=format!("IEA1-{}@{addr}/{}",self.site.id(),encode(&key));
        let spec=format!("{url}\n{}\n{id}\n{}\n{}\n{rate}\n{token}",hash.to_ascii_lowercase(),addr.ip(),self.site.split as u8);
        let script=include_str!("install.py").replace("__PARCEL__",&encode(spec.as_bytes()));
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
