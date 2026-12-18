//! Opt-in loopback console. No handler is installed on the player listener.
use std::{io, sync::{Arc,Mutex}, time::{Duration,Instant}};
use tokio::{sync::Mutex as AsyncMutex, task::JoinSet};
use crate::{UnifiedEdgeHost as Host, edge_http::json_quote,
    quorum::{ArchiveRecoveryStats, Failover, Group, world::{World,ReconnectStats,CheckpointHealth}}};

mod logging;
mod settings;
mod launch;
use launch::pair;
pub use launch::Launch;
mod http;
pub use settings::Prepared;
pub use http::{Console,Key};

// Only aggregate values cross the authenticated management channel. This
// serializer is shared by the single-host and per-partition views.
fn combat_queue_json(host: &Host) -> String {
    let s = host.combat_queue_stats();
    match s.last_sample_age_ms {
        Some(age) => format!(
            r#"{{"samples":{},"p50Us":{},"p95Us":{},"maxUs":{},"ageMs":{age}}}"#,
            s.samples, s.p50_us, s.p95_us, s.max_us),
        None => "null".into(),
    }
}

fn transport_json() -> String {
    let Some(s) = crate::machine::system::snapshot() else { return "null".into() };
    let number = |n: Option<u64>| n.map_or_else(|| "null".into(), |v| v.to_string());
    let p = s.protection;
    format!(concat!(
        r#"{{"stealPeak":{},"txPeak":{},"retryPeak":{},"out":{},"retrans":{},"#,
        r#""steal":{},"burst":{},"retransmit":{},"recovering":{}}}"#),
        number(s.steal_peak.map(u64::from)), number(s.tx_peak.map(u64::from)),
        number(s.retries_peak), number(s.latest.tcp.map(|v| v.0)), number(s.latest.tcp.map(|v| v.1)),
        p.steal, p.burst, p.retransmit, p.recovering)
}

fn ingress_json(host: &Host) -> String {
    let s = host.ingress_stats();
    format!(concat!(
        r#"{{"base":{},"limit":{},"reduced":{},"reductions":{},"opens":{},"recent":{},"#,
        r#""source":{},"global":{},"capacity":{},"denied":{},"active":{},"bans":{},"#,
        r#""invalid":{},"rate":{},"untracked":{}}}"#),
        s.opens_per_second, s.current_limit(), s.reduced, s.reductions, s.accepted,
        s.recent_rejections, s.rejected_source, s.rejected_global, s.rejected_capacity,
        s.rejected_suspended, s.suspended, s.suspensions, s.invalid_signatures,
        s.rate_disconnects, s.untracked)
}

struct Active {
    host: Arc<Host>,
    epoch: u64,
    recovery: Option<(ReconnectStats, ArchiveRecoveryStats)>,
    checkpoints: Vec<CheckpointHealth>,
}

struct Local {
    log: crate::diagnostics::RunLog,
    id: u32,
    saved: Arc<AsyncMutex<settings::Saved>>,
    live: Box<dyn Fn() -> Result<Option<Active>,()> + Send + Sync>,
    world: bool,
    station: Option<Arc<launch::Station>>,
    group: Option<Group>,
    replicas: Mutex<Option<(Instant,[Option<u64>;3])>>,
    edits: Mutex<u64>,
}

enum Source {
    Local(Local),
    Tunnel { port: u16, key: Key },
    Paired(pair::Peer),
    Managed(u32),
}

pub struct Node {
    name: String,
    source: Source,
}

impl Prepared {
    fn node(self, name: &str, group: Option<Group>, live: impl Fn() -> Result<Option<Active>,()> + Send + Sync + 'static) -> Node {
        Node { name: name.into(), source: Source::Local(Local {
            log: self.saved.runtime_log(self.id),
            id: self.id, world: group.is_some(), group, station:None, live: Box::new(live),
            replicas: Mutex::new(None), edits: Mutex::new(self.saved.revision),
            saved: Arc::new(AsyncMutex::new(self.saved)),
        }) }
    }

    pub fn edge(self, name: &str, host: &Arc<Host>) -> Node {
        let weak = Arc::downgrade(host);
        self.node(name,None,move || Ok(weak.upgrade().map(|host|Active { host, epoch: 0, recovery: None, checkpoints: vec![] })))
    }

    /// Follow the supervisor across elections without holding the host open.
    pub fn world(self, name: &str, group: &Group, service: &Failover<World>) -> Node {
        let current = service.observe_host();
        self.node(name,Some(group.clone()),move || {
            Ok(current()?.map(|(host,epoch,world)|Active { host, epoch,
                recovery: Some((world.reconnect_stats(),world.archive_recovery())),
                checkpoints:world.checkpoint_health() }))
        })
    }
}

impl Node {
    /// Forward only to the first local node of another console via a fixed
    /// loopback port (e.g. an SSH forward). The browser never gets its key.
    pub fn tunnel(name: &str, port: u16, key: Key) -> Self {
        Self { name: name.into(), source: Source::Tunnel { port, key } }
    }
}

// Keep the complete health decision even when a very large world would
// exceed the 32 KiB management tunnel. Always show affected slots first.
fn checkpoint_json(mut maps: Vec<CheckpointHealth>) -> String {
    if maps.is_empty() {return "null".into()}
    maps.sort_by_key(|m| (!m.blocks_release(),m.slot));
    let blocked=maps.iter().filter(|m|m.blocks_release()).count();
    let mut rows=String::new();
    for m in &maps {
        let age=m.confirmed_age_ms.map_or_else(||"null".into(),|n|n.to_string());
        let row=format!(r#"[{},{},{},"{:?}",{age},{},{}]"#,m.slot,m.map,m.channel,
            m.state,m.consecutive_failures,m.required);
        if rows.len()+row.len()+1>16*1024 {break}
        if !rows.is_empty(){rows.push(',')}
        rows.push_str(&row);
    }
    format!(r#"{{"count":{},"blocked":{blocked},"rows":[{rows}]}}"#,maps.len())
}

impl Local {
    fn active(&self) -> Result<Option<Active>,()> {
        let active = (self.live)()?;
        if active.as_ref().is_some_and(|a|a.host.node_id().0 != self.id || a.host.world_stopping()) {return Err(())}
        Ok(active)
    }

    #[cfg(test)]
    fn snapshot(&self) -> Result<String,u16> {
        self.snapshot_with(self.saved.try_lock().map_err(|_|503u16)?.json())
    }

    fn snapshot_with(&self,settings:String)->Result<String,u16> {
        let replicas = self.replicas.lock().unwrap().as_ref()
            .filter(|(at,_)|at.elapsed()<Duration::from_secs(12))
            .map(|(_,items)|format!("[{}]",items.iter().map(|n|match n {
                None => "null".into(), Some(v) => format!("\"{v}\""),
            }).collect::<Vec<String>>().join(","))).unwrap_or_else(||"null".into());
        let status = self.active();
        let stopped = status.is_err() || (!self.world && matches!(status,Ok(None)));
        let details = if let Ok(Some(a)) = status {
            let version = self.edits.lock().unwrap();
            let host = &a.host;
            let (assessment, sizing, free) = host.owner_capacity();
            let sizing = sizing.map(|p| {
                let safe = u64::from(p.connections) * 8 / 10;
                let available = safe.saturating_sub(u64::from(p.connections).saturating_sub(free as u64));
                format!(concat!(
                    r#"{{"worker":{},"primary":{},"egress":{},"connections":{},"free":{},"#,
                    r#""shared":{},"dense":{}}}"#),
                    p.worker, p.primary, p.egress, safe, available, p.shared, p.dense)
            }).unwrap_or_else(|| "null".into());
            let net = host.egress_health();
            let storage = host.storage_health();
            let tick = host.tick_health();
            let admission = host.admission_stats();
            let number = |v: Option<u32>| v.map(|x|x.to_string()).unwrap_or_else(||"null".into());
            let pressure = assessment.and_then(|s|s.pressure).map(|s|format!("{s:?}")).unwrap_or_default();
            let warning = host.bandwidth_warning();
            let warning_kind = warning.map(|w|format!("{:?}",w.state)).unwrap_or_default();
            let recovery = a.recovery.map(|(r,s)|format!(concat!(
                r#"{{"open":{},"total":{},"rate":{},"waiting":{},"peak":{},"deferred":{},"pressure":"{:?}","#,
                r#""archives":{{"restoreUs":{},"shared":{},"disk":{},"sharedBytes":{},"avoidedReadBytes":{},"#,
                r#""pinned":{},"charged":{},"budget":{}}}}}"#),
                r.open_maps,r.total_maps,r.grants_per_second,r.waiting,r.peak_waiting,r.deferred,r.pressure,
                s.restore_us,s.shared_roles,s.disk_roles,s.shared_bytes,s.avoided_read_bytes,
                s.pinned_roles,s.charged_bytes,s.budget_bytes
            )).unwrap_or_else(||"null".into());
            format!(concat!(
                r#"{{"socket":"{}","epoch":"{}","edit":"{}","switches":{:?},"maps":{},"players":{},"recommended":{},"compute":{},"pressure":{},"#,
                r#""out":{},"target":{},"saturated":{},"warning":{},"missed":{},"busy":{},"tickUs":{},"#,
                r#""warningKind":"{}","motionQuality":"{:?}","effort":"{:?}","packingPressure":{},"delayed":{},"late":{},"thinned":{},"#,
                r#""storage":"{:?}","pending":{},"oldest":{},"failed":{},"overdue":{},"blocked":{},"#,
                r#""sizing":{},"maintenance":{},"paceSeconds":{},"batch":{},"#,
                r#""accepted":{},"timeouts":{},"entry":{},"ingress":{},"combatQueue":{},"checkpoints":{},"recovery":{}}}"#),
                host.local_addr(),a.epoch,*version,host.owner_switches(),host.mounted_world_map_count(),
                number(assessment.map(|s|s.players)),number(assessment.and_then(|s|s.recommended_players)),
                number(assessment.map(|s|s.compute_bps)),json_quote(&pressure),
                net.payload_kbps,net.target_kbps,net.saturated,json_quote(&warning.map(|w|w.to_string()).unwrap_or_default()),
                tick.missed_deadlines,tick.under_pressure,tick.last_work_us,
                warning_kind,host.motion_quality(),host.packing_effort(),host.packing_stats().egress_pressure,
                number(assessment.map(|v| v.delayed_players_bps)),number(assessment.map(|v| v.late_turns_bps)),
                assessment.is_some_and(|v| v.motion_thinned),
                storage.phase,storage.pending,storage.oldest_pending_ms,storage.failed_archives,
                storage.checkpoint_overdue(),storage.memory.blocked,
                sizing,host.in_maintenance(),host.owner_pacing(),admission.batch_per_50ms,admission.accepted,admission.timed_out,host.entry_json(),ingress_json(host),combat_queue_json(host),checkpoint_json(a.checkpoints),recovery)
        } else { "null".into() };
        let setup=self.station.as_ref().map(|s|s.status()).unwrap_or_else(||"null".into());
        let transfers=self.group.clone().or_else(||self.station.as_ref().and_then(|s|s.group()))
            .map(|group| {
                let t=group.snapshot_transfers();
                let kbps=t.send_kbps.map(|v|v.to_string()).unwrap_or_else(||"null".into());
                format!(r#"{{"local":{},"received":{},"sent":{},"full":{},"image":{},"payload":{},"streams":{},"resumed":{},"prefix":{},"kbps":{kbps}}}"#,
                    t.local,t.delta_fetches,t.delta_installs,t.full,t.image_bytes,t.payload_bytes,
                    t.streams,t.resumed,t.resumed_bytes)
            }).unwrap_or_else(||"null".into());
        let m=crate::machine::status();
        let machine=format!(r#"{{"processes":{},"hosts":{},"ceiling":{},"foreground":{},"bulk":{},"cpu":{},"memory":{},"disk":{},"congested":{},"waiting":{},"transport":{}}}"#,
            m.processes,m.hosts,m.ceiling_kbps,m.foreground_kbps,m.bulk_kbps,
            m.cpu_pressure,m.memory_pressure,m.disk_pressure,m.congested,m.waiting_for_peers,transport_json());
        Ok(format!(r#"{{"setup":{setup},"id":{},"world":{},"stopped":{stopped},"replicas":{},{},"transfers":{transfers},"machine":{machine},"live":{}}}"#,
            self.id,self.world,replicas,settings,details))
    }

    fn switches(&self, body: &str, valid: impl FnOnce()->bool) -> Result<String,u16> {
        if self.station.as_ref().is_some_and(|s|s.multiple_active()) {return Err(409)}
        let mut version = self.edits.lock().unwrap();
        let a = self.active().ok().flatten().ok_or(409u16)?;
        let mut parts = body.split('/');
        if parts.next() != Some(version.to_string().as_str()) || parts.next() != Some(a.epoch.to_string().as_str()) {
            return Err(409);
        }
        // Keep the existing authenticated, versioned live route. Changing
        // join pacing must never also change logging or packing preferences.
        if parts.clone().next() == Some("pace") {
            parts.next();
            let enable = match (parts.next(), parts.next()) {
                (Some("start"), None) => true,
                (Some("stop"), None) => false,
                _ => return Err(400),
            };
            if !valid() { return Err(503); }
            if !a.host.set_owner_pacing(enable) { return Err(409); }
            *version = version.wrapping_add(1);
            return Ok("ok".into());
        }
        let bits = |v: Option<&str>| match v.map(str::as_bytes) {
            Some([a,b,c]) if [*a,*b,*c].iter().all(|b|matches!(b,b'0'|b'1')) =>
                Ok([*a==b'1', *b==b'1', *c==b'1']),
            _ => Err(400u16),
        };
        let before = bits(parts.next())?;
        let after = bits(parts.next())?;
        if parts.next().is_some() { return Err(400); }
        if a.host.owner_switches()!=before { return Err(409); }
        if !valid() {return Err(503)}
        a.host.set_bandwidth_logging(after[0]);
        a.host.set_capacity_logging(after[1]);
        a.host.set_adaptive_packing(after[2]);
        *version = version.wrapping_add(1);
        Ok("ok".into())
    }

    async fn handle(&self, action: &str, body: &str) -> Result<String,u16> {
        self.checked(action,body,||true).await
    }

    async fn checked(&self, action:&str, body:&str, valid:impl FnOnce()->bool+Send+'static)->Result<String,u16> {
        match action {
            "log" if body.is_empty() => Ok(self.log.snapshot()),
            "incidents" if body.is_empty() => Ok(self.log.incident_bundle()),
            "state" => {
                // Joining publishes its link before activation. Briefly wait
                // for configuration commit rather than report a false outage.
                let settings=tokio::time::timeout(Duration::from_secs(1),self.saved.lock()).await.map_err(|_|503u16)?.json();
                self.snapshot_with(settings)
            }
            "live" if body.starts_with("shift/") => self.shift(body,valid).await,
            "live" if body.starts_with("host/") => self.host_change(body,valid).await,
            "live" => self.switches(body,valid),
            "preview" | "save" => {
                let mut saved = self.saved.clone().try_lock_owned().map_err(|_|409u16)?;
                let persist = action=="save";
                let text = body.to_owned();
                tokio::task::spawn_blocking(move ||saved.checked(&text,persist,valid)).await.map_err(|_|500u16)?
            }
            _ => Err(404),
        }
    }
}

#[cfg(test)]
mod tests;
