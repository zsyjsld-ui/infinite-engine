//! An operator station gets a separate, revocable key at each of the
//! three sites. A portal is never a voter or a deployment coordinator.
use super::*;
mod client;
pub(in crate::owner) use client::Portal;

#[derive(Clone)]
struct Grant {
    tag:String,
    key:Secret,
}

pub(in crate::owner::launch::pair) struct Gate {
    code:Option<(Code,Term)>,
    grant:Option<Grant>,
    changing:Arc<AsyncMutex<()>>,
}

impl Gate {
    pub(in crate::owner::launch::pair) fn open(site:&Station)->io::Result<Self> {
        let grant=match disk::read(site,"pair-portal")?.as_deref() {
            None|Some("off")=>None,
            Some(data)=>{
                let (tag,key)=data.split_once('/').ok_or_else(invalid)?;
                decode(tag)?;
                Some(Grant {tag:tag.into(),key:decode(key)?})
            }
        };
        Ok(Self {code:None,grant,changing:Default::default()})
    }

    pub(in crate::owner::launch::pair) fn cancel(&mut self) {self.code=None;}

    pub(in crate::owner::launch::pair) fn info(&self)->String {
        let now=Instant::now();
        let pending=self.code.as_ref().filter(|(c,_)|c.expires>now);
        let (generation,seconds)=pending.map_or((0,0),|(c,_)|
            (c.generation,c.expires.saturating_duration_since(now).as_secs()+1));
        format!(r#"{{"active":{},"generation":"{generation}","seconds":{seconds}}}"#,self.grant.is_some())
    }
}

impl Pairing {
    fn fingerprint(&self)->Result<String,u16> {
        let state=self.site.state.lock().unwrap();
        let plan=&state.mounted.as_ref().ok_or(CONFLICT)?.plan;
        Ok(encode(&plan::derive(self.site.authority(),b"portal-group-v1",&plan.text)))
    }

    fn elected(&self)->Result<Term,u16> {
        let c=self.active_control()?;
        c.primary().filter(|t|t.id==c.id).ok_or(503)
    }

    pub(in crate::owner::launch::pair) fn grant_key(&self,mode:u8)->Result<Secret,u16> {
        let c=self.active_control()?;
        let access=self.access.lock().unwrap();
        match mode {
            3=>access.portal.code.as_ref().filter(|(code,t)|
                code.expires>Instant::now() && c.primary()==Some(*t)).map(|(code,_)|code.key).ok_or(410),
            4=>access.portal.grant.as_ref().map(|g|g.key).ok_or(403),
            _=>Err(403),
        }
    }

    pub(in crate::owner::launch::pair) async fn grant_change(self:&Arc<Self>,action:&str,input:&str)->Result<String,u16> {
        let guard=self.access.lock().unwrap().portal.changing.clone();
        let _guard=guard.try_lock().map_err(|_|CONFLICT)?;
        if action=="portal-cancel" {
            let mut access=self.access.lock().unwrap();
            if access.portal.code.as_ref().is_some_and(|(c,_)|input!=c.generation.to_string()) {return Err(CONFLICT)}
            access.portal.cancel();
            return Ok("ok".into())
        }
        if !input.is_empty() {return Err(400)}
        let t=self.elected()?;
        match action {
            "portal-issue"=>{
                let key=random()?;
                let generation=getrandom::u64().map_err(|_|500u16)?;
                let group=self.fingerprint()?;
                let code=Code {worker:false,key,generation,expires:Instant::now()+TTL};
                self.access.lock().unwrap().portal.code=Some((code,t));
                Ok(format!("{generation}\nIEP1-{}@{}/{group}/{}",t.id,self.addr,encode(&key)))
            }
            "portal-revoke"=>{
                self.access.lock().unwrap().portal.cancel();
                self.distribute(t,"off").await?;
                Ok("ok".into())
            }
            _=>Err(400),
        }
    }

    pub(in crate::owner::launch::pair) async fn redeem(self:&Arc<Self>,key:Secret,group:&str)->Result<String,u16> {
        let guard=self.access.lock().unwrap().portal.changing.clone();
        let _guard=guard.try_lock().map_err(|_|CONFLICT)?;
        if self.fingerprint()?!=group {return Err(CONFLICT)}
        let t=self.elected()?;
        {
            let mut access=self.access.lock().unwrap();
            if !self.allowed(&access) || !access.portal.code.as_ref().is_some_and(|(c,term)|
                *term==t && c.key==key && c.expires>Instant::now()) {return Err(410)}
            access.portal.cancel();
        }
        let c=self.active_control()?;
        c.probe().await?;
        let tag=encode(&random()?);
        self.distribute(t,&tag).await
    }

    // The same generation must be present at both ends of a relay. A
    // partial rotation cannot extend an old key to a newly enrolled site.
    async fn distribute(self:&Arc<Self>,t:Term,tag:&str)->Result<String,u16> {
        let c=self.active_control()?;
        c.authorize(t).await?;
        let data=format!("{}/{tag}",t.nonce);
        let mut jobs=JoinSet::new();
        for peer in &c.peers {
            let (p,body)=(peer.clone(),data.clone());
            jobs.spawn(async move {p.control(t.id,"portal-install",&body).await});
        }
        let local=self.install_grant(t.id,&data).await;
        let mut records=Vec::new();
        while let Some(result)=jobs.join_next().await {
            if let Ok(Ok(line))=result {records.push(line)}
        }
        if records.len()!=2 {return Err(502)}
        records.push(local?);
        Ok(records.join(","))
    }

    pub(super) async fn install_grant(self:&Arc<Self>,sender:u32,input:&str)->Result<String,u16> {
        let (nonce,tag)=input.split_once('/').ok_or(400u16)?;
        let term=Term {id:sender,nonce:nonce.parse().map_err(|_|400u16)?};
        let edit=self.edit.clone().try_lock_owned().map_err(|_|CONFLICT)?;
        let grant=if tag=="off" {None} else {
            decode(tag).map_err(|_|400u16)?;
            Some(Grant {tag:tag.into(),key:random()?})
        };
        let this=self.clone();
        tokio::task::spawn_blocking(move || {
            let _edit=edit;
            if this.active_control()?.primary()!=Some(term) {return Err(503)}
            let mut reply="ok".to_owned();
            let record=if let Some(g)=&grant {
                reply=format!("{}@{}/{}",this.site.id(),this.addr,encode(&g.key));
                format!("{}/{}",g.tag,encode(&g.key))
            } else {"off".to_owned()};
            disk::save(&this.site,"pair-portal",&record).map_err(|_|500u16)?;
            let mut access=this.access.lock().unwrap();
            access.portal.cancel();
            access.portal.grant=grant;
            Ok(reply)
        }).await.map_err(|_|500u16)?
    }

    pub(in crate::owner::launch::pair) async fn portal_request(self:&Arc<Self>,key:Secret,action:&str,input:&str)->Result<String,u16> {
        let c=self.active_control()?;
        let grant=self.access.lock().unwrap().portal.grant.clone().filter(|g|g.key==key).ok_or(403u16)?;
        if action=="status" && input.is_empty() {
            return Ok(c.primary().map_or(0,|t|t.id).to_string())
        }
        if !matches!(action,"state"|"log"|"incidents"|"preview"|"live"|"save") {return Err(403)}
        let (id,body)=input.split_once('/').ok_or(400u16)?;
        let target=id.parse::<u32>().map_err(|_|400u16)?;
        if target==c.id {return self.portal_local(action,body).await}
        c.peer(target)?.control(c.id,"portal-relay",&format!("{}/{action}/{body}",grant.tag)).await
    }

    pub(super) async fn relay_grant(self:&Arc<Self>,input:&str)->Result<String,u16> {
        let (tag,op)=input.split_once('/').ok_or(400u16)?;
        if !self.access.lock().unwrap().portal.grant.as_ref().is_some_and(|g|g.tag==tag) {return Err(403)}
        let (action,body)=op.split_once('/').ok_or(400u16)?;
        self.portal_local(action,body).await
    }

    async fn portal_local(self:&Arc<Self>,action:&str,body:&str)->Result<String,u16> {
        self.active_control()?;
        match action {
            "state"|"log"|"incidents"|"preview"=>self.local().handle(action,body).await,
            "live"|"save"=>self.manage(self.site.id(),action,body).await,
            _=>Err(403),
        }
    }
}
