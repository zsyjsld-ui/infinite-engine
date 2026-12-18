//! Dedicated active/standby edge. All channels of a group move together.
//! Generic durable director assignments must never be mixed with this group.
use super::*;
use crate::{UnifiedEdgeConfig,UnifiedEdgeHost,WorldShardSpec,EdgeHttpRequest,EdgeHttpResponse,
    async_http_handler,critical_store::RecordKey,battle_application::BattleApplication,
    cluster_edge::HostedWorldMapShard};
use infinite_cluster::{NodeId,WorkloadDemand,durable::{Authority,ChannelKey,ImageStamp,MapImage}};
use std::{path::PathBuf,sync::Weak};
use tokio::sync::{mpsc,oneshot};
use base64ct::{Base64,Encoding};
mod entry;
pub use entry::LoginKey;
mod images;
mod checkpoints;
use checkpoints::Checkpoints;
pub use checkpoints::{CheckpointHealth, CheckpointState};
pub(crate) mod reconnect;
pub use reconnect::{Stats as ReconnectStats,Retry as ReconnectRetry,Pressure as ReconnectPressure};
use images::{Images,CONTROL};

const ENTRY_TTL_MS: u64 = 10_000;

#[derive(Clone)]
pub struct Map {
    pub archive:ArchiveSpec,
    pub demand:WorkloadDemand,
    /// Only used before the first image is published. Identical on all candidates.
    pub initial:Arc<[u8]>,
}

#[derive(Clone)]
pub struct Config {
    pub edge:UnifiedEdgeConfig,
    pub cache_parent:PathBuf,
    pub maps:Vec<Map>,
    pub checkpoint_interval:Duration,
    /// Externally reachable endpoint behind a reverse proxy, if needed.
    pub public_ws:Option<String>,
}

impl Config {
    pub fn new(edge:UnifiedEdgeConfig,cache_parent:PathBuf,maps:Vec<Map>)->Self {
        Self { edge,cache_parent,maps,checkpoint_interval:Duration::from_secs(10),public_ws:None }
    }

    // Leave existing online/dirty reservations intact. Use at most one
    // eighth of the remaining safe capacity, up to one live replica image.
    fn shared_budget(&self) -> u64 {
        let mib = self.edge.capacity.safe_memory_ceiling_mib()
            .saturating_sub(self.edge.base_memory_mib);
        let maps = self.maps.iter().map(|m| u64::from(m.demand.memory_mib) << 20).sum::<u64>();
        let online = crate::capacity::storage::memory::Budget::limit(mib);
        let spare = (u64::from(mib) << 20).saturating_sub(maps).saturating_sub(online);
        (spare / 8).min(32 << 20)
    }

    pub(crate) fn check(&mut self)->Result<[u8;32],Error> {
        self.maps.sort_by_key(|m|m.archive.slot);
        let specs:Vec<_>=self.maps.iter().map(|m|m.archive).collect();
        players::check(&self.cache_parent,&specs,true)?;
        let c=&self.edge;
        if c.node_id.0==0 || c.vpc_bind_addr.is_some() || c.cluster_secret==[0;32]
            || !(Duration::from_millis(250)..=Duration::from_secs(3600)).contains(&self.checkpoint_interval)
            || self.public_ws.as_ref().is_some_and(|url| {
                !url.starts_with("wss://") || url.len()<=6 || url.contains(['@','#','?'])
                    || url.chars().any(char::is_whitespace)
            }) { return Err(Error::Configuration); }
        let mut hash=Sha256::new().chain_update(b"world-manifest-v1");
        let (mut cpu,mut net,mut ram)=(0u64,0u64,u64::from(c.base_memory_mib));
        for item in &self.maps {
            if !(1..=images::LIMIT).contains(&item.initial.len()) { return Err(Error::Configuration); }
            let a=item.archive;
            hash.update(a.slot.to_le_bytes());
            hash.update(a.map.0.to_le_bytes());
            hash.update(a.channel.0.to_le_bytes());
            hash.update(a.hash);
            hash.update(Sha256::digest(&item.initial));
            let d=item.demand;
            cpu+=u64::from(d.cpu_millicores);
            net+=u64::from(d.egress_kbps);
            ram+=u64::from(d.memory_mib);
        }
        let cap=c.capacity;
        if cpu>u64::from(cap.safe_cpu_ceiling_mcpu())
            || net>u64::from(cap.safe_egress_ceiling_kbps())
            || ram>u64::from(cap.safe_memory_ceiling_mib()) {
            return Err(Error::Archive("world exceeds candidate CPU, egress or memory budget".into()));
        }
        Ok(hash.finalize().into())
    }
}

/// Returned exclusively by the application's trusted authentication callback.
/// The client cannot choose a slot or account by editing a URL.
#[derive(Clone,Copy)]
pub struct Admission { pub account:u64,pub slot:u16 }

type Load=Arc<dyn Fn(&MapImage)->Result<(WorldShardSpec,Box<dyn BattleApplication>),String>+Send+Sync>;
type Authorize=Arc<dyn Fn(&EdgeHttpRequest)->Option<Admission>+Send+Sync>;
type ResultTx=oneshot::Sender<Result<(),Error>>;
enum Command { Save(ResultTx), Drain(ResultTx) }

#[derive(Clone)]
pub struct World {
    host:Weak<UnifiedEdgeHost>,
    db:CriticalClient,
    fence:Arc<Fence>,
    slots:Arc<Vec<ArchiveSpec>>,
    checkpoints:Arc<Checkpoints>,
    commands:mpsc::Sender<Command>,
    queue:Arc<reconnect::Gate>,
    recovery:players::Recovery,
    epoch:u64,
    node:NodeId,
    ws:Arc<str>,
}

impl World {
    pub fn epoch(&self)->u64 { self.epoch }

    /// Route only the declared slots to this generation.
    pub fn archives(&self)->&[ArchiveSpec] {&self.slots}

    /// Per-slot application image status for this generation, separate from role archives.
    pub fn checkpoint_health(&self)->Vec<CheckpointHealth> {self.checkpoints.snapshot()}

    pub(crate) fn host(&self)->Option<Arc<UnifiedEdgeHost>> {
        self.host.upgrade().filter(|_|self.fence.ready())
    }

    pub(crate) async fn release_partition(&self)->Result<(),Error> {
        self.command(Command::Drain).await?;
        self.fence.revoke();
        Ok(())
    }
    /// Stop issuing public tickets while existing connections finish playing.
    pub fn maintenance(&self)->bool {
        self.host.upgrade().is_some_and(|h|h.in_maintenance())
    }
    // Account zero is reserved for the authenticated resource-host probe.
    // Only coarse load hints cross the broker. They never override admission.
    fn entry_hint(&self) -> String {
        let Some(host) = self.host().filter(|h| !h.world_stopping()) else {
            return r#","closed":true"#.into();
        };
        let (out, full) = host.recovery_load();
        let capacity = host.capacity_assessment();
        let admission=self.queue.signal();
        let compute = capacity.map_or(0, |c| c.compute_bps / 100).min(100).max(admission.cpu);
        let used = (u64::from(out.payload_kbps) * 100).checked_div(u64::from(out.target_kbps))
            .unwrap_or(0).min(100).max(u64::from(admission.used));
        let closed = full || host.storage_health().phase == crate::StoragePhase::Paused
            || admission.mode==reconnect::Mode::Returning;
        let slow=admission.mode==reconnect::Mode::Slow;
        let pressure = slow || out.saturated || capacity.is_some_and(|c| c.pressure.is_some()
            || c.motion_thinned || c.additional_players() == Some(0));
        format!(r#","compute":{compute},"used":{used},"pressure":{pressure},"closed":{closed},"slow":{slow}"#)
    }

    pub(crate) fn maintenance_mode(&self, paused:bool)->Result<(),u16> {
        let host=self.host.upgrade().filter(|h|self.fence.ready() && !h.world_stopping()).ok_or(409u16)?;
        host.toggle_maintenance(paused)
    }
    /// Current generation only. Does not retain any role images.
    pub fn archive_recovery(&self) -> ArchiveRecoveryStats { self.recovery.stats() }
    pub fn reconnect_stats(&self)->ReconnectStats { self.queue.stats() }
    pub fn node(&self)->NodeId { self.node }
    pub fn ws_endpoint(&self)->&str { &self.ws }

    /// Wait for the current application images to reach a majority.
    /// Role checkpoints have a separate schedule and are flushed by drain_world.
    pub async fn checkpoint(&self)->Result<(),Error> {
        self.command(Command::Save).await
    }

    async fn command(&self,cmd:fn(ResultTx)->Command)->Result<(),Error> {
        if !self.fence.ready() { return Err(Error::Stopped); }
        let (tx,rx)=oneshot::channel();
        self.commands.send(cmd(tx)).await.map_err(|_|Error::Stopped)?;
        rx.await.map_err(|_|Error::Stopped)?
    }

    /// Only after authenticating the caller and resolving its authoritative location.
    pub async fn grant(&self,player:Admission)->Result<crate::DirectMapSessionGrant,Error> {
        if player.account==0 || self.maintenance() || !self.fence.ready() { return Err(Error::Stopped); }
        let index=self.slots.binary_search_by_key(&player.slot,|slot|slot.slot).map_err(|_|Error::Configuration)?;
        let slot=self.slots[index];
        let pass=self.queue.enter(index,player).await?;
        let host=self.host.upgrade().ok_or(Error::Stopped)?;
        if !self.fence.ready() || host.world_stopping() || host.in_maintenance() { return Err(Error::Stopped); }
        let result=tokio::task::spawn_blocking(move || {
            let id=getrandom::u64().map_err(|_|Error::Stopped)?.max(1);
            let ticket=host.issue_direct_map_entry_session(player.account,id,slot.map,slot.channel,ENTRY_TTL_MS)
                .map_err(Error::Archive)?;
            Ok::<_,Error>((ticket,pass))
        }).await.map_err(|_|Error::Stopped)?;
        let (ticket,_pass)=match result {
            Err(Error::Archive(_)) if self.fence.ready() && self.queue.stats().pressure!=ReconnectPressure::Healthy=>
                return Err(self.queue.defer()),
            other=>other?,
        };
        // Cross a fresh barrier *after* admission, including any wait for the pool.
        let row=self.db.read(CONTROL).await.map_err(Error::Storage)?;
        let data=row.value.ok_or(Error::Stopped)?;
        if self.maintenance() || !self.fence.ready() || ticket.map_epoch!=self.epoch || data.len()!=60
            || data[32..40]!=self.epoch.to_le_bytes() || data[40..44]!=self.node.0.to_le_bytes() {
            return Err(Error::Stopped);
        }
        self.queue.issued();
        Ok(crate::DirectMapSessionGrant { ws_endpoint:self.ws.to_string(),..ticket })
    }

    async fn session(&self,player:Admission)->EdgeHttpResponse {
        let ticket=match self.grant(player).await {
            Ok(ticket)=>ticket,
            Err(Error::Reconnecting(r))=>return EdgeHttpResponse::new(429)
                .with_header("Retry-After",r.retry_ms.div_ceil(1000).to_string())
                .with_header("X-Reconnect-Ms",r.retry_ms.to_string())
                .with_header("X-Reconnect-Queue",r.waiting.to_string())
                .with_header("Access-Control-Expose-Headers","Retry-After, X-Reconnect-Ms, X-Reconnect-Queue")
                .with_header("Cache-Control","no-store"),
            Err(_)=>return unavailable(),
        };
        let mut fields=format!(r#""ws":{},"token":"{}","mapId":{},"channelId":{},"mapEpoch":"{}","maintenanceCheck":true,"nodeId":{},"ticketTtlMs":{ENTRY_TTL_MS}"#,
            crate::edge_http::json_quote(&ticket.ws_endpoint),Base64::encode_string(&ticket.token_bytes),
            ticket.map_id.0,ticket.channel_id.0,ticket.map_epoch,self.node.0);
        if let Some(keys)=ticket.bootstrap_keys {
            fields.push_str(&format!(r#","wireBootstrap":"{}""#,Base64::encode_string(&keys)));
        }
        #[cfg(feature="webtransport")]
        if let Some(host)=self.host.upgrade().filter(|h|h.ws_endpoint()==self.ws_endpoint()) {
            if let (Some(wt),Some(pin))=(host.webtransport_endpoint(),host.webtransport_cert_hash_sha256()) {
                fields.push_str(&format!(r#","wt":{},"wtCertHashSha256":"{}","wtCommandAssist":1"#,
                    crate::edge_http::json_quote(wt),Base64::encode_string(&pin)));
            }
        }
        EdgeHttpResponse::json(200,format!("{{{fields}}}")).with_header("Cache-Control","no-store")
    }
}

fn unavailable()->EdgeHttpResponse {
    EdgeHttpResponse::new(503).with_header("Retry-After","1").with_header("Cache-Control","no-store")
}

struct Owner {
    task:JoinHandle<()>, pump:JoinHandle<()>, _store:CriticalStore,
    fence:Arc<Fence>, host:Arc<UnifiedEdgeHost>,
}
impl Drop for Owner {
    fn drop(&mut self) {
        self.fence.revoke();
        self.host.request_stop();
        self.task.abort();
        self.pump.abort();
    }
}

impl Failover<World> {
    pub(crate) fn observe_host(&self) -> impl Fn() -> Result<Option<(Arc<UnifiedEdgeHost>,u64,World)>,()> + Send + Sync + use<> {
        let watch=self.state.clone();
        move || {
            watch.has_changed().map_err(|_|())?;
            let guard=watch.borrow();
            let Some(session)=guard.as_ref() else { return Ok(None) };
            let world=&session.client;
            if !world.fence.ready() { return Ok(None); }
            Ok(world.host.upgrade().map(|h|(h,world.epoch(),world.clone())))
        }
    }

    // A standby may be restoring its first session when the operator asks
    // it to leave. Let acquisition settle. Never abort a newly live session.
    pub(crate) async fn retire(&mut self, epoch:u64, limit:Duration)->Result<(),Error> {
        if epoch!=0 {
            // A stale management request must neither disable re-election
            // nor drain a replacement published after the epoch check.
            let session = {
                let state = self.state.borrow();
                let session = state.as_ref().filter(|s| s.client.epoch() == epoch && s.alive.valid())
                    .ok_or(Error::Stopped)?;
                self.retiring.store(true, Ordering::Release);
                session.clone()
            };
            return self.drain_session(session, limit).await;
        }
        self.retiring.store(true,Ordering::Release);
        let started=tokio::time::Instant::now();
        while !self.task.is_finished() {
            if self.active().is_some() {
                self.retiring.store(false,Ordering::Release);
                return Err(Error::Stopped);
            }
            if started.elapsed()>=limit {return Err(Error::Stopped)}
            sleep(Duration::from_millis(30)).await;
        }
        Ok(())
    }

    /// Use this for planned stops. Retain the supervisor and retry on timeout.
    /// Dropping the supervisor or calling shutdown directly simulates a crash.
    pub async fn drain_world(&mut self,limit:Duration)->Result<(),Error> {
        let session=self.active().ok_or(Error::Stopped)?;
        self.drain_session(session, limit).await
    }

    async fn drain_session(&mut self, session: Session<World>, limit: Duration) -> Result<(), Error> {
        timeout(limit,session.client.command(Command::Drain)).await.map_err(|_|Error::Stopped)??;
        {
            // Keep publication serialized with the final check. A delayed
            // drain acknowledgement cannot authorize stopping a new owner.
            let state = self.state.borrow();
            if !state.as_ref().is_some_and(|s| Arc::ptr_eq(&s.alive, &session.alive) && s.alive.valid()) {
                return Err(Error::Stopped);
            }
            self.retiring.store(true, Ordering::Release);
            session.alive.revoke();
            self.task.abort();
        }
        while !self.task.is_finished() { tokio::task::yield_now().await; }
        Ok(())
    }
}

impl Group {
    /// Start this on each candidate. The application supplies the image loader
    /// and authenticates GET /session. Other HTTP requests go to edge.http_handler.
    pub fn worlds(&self,mut config:Config,
        load:impl Fn(&MapImage)->Result<(WorldShardSpec,Box<dyn BattleApplication>),String>+Send+Sync+'static,
        authorize:impl Fn(&EdgeHttpRequest)->Option<Admission>+Send+Sync+'static,
    )->Result<Failover<World>,Error> {
        if self.layout!=Layout::World { return Err(Error::Configuration); }
        let manifest=config.check()?;
        self.tail.flow.configure(config.edge.capacity.safe_egress_ceiling_kbps());
        let (load,auth,history)=(Arc::new(load),Arc::new(authorize),self.history);
        Ok(self.supervise(move |log|start(log,config.clone(),manifest,history,load.clone(),auth.clone())))
    }
}

async fn start(log:CriticalJournal<Mirror>,mut config:Config,manifest:[u8;32],history:[u8;16],
    load:Load,authorize:Authorize)->Result<(Owner,World),Error>
{
    let queue=reconnect::Gate::new(&config);
    let flow=log.backend().group.tail.flow.clone();
    let (fence,term)=(log.backend().alive.clone(),log.backend().term);
    let rows=log.backend().rows.clone();
    // Reject drift before the archive loader can create a new slot.
    if let Some(existing)=rows.get(&CONTROL) {
        if existing.get(9..41)!=Some(manifest.as_slice()) { return Err(Error::Configuration); }
    }
    let slots:Arc<Vec<_>>=Arc::new(config.maps.iter().map(|m|m.archive).collect());
    let budget=config.shared_budget();
    let (store,archives)=players::restore(log,history,config.cache_parent,slots.as_ref().clone(),true,budget).await?;
    let db=store.client();
    let node=config.edge.node_id;
    let mut images=Images::open(db.clone(),&rows,manifest)?;
    drop(rows);
    let epoch=images.bind(manifest,node,term).await?;
    let fallback=config.edge.http_handler.take();
    let origins=Arc::new(config.edge.allowed_origins.clone().unwrap_or_default());
    // Never let a ticket from an earlier instance (even at the same
    // address and node ID) enter a new hosted generation.
    config.edge.cluster_secret=Sha256::new().chain_update(b"world-tickets-v1")
        .chain_update(config.edge.cluster_secret).chain_update(history)
        .chain_update(term.to_le_bytes()).finalize().into();
    let host=Arc::new(UnifiedEdgeHost::start_world(config.edge,fence.clone(),queue.clone()).await.map_err(Error::Archive)?);
    let mut required=Vec::with_capacity(slots.len());
    for map in config.maps {
        let a=map.archive;
        let key=ChannelKey { map:a.map,channel:a.channel };
        let authority=Authority {key,node,epoch};
        let image=match images.read(a.slot,authority)? {
            Some(image)=>image,
            None=>{
                images.save(a.slot,&map.initial).await?;
                images.read(a.slot,authority)?.ok_or(Error::Stopped)?
            }
        };
        let archive=archives.take(a.slot).ok_or(Error::Stopped)?;
        let (target,load)=(host.clone(),load.clone());
        let needs_image=tokio::task::spawn_blocking(move || {
            let (spec,app)=load(&image).map_err(Error::Archive)?;
            let required=app.requires_world_checkpoint();
            if spec.map.hash!=a.hash { return Err(Error::Configuration); }
            target.mount_archived_world_shard(HostedWorldMapShard {
                map_id:a.map,channel_id:a.channel,map_epoch:epoch,demand:map.demand,
            },spec,app,archive).map_err(Error::Archive)?;
            Ok::<_,Error>(required)
        }).await.map_err(|_|Error::Stopped)??;
        required.push(needs_image);
    }
    let checkpoints=Arc::new(Checkpoints::new(slots.clone(),required,config.checkpoint_interval));
    let inventory=host.control_inventory().ok_or(Error::Stopped)?;
    if inventory.node!=node || inventory.maps.len()!=slots.len() || slots.iter().any(|a|
        inventory.maps.get(&ChannelKey{map:a.map,channel:a.channel})!=Some(&epoch)) {
        return Err(Error::Stopped);
    }
    let (commands,rx)=mpsc::channel(8);
    let ws=config.public_ws.unwrap_or_else(||host.ws_endpoint().to_owned()).into();
    let client=World {host:Arc::downgrade(&host),db:db.clone(),fence:fence.clone(),
        slots,checkpoints:checkpoints.clone(),queue:queue.clone(),recovery:archives.recovery.clone(),commands,epoch,node,ws};
    let service=client.clone();
    host.set_http_handler(Some(async_http_handler(move |request| {
        let (service,auth,other,origins)=(service.clone(),authorize.clone(),fallback.clone(),origins.clone());
        async move {
            if request.path!="/session" && request.path!="/session/maintenance" {
                return match other {
                    Some(handler)=>handler.handle(request).await,
                    None=>EdgeHttpResponse::not_found(),
                };
            }
            if request.method!="GET" { return EdgeHttpResponse::new(405); }
            let origin=request.header("origin");
            if !origins.is_empty() && origin.is_some_and(|o|!origins.iter().any(|s|s==o)) {
                return EdgeHttpResponse::forbidden("unexpected origin");
            }
            let response=match auth(&request) {
                Some(p) if request.path=="/session/maintenance" && !service.archives().iter().any(|s|s.slot==p.slot)=>unavailable(),
                Some(p) if request.path=="/session/maintenance"=>
                    EdgeHttpResponse::json(200,format!(r#"{{"maintenance":{},"epoch":"{}"{}}}"#,
                        service.maintenance(),service.epoch(),if p.account==0 {service.entry_hint()} else {String::new()}))
                        .with_header("Cache-Control","no-store"),
                Some(_) if service.maintenance()=>EdgeHttpResponse::new(503)
                    .with_header("X-World-Maintenance","1").with_header("Retry-After","15")
                    .with_header("Access-Control-Expose-Headers","X-World-Maintenance, Retry-After")
                    .with_header("Cache-Control","no-store"),
                Some(player)=>service.session(player).await,
                None=>EdgeHttpResponse::unauthorized("authentication required").with_header("Cache-Control","no-store"),
            }.with_header("Connection","close");
            if let Some(value)=origin.filter(|o|*o!="null" && origins.iter().any(|s|s==o)) {
                return response.with_header("Access-Control-Allow-Origin",value)
                    .with_header("Access-Control-Allow-Credentials","true").with_header("Vary","Origin");
            }
            response
        }
    })));
    db.read(CONTROL).await.map_err(Error::Storage)?;
    if !fence.valid() { return Err(Error::Stopped); }
    fence.publish();
    let (target,proof)=(host.clone(),fence.clone());
    let pump=tokio::spawn(async move { queue.run(&target,&proof,&flow).await; });
    let owner_host = host.clone();
    let guard=Running(fence.clone());
    let task=tokio::spawn(async move {
        let _stop=guard;
        drive(host,checkpoints,images,rx,config.checkpoint_interval,&_stop.0).await;
    });
    Ok((Owner {task,pump,_store:store,fence,host:owner_host},client))
}

struct Running(Arc<Fence>);
impl Drop for Running {
    fn drop(&mut self) { self.0.revoke(); }
}

async fn drive(host:Arc<UnifiedEdgeHost>,checkpoints:Arc<Checkpoints>,mut images:Images,
    mut commands:mpsc::Receiver<Command>,period:Duration,fence:&Fence)
{
    let mut timer=tokio::time::interval_at(tokio::time::Instant::now()+checkpoints.first_delay(),period);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut monitor=tokio::time::interval(BEAT);
    let mut draining=false;
    let mut drained=false;
    loop {
        let command=tokio::select! {
            _=timer.tick(),if !draining=>None,
            _=monitor.tick(),if !draining=>{
                if host.world_stopping() || !host.failed_world_maps().is_empty() { break; }
                continue;
            }
            request=commands.recv()=>match request { Some(request)=>Some(request),None=>break },
        };
        let reply=match command {
            Some(Command::Drain(tx)) if drained=>{
                // The original waiter may have timed out during the final
                // capture. The simulation is stopped and cannot get dirtier.
                let _=tx.send(if fence.ready() {Ok(())} else {Err(Error::Stopped)});
                continue;
            }
            Some(Command::Drain(tx))=>{
                draining=true;
                if let Err(e)=host.flush_world_for_stop().await {
                    let _=tx.send(Err(Error::Archive(e)));
                    continue;
                }
                Some(tx)
            }
            Some(Command::Save(tx)) if draining=>{ let _=tx.send(Err(Error::Stopped)); continue; }
            Some(Command::Save(tx))=>Some(tx),
            None=>None,
        };
        let result=checkpoints.capture(&host,fence,&mut images).await;
        if let Err(e)=&result { eprintln!("部分地图快照未确认，请检查对应恢复点。{e:?}"); }
        if draining && result.is_ok() { drained=true; }
        if let Some(tx)=reply { let _=tx.send(result); }
    }
}

#[cfg(test)]
mod tests;
