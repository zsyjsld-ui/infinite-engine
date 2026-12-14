//! Candidate participation is independent of the fixed storage roster.
//! Keep voters mounted during a planned stop. A timed-out drain keeps its
//! supervisor and the original epoch until confirmed or explicitly retried.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Staged, Running, Joining, Draining(u64), Retry(u64), Parked,
}

impl Phase {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Staged=>"staged", Self::Running=>"running", Self::Joining=>"joining",
            Self::Draining(_)=>"draining", Self::Retry(_)=>"retry", Self::Parked=>"parked",
        }
    }
}

impl Mounted {
    pub(super) fn extra(&self)->bool { self.plan.index==3 }
    pub(super) fn epoch(&self)->u64 {
        match self.phase {
            Phase::Retry(id)|Phase::Draining(id)=>id,
            _=>self.service.as_ref().and_then(|s|s.active()).map_or(0,|s|s.client.epoch()),
        }
    }
}

impl Station {
    async fn mark(self:&Arc<Self>, run:bool)->Result<(),u16> {
        let site=self.clone();
        tokio::task::spawn_blocking(move || {
            let label=site.state.lock().unwrap().mounted.as_ref().ok_or(409u16)?.plan.label.clone();
            let intent=if run {"run"} else {"park"};
            pair::write_mark(&site,&format!("{intent}/{label}")).map_err(|_|500u16)
        }).await.map_err(|_|500u16)?
    }

    async fn join(self:&Arc<Self>,saved:Arc<AsyncMutex<settings::Saved>>)->Result<(),u16> {
        let group=self.group().ok_or(409u16)?;
        if group.inspect().await.iter().flatten().count()<2 {return Err(503)}
        let mut saved=saved.try_lock_owned().map_err(|_|409u16)?;
        let mut config=self.config.clone();
        saved.launch(&mut config.edge,false)?;
        config.check().map_err(|_|422u16)?;
        let listener=TcpListener::bind(config.edge.bind_addr).await.map_err(|_|423u16)?;
        drop(listener);
        self.mark(true).await?;
        let site=self.clone();
        let result=tokio::task::spawn_blocking(move ||site.activate(&mut saved,true)).await.map_err(|_|500u16)?;
        if result.is_err() { self.mark(false).await?; }
        result
    }

    async fn leave(self:&Arc<Self>,epoch:u64,retry:bool)->Result<(),u16> {
        if !retry {
            if let Err(e)=self.mark(false).await {
                self.state.lock().unwrap().mounted.as_mut().unwrap().phase=Phase::Running;
                return Err(e)
            }
        }
        let mut service=self.state.lock().unwrap().mounted.as_mut().unwrap().service.take().ok_or(409u16)?;
        let result=service.retire(epoch,Duration::from_secs(45)).await;
        // A newly elected primary won the standby race. Keep serving and
        // ask for a new confirmation against the actual live epoch.
        let raced=epoch==0 && result.is_err() && service.active().is_some();
        let restored=if raced { self.mark(true).await } else {Ok(())};
        let mut state=self.state.lock().unwrap();
        let m=state.mounted.as_mut().unwrap();
        if result.is_ok() {
            m.phase=Phase::Parked;
            Ok(())
        } else {
            m.service=Some(service);
            m.phase=if raced {Phase::Running} else {Phase::Retry(epoch)};
            restored?;
            Err(503)
        }
    }
}

impl Local {
    pub(in crate::owner) async fn host_change(&self,body:&str,valid:impl FnOnce()->bool)->Result<String,u16> {
        let site=self.station.clone().ok_or(409u16)?;
        let change=site.changes.clone().try_lock_owned().map_err(|_|409u16)?;
        let parts:Vec<_>=body.split('/').collect();
        let ["host",id,revision,generation,action]=parts[..] else { return Err(400) };
        if !valid() {return Err(503)}
        let mut state=site.state.lock().unwrap();
        if id!=self.id.to_string() || revision!=state.revision.to_string() {return Err(409)}
        let m=state.mounted.as_mut().ok_or(409u16)?;
        let epoch=m.epoch();
        if generation!=epoch.to_string() { return Err(409); }
        let retry=m.phase==Phase::Retry(epoch);
        match (action,m.phase) {
            ("maintain"|"cancel", Phase::Running) if epoch!=0=>{
                let session=m.service.as_ref().and_then(|s|s.active()).ok_or(409u16)?;
                if session.client.epoch()!=epoch { return Err(409) }
                session.client.maintenance_mode(action=="maintain")?;
            }
            ("join",Phase::Parked)=>m.phase=Phase::Joining,
            ("leave",Phase::Running)=>{
                let service=m.service.as_ref().ok_or(409u16)?;
                if epoch!=0 && !service.active().is_some_and(|s|s.client.epoch()==epoch && s.client.maintenance()) {
                    return Err(409)
                }
                m.phase=Phase::Draining(epoch);
            }
            ("retry",Phase::Retry(_))=>m.phase=Phase::Draining(epoch),
            _=>return Err(409),
        }
        state.error=0;
        state.revision=state.revision.wrapping_add(1);
        drop(state);
        let join=action=="join";
        if join || action=="leave" || retry {
            let saved=self.saved.clone();
            // Outlive a lost HTTP response. Only the observed phase confirms
            // completion, accepting this request is not a successful drain.
            tokio::spawn(async move {
                let _change=change;
                let result=if join {site.join(saved).await} else {site.leave(epoch,retry).await};
                if let Err(code)=result {
                    let mut state=site.state.lock().unwrap();
                    if join {state.mounted.as_mut().unwrap().phase=Phase::Parked;}
                    state.error=code;
                    state.revision=state.revision.wrapping_add(1);
                }
            });
            return Ok("accepted".into())
        }
        Ok("ok".into())
    }
}
