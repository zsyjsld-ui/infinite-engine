//! Enrolled world hosts. The web client only selects already registered
//! nodes. No shell commands, listener addresses or file paths come from it.
use super::*;
use crate::{EdgeHttpRequest, WorldShardSpec, battle_application::BattleApplication,
    quorum::{Replica, world::{Admission,Config}}};
use infinite_cluster::durable::MapImage;
use std::{fs, io::Write, net::SocketAddr, path::{Path,PathBuf}};
use tokio::net::TcpListener;
mod plan;
mod partitions;
pub(super) mod paths;
use partitions::Services;
mod lifecycle;
mod archive;
use lifecycle::Phase;
mod ready;
pub(super) mod pair;
use plan::Plan;

type Start = dyn Fn(&Group,Config)->Result<Failover<World>,u16> + Send + Sync;
struct Mounted {
    plan: Plan,
    group: Group,
    _voters: Vec<Replica>,
    service: Option<Services>,
    groups:Vec<Group>,
    phase: Phase,
}

struct State {
    error:u16,
    detached:bool,
    revision:u64,
    socket: Option<ready::Ready>,
    reserved:Vec<TcpListener>,
    mounted: Option<Mounted>,
}

pub(super) struct Station {
    log: std::sync::OnceLock<crate::diagnostics::RunLog>,
    dir: PathBuf,
    split:bool,
    config: Config,
    manifest:[u8;32],
    ticketed:std::sync::OnceLock<Arc<crate::quorum::world::LoginKey>>,
    export:Arc<Mutex<Option<archive::Capture>>>,
    exporting:Arc<AsyncMutex<()>>,
    nonce:u128,
    binding:std::sync::OnceLock<pair::Binding>,
    tag: String,
    offer: String,
    address: SocketAddr,
    start: Box<Start>,
    workers:Mutex<Vec<u32>>,
    spread:pair::spread::Storage,
    paths:Mutex<paths::History>,
    changes: Arc<AsyncMutex<()>>,
    state: Mutex<State>,
}

// Enrollment and membership are immutable. Never replace a lost journal
// with a new empty one, even if creation failed halfway through.
fn create(path:&Path, data:&str) -> io::Result<()> {
    let mut file=fs::File::create_new(path)?;
    file.write_all(data.as_bytes())?;
    file.sync_all()?;
    #[cfg(unix)]
    fs::File::open(path.parent().unwrap())?.sync_all()?;
    Ok(())
}

fn existing(path:&Path)->io::Result<Option<String>> {
    match path.symlink_metadata() {
        Err(e) if e.kind()==io::ErrorKind::NotFound => Ok(None),
        Ok(meta) if meta.is_file() && meta.len()>0 && meta.len()<=2048 =>
            fs::read_to_string(path).map(Some),
        _ => Err(io::Error::other("invalid enrollment record")),
    }
}

/// Keep a handle independently of the console, for application routing and
/// planned shutdown. The host is elected by the normal quorum supervisor.
#[derive(Clone)]
pub struct Launch(Arc<Station>);

fn private(addr:SocketAddr)->bool {
    match addr.ip() {
        std::net::IpAddr::V4(v)=>v.is_loopback() || v.is_private(),
        std::net::IpAddr::V6(v)=>v.is_loopback() || v.is_unique_local(),
    }
}

impl Launch {
    /// Use a dedicated persistent cache_parent per node. The supplied cluster
    /// secret must be private and random. Manually registered peers share it.
    /// Invitation-based peers keep independent local secrets.
    pub async fn enroll(name:&str, config:Config, bind:SocketAddr,
        load:impl Fn(&MapImage)->Result<(WorldShardSpec,Box<dyn BattleApplication>),String>+Send+Sync+'static,
        auth:impl Fn(&EdgeHttpRequest)->Option<Admission>+Send+Sync+'static,
    ) -> io::Result<(Self,Node)> {
        Self::enroll_with_partitions(name,config,bind,false,load,auth).await
    }

    /// Call before opening the pairing listener on each ticketed host.
    pub fn require_ticketed_workers(&self,key:Arc<crate::quorum::world::LoginKey>) {
        self.0.ticketed.get_or_init(||key);
    }

    /// Opt in only for fresh, independently restorable channels. Each channel
    /// reserves one consecutive private voter port and one game listener.
    pub async fn enroll_with_partitions(name:&str, mut config:Config, bind:SocketAddr,split:bool,
        load:impl Fn(&MapImage)->Result<(WorldShardSpec,Box<dyn BattleApplication>),String>+Send+Sync+'static,
        auth:impl Fn(&EdgeHttpRequest)->Option<Admission>+Send+Sync+'static,
    ) -> io::Result<(Self,Node)> {
        if !private(bind) {
            return Err(io::Error::other("choose an explicit private interface"));
        }
        let root=config.cache_parent.clone();
        let original=config.edge.clone();
        let mut prepared=Prepared::load_world(&root,&mut config)?;
        let mut digest=config.check().map_err(|_|io::Error::other("invalid world configuration"))?;
        if split {
            use sha2::{Digest,Sha256};
            if !(2..=8).contains(&config.maps.len()) || config.public_ws.is_some() {
                return Err(io::Error::other("partitioned worlds require 2..8 separate channels and per-channel routes"))
            }
            digest=Sha256::new().chain_update(b"partitioned-v1").chain_update(digest).finalize().into();
        }
        let tag=plan::manifest_tag(&config,digest);
        config.edge=original;
        let dir=root.join("membership");
        fs::create_dir_all(&dir)?;
        let path=dir.join("site");
        let prior=existing(&path)?;
        let (address,nonce)=if let Some(text)=&prior {
            let mut fields=text.split(',');
            let addr:SocketAddr=fields.nth(1).and_then(|v|v.parse().ok()).ok_or(io::Error::other("site address"))?;
            if addr.ip()!=bind.ip() || (bind.port()!=0 && bind!=addr) {return Err(io::Error::other("site address changed"))}
            (addr,fields.next().and_then(|v|v.parse::<u128>().ok()).ok_or(io::Error::other("site identity"))?)
        } else {
            if fs::read_dir(&dir)?.next().is_some() {return Err(io::Error::other("missing enrollment identity"))}
            let mut bytes=[0;16];
            getrandom::fill(&mut bytes).map_err(|_|io::Error::other("random"))?;
            (bind,u128::from_le_bytes(bytes))
        };
        let lanes=if split {config.maps.len()} else {1};
        // Ephemeral loopback assignments can otherwise collide with another
        // enrollment between preflight and activation. Hold both extra ranges.
        let width=if split && address.port()==0 {16+lanes} else {lanes};
        let (socket,reserved)=partitions::reserve(address,width,prior.is_some()).await?;
        let address=socket.local_addr()?;
        let offer=plan::sign(&config,&tag,address,nonce);
        if let Some(text)=prior {
            if text!=offer {return Err(io::Error::other("site identity, manifest or key changed"))}
        } else {create(&path,&offer)?;}
        let (load,auth)=(Arc::new(load),Arc::new(auth));
        let ready=ready::Ready::listen(socket,&offer);
        let site=Arc::new(Station {
            log:Default::default(),split,dir,config,tag,offer,address,manifest:digest,ticketed:Default::default(),export:Default::default(),exporting:Default::default(),nonce,binding:Default::default(),
            start:Box::new(move |group,config| {
                let (a,b)=(load.clone(),auth.clone());
                group.worlds(config,move |m|a(m),move |r|b(r)).map_err(|_|422)
            }),
            spread:Default::default(),workers:Default::default(),paths:Default::default(),changes:Default::default(),
            state:Mutex::new(State {error:0,detached:false,revision:getrandom::u64().map_err(|_|io::Error::other("random"))?,socket:Some(ready),reserved,mounted:None}),
        });
        pair::restore(&site)?;
        let enabled=existing(&site.dir.join("enabled"))?;
        let original=existing(&site.dir.join("plan"))?;
        let worker=pair::restore_worker(&site)?;
        let parked=pair::read_mark(&site)?;
        site.spread.load(&site)?;
        if let Some(m)=worker {
            if original.is_some() || enabled.is_some() || site.binding.get().is_some()
                || (0..3).any(|i|site.dir.join(format!("voter-{i}")).exists()) {
                return Err(io::Error::other("conflicting host identity"))
            }
            let resume=parked.as_deref()==Some(&format!("run/{}",m.plan.label));
            if parked.is_some() && !resume && parked.as_deref()!=Some(&format!("park/{}",m.plan.label)) {
                return Err(io::Error::other("invalid host intent"))
            }
            {
                let mut state=site.state.lock().unwrap();
                state.socket.take();
                state.reserved.clear();
                state.mounted=Some(m);
            }
            site.restore_spread().await.map_err(|_|io::Error::other("cannot resume voting worker"))?;
            if resume { site.activate(&mut prepared.saved,true).map_err(|_|io::Error::other("cannot resume candidate"))?; }
        } else if let Some(text)=original {
            let plan=Plan::check(&site,&text).map_err(|_|io::Error::other("invalid world membership"))?;
            if enabled.as_ref().is_some_and(|s|s!=&plan.label) {return Err(io::Error::other("invalid activation"))}
            let pause=parked.as_deref()==Some(&format!("park/{}",plan.label));
            if parked.is_some() && (enabled.is_none() || (!pause && parked.as_deref()!=Some(&format!("run/{}",plan.label)))) {
                return Err(io::Error::other("invalid host intent"))
            }
            site.mount(plan,true).await.map_err(|_|io::Error::other("cannot reopen original replica"))?;
            site.restore_spread().await.map_err(|_|io::Error::other("cannot restore voting routes"))?;
            if pause {
                site.state.lock().unwrap().mounted.as_mut().unwrap().phase=Phase::Parked;
            } else if enabled.is_some() {
                let station=site.clone();
                prepared=tokio::task::spawn_blocking(move || {
                    station.activate(&mut prepared.saved,true).map_err(|_|io::Error::other("cannot resume world"))?;
                    Ok::<_,io::Error>(prepared)
                }).await??;
            }
        } else if site.spread.record().is_some() || parked.is_some() || enabled.is_some() || site.dir.join("source-history").try_exists()? || (0..3).any(|i|site.dir.join(format!("voter-{i}")).exists()) {
            return Err(io::Error::other("missing membership, refusing to initialize"));
        }
        let observer=site.clone();
        let mut node=prepared.node(name,None,move ||observer.observe());
        if let Source::Local(local)=&mut node.source {
            let _=site.log.set(local.log.clone());
            local.world=true;
            local.station=Some(site.clone());
        }
        Ok((Self(site),node))
    }

    /// After stopping the console, stop standby candidates first and
    /// drain the leader while all voters are still running. Retry on error.
    pub async fn stop_candidate(&self, limit:Duration) -> Result<(),crate::quorum::Error> {
        let change=self.0.changes.clone().lock_owned().await;
        let service=self.0.state.lock().unwrap().mounted.as_mut().and_then(|m|{
            let epoch=m.epoch();
            m.service.take().map(|s|(s,epoch))
        });
        let Some((mut service,epoch))=service else {return Ok(())};
        // A caller's timeout must not drop the only owner of pending saves.
        // Keep the station and serialization guard until completion or put
        // the same supervisors back before allowing another stop attempt.
        let site=self.0.clone();
        tokio::spawn(async move {
            let _change=change;
            let started=Instant::now();
            if let Some(log)=site.log.get() {log.record("drain_begin",&[])}
            if let Err(e)=service.retire(&site,epoch,limit).await {
                site.state.lock().unwrap().mounted.as_mut().unwrap().service=Some(service);
                if let Some(log)=site.log.get() {
                    log.record("drain_retry",&[("elapsedMs",started.elapsed().as_millis() as u64)]);
                }
                return Err(e);
            }
            if let Some(log)=site.log.get() {
                log.record("drain_ok",&[("elapsedMs",started.elapsed().as_millis() as u64)]);
                let log=log.clone();
                let _=tokio::time::timeout(Duration::from_millis(125),
                    tokio::task::spawn_blocking(move ||log.wait_for_writer(Duration::from_millis(100)))).await;
            }
            Ok(())
        }).await.map_err(|_|crate::quorum::Error::Stopped)?
    }

    pub fn active(&self) -> Option<World> {
        self.active_worlds().into_iter().next()
    }

    /// Live channel endpoints in stable manifest order. A split host can
    /// serve several while the other channels run on different machines.
    pub fn active_worlds(&self)->Vec<World> {
        self.0.active_worlds()
    }
}

impl Station {
    pub(super) fn active_worlds(&self)->Vec<World> {
        self.state.lock().unwrap().mounted.as_ref().and_then(|m|m.service.as_ref())
            .map(|s|s.active()).unwrap_or_default()
    }
}

impl Station {
    fn authority(&self)->&[u8;32] {
        self.binding.get().map_or(&self.config.edge.cluster_secret,|b|&b.key)
    }
    fn signed_offer(&self)->&str {
        self.binding.get().map_or(&self.offer,|b|&b.offer)
    }
    fn manifest_tag(&self)->&str {
        self.binding.get().map_or(&self.tag,|b|&b.tag)
    }

    pub(super) fn group(&self)->Option<Group> {
        self.state.lock().unwrap().mounted.as_ref().map(|m|m.group.clone())
    }

    pub(super) fn multiple_active(&self)->bool {
        self.split && self.state.lock().unwrap().mounted.as_ref().and_then(|m|m.service.as_ref())
            .is_some_and(|s|s.active().len()>1)
    }

    fn observe(&self)->Result<Option<Active>,()> {
        let state=self.state.lock().unwrap();
        let Some(service)=state.mounted.as_ref().and_then(|m|m.service.as_ref()) else {return Ok(None)};
        service.observe()
    }

    pub(super) fn status(&self)->String {
        let state=self.state.lock().unwrap();
        let (phase,group,ids)=match &state.mounted {
            Some(m)=>(m.phase.name(),m.plan.label.as_str(),m.plan.ids.as_slice()),
            None=>(if state.detached {"detached"} else if state.socket.is_some() {"ready"} else {"blocked"},"",&[][..]),
        };
        let starter=state.mounted.as_ref().is_some_and(|m|m.plan.starter() && !m.extra());
        let rev=state.revision;
        let error=state.error;
        let extra=state.mounted.as_ref().is_some_and(|m|m.extra());
        let epoch=state.mounted.as_ref().map_or(0,Mounted::epoch);
        let workers=self.workers.lock().unwrap().clone();
        let partitions=self.partition_json(&state);
        let paths=self.paths.lock().unwrap().json(group);
        let storage=self.spread.json(ids);
        let backup_id=state.mounted.as_ref().filter(|_|starter)
            .map_or_else(String::new,|m|self.backup_id(m));
        format!(r#"{{"phase":"{phase}","paths":{paths},"starter":{starter},"backupId":"{backup_id}","storage":{storage},"partitions":{partitions},"hostError":{error},"workers":{workers:?},"revision":"{rev}","epoch":"{epoch}","extra":{extra},"group":"{group}","members":{ids:?},"match":"{}","address":"{}","maps":{},"port":{}}}"#,
            &self.manifest_tag()[..16],self.address,self.config.maps.len(),self.config.edge.bind_addr.port())
    }

    async fn mount(&self,plan:Plan,reopen:bool)->Result<(),u16> {
        let mut extra=Vec::new();
        if plan.ids.len()==1 && !self.split {
            for _ in 0..2 {extra.push(TcpListener::bind("127.0.0.1:0").await.map_err(|_|503u16)?)}
        }
        let mut group=plan.group(self,&extra)?;
        let mut seeded=false;
        if !reopen && self.dir.parent().unwrap().join("recover").try_exists().map_err(|_|500u16)? {
            if !plan.starter() {return Err(409)}
            let dir=self.dir.clone();
            let manifest=self.manifest;
            let count=self.config.maps.len();
            let history=tokio::task::spawn_blocking(move ||archive::origin(&dir,manifest,count)).await.map_err(|_|500u16)??;
            group=plan.with_history(self,history)?;
            seeded=true;
        }
        let groups=self.partition_groups(&group)?;
        let held=self.state.lock().unwrap().reserved.len()+1;
        let mut additional=if held==16+groups.len() {Vec::new()}
            else if held==groups.len() {plan.reserve_extra(groups.len(),reopen).await?}
            else {return Err(423)};
        group.set_node_capacity(self.config.edge.capacity);
        if seeded {
            let dir=self.dir.clone();
            let manifest=self.manifest;
            let copies=groups.clone();
            tokio::task::spawn_blocking(move ||archive::restore(&dir,manifest,copies)).await.map_err(|_|500u16)??;
        }
        let mut sockets=std::mem::take(&mut self.state.lock().unwrap().reserved);
        if held==16+groups.len() {
            let rest=sockets.split_off(groups.len()-1);
            if plan.starter() {
                for (n,s) in rest.into_iter().enumerate() {
                    let offset=n+groups.len();
                    if offset>=8 && offset%8<groups.len(){additional.push((offset%8,offset/8,s));}
                }
            }
        }
        let ready=self.state.lock().unwrap().socket.take().ok_or(409u16)?;
        let socket=ready.take().await?;
        if !reopen {
            let path=self.dir.join("plan");
            let text=plan.text.clone();
            tokio::task::spawn_blocking(move ||create(&path,&text)).await.map_err(|_|500u16)?.map_err(|_|500u16)?;
        }
        let mut voters=Vec::new();
        for (i,socket) in std::iter::once(socket).chain(extra).enumerate() {
            let idx=i+plan.index;
            let path=self.dir.join(format!("voter-{idx}"));
            let voter=if reopen || seeded {
                if !path.is_dir() {return Err(500)}
                group.open_replica(idx,&path,socket).await
            } else {
                let group=group.clone();
                tokio::task::spawn_blocking(move ||group.create_replica(idx,path,socket)).await.map_err(|_|500u16)?
            };
            voters.push(voter.map_err(|_|500u16)?);
        }
        additional.extend(sockets.into_iter().enumerate().map(|(i,s)|(i+1,plan.index,s)));
        for (lane,idx,socket) in additional {
            if plan.starter() && self.spread.moved(idx) { continue }
            let path=self.dir.join(if lane==0 {format!("voter-{idx}")} else {format!("partition-{lane}-voter-{idx}")});
            let group=groups[lane].clone();
            let voter=if reopen || seeded {
                group.open_replica(idx,&path,socket).await
            } else {
                tokio::task::spawn_blocking(move ||group.create_replica(idx,path,socket)).await.map_err(|_|500u16)?
            };
            voters.push(voter.map_err(|_|500u16)?);
        }
        self.state.lock().unwrap().mounted=Some(Mounted {plan,group,groups,_voters:voters,service:None,phase:Phase::Staged});
        Ok(())
    }

    fn activate(&self, saved:&mut settings::Saved, reopen:bool) -> Result<(),u16> {
        let (groups,label,index)={
            let state=self.state.lock().unwrap();
            let m=state.mounted.as_ref().ok_or(409u16)?;
            if m.service.is_some() {return Ok(())}
            (m.groups.clone(),m.plan.label.clone(),m.plan.index)
        };
        let mut config=self.config.clone();
        saved.launch(&mut config.edge,true)?;
        config.check().map_err(|_|422u16)?;
        if !reopen {create(&self.dir.join("enabled"),&label).map_err(|_|500u16)?}
        let service=Services::start(self,groups,config,index)?;
        let mut state=self.state.lock().unwrap();
        let m=state.mounted.as_mut().unwrap();
        m.service=Some(service);
        m.phase=Phase::Running;
        Ok(())
    }
}

impl Station {
    async fn operation(self:Arc<Self>, mut saved:tokio::sync::OwnedMutexGuard<settings::Saved>, action:&str, body:&str)->Result<String,u16> {
        let (version,input)=body.split_once('/').ok_or(400u16)?;
        if version!=saved.revision.to_string() {return Err(409)}
        if action=="offer" {return Ok(self.signed_offer().to_owned())}
        let plan=Plan::check(&self,input)?;
        let (mounted,running)={
            let state=self.state.lock().unwrap();
            match &state.mounted {
                Some(m) if !m.extra() && matches!(m.phase,Phase::Staged|Phase::Running) && m.plan.text==input => (true,m.service.is_some()),
                None if state.socket.is_some() => (false,false),
                _=>return Err(409),
            }
        };
        match action {
            "validate" if !running => {
                let mut config=self.config.clone();
                let (_guard,addr)=tokio::task::spawn_blocking(move || {
                    saved.launch(&mut config.edge,false)?;
                    config.check().map_err(|_|422u16)?;
                    Ok::<_,u16>((saved,config.edge.bind_addr))
                }).await.map_err(|_|500u16)??;
                self.check_ports(addr).await?;
                plan.preflight(&self).await?;
            }
            "stage" if !mounted => self.mount(plan,false).await?,
            "verify"|"activate" if !running => {
                self.verify_groups(3).await?;
                if action=="activate" {
                    tokio::task::spawn_blocking(move ||self.activate(&mut saved,false)).await.map_err(|_|500u16)??;
                }
            }
            "stage"|"validate"|"verify"|"activate"=>{},
            _=>return Err(404),
        }
        Ok("ok".into())
    }
}

impl Local {
    pub(super) async fn setup(&self,action:&str,body:&str)->Result<String,u16> {
        let station=self.station.clone().ok_or(409u16)?;
        let settings=self.saved.clone().try_lock_owned().map_err(|_|409u16)?;
        let (action,body)=(action.to_owned(),body.to_owned());
        // Keep the slot until disk work finishes, even after disconnect.
        tokio::spawn(async move {station.operation(settings,&action,&body).await})
            .await.map_err(|_|500u16)?
    }
}

async fn request(node:&Node,action:&str,body:&str)->Result<String,u16> {
    match &node.source {
        Source::Local(local)=>local.setup(action,body).await,
        Source::Managed(_)=>Err(409),
        Source::Paired(peer)=>peer.call(action,body).await,
        Source::Tunnel {port,key}=>tokio::time::timeout(Duration::from_secs(6),
            http::forward(*port,key,action,body)).await.map_err(|_|504u16)?,
    }
}

// All sites must agree before creating any voter. A staged or running
// node cannot be rebound. Retry the same selection after a lost reply.
pub(super) async fn deploy(nodes:&[Arc<Node>], input:&str, check_only:bool)->Result<String,u16> {
    if input.len()>200 {return Err(400)}
    let mut targets=Vec::new();
    for part in input.split(',') {
        let (index,revision)=part.split_once('/').ok_or(400u16)?;
        let index=index.parse::<usize>().map_err(|_|400u16)?;
        let revision=revision.parse::<u64>().map_err(|_|400u16)?;
        if index>=nodes.len() || targets.iter().any(|&(i,_)|i==index) {return Err(400)}
        targets.push((index,revision));
    }
    if !matches!(targets.len(),1|3) {return Err(400)}
    let mut plan=String::new();
    for phase in ["offer","validate","stage","verify","activate"] {
        if check_only && phase=="stage" {break}
        let mut work=JoinSet::new();
        for &(i,v) in &targets {
            let node=nodes[i].clone();
            let body=format!("{v}/{plan}");
            work.spawn(async move {request(&node,phase,&body).await});
        }
        let mut offers=Vec::new();
        let mut error=None;
        while let Some(reply)=work.join_next().await {
            match reply.map_err(|_|500u16)? {
                Ok(data) if phase=="offer"=>{
                    let id=data.split(',').next().and_then(|s|s.parse::<u32>().ok()).ok_or(502u16)?;
                    offers.push((id,data));
                }
                Ok(_)=>{},
                Err(code)=>error=Some(code),
            }
        }
        if let Some(code)=error {return Err(code)}
        if phase=="offer" {
            offers.sort_by_key(|(id,_)|*id);
            plan=offers.into_iter().map(|(_,s)|s).collect::<Vec<_>>().join(";");
        }
    }
    Ok("ok".into())
}

#[cfg(test)]
mod tests;
