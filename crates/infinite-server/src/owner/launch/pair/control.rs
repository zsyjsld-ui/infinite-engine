//! Management is an explicit, independent three-site trust domain. The
//! existing hub can install it only after both other consoles opt in.
//! A staged site already fences legacy writes, even across restarts.
use super::*;
use std::sync::atomic::{AtomicBool,Ordering};
mod lease;
pub(in crate::owner) mod portal;
use lease::{Lease,Term};

pub(super) struct Control {
    id:u32,
    peers:[Peer;2],
    record:String,
    armed:AtomicBool,
    lease:Mutex<Lease>,
}

impl Control {
    fn parse(site:&Station,local:SocketAddr,record:&str,armed:bool,restart:bool)->io::Result<Self> {
        let binding=site.binding.get().ok_or_else(invalid)?;
        let (seed,roster)=record.split_once('/').ok_or_else(invalid)?;
        let seed=decode(seed)?;
        let entries=roster.split(',').map(endpoint).collect::<io::Result<Vec<_>>>()?;
        let state=site.state.lock().unwrap();
        let m=state.mounted.as_ref().filter(|m|!m.extra() && (restart || m.service.is_some())).ok_or_else(invalid)?;
        let plan=&m.plan;
        let id=site.id();
        if entries.len()!=3 || plan.ids.len()!=3 || !plan.ids.contains(&binding.hub)
            || entries[plan.index]!=(id,local) {return Err(invalid())}
        let mut peers=Vec::new();
        for (i,&(other,addr)) in entries.iter().enumerate() {
            if other!=plan.ids[i] || addr.ip()!=plan.addresses[i].ip()
                || entries[..i].iter().any(|e|e.1==addr) {return Err(invalid())}
            if other!=id {
                let context=format!("{}/{roster}/{}/{}",plan.text,id.min(other),id.max(other));
                let key=plan::derive(&seed,b"owner-control-v1",&context);
                peers.push(Peer {id:other,addr,key});
            }
        }
        let rank=if binding.hub==id {0} else if peers.iter().any(|p|p.id!=binding.hub && p.id<id) {2} else {1};
        Ok(Self {id,peers:peers.try_into().map_err(|_|invalid())?,record:record.into(),armed:AtomicBool::new(armed),
            lease:Mutex::new(Lease::new(Instant::now(),rank,restart))})
    }

    pub(super) fn contains(&self,id:u32)->bool {self.peers.iter().any(|p|p.id==id)}

    fn peer(&self,id:u32)->Result<&Peer,u16> {
        self.peers.iter().find(|p|p.id==id).ok_or(403)
    }

    fn armed(&self)->bool {self.armed.load(Ordering::Acquire)}

    async fn probe(&self)->Result<(),u16> {
        let mut jobs=JoinSet::new();
        for p in &self.peers {
            let (peer,id)=(p.clone(),self.id);
            jobs.spawn(async move {peer.control(id,"ping","").await});
        }
        while let Some(reply)=jobs.join_next().await {
            if !matches!(reply,Ok(Ok(s)) if s=="yes") {return Err(502)}
        }
        Ok(())
    }
}

impl Pairing {
    pub(in crate::owner) fn installed(&self)->bool {self.control.get().is_some()}

    pub(super) fn restore_control(&self)->io::Result<()> {
        if let Some(data)=disk::read(&self.site,"pair-control")? {
            let (phase,record)=data.split_once('/').ok_or_else(invalid)?;
            let armed=match phase {"staged"=>false,"armed"=>true,_=>return Err(invalid())};
            let c=Control::parse(&self.site,self.addr,record,armed,true)?;
            self.control.set(c).map_err(|_|invalid())?;
        }
        Ok(())
    }

    fn hub(&self)->bool {self.site.binding.get().is_some_and(|b|b.hub==self.site.id())}

    fn eligible(&self)->bool {
        self.site.binding.get().is_some_and(|b|self.site.state.lock().unwrap().mounted.as_ref()
            .is_some_and(|m|!m.extra() && (self.installed() || m.service.is_some()) && m.plan.ids.len()==3 && m.plan.ids.contains(&b.hub)))
    }

    fn allowed(&self,access:&Access)->bool {
        self.hub() || (access.permit && access.remote.is_some())
    }

    fn available(&self)->Result<&Control,u16> {
        self.control.get().filter(|_|self.allowed(&self.access.lock().unwrap())).ok_or(503)
    }

    pub(super) fn managed_nodes(&self)->Option<Vec<Node>> {
        let c=self.control.get()?;
        if !self.allowed(&self.access.lock().unwrap()) {return Some(Vec::new())}
        Some(c.peers.iter().map(|p|Node {
            name:format!("配对节点 {:02}",p.id),source:Source::Managed(p.id),
        }).collect())
    }

    pub(super) fn control_info(&self,access:&Access)->String {
        let installed=self.installed();
        let eligible=self.eligible();
        let permitted=self.allowed(access);
        let armed=self.control.get().is_some_and(Control::armed);
        let primary=if armed && permitted {self.control.get().and_then(Control::primary).map_or(0,|t|t.id)} else {0};
        format!(r#"{{"eligible":{eligible},"permitted":{permitted},"installed":{installed},"armed":{armed},"primary":{primary}}}"#)
    }

    pub(super) async fn permit(self:&Arc<Self>,yes:bool)->Result<String,u16> {
        let edit=self.edit.clone().try_lock_owned().map_err(|_|CONFLICT)?;
        let saved=self.local().saved.clone().try_lock_owned().map_err(|_|CONFLICT)?;
        if self.hub() || !self.eligible() {return Err(CONFLICT)}
        let key=self.access.lock().unwrap().remote.ok_or(CONFLICT)?;
        let this=self.clone();
        tokio::task::spawn_blocking(move || {
            let (_edit,_saved)=(edit,saved);
            let record=if yes {format!("allow/{}",encode(&key))} else {encode(&key)};
            disk::save(&this.site,"pair-access",&record).map_err(|_|500u16)?;
            let mut access=this.access.lock().unwrap();
            access.permit=yes;
            if !yes {access.portal.cancel();}
            Ok("ok".into())
        }).await.map_err(|_|500u16)?
    }

    pub(super) async fn install(self:&Arc<Self>,action:&str,record:&str,auth:Option<Secret>)->Result<String,u16> {
        let edit=self.edit.clone().try_lock_owned().map_err(|_|CONFLICT)?;
        let parsed=Control::parse(&self.site,self.addr,record,false,false).map_err(|_|422u16)?;
        {
            let access=self.access.lock().unwrap();
            if !self.allowed(&access) || self.hub()!=auth.is_none() || auth!=access.remote {return Err(423)}
            if self.hub() && (access.links.len()!=2 || access.links.iter().any(|p|
                parsed.peer(p.id).map_or(true,|x|x.addr!=p.addr))) {return Err(CONFLICT)}
        }
        let existing=self.control.get();
        if existing.is_some_and(|c|c.record!=record) {return Err(CONFLICT)}
        match action {
            "control-check"=>return Ok("ok".into()),
            "control-probe"=>{
                existing.ok_or(CONFLICT)?.probe().await?;
                return Ok("ok".into())
            }
            "control-stage" if existing.is_some()=>return Ok("ok".into()),
            "control-stage"=>{},
            "control-arm" if existing.is_some_and(Control::armed)=>return Ok("ok".into()),
            "control-arm" if existing.is_some()=>{},
            _=>return Err(CONFLICT),
        }
        let saved=self.local().saved.clone().try_lock_owned().map_err(|_|CONFLICT)?;
        let this=self.clone();
        let arm=action=="control-arm";
        tokio::task::spawn_blocking(move || {
            let (_edit,_saved)=(edit,saved);
            let phase=if arm {"armed"} else {"staged"};
            disk::save(&this.site,"pair-control",&format!("{phase}/{}",parsed.record)).map_err(|_|500u16)?;
            if arm {
                let c=this.control.get().ok_or(CONFLICT)?;
                c.lease.lock().unwrap().start(Instant::now());
                c.armed.store(true,Ordering::Release);
            } else {
                this.control.set(parsed).map_err(|_|CONFLICT)?;
            }
            Ok("ok".into())
        }).await.map_err(|_|500u16)?
    }

    pub(super) async fn enable(self:&Arc<Self>)->Result<String,u16> {
        if !self.hub() || !self.eligible() {return Err(CONFLICT)}
        let links=self.access.lock().unwrap().links.clone();
        let record=if let Some(c)=self.control.get() {c.record.clone()} else {
            let mut entries=links.iter().map(|p|(p.id,p.addr)).collect::<Vec<_>>();
            entries.push((self.site.id(),self.addr));
            entries.sort();
            let roster=entries.iter().map(|(id,a)|format!("{id}@{a}")).collect::<Vec<_>>().join(",");
            format!("{}/{}",encode(&random()?),roster)
        };
        // Install the durable intent here first, arm here last. A retry uses
        // exactly the same keys and roster, including after a lost reply.
        for action in ["control-check","control-stage","control-probe","control-arm"] {
            if action!="control-arm" {self.install(action,&record,None).await?;}
            let mut jobs=JoinSet::new();
            for peer in &links {
                let (p,r)=(peer.clone(),record.clone());
                jobs.spawn(async move {p.call(action,&r).await});
            }
            while let Some(reply)=jobs.join_next().await {
                if reply.map_err(|_|502u16)??!="ok" {return Err(502)}
            }
            if action=="control-arm" {self.install(action,&record,None).await?;}
        }
        Ok("ok".into())
    }
}

impl Pairing {
    pub(super) async fn heartbeat(self:Arc<Self>) {
        loop {
            if let Ok(c)=self.available() {
                if c.armed() {c.elect().await;}
            }
            tokio::time::sleep(Duration::from_millis(450)).await;
        }
    }

    pub(super) fn control_key(&self,sender:u32)->Result<Secret,u16> {
        Ok(self.available()?.peer(sender)?.key)
    }

    fn active_control(&self)->Result<&Control,u16> {
        self.available().and_then(|c|if c.armed() {Ok(c)} else {Err(503)})
    }

    pub(super) async fn legacy(self:&Arc<Self>,action:&str,input:&str,credential:Option<Secret>)->Result<String,u16> {
        let this=self.clone();
        self.local().checked(action,input,move || !this.installed() &&
            credential.is_none_or(|key|this.credential(0)==Ok(key))).await
    }

    pub(in crate::owner) async fn manage(self:&Arc<Self>,target:u32,action:&str,input:&str)->Result<String,u16> {
        if !self.installed() && target==self.site.id() {
            return self.legacy(action,input,None).await
        }
        let c=self.available()?;
        if matches!(action,"state"|"log"|"incidents"|"preview") {
            return c.peer(target)?.control(c.id,action,input).await
        }
        let t=self.active_control()?.primary().ok_or(503u16)?;
        if t.id==c.id {self.submit(t,target,action,input).await}
        else {
            c.peer(t.id)?.control(c.id,"submit",&format!("{}/{target}/{action}/{input}",t.nonce)).await
        }
    }

    async fn submit(self:&Arc<Self>,t:Term,target:u32,action:&str,input:&str)->Result<String,u16> {
        let c=self.active_control()?;
        if t.id!=c.id || c.primary()!=Some(t) {return Err(503)}
        if !matches!(action,"save"|"live") {return Err(403)}
        if target==c.id {self.apply(t,action,input).await}
        else {c.peer(target)?.control(c.id,"apply",&format!("{}/{action}/{input}",t.nonce)).await}
    }

    async fn apply(self:&Arc<Self>,t:Term,action:&str,input:&str)->Result<String,u16> {
        if !matches!(action,"save"|"live") {return Err(403)}
        let deadline=self.active_control()?.authorize(t).await?;
        let this=self.clone();
        self.local().checked(action,input,move ||Instant::now()<deadline &&
            this.active_control().is_ok_and(|c|c.primary()==Some(t))).await
    }

    pub(super) async fn control_request(self:&Arc<Self>,sender:u32,action:&str,input:&str)->Result<String,u16> {
        let c=self.available()?;
        c.peer(sender)?;
        if action=="ping" {return Ok("yes".into())}
        if !c.armed() {return Err(503)}
        match action {
            "portal-install"=>self.install_grant(sender,input).await,
            "portal-relay"=>self.relay_grant(input).await,
            "vote"|"announce"|"witness"=>{
                let (id,nonce)=input.split_once('/').ok_or(400u16)?;
                let t=Term {id:id.parse().map_err(|_|400u16)?,nonce:nonce.parse().map_err(|_|400u16)?};
                let mut lease=c.lease.lock().unwrap();
                let now=Instant::now();
                let ok=match action {
                    "vote" if t.id==sender=>lease.grant(t,now),
                    "announce" if t.id==sender=>lease.publish(t,now,now),
                    "witness" if t.id==sender=>lease.holds(t,now),
                    "witness" if t.id==c.id=>lease.leader(now)==Some(t),
                    _=>false,
                };
                Ok(if ok {"yes"} else {"no"}.into())
            }
            "state"|"log"|"incidents"|"preview"=>self.local().handle(action,input).await,
            "submit"|"apply"=>{
                let (nonce,data)=input.split_once('/').ok_or(400u16)?;
                let nonce=nonce.parse().map_err(|_|400u16)?;
                if action=="apply" {
                    let (op,body)=data.split_once('/').ok_or(400u16)?;
                    self.apply(Term {id:sender,nonce},op,body).await
                } else {
                    let (target,data)=data.split_once('/').ok_or(400u16)?;
                    let (op,body)=data.split_once('/').ok_or(400u16)?;
                    self.submit(Term {id:c.id,nonce},target.parse().map_err(|_|400u16)?,op,body).await
                }
            }
            _=>Err(403),
        }
    }
}
