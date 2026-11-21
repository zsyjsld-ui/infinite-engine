//! Clean production-grade `BattleApplication` world host (`WorldHostConfig`,
//! `run_world_host`, `run_secured_world_host`).
//!
//! Decouples authoritative `NB01` / `IC v9` / `IS` / `IP` / `NA01` + `ISG1` world
//! hosting from `battle_service`'s historical G3 synthetic training-arena fixtures
//! (`abilities: 0..=8`, dummy respawns, reserved skill IDs `1..=15`, and arena
//! auto-recovery periodic effects). All gameplay loadouts, NPC populations,
//! interaction policies, and persistence hooks belong strictly to `BattleApplication`.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    net::{IpAddr, Ipv4Addr},
    num::{NonZeroU16, NonZeroU32},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use futures_util::{SinkExt, StreamExt};
use infinite_core::{
    CadenceGrace, CadenceTiming, CombatAttributes, ComponentScope, ConnectionId, EntityId,
    GridPosition, HealthError, NetworkBudget, NetworkNoticeKind, RouteCheckpoint, ViewRect,
    MAX_COMBAT_SYNC_PACKET_BYTES, MAX_COMPONENT_PACKET_BYTES,
};
use infinite_protocol::{
    application as app_wire,
    battle::{self, Command, Owner},
    state_delta::StateEncoder,
    wire,
};
use infinite_runtime::{
    ActorView, AreaRule, AutonomyConfig, BattleError, BattleInput, BattleRuntime, BattleSkill,
    CastWaitPolicy, ChasePolicy, Config as MovementConfig, ControlToken, Input, MovementRuntime,
    Phase, RuntimeError, TargetedAttack,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot, watch, Semaphore},
    time::timeout,
};
use tokio_tungstenite::{
    accept_hdr_async_with_config,
    tungstenite::{
        handshake::server::{ErrorResponse, Request, Response},
        protocol::{CloseFrame, WebSocketConfig},
        Message,
    },
};

use crate::{
    application_requests::{RequestError, RequestWindow},
    battle_application::BattleApplication,
    guard_session::{InboundFrameOutcome, ServerGuardConfig, SessionGuardContext},
    service::{Account, Options},
    visibility::BattleVisibility,
};

pub use crate::battle_service::AdmissionConfig;

const SEND_TIMEOUT: Duration = Duration::from_millis(500);
const DEFAULT_MAX_CONNECTIONS: usize = 64;
const DEFAULT_MAX_CONTROLLERS: usize = 288;
const DEFAULT_HIT_CAPACITY: usize = 4096;
const DEFAULT_LIFECYCLE_CAPACITY: usize = 128;

pub struct WorldHostConfig {
    pub options: Options,
    pub bind_addr: IpAddr,
    pub allow_non_loopback_origin: bool,
    pub max_connections: usize,
    pub max_controllers: usize,
    pub hit_capacity: usize,
    pub lifecycle_capacity: usize,
    pub view_half_width: i32,
    pub view_half_height: i32,
    pub cadence_grace: CadenceGrace,
    pub chase_policy: ChasePolicy,
    pub default_attack: TargetedAttack,
    pub default_area: Option<AreaRule>,
    pub default_player_max_health: NonZeroU32,
    pub admission: AdmissionConfig,
    /// Enable `Bandwidth 2.0`: `IS\x03` compact slot-delta motion wire + `ITB1` per-tick
    /// multi-channel frame coalescing (single `ISG1` envelope + single WebSocket/TCP send).
    pub bandwidth_v2: bool,
    /// Optional two-ring distance-tiered AOI frequency policy (`内圈 20Hz + 外圈降频预加载`).
    pub motion_lod: Option<infinite_core::MotionLodPolicy>,
}

impl WorldHostConfig {
    pub fn new(options: Options) -> Self {
        Self {
            options,
            bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
            allow_non_loopback_origin: false,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            max_controllers: DEFAULT_MAX_CONTROLLERS,
            hit_capacity: DEFAULT_HIT_CAPACITY,
            lifecycle_capacity: DEFAULT_LIFECYCLE_CAPACITY,
            view_half_width: 16_384,
            view_half_height: 12_288,
            cadence_grace: CadenceGrace {
                maximum: 80,
                divisor: NonZeroU32::new(10).unwrap(),
            },
            chase_policy: ChasePolicy::default(),
            default_attack: TargetedAttack {
                skill: 0,
                timing_ms: CadenceTiming {
                    cooldown: 500,
                    recovery: None,
                },
                windup_ms: 150,
                range: 1536,
                damage: NonZeroU32::new(10).unwrap(),
                require_sight: true,
            },
            default_area: None,
            default_player_max_health: NonZeroU32::new(100).unwrap(),
            admission: AdmissionConfig::default(),
            bandwidth_v2: false,
            motion_lod: None,
        }
    }

    pub fn enable_bandwidth_v2(&mut self, lod: Option<infinite_core::MotionLodPolicy>) {
        self.bandwidth_v2 = true;
        self.motion_lod = lod;
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.max_connections == 0
            || self.max_connections > 1024
            || self.max_controllers < self.max_connections
            || self.max_controllers > 4096
            || self.hit_capacity == 0
            || self.lifecycle_capacity == 0
            || self.view_half_width <= 0
            || self.view_half_height <= 0
        {
            return Err("world host capacity bounds".into());
        }
        if self.admission.effect_work.get() as usize > infinite_core::MAX_EFFECT_WORK
            || self.admission.maximum_wait_ticks == 0
            || self.admission.cast_attempts_per_step == 0
            || self.admission.cast_attempts_per_step > self.max_controllers
        {
            return Err("world host admission configuration".into());
        }
        let o = &self.options;
        if o.instance == 0
            || o.instance > u64::MAX - 1_000_000
            || o.accounts.is_empty()
            || o.accounts.len() > 4096
            || o.origin.trim().is_empty()
            || o.accounts.iter().any(|a| a.id == 0 || a.id >= u64::MAX - 32)
        {
            return Err("world host options".into());
        }
        if !self.allow_non_loopback_origin
            && !o.origin.starts_with("http://127.0.0.1:")
            && !o.origin.starts_with("http://localhost:")
        {
            return Err("world host loopback origin required unless allow_non_loopback_origin is set".into());
        }
        Ok(())
    }
}

fn view_at(p: GridPosition, half_w: i32, half_h: i32) -> ViewRect {
    ViewRect {
        min: GridPosition {
            x: p.x.saturating_sub(half_w),
            y: p.y.saturating_sub(half_h),
        },
        max: GridPosition {
            x: p.x.saturating_add(half_w),
            y: p.y.saturating_add(half_h),
        },
    }
}

struct Snapshot {
    view: ActorView,
    cursor: Option<RouteCheckpoint>,
    sample_us: u64,
    owner: Owner,
}

#[derive(Default)]
struct OwnerGate {
    last: Option<(ActorView, Owner)>,
}

impl OwnerGate {
    fn due(&self, view: ActorView, owner: Owner, bandwidth_v2: bool) -> bool {
        let Some((old, old_owner)) = self.last else {
            return true;
        };
        let arrived = matches!(view.input, Input::Goal(_) | Input::RouteGoal(_))
            && view.phase == Phase::Arrived;
        let active_motion = view.input != Input::Stop && !arrived;
        if !bandwidth_v2 {
            if active_motion || view.tick.0.saturating_sub(old.tick.0) >= 5 {
                return true;
            }
            let mut comparable = view;
            comparable.tick = old.tick;
            comparable.lease_left = old.lease_left;
            return comparable != old || owner != old_owner;
        }
        if owner != old_owner {
            return true;
        }
        if matches!(view.input, Input::Direction { .. }) && view.lease_left <= 4 {
            return true;
        }
        let mut comparable = view;
        comparable.tick = old.tick;
        comparable.lease_left = old.lease_left;
        if active_motion && view.phase == Phase::Running && old.phase == Phase::Running {
            comparable.position = old.position;
            comparable.direction_remainder = old.direction_remainder;
        }
        if comparable != old {
            return true;
        }
        let stride = if active_motion { 2 } else { 20 };
        view.tick.0.saturating_sub(old.tick.0) >= stride
    }

    fn published(&mut self, view: ActorView, owner: Owner) {
        self.last = Some((view, owner));
    }
}

enum Inbound {
    Command(Command),
    Application(app_wire::Request),
    Ack([u8; 20]),
}

struct Join {
    account: Account,
    token: ControlToken,
    inputs: mpsc::Receiver<Inbound>,
    states: watch::Sender<Option<Arc<Snapshot>>>,
    packets: mpsc::Sender<Vec<u8>>,
    reply: oneshot::Sender<Result<(u64, EntityId, GridPosition), String>>,
}

struct Peer {
    token: ControlToken,
    inputs: mpsc::Receiver<Inbound>,
    states: watch::Sender<Option<Arc<Snapshot>>>,
    packets: mpsc::Sender<Vec<u8>>,
    visibility: ConnectionId,
    owner_gate: OwnerGate,
    application: RequestWindow,
    deferred: Option<Inbound>,
}

#[derive(Default)]
struct Counters {
    accepted: AtomicU64,
    closed: AtomicU64,
    received_bytes: AtomicU64,
    sent_bytes: AtomicU64,
    states: AtomicU64,
    deltas: AtomicU64,
    encode_ns: AtomicU64,
    history_peak: AtomicU64,
    exit_counts: [AtomicU64; 8],
}

#[derive(Default)]
struct Metrics {
    idle_skipped: u64,
    idle_ns: u128,
    ticks: u64,
    commands: u64,
    rejected: u64,
    events: u64,
    work: u64,
    total_ns: u128,
    max_ns: u128,
    late: u64,
    histogram: Vec<u64>,
    acks: u64,
    input_depth: usize,
    budget_exhausted: u64,
    simulate_ns: u128,
    application_ns: u128,
    owner_ns: u128,
    capture_ns: u128,
    poll_ns: u128,
    cache_sample_peak: usize,
    queue_sample_peak: usize,
    retries: usize,
    blocked: usize,
    notice_counts: [u64; 7],
    observe_failures: u64,
    input_retire_counts: [u64; 11],
}

impl Metrics {
    fn percentile_us(&self, p: u64) -> u64 {
        self.percentile_permille(p * 10)
    }

    fn percentile_permille(&self, p: u64) -> u64 {
        if self.ticks == 0 {
            return 0;
        }
        let target = (u128::from(self.ticks) * u128::from(p) + 999) / 1000;
        let mut sum = 0u128;
        for (i, &n) in self.histogram.iter().enumerate() {
            sum += u128::from(n);
            if sum >= target {
                return if i + 1 == self.histogram.len() {
                    ((self.max_ns + 999) / 1000) as u64
                } else {
                    (i as u64 + 1) * 50
                };
            }
        }
        0
    }

    fn extended_json(&self, c: &Counters) -> String {
        let r = |a: &AtomicU64| a.load(Ordering::Relaxed);
        format!(
            concat!(
                "{{\"ticks\":{},\"commands\":{},\"rejected_inputs\":{},\"combat_events\":{},",
                "\"navigation_work\":{},\"tick_mean_us\":{},\"tick_max_us\":{},\"late_over_50ms\":{},",
                "\"connections\":{},\"closed\":{},\"received_payload_bytes\":{},\"sent_payload_bytes\":{},",
                "\"owner_states\":{},\"owner_deltas\":{},\"owner_encode_ns\":{},\"owner_history_peak_bytes\":{},",
                "\"connection_exit_counts\":{:?},\"network_notice_counts\":{:?},\"observe_failures\":{},",
                "\"input_retire_counts\":{:?},\"tick_p50_us_upper\":{},\"tick_p95_us_upper\":{},",
                "\"tick_p99_us_upper\":{},\"tick_p999_us_upper\":{},\"inbound_acks\":{},",
                "\"max_input_depth\":{},\"input_budget_exhausted_ticks\":{},\"simulate_ns\":{},",
                "\"owner_snapshot_ns\":{},\"capture_observe_ns\":{},\"poll_ns\":{},",
                "\"sampled_sync_cache_peak_bytes\":{},\"sampled_packet_queue_peak\":{},",
                "\"retries\":{},\"blocked_writes\":{},\"idle_skipped_ticks\":{},",
                "\"idle_cpu_ns\":{},\"application_ns\":{}}}\n"
            ),
            self.ticks,
            self.commands,
            self.rejected,
            self.events,
            self.work,
            self.total_ns as f64 / self.ticks.max(1) as f64 / 1000.0,
            self.max_ns as f64 / 1000.0,
            self.late,
            r(&c.accepted),
            r(&c.closed),
            r(&c.received_bytes),
            r(&c.sent_bytes),
            r(&c.states),
            r(&c.deltas),
            r(&c.encode_ns),
            r(&c.history_peak),
            c.exit_counts.each_ref().map(|v| v.load(Ordering::Relaxed)),
            self.notice_counts,
            self.observe_failures,
            self.input_retire_counts,
            self.percentile_us(50),
            self.percentile_us(95),
            self.percentile_us(99),
            self.percentile_permille(999),
            self.acks,
            self.input_depth,
            self.budget_exhausted,
            self.simulate_ns,
            self.owner_ns,
            self.capture_ns,
            self.poll_ns,
            self.cache_sample_peak,
            self.queue_sample_peak,
            self.retries,
            self.blocked,
            self.idle_skipped,
            self.idle_ns,
            self.application_ns,
        )
    }
}

fn connection_exit(result: &Result<(), &str>) -> usize {
    match *result {
        Ok(()) => 0,
        Err("owner ACK timeout") => 1,
        Err("stream ended") => 2,
        Err("owner ended") => 3,
        Err("stream send timeout" | "owner send timeout" | "pong timeout" | "welcome timeout") => 4,
        Err("rate limit") => 5,
        Err("stream ACK identity" | "stream ACK not sent" | "ACK epoch" | "owner ACK not sent") => 6,
        Err(_) => 7,
    }
}

fn notice_index(kind: NetworkNoticeKind) -> usize {
    match kind {
        NetworkNoticeKind::Disconnected => 0,
        NetworkNoticeKind::AckTimeout => 1,
        NetworkNoticeKind::BlockedTimeout => 2,
        NetworkNoticeKind::InvalidWriter => 3,
        NetworkNoticeKind::EncodeFailed(_) => 4,
        NetworkNoticeKind::MotionEncodeFailed(_) => 5,
        NetworkNoticeKind::ComponentEncodeFailed(_) => 6,
    }
}

fn validate_application_treatments(
    application: &dyn BattleApplication,
    account: u64,
) -> Result<(), String> {
    let skills = application.treatment_skills(account);
    let resource = application.initial_resource(account);
    if resource.is_some_and(|r| r.current > r.maximum) {
        return Err("initial resource exceeds maximum".into());
    }
    if skills.len() > infinite_core::MAX_CADENCE_SKILLS {
        return Err("application treatment skill capacity".into());
    }
    let mut ids = BTreeSet::new();
    for skill in skills {
        if !ids.insert(skill.id) {
            return Err("duplicate application treatment skill".into());
        }
        if skill.timing_ms.cooldown == 0
            || skill.timing_ms.recovery.is_some_and(|(_, ms)| ms == 0)
        {
            return Err("application treatment timing".into());
        }
    }
    Ok(())
}

fn install_fresh_player_baseline(
    b: &mut BattleRuntime,
    token: ControlToken,
    account: u64,
    max_health: NonZeroU32,
    attack: TargetedAttack,
    area: Option<AreaRule>,
    application: &dyn BattleApplication,
) -> Result<(), String> {
    let resource = application
        .initial_resource(account)
        .unwrap_or(infinite_core::ResourceState {
            current: 100,
            maximum: 100,
        });
    let configure = |b: &mut BattleRuntime| -> Result<(), BattleError> {
        b.set_area_rule(token, area)?;
        b.configure_attributes(
            token,
            CombatAttributes {
                attack: attack.damage.get(),
                break_power: 0,
                defense: 0,
                maximum_health: max_health,
                maximum_resource: resource.maximum,
                level: NonZeroU16::new(1).unwrap(),
            },
        )?;
        b.resolve_attributes();
        b.configure_resource(token, resource.current, resource.maximum)?;
        for &skill in application.treatment_skills(account) {
            b.grant_skill(token, BattleSkill::Treatment(skill))?;
        }
        b.enable_components(token, ComponentScope::Nearby)?;
        b.set_perception_target(token, true)?;
        Ok(())
    };
    configure(b).map_err(|e| format!("player baseline: {e:?}"))
}

fn retire(
    id: u64,
    peers: &mut BTreeMap<u64, Peer>,
    b: &mut BattleRuntime,
    v: &mut BattleVisibility,
    application: &mut dyn BattleApplication,
) -> Result<(), String> {
    if let Some(p) = peers.remove(&id) {
        let entity = b
            .movement()
            .view(id)
            .map_err(|e| format!("retire identity: {e:?}"))?
            .entity;
        application.session_closed(p.token, entity)?;
        b.revoke(p.token).map_err(|e| format!("revoke: {e:?}"))?;
        drop(v.remove(p.visibility).map_err(|e| format!("remove: {e:?}"))?);
    }
    Ok(())
}

struct SimSpec {
    max_connections: usize,
    view_half_w: i32,
    view_half_h: i32,
    default_attack: TargetedAttack,
    default_area: Option<AreaRule>,
    default_max_hp: NonZeroU32,
    bandwidth_v2: bool,
    motion_lod: Option<infinite_core::MotionLodPolicy>,
}

fn simulate_world(
    mut b: BattleRuntime,
    mut joins: mpsc::Receiver<Join>,
    stop: Arc<AtomicBool>,
    start: Instant,
    stream: u64,
    spec: SimSpec,
    mut application: Box<dyn BattleApplication>,
) -> Result<Metrics, String> {
    let mut peers = BTreeMap::<u64, Peer>::new();
    let mut visibility = BattleVisibility::for_battle(stream, spec.max_connections, &b)
        .map_err(|e| format!("visibility: {e:?}"))?;
    if spec.bandwidth_v2 {
        visibility.configure_bandwidth_v2(true, spec.motion_lod);
    }
    let mut m = Metrics {
        histogram: vec![0; 4001],
        ..Metrics::default()
    };
    let mut next = start + Duration::from_millis(50);
    let mut input_cursor = 0usize;
    let mut owner_cursor = 0usize;

    let mut application_players = Vec::with_capacity(spec.max_connections);
    let mut peer_ids = Vec::with_capacity(spec.max_connections);
    let mut remove = Vec::with_capacity(spec.max_connections);
    let mut failed = Vec::with_capacity(spec.max_connections);

    while !stop.load(Ordering::Acquire) {
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
        let now = Instant::now();
        if now.duration_since(next) > Duration::from_millis(50) {
            m.late += 1;
        }
        if now.duration_since(next) > Duration::from_millis(200) {
            next = now;
        }
        next += Duration::from_millis(50);
        let begin = Instant::now();

        for _ in 0..16 {
            let Ok(j) = joins.try_recv() else { break };
            if j.reply.is_closed() {
                continue;
            }
            retire(j.token.id, &mut peers, &mut b, &mut visibility, application.as_mut())?;
            let fresh = b.view(j.token.id).is_err();
            let attached = if !fresh {
                b.renew(j.token).map(|_| ())
            } else {
                b.attach(
                    j.token,
                    j.account.position,
                    j.account.speed,
                    spec.default_max_hp.get(),
                    spec.default_max_hp,
                    spec.default_attack,
                )
                .map(|_| ())
            };
            if let Err(e) = attached {
                let _ = j.reply.send(Err(format!("admission: {e:?}")));
                continue;
            }
            if fresh {
                if let Err(e) = install_fresh_player_baseline(
                    &mut b,
                    j.token,
                    j.account.id,
                    spec.default_max_hp,
                    spec.default_attack,
                    spec.default_area,
                    application.as_ref(),
                ) {
                    let _ = b.revoke(j.token);
                    let _ = j.reply.send(Err(e));
                    continue;
                }
            }
            let pre_actor = b
                .movement()
                .view(j.token.id)
                .map_err(|e| format!("joined: {e:?}"))?;
            let app_start = Instant::now();
            let admitted = application.admit_session(&mut b, j.account.id, j.token, pre_actor.entity)?;
            m.application_ns += app_start.elapsed().as_nanos();
            if !admitted {
                application.session_closed(j.token, pre_actor.entity)?;
                b.revoke(j.token)
                    .map_err(|e| format!("admission revoke: {e:?}"))?;
                let _ = j.reply.send(Err("application capacity".into()));
                continue;
            }
            // Re-read post-admission actor view so persistent saved-coordinate
            // relocation inside `admit_session` anchors camera & `ISG1` witness!
            let actor = b
                .movement()
                .view(j.token.id)
                .map_err(|e| format!("joined post-admit: {e:?}"))?;
            let cam = view_at(actor.position, spec.view_half_w, spec.view_half_h);
            match visibility.attach_owner(cam, actor.entity, j.packets.clone()) {
                Ok((id, s)) => {
                    peers.insert(
                        j.token.id,
                        Peer {
                            token: j.token,
                            inputs: j.inputs,
                            states: j.states,
                            packets: j.packets,
                            visibility: id,
                            owner_gate: OwnerGate::default(),
                            application: RequestWindow::new(j.token.epoch),
                            deferred: None,
                        },
                    );
                    let _ = j.reply.send(Ok((s, actor.entity, actor.position)));
                }
                Err(e) => {
                    application.session_closed(j.token, actor.entity)?;
                    b.revoke(j.token)
                        .map_err(|e| format!("admission revoke: {e:?}"))?;
                    let _ = j.reply.send(Err(format!("visibility: {e:?}")));
                }
            }
        }

        let app_start = Instant::now();
        application.before_commands(&mut b)?;
        m.application_ns += app_start.elapsed().as_nanos();

        peer_ids.clear();
        peer_ids.extend(peers.keys().copied());
        remove.clear();
        let mut allowance = 128usize;
        let first = input_cursor;

        for offset in 0..peer_ids.len() {
            let index = (first + offset) % peer_ids.len();
            let id = peer_ids[index];
            let p = peers.get_mut(&id).unwrap();
            m.input_depth = m.input_depth.max(p.inputs.len());
            let mut invalid = p.states.is_closed();
            let mut retire_reason = 0;

            for _ in 0..16 {
                if invalid || allowance == 0 {
                    break;
                }
                match p.deferred.take().map_or_else(|| p.inputs.try_recv(), Ok) {
                    Ok(Inbound::Ack(ack)) => {
                        allowance -= 1;
                        m.acks += 1;
                        if visibility.acknowledge(p.visibility, &ack).is_err() {
                            invalid = true;
                            retire_reason = 1;
                        }
                    }
                    Ok(Inbound::Application(c)) => {
                        allowance -= 1;
                        if c.command.epoch != p.token.epoch {
                            invalid = true;
                            retire_reason = 2;
                            break;
                        }
                        let permit = match p.packets.try_reserve() {
                            Ok(permit) => permit,
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                p.deferred = Some(Inbound::Application(c));
                                break;
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                invalid = true;
                                retire_reason = 3;
                                break;
                            }
                        };
                        let at = Instant::now();
                        let result = p
                            .application
                            .execute(c, || application.application_request(&mut b, p.token, c));
                        m.application_ns += at.elapsed().as_nanos();
                        let reply = match result {
                            Ok(reply) => reply,
                            Err(RequestError::Application(e)) => return Err(e),
                            Err(_) => {
                                invalid = true;
                                retire_reason = 4;
                                break;
                            }
                        };
                        m.commands += 1;
                        if reply.status != 0 {
                            m.rejected += 1;
                        }
                        permit.send(app_wire::reply(&reply).map_err(str::to_string)?);
                    }
                    Ok(Inbound::Command(c)) => {
                        allowance -= 1;
                        m.commands += 1;
                        if c.epoch != p.token.epoch {
                            invalid = true;
                            retire_reason = 5;
                            break;
                        }
                        let actor = b
                            .movement()
                            .view(id)
                            .map_err(|e| format!("revision: {e:?}"))?;
                        if c.revision < actor.motion_revision {
                            m.rejected += 1;
                            continue;
                        }
                        if c.revision > actor.motion_revision {
                            invalid = true;
                            retire_reason = 6;
                            break;
                        }
                        let result = if let Some(policy) = application.interaction_policy() {
                            b.submit_with_policy(p.token, c.sequence, c.input, policy)
                        } else {
                            let eligible = match c.input {
                                BattleInput::Attack(target) => {
                                    target != actor.entity
                                        && b.movement().control_for(target).is_some()
                                }
                                _ => true,
                            };
                            if eligible {
                                b.submit(p.token, c.sequence, c.input)
                            } else {
                                Err(BattleError::Identity)
                            }
                        };
                        if let Err(error) = result {
                            m.rejected += 1;
                            let controlled = matches!(error, BattleError::Controlled);
                            let terminal = controlled
                                || matches!(error, BattleError::Dead | BattleError::PolicyDenied);
                            if matches!(c.input, BattleInput::Move(_)) && !terminal {
                                invalid = true;
                                retire_reason = if matches!(
                                    error,
                                    BattleError::Runtime(RuntimeError::Health(
                                        HealthError::Depleted
                                    ))
                                ) {
                                    10
                                } else {
                                    7
                                };
                            } else if p
                                .packets
                                .try_send(battle::rejected(
                                    p.token.epoch,
                                    c.sequence,
                                    if controlled { 2 } else { 1 },
                                ))
                                .is_err()
                            {
                                invalid = true;
                                retire_reason = 8;
                            }
                        }
                    }
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        invalid = true;
                        retire_reason = 9;
                        break;
                    }
                }
            }
            if invalid {
                m.input_retire_counts[retire_reason] += 1;
                remove.push(id);
            }
            input_cursor = (index + 1) % peer_ids.len();
            if allowance == 0 {
                break;
            }
        }
        if allowance == 0 {
            m.budget_exhausted += 1;
        }
        for &id in &remove {
            retire(id, &mut peers, &mut b, &mut visibility, application.as_mut())?;
        }

        application_players.clear();
        for p in peers.values() {
            application_players.push(
                b.movement()
                    .view(p.token.id)
                    .map_err(|e| format!("application player: {e:?}"))?
                    .entity,
            );
        }
        let app_start = Instant::now();
        application.before_step(&mut b, &application_players)?;
        m.application_ns += app_start.elapsed().as_nanos();

        if peers.is_empty() && joins.is_empty() {
            let app = application.map_work();
            let activity = b.activity(app);
            let current = b.movement().tick();
            let wall = infinite_core::Tick(
                (start.elapsed().as_millis() / 50).min(u128::from(u64::MAX)) as u64,
            );
            let target = activity.wake_tick.map_or(wall, |due| due.min(wall));
            if !activity.continuous && !activity.pending && target > current {
                b.sleep_until(target, app)
                    .map_err(|e| format!("idle clock: {e:?}"))?;
                m.idle_skipped += target.0 - current.0;
                m.idle_ns += begin.elapsed().as_nanos();
                continue;
            }
        }

        let phase = Instant::now();
        let report = if let Some(policy) = application.interaction_policy() {
            b.step_with_policy(policy)
        } else {
            b.step()
        }
        .map_err(|e| format!("battle step: {e:?}"))?;
        m.simulate_ns += phase.elapsed().as_nanos();
        m.ticks += 1;
        m.work += u64::from(report.navigation_work);
        m.events += b.timeline().len() as u64;

        let app_start = Instant::now();
        application.observe(&b)?;
        let projections = application.projections();
        if projections.len() > 1024 {
            return Err("application projection capacity".into());
        }
        for p in projections {
            b.set_application_projection(p.entity, p.instance, p.fields)
                .map_err(|e| format!("application projection: {e:?}"))?;
        }
        m.application_ns += app_start.elapsed().as_nanos();

        let sample_us = start.elapsed().as_micros() as u64;
        let mut budget = NetworkBudget {
            work: spec.max_connections * 4,
            bytes: 256 * 1024,
        };

        let phase = Instant::now();
        peer_ids.clear();
        peer_ids.extend(peers.keys().copied());
        let first = owner_cursor;
        for offset in 0..peer_ids.len() {
            let index = (first + offset) % peer_ids.len();
            let id = peer_ids[index];
            let p = peers.get_mut(&id).unwrap();
            let view = b
                .movement()
                .view(id)
                .map_err(|e| format!("owner: {e:?}"))?;
            let owner = b
                .view(id)
                .map_err(|e| format!("battle owner: {e:?}"))?
                .into();
            visibility
                .view(
                    p.visibility,
                    view_at(view.position, spec.view_half_w, spec.view_half_h),
                )
                .map_err(|e| format!("camera: {e:?}"))?;
            if !p.owner_gate.due(view, owner, spec.bandwidth_v2) {
                continue;
            }
            let cursor = b
                .movement()
                .checkpoint(id)
                .map_err(|e| format!("cursor: {e:?}"))?;
            let cost = battle::OWNER_HEADER
                + wire::STATE_HEADER
                + cursor.as_ref().map_or(0, |c| 40 + c.waypoints.len() * 8);
            if cost <= budget.bytes {
                budget.bytes -= cost;
                p.states.send_replace(Some(Arc::new(Snapshot {
                    view,
                    cursor,
                    sample_us,
                    owner,
                })));
                p.owner_gate.published(view, owner);
                owner_cursor = (index + 1) % peer_ids.len();
            }
        }
        m.owner_ns += phase.elapsed().as_nanos();

        let phase = Instant::now();
        visibility
            .capture(&mut b)
            .map_err(|e| format!("capture: {e:?}"))?;
        m.capture_ns += phase.elapsed().as_nanos();

        failed.clear();
        failed.extend(visibility.faults().iter().map(|f| f.0));
        m.observe_failures += failed.len() as u64;
        b.clear_feedback();

        for connection in failed.drain(..) {
            if let Some(id) = peers
                .iter()
                .find_map(|(&id, p)| (p.visibility == connection).then_some(id))
            {
                retire(id, &mut peers, &mut b, &mut visibility, application.as_mut())?;
            }
        }

        let phase = Instant::now();
        for _ in 0..4 {
            if budget.work == 0 || budget.bytes == 0 {
                break;
            }
            let report = visibility
                .poll(sample_us / 1000, &mut budget)
                .map_err(|e| format!("send scheduling: {e:?}"))?;
            m.retries += report.retries;
            m.blocked += report.blocked;
            for n in visibility.notices() {
                m.notice_counts[notice_index(n.kind)] += 1;
                failed.push(n.connection);
            }
        }
        m.poll_ns += phase.elapsed().as_nanos();

        for connection in failed.drain(..) {
            if let Some(id) = peers
                .iter()
                .find_map(|(&id, p)| (p.visibility == connection).then_some(id))
            {
                retire(id, &mut peers, &mut b, &mut visibility, application.as_mut())?;
            }
        }

        if m.ticks % 20 == 0 {
            m.cache_sample_peak = m
                .cache_sample_peak
                .max(visibility.retained_payload_capacity_bytes());
            m.queue_sample_peak = m.queue_sample_peak.max(
                peers
                    .values()
                    .map(|p| p.packets.max_capacity() - p.packets.capacity())
                    .sum(),
            );
        }

        let ns = begin.elapsed().as_nanos();
        m.total_ns += ns;
        m.max_ns = m.max_ns.max(ns);
        m.histogram[(ns / 50_000).min(4000) as usize] += 1;
    }
    Ok(m)
}

struct Network {
    accounts: Vec<Account>,
    origin: String,
    instance: u64,
    map: [u8; 32],
    epoch: AtomicU64,
    joins: mpsc::Sender<Join>,
    counters: Arc<Counters>,
    start: Instant,
    guard: Option<Arc<ServerGuardConfig>>,
    bandwidth_v2: bool,
}

async fn refuse_join(
    ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
) -> Result<(), &'static str> {
    let frame = CloseFrame {
        code: 1013.into(),
        reason: "world admission unavailable; retry later".into(),
    };
    let _ = timeout(SEND_TIMEOUT, ws.send(Message::Close(Some(frame)))).await;
    Err("admission")
}

async fn connection(stream: TcpStream, n: Arc<Network>) -> Result<(), &'static str> {
    stream.set_nodelay(true).map_err(|_| "tcp")?;
    let origin = n.origin.clone();
    let verify = move |req: &Request, response: Response| -> Result<Response, ErrorResponse> {
        if req.uri().path() != "/ws"
            || req.uri().query().is_some()
            || req.headers().get("origin").and_then(|h| h.to_str().ok()) != Some(origin.as_str())
        {
            return Err(tokio_tungstenite::tungstenite::http::Response::builder()
                .status(403)
                .body(Some("origin/path".into()))
                .unwrap());
        }
        Ok(response)
    };
    let config = WebSocketConfig::default()
        .read_buffer_size(4096)
        .write_buffer_size(0)
        .max_write_buffer_size(MAX_COMBAT_SYNC_PACKET_BYTES.max(MAX_COMPONENT_PACKET_BYTES) * 2)
        .max_message_size(Some(256))
        .max_frame_size(Some(256));
    let mut ws = timeout(
        Duration::from_secs(3),
        accept_hdr_async_with_config(stream, verify, Some(config)),
    )
    .await
    .map_err(|_| "handshake timeout")?
    .map_err(|_| "handshake")?;

    let Message::Binary(hello_raw) = timeout(Duration::from_secs(3), ws.next())
        .await
        .map_err(|_| "hello timeout")?
        .ok_or("hello closed")?
        .map_err(|_| "hello socket")?
    else {
        return Err("hello binary");
    };
    n.counters
        .received_bytes
        .fetch_add(hello_raw.len() as u64, Ordering::Relaxed);
    let now_ms = n.start.elapsed().as_millis() as u64;
    let (account, mut session_guard) =
        SessionGuardContext::authenticate_hello(n.guard.as_ref(), &n.accounts, &hello_raw, now_ms)?;
    let epoch = n
        .epoch
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1))
        .map_err(|_| "epoch exhausted")?;
    let token = ControlToken {
        id: account.id,
        epoch,
    };
    let (tx, inputs) = mpsc::channel(32);
    let (states, mut rx) = watch::channel(None);
    let (packets, mut packets_rx) = mpsc::channel(2);
    let (reply, result) = oneshot::channel();

    if n.joins
        .try_send(Join {
            account,
            token,
            inputs,
            states,
            packets,
            reply,
        })
        .is_err()
    {
        return refuse_join(&mut ws).await;
    }

    let (stream_id, owner, owner_pos) = match timeout(Duration::from_secs(2), result)
        .await
        .map_err(|_| "join timeout")?
        .map_err(|_| "simulation unavailable")?
    {
        Ok(join) => join,
        Err(_) => return refuse_join(&mut ws).await,
    };

    let raw_welcome = battle::welcome(&battle::Welcome {
        epoch,
        actor: token.id,
        instance: n.instance,
        map: n.map,
        stream: stream_id,
        owner,
        targets: Vec::new(),
    })?;
    let welcome = session_guard.prepare_welcome(
        epoch,
        n.map,
        owner_pos,
        raw_welcome,
        n.start.elapsed().as_millis() as u64,
    )?;
    let len = welcome.len();
    timeout(SEND_TIMEOUT, ws.send(Message::Binary(welcome.into())))
        .await
        .map_err(|_| "welcome timeout")?
        .map_err(|_| "welcome socket")?;
    n.counters
        .sent_bytes
        .fetch_add(len as u64, Ordering::Relaxed);
    n.counters.accepted.fetch_add(1, Ordering::Relaxed);

    let mut rate_start = Instant::now();
    let mut rate = 0;
    let mut ack_at = Instant::now();
    let mut last_ack = (0, 0);
    let mut sent = VecDeque::with_capacity(128);
    let mut channel_sent = [0u64; 3];
    let mut channel_ack = [0u64; 3];
    let mut encoder = StateEncoder::default();
    let mut guard = tokio::time::interval(Duration::from_millis(250));

    loop {
        tokio::select! {
            _ = guard.tick() => {
                if ack_at.elapsed() > Duration::from_secs(5) {
                    return Err("owner ACK timeout");
                }
            },
            packet = packets_rx.recv() => {
                let packet = packet.ok_or("stream ended")?;
                let now_ms = n.start.elapsed().as_millis() as u64;
                let record_channel = |pkt: &[u8], ch_sent: &mut [u64; 3]| {
                    let ch = if pkt.starts_with(b"IS") {
                        Some(0)
                    } else if pkt.starts_with(b"IC") {
                        Some(1)
                    } else if pkt.starts_with(b"IP") {
                        Some(2)
                    } else {
                        None
                    };
                    if let Some(i) = ch {
                        ch_sent[i] = u64::from_le_bytes(pkt[12..20].try_into().unwrap());
                    }
                };

                if !n.bandwidth_v2 {
                    record_channel(&packet, &mut channel_sent);
                    let out_pkt = session_guard.prepare_stream(packet, now_ms)?;
                    let len = out_pkt.len();
                    timeout(SEND_TIMEOUT, ws.send(Message::Binary(out_pkt.into())))
                        .await
                        .map_err(|_| "stream send timeout")?
                        .map_err(|_| "stream socket")?;
                    n.counters.sent_bytes.fetch_add(len as u64, Ordering::Relaxed);
                } else {
                    let mut subframes = Vec::with_capacity(4);
                    record_channel(&packet, &mut channel_sent);
                    subframes.push(session_guard.scramble_stream_unsealed(packet, now_ms)?);
                    while subframes.len() < 8 {
                        let Ok(extra) = packets_rx.try_recv() else { break };
                        record_channel(&extra, &mut channel_sent);
                        subframes.push(session_guard.scramble_stream_unsealed(extra, now_ms)?);
                    }
                    let mut pending_owner_commit: Option<(Arc<[u8]>, bool, u64, u64)> = None;
                    if subframes.len() < 16 && rx.has_changed().unwrap_or(false) {
                        if let Some(s) = rx.borrow_and_update().clone() {
                            let begin = Instant::now();
                            let full: Arc<[u8]> = wire::state(s.view, s.cursor.as_ref(), s.sample_us).into();
                            let inner = encoder.encode_compact(&full)?;
                            let delta = matches!(inner[4], 131 | 133);
                            let raw_owner = battle::owner_compact(s.owner, &inner)?;
                            let plain_owner = session_guard.scramble_owner_unsealed(
                                s.view.tick.0,
                                s.view.position,
                                s.view.intent_seq,
                                s.view.motion_revision,
                                raw_owner,
                            )?;
                            n.counters.encode_ns.fetch_add(begin.elapsed().as_nanos() as u64, Ordering::Relaxed);
                            subframes.push(plain_owner);
                            pending_owner_commit = Some((full, delta, s.view.tick.0, s.owner.received));
                        }
                    }
                    let coalesced = infinite_protocol::bundle::encode_coalesced_or_single(&subframes)
                        .map_err(|_| "bundle encode")?;
                    let sealed = session_guard.seal_outbound(coalesced)?;
                    let len = sealed.len();
                    timeout(SEND_TIMEOUT, ws.send(Message::Binary(sealed.into())))
                        .await
                        .map_err(|_| "coalesced send timeout")?
                        .map_err(|_| "coalesced socket")?;
                    n.counters.sent_bytes.fetch_add(len as u64, Ordering::Relaxed);
                    if let Some((full, delta, tick, received)) = pending_owner_commit {
                        encoder.commit_sent(full)?;
                        n.counters.history_peak.fetch_max(encoder.retained_bytes() as u64, Ordering::Relaxed);
                        if delta {
                            n.counters.deltas.fetch_add(1, Ordering::Relaxed);
                        }
                        n.counters.states.fetch_add(1, Ordering::Relaxed);
                        if sent.len() == 128 {
                            sent.pop_front();
                        }
                        sent.push_back((tick, received));
                    }
                }
            },
            changed = rx.changed() => {
                changed.map_err(|_| "owner ended")?;
                let snapshot = rx.borrow_and_update().clone();
                let Some(s) = snapshot else { continue };
                let begin = Instant::now();
                let full: Arc<[u8]> = wire::state(s.view, s.cursor.as_ref(), s.sample_us).into();
                let (inner, raw_owner) = if n.bandwidth_v2 {
                    let i = encoder.encode_compact(&full)?;
                    let r = battle::owner_compact(s.owner, &i)?;
                    (i, r)
                } else {
                    let i = encoder.encode(&full)?;
                    let r = battle::owner(s.owner, &i)?;
                    (i, r)
                };
                let delta = matches!(inner[4], 131 | 133);
                if !n.bandwidth_v2 {
                    let bytes = session_guard.prepare_owner(
                        s.view.tick.0,
                        s.view.position,
                        s.view.intent_seq,
                        s.view.motion_revision,
                        raw_owner,
                    )?;
                    let len = bytes.len();
                    n.counters.encode_ns.fetch_add(begin.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    timeout(SEND_TIMEOUT, ws.send(Message::Binary(bytes.into())))
                        .await
                        .map_err(|_| "owner send timeout")?
                        .map_err(|_| "owner socket")?;
                    encoder.commit_sent(full)?;
                    n.counters.history_peak.fetch_max(encoder.retained_bytes() as u64, Ordering::Relaxed);
                    if delta {
                        n.counters.deltas.fetch_add(1, Ordering::Relaxed);
                    }
                    n.counters.sent_bytes.fetch_add(len as u64, Ordering::Relaxed);
                    n.counters.states.fetch_add(1, Ordering::Relaxed);
                    if sent.len() == 128 {
                        sent.pop_front();
                    }
                    sent.push_back((s.view.tick.0, s.owner.received));
                } else {
                    let now_ms = n.start.elapsed().as_millis() as u64;
                    let mut subframes = Vec::with_capacity(4);
                    let plain_owner = session_guard.scramble_owner_unsealed(
                        s.view.tick.0,
                        s.view.position,
                        s.view.intent_seq,
                        s.view.motion_revision,
                        raw_owner,
                    )?;
                    n.counters.encode_ns.fetch_add(begin.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    while subframes.len() < 8 {
                        let Ok(pkt) = packets_rx.try_recv() else { break };
                        let ch = if pkt.starts_with(b"IS") {
                            Some(0)
                        } else if pkt.starts_with(b"IC") {
                            Some(1)
                        } else if pkt.starts_with(b"IP") {
                            Some(2)
                        } else {
                            None
                        };
                        if let Some(i) = ch {
                            channel_sent[i] = u64::from_le_bytes(pkt[12..20].try_into().unwrap());
                        }
                        subframes.push(session_guard.scramble_stream_unsealed(pkt, now_ms)?);
                    }
                    subframes.push(plain_owner);
                    let coalesced = infinite_protocol::bundle::encode_coalesced_or_single(&subframes)
                        .map_err(|_| "bundle encode")?;
                    let sealed = session_guard.seal_outbound(coalesced)?;
                    let len = sealed.len();
                    timeout(SEND_TIMEOUT, ws.send(Message::Binary(sealed.into())))
                        .await
                        .map_err(|_| "coalesced send timeout")?
                        .map_err(|_| "coalesced socket")?;
                    encoder.commit_sent(full)?;
                    n.counters.history_peak.fetch_max(encoder.retained_bytes() as u64, Ordering::Relaxed);
                    if delta {
                        n.counters.deltas.fetch_add(1, Ordering::Relaxed);
                    }
                    n.counters.sent_bytes.fetch_add(len as u64, Ordering::Relaxed);
                    n.counters.states.fetch_add(1, Ordering::Relaxed);
                    if sent.len() == 128 {
                        sent.pop_front();
                    }
                    sent.push_back((s.view.tick.0, s.owner.received));
                }
            },
            message = ws.next() => {
                let message = message.ok_or("closed")?.map_err(|_| "socket")?;
                if rate_start.elapsed() >= Duration::from_secs(1) {
                    rate_start = Instant::now();
                    rate = 0;
                }
                rate += 1;
                if rate > 128 {
                    return Err("rate limit");
                }
                match message {
                    Message::Binary(raw_in) => {
                        n.counters.received_bytes.fetch_add(raw_in.len() as u64, Ordering::Relaxed);
                        let bytes = match session_guard.open_inbound(&raw_in, n.start.elapsed().as_millis() as u64)? {
                            InboundFrameOutcome::Forward(b) => b,
                            InboundFrameOutcome::DroppedDecoyTrap => continue,
                        };
                        if bytes.starts_with(b"IACK") {
                            let cack = infinite_protocol::bundle::CombinedAck::decode(&bytes)
                                .map_err(|_| "combined ACK decode")?;
                            if (cack.motion_ia_seq.is_some()
                                || cack.combat_ca_seq.is_some()
                                || cack.component_iq_seq.is_some())
                                && cack.stream_id != stream_id
                            {
                                return Err("stream ACK identity");
                            }
                            for (i, maybe_frame) in [
                                (0usize, cack.ia_frame()),
                                (1usize, cack.ca_frame()),
                                (2usize, cack.iq_frame()),
                            ] {
                                if let Some(frame) = maybe_frame {
                                    let seq = u64::from_le_bytes(frame[12..20].try_into().unwrap());
                                    if seq == channel_ack[i] && seq != 0 {
                                        continue;
                                    }
                                    if seq == 0 || seq != channel_sent[i] {
                                        return Err("stream ACK not sent");
                                    }
                                    tx.try_send(Inbound::Ack(frame))
                                        .map_err(|_| "stream ACK capacity")?;
                                    channel_ack[i] = seq;
                                }
                            }
                            if let Some((e, tick, received)) = cack.owner_ack {
                                if e != epoch {
                                    return Err("ACK epoch");
                                }
                                if (tick, received) != last_ack {
                                    if tick <= last_ack.0 || !sent.contains(&(tick, received)) {
                                        return Err("owner ACK not sent");
                                    }
                                    encoder.acknowledge(epoch, tick)?;
                                    session_guard.mark_owner_acknowledged();
                                    last_ack = (tick, received);
                                    ack_at = Instant::now();
                                    while sent.front().is_some_and(|v| v.0 <= tick) {
                                        sent.pop_front();
                                    }
                                }
                            }
                        } else if bytes.starts_with(b"IA") || bytes.starts_with(b"CA") || bytes.starts_with(b"IQ") {
                            let i = if bytes.starts_with(b"IQ") {
                                2
                            } else {
                                usize::from(bytes.starts_with(b"CA"))
                            };
                            let prefix = match i {
                                0 => b"IA\x01\x00",
                                1 => b"CA\x01\x00",
                                _ => b"IQ\x02\x00",
                            };
                            if bytes.len() != 20
                                || &bytes[..4] != prefix
                                || u64::from_le_bytes(bytes[4..12].try_into().unwrap()) != stream_id
                            {
                                return Err("stream ACK identity");
                            }
                            let seq = u64::from_le_bytes(bytes[12..20].try_into().unwrap());
                            if seq == channel_ack[i] && seq != 0 {
                                continue;
                            }
                            if seq == 0 || seq != channel_sent[i] {
                                return Err("stream ACK not sent");
                            }
                            tx.try_send(Inbound::Ack(bytes.as_slice().try_into().unwrap()))
                                .map_err(|_| "stream ACK capacity")?;
                            channel_ack[i] = seq;
                        } else if bytes.starts_with(b"NA01") {
                            let c = app_wire::Request::decode(&bytes)?;
                            if c.command.epoch != epoch {
                                return Err("application epoch");
                            }
                            tx.try_send(Inbound::Application(c))
                                .map_err(|_| "application input capacity")?;
                        } else if bytes.starts_with(b"NB01") && bytes.get(4) == Some(&2) {
                            let c = battle::decode_command(&bytes)?;
                            if c.epoch != epoch {
                                return Err("command epoch");
                            }
                            tx.try_send(Inbound::Command(c))
                                .map_err(|_| "input capacity")?;
                        } else if bytes.starts_with(b"NB01") && bytes.get(4) == Some(&3) {
                            let (e, tick, received) = battle::decode_ack(&bytes)?;
                            if e != epoch {
                                return Err("ACK epoch");
                            }
                            if (tick, received) == last_ack {
                                continue;
                            }
                            if tick <= last_ack.0 || !sent.contains(&(tick, received)) {
                                return Err("owner ACK not sent");
                            }
                            encoder.acknowledge(epoch, tick)?;
                            session_guard.mark_owner_acknowledged();
                            last_ack = (tick, received);
                            ack_at = Instant::now();
                            while sent.front().is_some_and(|v| v.0 <= tick) {
                                sent.pop_front();
                            }
                        } else if let wire::ClientFrame::Ping { sent_us } = wire::decode(&bytes)? {
                            let raw_pong = wire::pong(sent_us, n.start.elapsed().as_micros() as u64);
                            let pong = session_guard.prepare_pong(raw_pong)?;
                            n.counters.sent_bytes.fetch_add(pong.len() as u64, Ordering::Relaxed);
                            timeout(SEND_TIMEOUT, ws.send(Message::Binary(pong.into())))
                                .await
                                .map_err(|_| "pong timeout")?
                                .map_err(|_| "pong socket")?;
                        } else {
                            return Err("frame kind");
                        }
                    }
                    Message::Close(_) => return Ok(()),
                    Message::Ping(_) => {
                        timeout(SEND_TIMEOUT, ws.flush())
                            .await
                            .map_err(|_| "ping timeout")?
                            .map_err(|_| "ping socket")?;
                    }
                    Message::Pong(_) => {}
                    _ => return Err("binary required"),
                }
            }
        }
    }
}

pub async fn run_world_host(
    config: WorldHostConfig,
    application: Box<dyn BattleApplication>,
) -> Result<(), String> {
    run_world_host_internal(config, None, application).await
}

pub async fn run_secured_world_host(
    config: WorldHostConfig,
    guard: ServerGuardConfig,
    application: Box<dyn BattleApplication>,
) -> Result<(), String> {
    run_world_host_internal(config, Some(Arc::new(guard)), application).await
}

async fn run_world_host_internal(
    config: WorldHostConfig,
    guard: Option<Arc<ServerGuardConfig>>,
    mut application: Box<dyn BattleApplication>,
) -> Result<(), String> {
    config.validate()?;
    if !application.manages_population() {
        return Err("world host requires application-managed population".into());
    }
    for account in &config.options.accounts {
        validate_application_treatments(application.as_ref(), account.id)?;
    }

    let movement = MovementRuntime::new(
        config.options.map.map,
        MovementConfig {
            max_controllers: config.max_controllers,
            commands_per_tick: 256,
            navigation_work: 65_536,
            ..MovementConfig::default()
        },
    )
    .map_err(|e| format!("movement: {e:?}"))?;

    let mut runtime = BattleRuntime::with_hit_capacity(
        movement,
        config.max_controllers,
        config.cadence_grace,
        config.chase_policy,
        config.hit_capacity,
    )
    .map_err(|e| format!("battle: {e:?}"))?;

    runtime
        .configure_effect_work_limit(config.admission.effect_work)
        .map_err(|e| format!("effect admission: {e:?}"))?;
    runtime
        .configure_cast_wait_policy(CastWaitPolicy {
            maximum_wait_ticks: config.admission.maximum_wait_ticks,
            attempts_per_step: config.admission.cast_attempts_per_step,
        })
        .map_err(|e| format!("cast wait: {e:?}"))?;
    runtime
        .enable_autonomy(AutonomyConfig::default())
        .map_err(|e| format!("autonomy: {e:?}"))?;
    runtime
        .enable_npc_lifecycle(config.lifecycle_capacity)
        .map_err(|e| format!("lifecycle: {e:?}"))?;

    application.initialize(&mut runtime)?;

    let listener = TcpListener::bind((config.bind_addr, config.options.port))
        .await
        .map_err(|e| format!("bind: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let (tx, rx) = mpsc::channel(config.max_connections.max(64));
    let stop = Arc::new(AtomicBool::new(false));
    let counters = Arc::new(Counters::default());
    let start = Instant::now();

    let network = Arc::new(Network {
        accounts: config.options.accounts,
        origin: config.options.origin,
        instance: config.options.instance,
        map: config.options.map.hash,
        epoch: AtomicU64::new(config.options.instance),
        joins: tx,
        counters: counters.clone(),
        start,
        guard,
        bandwidth_v2: config.bandwidth_v2,
    });

    tokio::fs::write(
        &config.options.ready,
        format!(
            "{{\"port\":{port},\"pid\":{},\"instance\":\"{}\",\"protocol\":\"NB01\",\"host\":\"world_host\",\"effect_work_limit\":{},\"cast_wait_ticks\":{},\"cast_attempts\":{}}}",
            std::process::id(),
            config.options.instance,
            config.admission.effect_work.get(),
            config.admission.maximum_wait_ticks,
            config.admission.cast_attempts_per_step,
        ),
    )
    .await
    .map_err(|e| format!("ready: {e}"))?;

    let spec = SimSpec {
        max_connections: config.max_connections,
        view_half_w: config.view_half_width,
        view_half_h: config.view_half_height,
        default_attack: config.default_attack,
        default_area: config.default_area,
        default_max_hp: config.default_player_max_health,
        bandwidth_v2: config.bandwidth_v2,
        motion_lod: config.motion_lod,
    };
    let instance = config.options.instance;
    let flag = stop.clone();
    let simulation = std::thread::Builder::new()
        .name("infinite-world-host".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                simulate_world(runtime, rx, flag.clone(), start, instance, spec, application)
            }))
            .unwrap_or_else(|_| Err("world host panic".into()));
            flag.store(true, Ordering::Release);
            result
        })
        .map_err(|e| e.to_string())?;

    let slots = Arc::new(Semaphore::new(config.max_connections));
    let mut tasks = tokio::task::JoinSet::new();
    let mut poll = tokio::time::interval(Duration::from_millis(250));
    let mut failure = None;

    loop {
        tokio::select! {
            _ = poll.tick() => {
                if stop.load(Ordering::Acquire) || tokio::fs::try_exists(&config.options.stop).await.unwrap_or(false) {
                    break;
                }
            },
            result = listener.accept() => {
                match result {
                    Ok((stream, _)) => {
                        if let Ok(permit) = slots.clone().try_acquire_owned() {
                            let n = network.clone();
                            tasks.spawn(async move {
                                let _permit = permit;
                                let result = connection(stream, n.clone()).await;
                                n.counters.exit_counts[connection_exit(&result)].fetch_add(1, Ordering::Relaxed);
                                n.counters.closed.fetch_add(1, Ordering::Relaxed);
                            });
                        }
                    },
                    Err(e) => {
                        failure = Some(format!("accept: {e}"));
                        break;
                    }
                }
            },
            _ = tasks.join_next(), if !tasks.is_empty() => {}
        }
    }

    stop.store(true, Ordering::Release);
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    let metrics = simulation.join().map_err(|_| "world host join")??;
    tokio::fs::write(config.options.metrics, metrics.extended_json(&counters))
        .await
        .map_err(|e| format!("metrics: {e}"))?;
    if let Some(e) = failure {
        return Err(e);
    }
    Ok(())
}
