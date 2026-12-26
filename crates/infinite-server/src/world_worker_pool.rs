//! Bounded Multi-Core World Worker Pool (`MultiWorldWorkerPool`) & `BattleWorldShard`.
//!
//! Designed for `2C + 5M` CVMs up to `16+` core dedicated nodes co-hosting multiple stateful
//! War3 RPG rooms (*Defense of Athena*, *Gem TD*, *DotA*) alongside Open-World MMORPG map shards:
//! - Persistent `W`-thread pool (`worker_count = 2` spawns `1` background helper + uses coordinator
//!   as Worker #0, avoiding per-room OS thread proliferation and scheduler jitter);
//! - `O(1)` fast-skip for dormant/empty map shards;
//! - **Longest-Processing-Time-First (LPT)** ordering + lock-free `AtomicUsize` work-stealing
//!   cursor so heavy RPG siege/TD waves never head-of-line block lighter shards on another core;
//! - Built-in `BattleWorldShard` pre-wired with `BattleRuntime + BattleApplication + G9 Bandwidth 2.0`.

use std::{
    any::Any,
    collections::{BTreeMap, BTreeSet, VecDeque},
    num::{NonZeroU16, NonZeroU32, NonZeroUsize},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::Instant,
};

use infinite_core::{
    CadenceGrace, CadenceTiming, CombatAttributes, ComponentScope, ConnectionId, EntityId,
    GridPosition, MotionLodPolicy, NavigationConfig, NetworkBudget, ViewRect,
};
use infinite_protocol::{
    application as app_wire,
    asset::MapAsset,
    battle::{self, Owner},
    bundle::{CombinedAck, PrivateDeltaFrame, decode_private_ack},
    state_delta::StateEncoder,
    wire::{self, ClientFrame},
};
use infinite_runtime::{
    ActorView, AreaRule, AutonomyConfig, BattleInput, BattleRuntime, BattleSkill, CastWaitPolicy,
    ChasePolicy, Config as MovementConfig, ControlToken, Input, MovementRuntime, Phase,
    TargetedAttack,
};
use tokio::sync::mpsc;

use crate::{
    application_requests::RequestWindow,
    battle_application::{BattleApplication, PrivateDeltaEnvelope},
    battle_service::AdmissionConfig,
    visibility::BattleVisibility,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShardStepStats {
    pub shard_id: u64,
    pub elapsed_ns: u64,
    pub active_players: usize,
    pub live_entities: usize,
    pub navigation_work: u32,
    pub network_writes: usize,
}

pub trait ManagedWorldShard: Send + 'static {
    fn shard_id(&self) -> u64;
    fn label(&self) -> &str;
    /// Called when mounted into `MultiWorldWorkerPool` at `current_pool_tick`.
    fn notify_mounted(&mut self, _current_pool_tick: u64) {}
    /// Called before external mutation/attach via `with_shard_mut` so an empty dormant shard
    /// catches up its idle simulation clock (`sleep_until`) up to `current_pool_tick` without
    /// freezing monster respawn / corpse / drop timers across the slept interval!
    fn sync_to_pool_tick(&mut self, _current_pool_tick: u64) {}
    /// When `true`, the worker pool skips stepping this shard in `O(1)` without waking workers.
    fn is_dormant(&self) -> bool;
    /// Estimated heap + struct bytes retained by this shard (for 300-map resident memory accounting).
    fn retained_memory_bytes_estimate(&self) -> usize {
        0
    }
    /// Scheduled pool tick at which an empty shard should next wake (`0` = awake immediately,
    /// `u64::MAX` = sleep indefinitely until external mutation/join).
    fn next_wake_tick(&self, next_pool_tick: u64) -> u64 {
        if self.is_dormant() {
            u64::MAX
        } else {
            next_pool_tick
        }
    }
    /// Reduce optional work without changing the authoritative simulation step.
    fn set_tick_pressure(&mut self, _pressured: bool) {}
    /// Only replaceable position deltas may be deferred when the node is busy.
    fn set_coordinate_stride(&mut self, _ticks: u8) {}
    /// Suppress optional opponent updates while preserving normal motion slots.
    fn set_motion_headroom(&mut self, _allowed: bool) {}
    /// Optional visual detail only. Custom shards may keep their own policy.
    fn set_motion_quality(&mut self, _quality: crate::MotionQuality) {}
    /// Active players awaiting overdue motion ACKs at the last successful step.
    fn delayed_motion_players(&self) -> usize { 0 }
    /// Total visible entities and newly queued combat deliveries across
    /// recipients at the last successful step. Optional for custom shards.
    fn combat_fanout(&self) -> (usize, usize) { (0, 0) }
    fn step_tick(&mut self, tick: u64, now_ms: u64, work_budget: u32) -> Result<ShardStepStats, String>;
    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
}

const SHARED_ACK_MARGIN_MS: u64 = 150;
// Five normal 50 ms steps, the longest active-owner sampling interval.
const ACTIVE_OWNER_REFRESH_MS: u64 = 250;

// Per-session queue estimate from newly confirmed authority snapshots.
// The times include simulation scheduling and both directions of the link.
// Do not treat a stable high RTT as congestion or change the tick budget.
#[derive(Default)]
struct OwnerPressure {
    floor: u64,
    samples: u8,
    last: u64,
    drift_at: u64,
    elevated: u8,
    first_slow: u64,
    since: u64,
    until: u64,
}

impl OwnerPressure {
    fn observe(&mut self, now: u64, age: u64) {
        if age > 3000 { return; }
        if self.samples == 0 || now.saturating_sub(self.last) > 3000 {
            *self = Self { floor: age, samples: 1, last: now, drift_at: now, ..Self::default() };
            return;
        }
        // A batch of late ACKs in a single turn is one observation, not a trend.
        if now <= self.last { return; }
        self.last = now;
        let drift = now.saturating_sub(self.drift_at) / 1000;
        self.drift_at += drift * 1000;
        self.floor = age.min(self.floor.saturating_add(drift * 3));
        let extra = age - self.floor;
        // Compact receipts can briefly reduce the measured round trip while
        // the path is still queued. Require the same sustained evidence at
        // a lower renewal threshold to avoid refilling the bottleneck.
        let threshold = if self.active(now) { 60 } else { 100 };
        if self.samples >= 3 && extra >= threshold {
            if self.elevated == 0 { self.first_slow = now; }
            self.elevated = self.elevated.saturating_add(1);
            if self.elevated >= 3 && now.saturating_sub(self.first_slow) >= 250 {
                if !self.active(now) { self.since = now; }
                self.until = now.saturating_add(2200);
            }
        } else {
            self.elevated = 0;
        }
        self.samples = self.samples.saturating_add(1);
    }

    fn active(&self, now: u64) -> bool { now < self.until }
}

#[derive(Default)]
struct ShardOwnerGate {
    last: Option<(ActorView, Owner)>,
    last_sample_ms: u64,
    last_priority_ms: Option<u64>,
    reversal_origin: Option<GridPosition>,
    last_reversal_ms: Option<u64>,
}

impl ShardOwnerGate {
    fn advanced(view: ActorView, origin: GridPosition) -> bool {
        let Input::Direction { x, y } = view.input else { return false };
        let dx = i64::from(view.position.x) - i64::from(origin.x);
        let dy = i64::from(view.position.y) - i64::from(origin.y);
        i64::from(x) * dx + i64::from(y) * dy > 0
    }

    // Only a new attack intent, never an idle refresh, movement or a
    // replay. Bound extra sealed writes independently for each session.
    fn priority_attack(&self, owner: Owner, now_ms: u64) -> bool {
        owner.target.is_some() && owner.intent == owner.received
            && self.last.is_some_and(|(_, old)| owner.intent > old.received)
            && self.last_priority_ms.is_none_or(|t| now_ms.saturating_sub(t) >= 250)
    }

    fn due(&self, view: ActorView, owner: Owner, delayed: bool, queued: bool, now_ms: u64) -> bool {
        let Some((old, old_owner)) = self.last else {
            return true;
        };
        let arrived = matches!(view.input, Input::Goal(_) | Input::RouteGoal(_))
            && view.phase == Phase::Arrived;
        let active_motion = (view.input != Input::Stop && !arrived) || view.catchup_backlog_us > 0;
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
            if (view.catchup_backlog_us > 0) == (old.catchup_backlog_us > 0) {
                comparable.catchup_backlog_us = old.catchup_backlog_us;
            }
        }
        if comparable != old {
            return true;
        }
        // A changed coordinate can still be behind the player's last visible
        // position. Spend a bounded extra sample only once it crosses that point.
        if view.tick.0 > old.tick.0
            && self.reversal_origin.is_some_and(|origin| Self::advanced(view, origin))
            && ((!delayed && !queued)
                || (now_ms.saturating_sub(self.last_sample_ms) >= if delayed { 100 } else { 50 }
                    && self.last_reversal_ms.is_none_or(|t| now_ms.saturating_sub(t) >= 200)))
        {
            return true;
        }
        // Only thin periodic samples after all semantic changes, input
        // acknowledgements and expiring direction leases have been handled.
        // A scheduler stall can make a few simulation ticks span several
        // network intervals. Refresh a moving owner once on the next turn.
        if active_motion && now_ms.saturating_sub(self.last_sample_ms) >= ACTIVE_OWNER_REFRESH_MS {
            return true;
        }
        let stride = if !active_motion { 20 } else if delayed { 5 } else if queued { 4 } else { 2 };
        view.tick.0.saturating_sub(old.tick.0) >= stride
    }

    fn published(&mut self, view: ActorView, owner: Owner, now_ms: u64) {
        // Track only accepted samples. A denied write must not consume this
        // opportunity or advance the baseline for the next compact state.
        self.reversal_origin = self.last.and_then(|(old, _)| {
            if view.phase != Phase::Running || old.phase != Phase::Running
                || view.epoch != old.epoch || view.motion_revision != old.motion_revision {
                return None;
            }
            let (Input::Direction { x: a, y: b }, Input::Direction { x, y }) =
                (old.input, view.input) else { return None };
            if view.intent_seq == old.intent_seq && view.input == old.input {
                let origin = self.reversal_origin?;
                if Self::advanced(view, origin) {
                    self.last_reversal_ms = Some(now_ms);
                }
                return None;
            }
            let reversed = i64::from(x) * i64::from(a) + i64::from(y) * i64::from(b) < 0;
            (reversed && view.intent_seq > old.intent_seq && !Self::advanced(view, old.position))
                .then_some(old.position)
        });
        self.last_sample_ms = now_ms;
        self.last = Some((view, owner));
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum ShardAccount {
    Local(u64),
    Guest(infinite_protocol::federation::FederatedPlayerId),
}

impl ShardAccount {
    pub fn from_parts(account: u64, realm: Option<u32>) -> Self {
        use infinite_protocol::federation::{FederatedPlayerId, RealmId};
        match realm {
            None => Self::Local(account),
            Some(realm) => Self::Guest(FederatedPlayerId { home_realm: RealmId(realm), local_account_id: account }),
        }
    }
    pub fn account_id(self) -> u64 {
        match self { Self::Local(id) => id, Self::Guest(player) => player.local_account_id }
    }
    pub fn home_realm(self) -> Option<u32> {
        match self { Self::Local(_) => None, Self::Guest(player) => Some(player.home_realm.0) }
    }
}

#[derive(Default)]
struct RoomAccountHandles {
    ids: BTreeMap<ShardAccount, u64>,
    reverse: BTreeMap<u64, ShardAccount>,
    next: u64,
}

impl RoomAccountHandles {
    fn resolve(&mut self, identity: ShardAccount, runtime: &mut BattleRuntime) -> u64 {
        if let Some(id) = self.ids.get(&identity) { return *id; }
        let preferred = match identity { ShardAccount::Local(id) => Some(id), ShardAccount::Guest(_) => None };
        let id = match preferred.filter(|id| runtime.reserve_player_controller_id(*id)) {
            Some(id) => id,
            None => loop {
                let id = u64::MAX - self.next;
                self.next += 1;
                if runtime.reserve_player_controller_id(id) { break id; }
            },
        };
        self.ids.insert(identity, id);
        self.reverse.insert(id, identity);
        id
    }

    #[inline]
    fn identity_for_handle(&self, handle: u64) -> ShardAccount {
        self.reverse
            .get(&handle)
            .copied()
            .unwrap_or(ShardAccount::Local(handle))
    }
}

#[derive(Clone)]
struct MapVersion {
    epoch: u64,
    bits: Arc<[u8]>,
}

struct MapTransfer {
    target: MapVersion,
    chunks: Vec<Vec<u8>>,
}

struct MapDelivery {
    transfer: Arc<MapTransfer>,
    next: usize,
}

// Empty maps can spread a simultaneous grace expiry over several turns.
// Never defer an expiry past an authoritative gameplay step.
const IDLE_RETIREMENTS_PER_TURN: usize = 128;
const PER_PEER_INBOUND_QUEUE_CAP: usize = 64;
const PER_PEER_TICK_PACKET_CAP: usize = 16;
const MAX_UNACKED_PRIVATE_DELTAS: usize = 64;
const MAX_PENDING_PRIVATE_DELTAS: usize = 1024;
const PRIVATE_RETRANSMIT_MS: u64 = 200;
const MAX_PRIVATE_RETRANSMIT_MS: u64 = 1_000;
pub const DEFAULT_SHARD_VIEW_HALF_WIDTH: i32 = 16_384;
pub const DEFAULT_SHARD_VIEW_HALF_HEIGHT: i32 = 12_288;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrivateQueueError {
    PayloadTooLarge,
    PendingOverflow,
}

struct UnackedPrivateDelta {
    seq: u64,
    first_sent_ms: Option<u64>,
    last_sent_ms: Option<u64>,
    wire: Vec<u8>,
}

struct PeerPrivateStream {
    epoch: u64,
    stream_id: u64,
    next_seq: u64,
    acked_seq: u64,
    retry_ms: u64,
    feedback: private_traffic::Feedback,
    release_ms: u64,
    bulk_until: u64,
    unacked: VecDeque<UnackedPrivateDelta>,
    pending: VecDeque<PrivateDeltaEnvelope>,
}

impl PeerPrivateStream {
    fn new(epoch: u64, stream_id: u64) -> Self {
        Self {
            epoch,
            stream_id,
            next_seq: 1,
            acked_seq: 0,
            retry_ms: PRIVATE_RETRANSMIT_MS,
            feedback: private_traffic::Feedback::default(),
            release_ms: 0,
            bulk_until: 0,
            unacked: VecDeque::new(),
            pending: VecDeque::new(),
        }
    }

    fn acknowledge(&mut self, stream_id: u64, seq: u64, now_ms: u64) {
        if stream_id != self.stream_id || seq <= self.acked_seq || seq >= self.next_seq {
            return;
        }
        // The tail may still be waiting for its first successful enqueue.
        // Never retire it on an ACK for bytes the writer did not accept.
        let offset = (seq - self.acked_seq - 1) as usize;
        let Some(first) = self.unacked.get(offset).and_then(|f| f.first_sent_ms) else {
            return;
        };
        // Measure delivery through the application queue, including any
        // retries. Bound both the response to spikes and the recovery time.
        self.retry_ms = now_ms.saturating_sub(first).saturating_mul(2)
            .clamp(PRIVATE_RETRANSMIT_MS, MAX_PRIVATE_RETRANSMIT_MS);
        self.feedback.acknowledge(first, now_ms);
        self.acked_seq = seq;
        while self.unacked.front().is_some_and(|f| f.seq <= seq) {
            self.unacked.pop_front();
        }
    }

    fn queue_envelope(&mut self, env: PrivateDeltaEnvelope) -> Result<(), PrivateQueueError> {
        self.enqueue(env, false)
    }

    fn enqueue(&mut self, env: PrivateDeltaEnvelope, bulk: bool) -> Result<(), PrivateQueueError> {
        if env.payload.len() > infinite_protocol::bundle::MAX_PRIVATE_DELTA_PAYLOAD_BYTES {
            return Err(PrivateQueueError::PayloadTooLarge);
        }
        if self.pending.len() >= MAX_PENDING_PRIVATE_DELTAS {
            return Err(PrivateQueueError::PendingOverflow);
        }
        // A follow-up to an already paced batch shares its deadline.
        // Neither restart the timer nor release a burst an entire tick
        // early. An urgent reply lifts the hold without skipping any data.
        if !bulk || env.flags != 0 {
            self.release_ms = 0;
        }
        self.pending.push_back(env);
        Ok(())
    }

    fn pump_outbound(
        &mut self,
        conn_id: ConnectionId,
        visibility: &mut BattleVisibility,
        now_ms: u64,
    ) {
        let retry_ms = if !self.unacked.is_empty() && visibility.motion_delayed(conn_id, now_ms) {
            MAX_PRIVATE_RETRANSMIT_MS
        } else if self.bulk_until > now_ms {
            self.feedback.retry_interval(self.retry_ms, now_ms)
        } else {
            self.retry_ms
        };
        for unacked in self.unacked.iter_mut() {
            let due = unacked
                .last_sent_ms
                .is_none_or(|sent_ms| now_ms.saturating_sub(sent_ms) >= retry_ms);
            if due {
                if visibility.send_frame(conn_id, unacked.wire.as_slice()) {
                    unacked.first_sent_ms.get_or_insert(now_ms);
                    unacked.last_sent_ms = Some(now_ms);
                } else {
                    return;
                }
            }
        }
        if now_ms < self.release_ms {
            return;
        }
        while self.unacked.len() < MAX_UNACKED_PRIVATE_DELTAS {
            let Some(env) = self.pending.pop_front() else {
                break;
            };
            let seq = self.next_seq;
            let mut frame =
                PrivateDeltaFrame::new(self.epoch, self.stream_id, seq, env.channel, env.payload);
            frame.flags = env.flags;
            let wire = frame.encode().expect("validated private delta payload");
            self.next_seq = self.next_seq.saturating_add(1);
            let sent = visibility.send_frame(conn_id, wire.as_slice());
            self.unacked.push_back(UnackedPrivateDelta {
                seq,
                first_sent_ms: sent.then_some(now_ms),
                last_sent_ms: sent.then_some(now_ms),
                wire,
            });
            if !sent {
                break;
            }
        }
    }
}

/// Unified production shard specification merging `world_host.rs` capabilities
/// (staggered isometric `MapAsset`, `AdmissionConfig`, `AutonomyConfig`, natural population
/// lifecycle, `AreaRule`, treatment/resource baselines) directly into `BattleWorldShard`!
pub struct WorldShardSpec {
    pub map: MapAsset,
    pub max_connections: usize,
    pub max_controllers: usize,
    pub hit_capacity: usize,
    pub lifecycle_capacity: usize,
    pub population_slots: usize,
    pub shared_inbound_capacity: usize,
    pub rpg_swarm_nav: bool,
    pub keep_awake_when_empty: bool,
    pub deadline_sleep_when_empty: bool,
    pub view_half_width: i32,
    pub view_half_height: i32,
    pub cadence_grace: CadenceGrace,
    pub chase_policy: ChasePolicy,
    pub admission: AdmissionConfig,
    pub autonomy: Option<AutonomyConfig>,
    pub default_spawn: GridPosition,
    pub default_player_speed: u16,
    pub default_player_max_health: NonZeroU32,
    pub default_attack: TargetedAttack,
    pub default_area: Option<AreaRule>,
    pub motion_lod: Option<MotionLodPolicy>,
    pub reconnect_grace: std::time::Duration,
}

impl WorldShardSpec {
    pub fn new(map: MapAsset) -> Self {
        Self {
            map,
            max_connections: 128,
            max_controllers: 512,
            hit_capacity: 4096,
            lifecycle_capacity: 256,
            population_slots: 0,
            shared_inbound_capacity: 256,
            rpg_swarm_nav: true,
            keep_awake_when_empty: false,
            deadline_sleep_when_empty: true,
            view_half_width: DEFAULT_SHARD_VIEW_HALF_WIDTH,
            view_half_height: DEFAULT_SHARD_VIEW_HALF_HEIGHT,
            cadence_grace: CadenceGrace {
                maximum: 80,
                divisor: NonZeroU32::new(10).unwrap(),
            },
            chase_policy: ChasePolicy::default(),
            admission: AdmissionConfig::default(),
            autonomy: Some(AutonomyConfig::default()),
            default_spawn: GridPosition { x: 512, y: 512 },
            default_player_speed: 3200,
            default_player_max_health: NonZeroU32::new(100).unwrap(),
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
            motion_lod: Some(MotionLodPolicy::default()),
            reconnect_grace: DEFAULT_RECONNECT_GRACE,
        }
    }

    /// Lightweight resident configuration tailored for mounting 300+ persistent Open-World `IMAP v1.3`
    /// map shards on a single node with zero-wakeup empty dormancy and minimal idle heap footprint.
    pub fn resident_open_world(map: MapAsset) -> Self {
        Self {
            max_connections: 64,
            max_controllers: 256,
            hit_capacity: 512,
            lifecycle_capacity: 128,
            shared_inbound_capacity: 16,
            admission: AdmissionConfig {
                effect_work: NonZeroU32::new(512).unwrap(),
                maximum_wait_ticks: 100,
                cast_attempts_per_step: 256,
            },
            ..Self::new(map)
        }
    }
}

#[derive(Clone, Copy)]
struct PlayerSpawnDefaults {
    install_baseline: bool,
    spawn: GridPosition,
    speed: u16,
    max_hp: NonZeroU32,
    attack: TargetedAttack,
    area: Option<AreaRule>,
}

impl Default for PlayerSpawnDefaults {
    fn default() -> Self {
        Self {
            install_baseline: false,
            spawn: GridPosition { x: 512, y: 512 },
            speed: 3200,
            max_hp: NonZeroU32::new(1500).unwrap(),
            attack: TargetedAttack {
                skill: 0,
                timing_ms: CadenceTiming {
                    cooldown: 800,
                    recovery: None,
                },
                windup_ms: 0,
                range: 384,
                damage: NonZeroU32::new(50).unwrap(),
                require_sight: false,
            },
            area: None,
        }
    }
}

struct ShardPlayerPeer {
    awaiting_entry: bool,
    // Dropping this session closes its transport even when other packet senders remain.
    transport_lifetime: Option<tokio::sync::oneshot::Sender<Option<crate::battle_application::ApplicationClose>>>,
    probe: Option<Arc<crate::multi_room_daemon::combat_queue::Probe>>,
    peer_inbound_tx: mpsc::Sender<Vec<u8>>,
    peer_inbound_rx: mpsc::Receiver<Vec<u8>>,
    early: early_attack::Turn,
    deferred_app_reply: Option<Vec<u8>>,
    private_stream: PeerPrivateStream,
    token: ControlToken,
    entity: EntityId,
    conn_id: ConnectionId,
    stream_id: u64,
    state_encoder: StateEncoder,
    owner_gate: ShardOwnerGate,
    pressure: OwnerPressure,
    app_window: RequestWindow,
    last_view_rect: Option<ViewRect>,
    geometry: MapVersion,
    pending_map: Option<MapDelivery>,
    datagram_mode: bool,
    last_hybrid_command: u64,
}

impl ShardPlayerPeer {
    fn owner_ack(&mut self, runtime: &mut BattleRuntime, epoch: u64, tick: u64, now_ms: u64) {
        if epoch != self.token.epoch { return; }
        if let Ok(Some(sent_us)) = self.state_encoder.acknowledge_sample_us(epoch, tick) {
            if let Some(age) = now_ms.checked_sub(sent_us / 1000) {
                self.pressure.observe(now_ms, age);
                runtime.observe_owner_rtt(self.token, age);
            }
        }
    }
}

pub(crate) const DEFAULT_RECONNECT_GRACE: std::time::Duration = std::time::Duration::from_secs(60);

mod archive;
mod early_attack;
mod private_traffic;
pub use archive::{OfflineArchive, OfflineArchiveStats};
pub(crate) use archive::{ArchiveImage, ArchiveLookup, ArchiveRead};

/// Ready-to-run authoritative world/room shard combining `BattleRuntime`, `BattleApplication`,
/// and G9 `Bandwidth 2.0` (`IS\x03` + `MotionLodPolicy` + `NB01\x83` + `NM04\x85`) `BattleVisibility`.
pub struct BattleWorldShard {
    shard_id: u64,
    label: String,
    map_hash: [u8; 32],
    initial_geometry: MapVersion,
    geometry: MapVersion,
    map_transfers: BTreeMap<u64, Arc<MapTransfer>>,
    map_width: u32,
    runtime: BattleRuntime,
    visibility: BattleVisibility,
    connection_limit: usize,
    application: Box<dyn BattleApplication>,
    players: BTreeMap<u64, ShardPlayerPeer>,
    entry_gate: Option<EntryGate>,
    accounts: RoomAccountHandles,
    // Only live sessions whose public account differs from their runtime controller.
    account_by_controller: BTreeMap<u64, u64>,
    retained_players: BTreeMap<u64, (ControlToken, EntityId)>,
    // These sessions stopped movement but still own live combat work until
    // renewal or final retirement, even if the disconnect deadline is bypassed.
    held_sessions: std::collections::BTreeSet<u64>,
    // Keep the large actor image out of spare B-tree slots and splits.
    offline: BTreeMap<u64, (ControlToken, Arc<infinite_runtime::OfflinePlayer>)>,
    archive: Option<Box<OfflineArchive>>,
    retire_queue: std::collections::BTreeSet<(Instant, u64)>,
    retire_at: BTreeMap<u64,Instant>,
    reconnect_grace: std::time::Duration,
    session_tx: mpsc::Sender<(ControlToken, Vec<u8>)>,
    session_rx: mpsc::Receiver<(ControlToken, Vec<u8>)>,
    inbound_tx: mpsc::Sender<(u64, Vec<u8>)>,
    inbound_rx: mpsc::Receiver<(u64, Vec<u8>)>,
    input_cursor: usize,
    peer_keys_scratch: Vec<u64>,
    peer_packets_scratch: Vec<Vec<u8>>,
    player_entities_scratch: Vec<EntityId>,
    map_diff_scratch: Vec<(u32, u32, bool)>,
    owner_inner_scratch: Vec<u8>,
    private_traffic: private_traffic::Shared,
    bulk: private_traffic::Bulk,
    burst_pressure: bool,
    delayed_motion_players: usize,
    private_delta_scratch: Vec<PrivateDeltaEnvelope>,
    keep_awake_when_empty: bool,
    deadline_sleep_when_empty: bool,
    view_half_w: i32,
    view_half_h: i32,
    spawn_defaults: PlayerSpawnDefaults,
    last_stepped_pool_tick: u64,
    guard_config: Option<Arc<crate::guard_session::ServerGuardConfig>>,
    /// Successful ticks only: input/preparation, simulation, publication/transport.
    phase_ns: [u64; 3],
}

/// Optional one-shot readiness check for the initial world replica. The
/// application owns authorization, input fencing and its admission deadline.
/// Called on the simulation thread, so this check must never wait for IO.
pub type EntryGate = Arc<dyn Fn(u64, ControlToken) -> bool + Send + Sync>;

impl BattleWorldShard {
    /// Set before attaching peers. Each new transport (including reentry)
    /// waits independently. Welcome and private control traffic remain live.
    pub fn set_entry_gate(&mut self, gate: EntryGate) -> Result<(), String> {
        if !self.players.is_empty() {
            return Err("install the entry gate before attaching players".into());
        }
        self.entry_gate = Some(gate);
        Ok(())
    }

    pub fn new(
        shard_id: u64,
        label: impl Into<String>,
        runtime: BattleRuntime,
        application: Box<dyn BattleApplication>,
        max_connections: usize,
        keep_awake_when_empty: bool,
    ) -> Result<Self, String> {
        let shared_cap = (max_connections.max(4) * 8).min(512);
        Self::new_with_inbound_capacity(
            shard_id,
            label,
            runtime,
            application,
            max_connections,
            shared_cap,
            keep_awake_when_empty,
        )
    }

    fn new_with_inbound_capacity(
        shard_id: u64,
        label: impl Into<String>,
        mut runtime: BattleRuntime,
        mut application: Box<dyn BattleApplication>,
        max_connections: usize,
        shared_inbound_capacity: usize,
        keep_awake_when_empty: bool,
    ) -> Result<Self, String> {
        runtime.set_catchup_enabled(true);
        application.initialize(&mut runtime)?;
        let (initial_blocked_bitset, map_width) = runtime
            .movement()
            .world()
            .collision_map()
            .map(|m| (m.blocked_bitset().to_vec(), m.dimensions().0))
            .unwrap_or_else(|| (Vec::new(), 0));
        let initial_geometry = MapVersion { epoch: runtime.movement().world().collision_map().map_or(1, |m| m.geometry_epoch()), bits: initial_blocked_bitset.into() };
        // Keep initial stream ids within five varint bytes in packed updates,
        // including for randomized host shard ids. Fold only the starting offset
        // by a multiple of the scheduling period. Live counters never wrap here.
        const STREAM_SPAN: u128 = 120 << 28;
        let first_stream = 10_000 + (u128::from(shard_id) * 10_000 % STREAM_SPAN) as u64;
        let connection_limit = max_connections.max(4);
        let mut visibility = BattleVisibility::for_battle(first_stream, connection_limit, &runtime)
            .map_err(|e| format!("visibility init: {e:?}"))?;
        visibility.configure_bandwidth_v2(true, Some(MotionLodPolicy::default()));
        visibility.configure_motion_window(infinite_core::MAX_MOTION_WINDOW_PACKETS);
        visibility.configure_ordered_delivery();
        let chan_cap = shared_inbound_capacity.clamp(4, 4096);
        let (inbound_tx, inbound_rx) = mpsc::channel(chan_cap);
        let (session_tx, session_rx) = mpsc::channel(chan_cap);
        Ok(Self {
            session_tx, session_rx,
            shard_id,
            label: label.into(),
            map_hash: [0u8; 32],
            geometry: initial_geometry.clone(),
            initial_geometry,
            map_transfers: BTreeMap::new(),
            map_width,
            runtime,
            visibility,
            connection_limit,
            application,
            players: BTreeMap::new(),
            entry_gate: None,
            accounts: RoomAccountHandles::default(),
            account_by_controller: BTreeMap::new(),
            retained_players: BTreeMap::new(),
            held_sessions: Default::default(),
            offline: BTreeMap::new(),
            archive: None,
            retire_queue: Default::default(),
            retire_at: BTreeMap::new(),
            reconnect_grace: DEFAULT_RECONNECT_GRACE,
            inbound_tx,
            inbound_rx,
            input_cursor: 0,
            peer_keys_scratch: Vec::new(),
            peer_packets_scratch: Vec::new(),
            player_entities_scratch: Vec::new(),
            map_diff_scratch: Vec::new(),
            owner_inner_scratch: Vec::new(),
            private_traffic: private_traffic::Shared::default(),
            bulk: private_traffic::Bulk::default(),
            burst_pressure: false,
            delayed_motion_players: 0,
            private_delta_scratch: Vec::new(),
            keep_awake_when_empty,
            deadline_sleep_when_empty: false,
            view_half_w: DEFAULT_SHARD_VIEW_HALF_WIDTH,
            view_half_h: DEFAULT_SHARD_VIEW_HALF_HEIGHT,
            spawn_defaults: PlayerSpawnDefaults::default(),
            last_stepped_pool_tick: 0,
            guard_config: None,
            phase_ns: [0; 3],
        })
    }

    /// Construct a production `BattleWorldShard` from `WorldShardSpec`, wiring staggered isometric
    /// `CollisionMap`, `AdmissionConfig`, `AutonomyConfig`, `npc_lifecycle`, natural population slots,
    /// `MotionLodPolicy`, and full player combat/resource/treatment baseline installation!
    pub fn from_spec(
        shard_id: u64,
        label: impl Into<String>,
        spec: WorldShardSpec,
        application: Box<dyn BattleApplication>,
    ) -> Result<Self, String> {
        if spec.max_connections == 0
            || spec.max_controllers < spec.max_connections
            || spec.hit_capacity == 0
            || spec.view_half_width <= 0
            || spec.view_half_height <= 0
        {
            return Err("world shard spec bounds".into());
        }
        let mov_cfg = MovementConfig {
            max_controllers: spec.max_controllers,
            commands_per_tick: spec.max_controllers.min(512),
            navigation_work: if spec.rpg_swarm_nav { 262_144 } else { 65_536 },
            ..MovementConfig::default()
        };
        let movement = if spec.rpg_swarm_nav {
            MovementRuntime::new_with_navigation_config(
                spec.map.map,
                mov_cfg,
                NavigationConfig::rpg_swarm(),
            )
        } else {
            MovementRuntime::new(spec.map.map, mov_cfg)
        }
        .map_err(|e| format!("movement init: {e:?}"))?;

        let mut runtime = BattleRuntime::with_deferred_buffers(
            movement,
            spec.max_controllers,
            spec.cadence_grace,
            spec.chase_policy,
            spec.hit_capacity,
        )
        .map_err(|e| format!("battle init: {e:?}"))?;

        runtime
            .configure_effect_work_limit(spec.admission.effect_work)
            .map_err(|e| format!("effect admission: {e:?}"))?;
        runtime
            .configure_cast_wait_policy(CastWaitPolicy {
                maximum_wait_ticks: spec.admission.maximum_wait_ticks,
                attempts_per_step: spec.admission.cast_attempts_per_step.min(spec.max_controllers),
            })
            .map_err(|e| format!("cast wait: {e:?}"))?;
        if let Some(autonomy) = spec.autonomy {
            runtime
                .enable_autonomy(autonomy)
                .map_err(|e| format!("autonomy: {e:?}"))?;
        }
        if spec.lifecycle_capacity > 0 {
            runtime
                .enable_npc_lifecycle(spec.lifecycle_capacity)
                .map_err(|e| format!("npc lifecycle: {e:?}"))?;
        }
        if spec.population_slots > 0 {
            runtime
                .resize_npc_population(spec.population_slots)
                .map_err(|e| format!("npc population: {e:?}"))?;
        }

        let mut shard = Self::new_with_inbound_capacity(
            shard_id,
            label,
            runtime,
            application,
            spec.max_connections,
            spec.shared_inbound_capacity,
            spec.keep_awake_when_empty,
        )?;
        shard.set_map_hash(spec.map.hash);
        shard.deadline_sleep_when_empty = spec.deadline_sleep_when_empty;
        shard.set_view_half_extents(spec.view_half_width, spec.view_half_height);
        shard.set_reconnect_grace(spec.reconnect_grace);
        shard.visibility.configure_bandwidth_v2(true, spec.motion_lod);
        shard.spawn_defaults = PlayerSpawnDefaults {
            install_baseline: true,
            spawn: spec.default_spawn,
            speed: spec.default_player_speed,
            max_hp: spec.default_player_max_health,
            attack: spec.default_attack,
            area: spec.default_area,
        };
        Ok(shard)
    }

    pub fn set_view_half_extents(&mut self, half_w: i32, half_h: i32) {
        self.view_half_w = half_w.max(512);
        self.view_half_h = half_h.max(512);
    }

    pub fn view_half_extents(&self) -> (i32, i32) {
        (self.view_half_w, self.view_half_h)
    }

    pub(crate) fn timed_inbox(
        &mut self,
        account_id: u64,
        window: &Arc<crate::multi_room_daemon::combat_queue::Window>,
    ) -> Option<crate::multi_room_daemon::combat_queue::Inbox> {
        use crate::multi_room_daemon::combat_queue::{Inbox, Probe};
        let peer = self.players.get_mut(&account_id)?;
        let probe = Arc::new(Probe::new(window));
        peer.probe = Some(Arc::clone(&probe));
        Some(Inbox { tx: peer.peer_inbound_tx.clone(), probe })
    }

    pub fn peer_inbound_sender(&self, account_id: u64) -> Option<mpsc::Sender<Vec<u8>>> {
        self.players
            .get(&account_id)
            .map(|p| p.peer_inbound_tx.clone())
    }

    /// Enable Worker-thread direct `ITB2` packet coalescing & local subframe `Vec<u8>` buffer recycling (`G17`).
    /// Disabling coalescing preserves the order of already accepted frames, including
    /// bundles waiting for space in an individual player's outbound queue.
    pub fn set_worker_coalesce(&mut self, enabled: bool) {
        self.visibility.set_worker_coalesce(enabled);
    }

    pub fn worker_coalesce(&self) -> bool {
        self.visibility.worker_coalesce()
    }

    pub fn set_map_hash(&mut self, map_hash: [u8; 32]) {
        self.map_hash = map_hash;
    }

    pub fn set_guard_config(
        &mut self,
        guard_config: Option<Arc<crate::guard_session::ServerGuardConfig>>,
    ) {
        self.guard_config = guard_config;
    }

    pub fn map_hash(&self) -> [u8; 32] {
        self.map_hash
    }

    pub(crate) fn watch_session_closed(
        &mut self,
        account: u64,
    ) -> Result<tokio::sync::oneshot::Receiver<Option<crate::battle_application::ApplicationClose>>, String> {
        let peer = self.players.get_mut(&account).ok_or("session not attached")?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        peer.transport_lifetime = Some(tx);
        Ok(rx)
    }

    pub fn session_inbound_sender(&self) -> mpsc::Sender<(ControlToken, Vec<u8>)> {
        self.session_tx.clone()
    }

    pub(crate) fn session_account(&self, token: ControlToken) -> Option<u64> {
        let account = self.account_by_controller.get(&token.id).copied().unwrap_or(token.id);
        self.players.get(&account).filter(|peer| peer.token == token).map(|_| account)
    }

    pub fn detach_session(&mut self, token: ControlToken) -> Result<bool, String> {
        let Some(account) = self.session_account(token) else { return Ok(false); };
        self.detach_player(account)
    }

    pub fn inbound_sender(&self) -> mpsc::Sender<(u64, Vec<u8>)> {
        self.inbound_tx.clone()
    }

    pub(crate) fn world_checkpoint(&mut self) -> Result<Option<Vec<u8>>,String> {
        self.application.world_checkpoint(&self.runtime)
    }

    pub fn runtime(&self) -> &BattleRuntime {
        &self.runtime
    }

    pub fn runtime_mut(&mut self) -> &mut BattleRuntime {
        &mut self.runtime
    }

    pub fn visibility_mut(&mut self) -> &mut BattleVisibility {
        &mut self.visibility
    }

    /// Reconnect images resident in memory, excluding confirmed disk-only records.
    pub fn offline_player_count(&self) -> usize {
        self.offline.len()
    }

    pub fn offline_player_bytes(&self) -> usize {
        self.offline.values().map(|entry| {
            std::mem::size_of::<u64>() + std::mem::size_of_val(entry) + entry.1.retained_bytes()
        }).sum()
    }

    pub fn player_count(&self) -> usize {
        self.players.len()
    }

    // A redirect cannot reserve a seat across the network. Refuse known
    // blockers before retiring the source, then recheck on actual admission.
    pub(crate) fn can_receive_cutover(&self, identity: ShardAccount) -> bool {
        if self.check_archive_admission(identity).is_err() { return false; }
        let handle = self.accounts.ids.get(&identity);
        if handle.is_some_and(|id| self.players.contains_key(id)) { return true; }
        self.players.len() < self.connection_limit
            && (handle.is_some_and(|id| self.retained_players.contains_key(id))
                || self.runtime.npc_birth_room() != 0
                || self.retire_queue.first().is_some_and(|(when, _)| *when <= Instant::now()))
    }

    /// Handles stay stable across reconnects until the room and its application state retire.
    pub fn account_handle(&mut self, identity: ShardAccount) -> u64 {
        self.accounts.resolve(identity, &mut self.runtime)
    }

    fn simulate_when_empty(&self) -> bool {
        (self.keep_awake_when_empty || self.application.has_disconnected_simulation()) && !self.application.match_finished()
    }

    pub fn set_reconnect_grace(&mut self, grace: std::time::Duration) {
        self.reconnect_grace = grace;
    }

    fn schedule_retirement(&mut self, account_id: u64) {
        self.schedule_retirement_after(account_id, self.reconnect_grace);
    }

    fn schedule_retirement_after(&mut self, account_id: u64, grace: std::time::Duration) {
        // A grace period beyond this clock's representable future never expires.
        if let Some(when) = Instant::now().checked_add(grace) {
            if let Some(prev) = self.retire_at.insert(account_id, when) {
                self.retire_queue.remove(&(prev, account_id));
            }
            self.retire_queue.insert((when, account_id));
        }
    }

    /// Players still in grace or waiting for an idle retirement turn.
    pub fn pending_retirement_count(&self) -> usize {
        self.retire_queue.len()
    }

    fn retire_account(&mut self, account_id: u64) -> Result<(), String> {
        let &(token, entity) = self.retained_players.get(&account_id)
            .ok_or("retiring untracked account")?;
        if self.held_sessions.contains(&account_id) {
            self.application.expire_disconnected(&mut self.runtime, token, entity)?;
            self.runtime.revoke(token).map_err(|e| format!("revoke retained player: {e:?}"))?;
            self.held_sessions.remove(&account_id);
        }
        let state = self.runtime.retire_player(token)
            .map_err(|e| format!("retire player: {e:?}"))?;
        let state = Arc::new(state);
        if let Some(archive) = &mut self.archive {
            archive.queue(account_id, self.accounts.identity_for_handle(account_id), token,
                self.runtime.movement().tick().0.saturating_mul(50), Arc::clone(&state));
        }
        self.offline.insert(account_id, (token, state));
        self.retained_players.remove(&account_id);
        if let Some(when) = self.retire_at.remove(&account_id) {
            self.retire_queue.remove(&(when, account_id));
        }
        if self.retained_players.is_empty() {
            // Transient snapshots may dwarf a cold resident map. Keep the
            // geometry, account images and all session fences across dormancy.
            self.visibility.release_idle_frames();
            self.map_transfers.clear();
            self.map_diff_scratch = Vec::new();
            self.peer_keys_scratch = Vec::new();
            self.peer_packets_scratch = Vec::new();
            self.player_entities_scratch = Vec::new();
            self.owner_inner_scratch = Vec::new();
            self.private_delta_scratch = Vec::new();
            self.bulk = private_traffic::Bulk::default();
            self.private_traffic = private_traffic::Shared::default();
        }
        Ok(())
    }

    // Both the bounded worker sweep and immediate reconnect must honour an
    // extended retention deadline and finish the application session once.
    fn retire_due(&mut self, account: u64, when: Instant, now: Instant) -> Result<(), String> {
        let (token, entity) = self.retained_players[&account];
        if let Some(later) = self.application.disconnected_deadline(token, entity).filter(|t| *t > now) {
            self.retire_queue.remove(&(when, account));
            self.retire_at.insert(account, later);
            self.retire_queue.insert((later, account));
            return Ok(());
        }
        if !self.held_sessions.contains(&account) {
            self.application.expire_disconnected(&mut self.runtime, token, entity)?;
        }
        self.retire_account(account)
    }

    fn retire_expired(&mut self, now: Instant, limit: usize) -> Result<(), String> {
        for _ in 0..limit {
            let Some(&(when, account)) = self.retire_queue.first() else { break };
            if when > now { break; }
            self.retire_due(account, when, now)?;
        }
        Ok(())
    }

    pub fn attach_default_player(
        &mut self,
        account_id: u64,
        token: ControlToken,
        guest: Option<infinite_cluster::NormalizedGuestStats>,
        pkt_tx: mpsc::Sender<Vec<u8>>,
    ) -> Result<(EntityId, ConnectionId, u64), String> {
        self.attach_from_defaults(account_id, token, guest, pkt_tx, archive::Source::Direct, &mut || Ok(()))
    }

    #[cfg(test)]
    pub(crate) fn attach_prepared_player(&mut self, token: ControlToken,
        guest: Option<infinite_cluster::NormalizedGuestStats>, pkt_tx: mpsc::Sender<Vec<u8>>,
        image: Option<ArchiveImage>) -> Result<(EntityId, ConnectionId, u64), String> {
        self.attach_with_handoff(token, guest, pkt_tx, image, || Ok(()))
    }

    pub(crate) fn attach_with_handoff(&mut self, token: ControlToken,
        guest: Option<infinite_cluster::NormalizedGuestStats>, pkt_tx: mpsc::Sender<Vec<u8>>,
        image: Option<ArchiveImage>, mut finish: impl FnMut() -> Result<(), String>)
        -> Result<(EntityId, ConnectionId, u64), String> {
        self.attach_from_defaults(token.id, token, guest, pkt_tx, archive::Source::Host(image), &mut finish)
    }

    fn attach_from_defaults(&mut self, account_id: u64, token: ControlToken,
        guest: Option<infinite_cluster::NormalizedGuestStats>, pkt_tx: mpsc::Sender<Vec<u8>>,
        source: archive::Source, finish: &mut dyn FnMut() -> Result<(), String>)
        -> Result<(EntityId, ConnectionId, u64), String> {
        let d = self.spawn_defaults;
        if let Some(stats) = guest {
            self.attach_guest_inner(account_id, token, d.spawn, stats, d.attack, pkt_tx, source, finish)
        } else {
            self.attach_player_inner(account_id, token, d.spawn, d.speed, d.max_hp, d.attack, pkt_tx, None, source, finish)
        }
    }

    pub fn push_private_delta(
        &mut self,
        account_id: u64,
        channel: u8,
        flags: u8,
        payload: Vec<u8>,
        now_ms: u64,
    ) -> Result<(), String> {
        let queue_res = {
            let peer = self
                .players
                .get_mut(&account_id)
                .ok_or_else(|| "unknown player".to_string())?;
            peer.private_stream.queue_envelope(PrivateDeltaEnvelope {
                channel,
                flags,
                payload,
            })
        };
        match queue_res {
            Ok(()) => {
                if let Some(peer) = self.players.get_mut(&account_id) {
                    peer.private_stream
                        .pump_outbound(peer.conn_id, &mut self.visibility, now_ms);
                }
                Ok(())
            }
            Err(PrivateQueueError::PayloadTooLarge) => {
                Err("private delta payload exceeds 64 KiB".into())
            }
            Err(PrivateQueueError::PendingOverflow) => {
                self.detach_player(account_id)?;
                Err("private delta pending queue overflow".into())
            }
        }
    }

    pub fn unacked_private_delta_count(&self, account_id: u64) -> usize {
        self.players
            .get(&account_id)
            .map_or(0, |p| p.private_stream.unacked.len())
    }

    pub fn pending_private_delta_count(&self, account_id: u64) -> usize {
        self.players
            .get(&account_id)
            .map_or(0, |p| p.private_stream.pending.len())
    }

    pub fn attach_player(
        &mut self,
        account_id: u64,
        token: ControlToken,
        pos: GridPosition,
        speed: u16,
        hp: std::num::NonZeroU32,
        attack: infinite_runtime::TargetedAttack,
        pkt_tx: mpsc::Sender<Vec<u8>>,
    ) -> Result<(EntityId, ConnectionId, u64), String> {
        self.attach_player_inner(account_id, token, pos, speed, hp, attack, pkt_tx, None, archive::Source::Direct, &mut || Ok(()))
    }

    pub fn attach_guest(&mut self, account_id: u64, token: ControlToken, pos: GridPosition,
        stats: infinite_cluster::NormalizedGuestStats, attack: infinite_runtime::TargetedAttack,
        pkt_tx: mpsc::Sender<Vec<u8>>) -> Result<(EntityId, ConnectionId, u64), String> {
        self.attach_guest_inner(account_id, token, pos, stats, attack, pkt_tx, archive::Source::Direct, &mut || Ok(()))
    }

    fn attach_guest_inner(&mut self, account_id: u64, token: ControlToken, pos: GridPosition,
        stats: infinite_cluster::NormalizedGuestStats, mut attack: infinite_runtime::TargetedAttack,
        pkt_tx: mpsc::Sender<Vec<u8>>, source: archive::Source, finish: &mut dyn FnMut() -> Result<(), String>)
        -> Result<(EntityId, ConnectionId, u64), String> {
        let profile = self.application.guest_profile(stats);
        let hp = std::num::NonZeroU32::new(profile.hp.max(1)).unwrap();
        attack.damage = std::num::NonZeroU32::new(profile.attack.max(1)).unwrap();
        self.attach_player_inner(account_id, token, pos, profile.speed, hp, attack, pkt_tx, Some(profile), source, finish)
    }

    fn attach_player_inner(&mut self, account_id: u64, token: ControlToken, pos: GridPosition, speed: u16,
        hp: std::num::NonZeroU32, attack: infinite_runtime::TargetedAttack, pkt_tx: mpsc::Sender<Vec<u8>>,
        guest: Option<crate::battle_application::GuestProfile>, source: archive::Source,
        finish: &mut dyn FnMut() -> Result<(), String>)
        -> Result<(EntityId, ConnectionId, u64), String> {
        if self.archive.is_some() && account_id != token.id {
            return Err("archived shards require the stable account handle as controller".into());
        }
        let reservation = match &self.archive {
            Some(archive) => archive.reserve(account_id)?,
            None => None,
        };
        // An expired returning player needs its own image even if placed
        // last in the queue. For a new arrival, free one due controller slot.
        let now = Instant::now();
        if let Some(&when) = self.retire_at.get(&account_id).filter(|&&when| when <= now) {
            self.retire_due(account_id, when, now)?;
        } else if !self.retained_players.contains_key(&account_id) {
            self.retire_expired(now, 1)?;
        }
        let cold = if let Some(archive) = &mut self.archive {
            archive.load(self.shard_id, token, source, self.offline.get(&account_id).map(|(t, _)| *t))?
        } else if matches!(source, archive::Source::Host(Some(_))) {
            return Err("archived shard replaced during admission".into());
        } else { None };
        let saved = cold.or_else(|| self.offline.get(&account_id).map(|(_, s)| Arc::clone(s)));
        if self.offline.get(&account_id).is_some_and(|(old, _)| old.id != token.id || old.epoch >= token.epoch) {
            return Err("stale or mismatched player session".into());
        }
        let retained = self.retained_players.get(&account_id).copied();
        if retained.is_some_and(|(old, _)| old.id != token.id || old.epoch >= token.epoch) {
            return Err("stale or mismatched player session".into());
        }
        // The old route can close before the replacement finishes its WebSocket handshake.
        // Explicit delivery distinguishes replacement from ordinary route teardown.
        if let Some(previous) = self.players.get_mut(&account_id).and_then(|peer| peer.transport_lifetime.take()) {
            let _ = previous.send(None);
        }
        self.detach_player(account_id)?;
        let spawn_pos = self
            .application
            .preferred_spawn_position(account_id)
            .unwrap_or(pos);
        let entity = if let Some((_, entity)) = retained {
            self.runtime.renew(token).map_err(|e| format!("renew player: {e:?}"))?;
            entity
        } else {
            let saved = saved.as_deref();
            let position=saved.map(|s|s.position).filter(|&p|self.runtime.movement().world().collision_map().is_some_and(|map|map.is_walkable(p))).unwrap_or(spawn_pos);
            let health=saved.map(|s|s.health).unwrap_or(infinite_core::HealthState{current:hp.get(),maximum:hp});
            self.runtime.attach(token, position, speed, health.current, health.maximum, attack)
                .map_err(|e| format!("attach player: {e:?}"))?
        };
        if let Some(when) = self.retire_at.remove(&account_id) {
            self.retire_queue.remove(&(when, account_id));
        }
        if !self.runtime.player_controller_id_reserved(token.id) {
            self.runtime.retain_player_controller_id(token.id);
            self.accounts.ids.entry(ShardAccount::Local(account_id)).or_insert(token.id);
        }
        self.held_sessions.remove(&account_id);
        self.retained_players.insert(account_id, (token, entity));
        let _ = self
            .runtime
            .enable_components(token, ComponentScope::Nearby);
        let _ = self.runtime.set_perception_target(token, true);
        let admission = (|| {
            if retained.is_some() && guest.is_some() {
                self.runtime.update_base_movement_and_damage(token, speed, attack.damage).map_err(|e| format!("renew guest: {e:?}"))?;
            }
            if retained.is_none(){
                if let Some(saved) = saved.as_deref() {
                    self.runtime.restore_player(token,saved).map_err(|e|format!("restore player: {e:?}"))?;
                } else if self.spawn_defaults.install_baseline {
                    let res = self.application.initial_resource(account_id).unwrap_or(
                        infinite_core::ResourceState {
                            current: 100,
                            maximum: 100,
                        },
                    );
                    self.runtime
                        .set_area_rule(token, self.spawn_defaults.area)
                        .map_err(|e| format!("player area rule: {e:?}"))?;
                    self.runtime
                        .configure_attributes(
                            token,
                            CombatAttributes {
                                attack: attack.damage.get(),
                                break_power: 0,
                                defense: guest.map_or(0, |g| g.defense),
                                maximum_health: hp,
                                maximum_resource: res.maximum,
                                level: NonZeroU16::new(1).unwrap(),
                            },
                        )
                        .map_err(|e| format!("player attributes: {e:?}"))?;
                    self.runtime.resolve_attributes();
                    self.runtime
                        .configure_resource(token, res.current, res.maximum)
                        .map_err(|e| format!("player resource: {e:?}"))?;
                    for &skill in self.application.treatment_skills(account_id) {
                        self.runtime
                            .grant_skill(token, BattleSkill::Treatment(skill))
                            .map_err(|e| format!("player treatment skill: {e:?}"))?;
                    }
                }
            }
            if !self
                .application
                .admit_with_guest_profile(&mut self.runtime, account_id, token, entity, guest)?
            {
                return Err("session admission denied".into());
            }
            if retained.is_none() && saved.is_none() && guest.is_none() {
                self.application.restore_cold_player(&mut self.runtime, account_id, token)?;
            }
            self.application.joined(account_id, entity)?;
            let actual_pos = self
                .runtime
                .movement()
                .view(token.id)
                .map_err(|e| format!("player view: {e:?}"))?
                .position;
            let view = ViewRect {
                min: GridPosition {
                    x: actual_pos.x.saturating_sub(self.view_half_w),
                    y: actual_pos.y.saturating_sub(self.view_half_h),
                },
                max: GridPosition {
                    x: actual_pos.x.saturating_add(self.view_half_w),
                    y: actual_pos.y.saturating_add(self.view_half_h),
                },
            };
            let (conn_id, stream_id) = self
                .visibility
                .attach_owner(view, entity, pkt_tx)
                .map_err(|e| format!("attach visibility: {e:?}"))?;
            self.visibility.set_packed_records(conn_id, self.application.record_packing(account_id, token));
            // All destination checks, including visibility capacity, passed.
            // The old shard must release ownership before we consume the
            // saved image, register a checkpoint or publish this peer.
            if let Err(error) = finish() {
                let _ = self.visibility.remove(conn_id);
                return Err(error);
            }
            Ok((conn_id, stream_id, view))
        })();
        let (conn_id, stream_id, view) = match admission {
            Ok(join) => join,
            Err(error) => {
                let _ = self.application.session_closed(token, entity);
                let _ = self.runtime.revoke(token);
                if retained.is_none() {
                    // A provisional body was never a session. Do not put it in
                    // grace or let it overwrite the previous offline image.
                    self.runtime.retire_player(token).map_err(|e| format!("rollback player: {e:?}"))?;
                    self.retained_players.remove(&account_id);
                } else {
                    self.schedule_retirement(account_id);
                }
                return Err(error);
            }
        };
        self.offline.remove(&account_id);
        if let Some(a) = &mut self.archive { a.admitted(token, reservation); }
        if account_id != token.id {
            self.account_by_controller.insert(token.id, account_id);
        }
        let (peer_inbound_tx, peer_inbound_rx) = mpsc::channel(PER_PEER_INBOUND_QUEUE_CAP);
        self.players.insert(
            account_id,
            ShardPlayerPeer {
                awaiting_entry: self.entry_gate.is_some(),
                transport_lifetime: None,
                probe: None,
                peer_inbound_tx,
                peer_inbound_rx,
                early: Default::default(),
                deferred_app_reply: None,
                private_stream: PeerPrivateStream::new(token.epoch, stream_id),
                token,
                entity,
                conn_id,
                stream_id,
                state_encoder: StateEncoder::default(),
                owner_gate: ShardOwnerGate::default(),
                pressure: OwnerPressure::default(),
                app_window: RequestWindow::new(token.epoch),
                last_view_rect: Some(view),
                geometry: self.initial_geometry.clone(),
                pending_map: None,
                datagram_mode: false,
                last_hybrid_command: 0,
            },
        );
        Ok((entity, conn_id, stream_id))
    }

    pub fn set_peer_datagram_mode(&mut self, account_id: u64, enabled: bool) -> Result<(), String> {
        let Some(peer) = self.players.get_mut(&account_id) else {
            return Err("unknown player".to_string());
        };
        self.visibility
            .set_motion_datagram_mode(peer.conn_id, enabled)
            .map_err(|e| format!("set_motion_datagram_mode: {e:?}"))?;
        peer.datagram_mode = enabled;
        Ok(())
    }

    pub fn build_welcome_frame(&self, account_id: u64, instance_id: u64) -> Result<Vec<u8>, String> {
        let peer = self
            .players
            .get(&account_id)
            .ok_or_else(|| "unknown player for welcome".to_string())?;
        battle::welcome(&battle::Welcome {
            epoch: peer.token.epoch,
            actor: account_id.max(1),
            instance: instance_id.max(1),
            map: self.map_hash,
            stream: peer.stream_id,
            owner: peer.entity,
            targets: Vec::new(),
        })
        .map_err(str::to_string)
    }

    pub fn detach_player(&mut self, account_id: u64) -> Result<bool, String> {
        self.detach_player_with_grace(account_id, None)
    }

    /// Controlled disconnect entrypoint supporting custom grace overrides (e.g. safe-zone `0s` vs
    /// combat/match `60s` retention).
    pub fn detach_player_with_grace(
        &mut self,
        account_id: u64,
        grace_override: Option<std::time::Duration>,
    ) -> Result<bool, String> {
        let Some(peer) = self.players.remove(&account_id) else {
            return Ok(false);
        };
        self.account_by_controller.remove(&peer.token.id);
        let held=if grace_override.is_none() {
            self.application.retain_disconnected(&mut self.runtime,peer.token,peer.entity)
        } else {None};
        let closed=if held.is_some(){
            self.held_sessions.insert(account_id);
            self.runtime.stop_disconnected_motion(peer.token).map_err(|e|format!("stop disconnected player: {e:?}"))
        }else{
            let closed=self.application.session_detaching(&mut self.runtime,peer.token,peer.entity);
            self.runtime.revoke(peer.token).map_err(|e|format!("revoke player: {e:?}"))?;
            closed
        };
        let grace=held.map(|end|end.saturating_duration_since(Instant::now()))
            .unwrap_or_else(||grace_override.unwrap_or(self.reconnect_grace));
        let _ = self.visibility.remove(peer.conn_id);
        if grace_override == Some(std::time::Duration::ZERO) && !self.reconnect_grace.is_zero() {
            self.retire_account(account_id)?;
        } else {
            self.schedule_retirement_after(account_id, grace);
        }
        closed.map(|()| true)
    }

    /// Decision #3: Immediately retire a transferring player's entity on the source shard (`0s`,
    /// bypassing `reconnect_grace`) to eliminate dual-live characters across maps, while returning
    /// `transport_lifetime` so the caller can flush `MapCutoverRedirectWire` before closing WS!
    pub(crate) fn retire_player_for_cutover(
        &mut self,
        account_id: u64,
    ) -> Result<Option<tokio::sync::oneshot::Sender<Option<crate::battle_application::ApplicationClose>>>, String> {
        // A failed close must leave the old transport and its exact controller
        // available for retry. Do not detach into reconnect grace on a cutover.
        if let Some(peer) = self.players.get(&account_id) {
            self.application.session_closed(peer.token, peer.entity)?;
            self.runtime.revoke(peer.token)
                .map_err(|e| format!("revoke player for cutover: {e:?}"))?;
        }
        if self.retained_players.contains_key(&account_id) {
            self.retire_account(account_id)?;
        }
        let Some(mut peer) = self.players.remove(&account_id) else { return Ok(None) };
        self.account_by_controller.remove(&peer.token.id);
        let _ = self.visibility.remove(peer.conn_id);
        if self.retained_players.is_empty() {
            self.visibility.release_idle_frames();
        }
        Ok(peer.transport_lifetime.take())
    }

    pub fn submit_battle_input(
        &mut self,
        account_id: u64,
        sequence: u64,
        input: BattleInput,
    ) -> Result<(), String> {
        let peer = self
            .players
            .get(&account_id)
            .ok_or_else(|| "unknown player".to_string())?;
        self.runtime
            .submit(peer.token, sequence, input)
            .map(|_| ())
            .map_err(|e| format!("submit input: {e:?}"))
    }

    pub fn process_client_packet(
        &mut self,
        account_id: u64,
        bytes: &[u8],
        now_ms: u64,
    ) -> Result<(), String> {
        let Some(peer) = self.players.get_mut(&account_id) else {
            return Ok(());
        };
        if bytes.starts_with(b"IACK") {
            if let Ok(cack) = CombinedAck::decode(bytes) {
                if let Some(ia) = cack.ia_frame() {
                    let _ = self.visibility.acknowledge(peer.conn_id, &ia);
                }
                if let Some(ca) = cack.ca_frame() {
                    let _ = self.visibility.acknowledge(peer.conn_id, &ca);
                }
                if let Some(iq) = cack.iq_frame() {
                    let _ = self.visibility.acknowledge(peer.conn_id, &iq);
                }
                if let Some((epoch, tick, _)) = cack.owner_ack {
                    peer.owner_ack(&mut self.runtime, epoch, tick, now_ms);
                }
                if let Some(ib_seq) = cack.private_ib01_seq {
                    peer.private_stream.acknowledge(cack.stream_id, ib_seq, now_ms);
                    peer.private_stream
                        .pump_outbound(peer.conn_id, &mut self.visibility, now_ms);
                }
            }
            return Ok(());
        }
        if bytes.starts_with(b"BA\x01\x00") {
            if let Ok((stream_id, seq)) = decode_private_ack(bytes) {
                peer.private_stream.acknowledge(stream_id, seq, now_ms);
                peer.private_stream
                    .pump_outbound(peer.conn_id, &mut self.visibility, now_ms);
            }
            return Ok(());
        }
        if bytes.len() == 20
            && (bytes.starts_with(b"IA") || bytes.starts_with(b"CA") || bytes.starts_with(b"IQ"))
        {
            let ack: [u8; 20] = bytes.try_into().unwrap();
            let _ = self.visibility.acknowledge(peer.conn_id, &ack);
            return Ok(());
        }
        if bytes.starts_with(b"NB01\x03") {
            if let Ok((epoch, tick, _)) = battle::decode_ack(bytes) {
                peer.owner_ack(&mut self.runtime, epoch, tick, now_ms);
            }
            return Ok(());
        }
        if bytes.starts_with(b"NB01\x02") {
            if let Ok((cmd, stamp16)) = battle::decode_extended_command_stamped(bytes) {
                if cmd.epoch == peer.token.epoch {
                    if let Some(probe) = &peer.probe {
                        probe.visited(cmd.sequence);
                    }
                    let revision = self.runtime.movement().world().motion_revision(peer.entity)
                        .map_err(|e| format!("motion revision: {e:?}"))?;
                    if cmd.revision < revision { return Ok(()); }
                    if cmd.revision > revision {
                        if let Some(ref cfg) = self.guard_config {
                            let identity = self.accounts.identity_for_handle(account_id);
                            cfg.emit_scoped(
                                identity,
                                now_ms,
                                infinite_guard::GuardSignalKind::CheatProbe(
                                    infinite_guard::GuardProbeKind::OpcodeOrTargetDomainProbe,
                                ),
                            );
                        }
                        self.detach_player(account_id)?;
                        return Ok(());
                    }
                    // Reliable copies and UDP retries share one per-session input sequence.
                    // An application may reject an input before advancing the runtime.
                    // Consume that sequence once, including the rejection callback.
                    if peer.datagram_mode {
                        if cmd.sequence <= peer.last_hybrid_command
                            || self.runtime.view(peer.token.id)
                                .is_ok_and(|v| cmd.sequence <= v.received_sequence)
                        {
                            return Ok(());
                        }
                        peer.last_hybrid_command = cmd.sequence;
                    }
                    self.application.observe_battle_input(&self.runtime,account_id,cmd.sequence,cmd.input);
                    match cmd.input {
                        battle::ExtendedBattleInput::Runtime(input) => {
                            let res = if let Some(policy) = self.application.interaction_policy() {
                                self.runtime
                                    .submit_with_policy_stamped(peer.token, cmd.sequence, input, stamp16, policy)
                            } else {
                                self.runtime.submit_stamped(peer.token, cmd.sequence, input, stamp16)
                            };
                            if let Err(err) = res {
                                let terminal = matches!(err, infinite_runtime::BattleError::Dead |
                                    infinite_runtime::BattleError::Controlled | infinite_runtime::BattleError::PolicyDenied);
                                if terminal || !matches!(input, BattleInput::Move(_)) {
                                    let code = if matches!(err, infinite_runtime::BattleError::Controlled) {
                                        2
                                    } else {
                                        1
                                    };
                                    let rej = battle::rejected(peer.token.epoch, cmd.sequence, code);
                                    self.visibility.send_frame(peer.conn_id, rej);
                                }
                            }
                        }
                        other_ext => {
                            if let Err(code) = self.application.handle_extended_battle_input(
                                &mut self.runtime,
                                account_id,
                                peer.token,
                                cmd.sequence,
                                other_ext,
                            ) {
                                let rej = battle::rejected(peer.token.epoch, cmd.sequence, code.max(1));
                                self.visibility.send_frame(peer.conn_id, rej);
                            }
                        }
                    }
                }
            }
            return Ok(());
        }
        if bytes.starts_with(b"NA01") {
            if let Some(pending_reply) = peer.deferred_app_reply.take() {
                if !self.visibility.send_frame(peer.conn_id, pending_reply.as_slice()) {
                    peer.deferred_app_reply = Some(pending_reply);
                    return Ok(());
                }
            }
            if let Ok(ac) = app_wire::AnyRequest::decode(bytes) {
                if ac.epoch() == peer.token.epoch {
                    let token = peer.token;
                    let rt = &mut self.runtime;
                    let app = &mut self.application;
                    let req_for_app = ac.clone();
                    use crate::application_requests::RequestError;
                    let reply = match peer.app_window.execute_any(ac, || {
                        app.account_any_request(rt, account_id, token, req_for_app)
                    }) {
                        Ok(reply) => reply,
                        Err(RequestError::Application(error)) => return Err(error),
                        Err(RequestError::Identity | RequestError::Conflict) => return Ok(()),
                    };
                    if let Ok(wire_reply) = app_wire::reply(&reply) {
                        if !self.visibility.send_frame(peer.conn_id, wire_reply.as_slice()) {
                            peer.deferred_app_reply = Some(wire_reply);
                        }
                    }
                }
            }
            return Ok(());
        }
        if bytes.starts_with(b"NM04") {
            if let Ok(ClientFrame::Ping { sent_us }) = wire::decode(bytes) {
                let pong = wire::pong(sent_us, now_ms * 1000);
                self.visibility.send_frame(peer.conn_id, pong);
            }
        }
        Ok(())
    }
}

impl ManagedWorldShard for BattleWorldShard {
    fn delayed_motion_players(&self) -> usize { self.delayed_motion_players }
    fn combat_fanout(&self) -> (usize, usize) {
        if self.players.is_empty() { (0, 0) } else { self.visibility.fanout() }
    }

    fn set_coordinate_stride(&mut self, ticks: u8) {
        self.burst_pressure = ticks >= crate::egress::BURST_STRIDE;
        self.visibility.set_coordinate_stride(ticks);
    }

    fn set_motion_quality(&mut self, quality: crate::MotionQuality) {
        self.visibility.set_motion_quality(quality);
    }

    fn set_motion_headroom(&mut self, allowed: bool) {
        self.visibility.set_motion_headroom(allowed);
    }

    fn set_tick_pressure(&mut self, pressured: bool) {
        self.visibility.set_tick_pressure(pressured);
        if let Some(a) = &mut self.archive { a.set_checkpoint_pressure(pressured); }
    }

    fn shard_id(&self) -> u64 {
        self.shard_id
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn notify_mounted(&mut self, current_pool_tick: u64) {
        self.last_stepped_pool_tick = current_pool_tick;
    }

    fn sync_to_pool_tick(&mut self, current_pool_tick: u64) {
        let skipped = current_pool_tick.saturating_sub(self.last_stepped_pool_tick);
        if skipped == 0 {
            return;
        }
        if self.players.is_empty() && !self.simulate_when_empty() {
            let _ = self.retire_expired(Instant::now(), IDLE_RETIREMENTS_PER_TURN);
            self.runtime.clear_feedback();
            if self.application.match_finished() {
                self.last_stepped_pool_tick = current_pool_tick;
                return;
            }
            let app = self.application.map_work();
            let act = self.runtime.activity(app);
            let cur = self.runtime.movement().tick();
            let wall = infinite_core::Tick(cur.0.saturating_add(skipped));
            let target = act.wake_tick.map_or(wall, |due| due.min(wall));
            if !act.continuous && !act.pending && target > cur {
                if self.runtime.sleep_until(target, app).is_ok() {
                    let advanced = self.runtime.movement().tick().0.saturating_sub(cur.0);
                    self.last_stepped_pool_tick =
                        self.last_stepped_pool_tick.saturating_add(advanced);
                }
            }
        }
    }

    fn is_dormant(&self) -> bool {
        self.next_wake_tick(1) == u64::MAX
    }

    fn retained_memory_bytes_estimate(&self) -> usize {
        let map_bytes = self
            .runtime
            .movement()
            .world()
            .collision_map()
            .map_or(0, |m| m.blocked_bitset().len() + m.navigation_cache_bytes());
        let geo_bytes = if Arc::ptr_eq(&self.initial_geometry.bits, &self.geometry.bits) {
            self.initial_geometry.bits.len()
        } else {
            self.initial_geometry.bits.len() + self.geometry.bits.len()
        };
        let peer_bytes: usize = self
            .players
            .values()
            .map(|p| {
                std::mem::size_of::<ShardPlayerPeer>()
                    + p.state_encoder.retained_bytes()
                    + p.private_stream
                        .unacked
                        .iter()
                        .map(|u| u.wire.capacity())
                        .sum::<usize>()
                    + p.private_stream
                        .pending
                        .iter()
                        .map(|e| e.payload.capacity())
                        .sum::<usize>()
            })
            .sum();
        let scratch_bytes = self.peer_keys_scratch.capacity() * std::mem::size_of::<u64>()
            + self.peer_packets_scratch.capacity() * std::mem::size_of::<Vec<u8>>()
            + self.player_entities_scratch.capacity() * std::mem::size_of::<EntityId>()
            + self.map_diff_scratch.capacity() * std::mem::size_of::<(u32, u32, bool)>()
            + self.owner_inner_scratch.capacity()
            + self.bulk.retained_bytes()
            + self.private_delta_scratch.capacity() * std::mem::size_of::<PrivateDeltaEnvelope>();
        std::mem::size_of::<Self>()
            + self.label.capacity()
            + self.runtime.retained_battle_bytes()
            + self.offline_player_bytes()
            + self.archive.as_ref().map_or(0, |a| a.retained_bytes())
            + (self.accounts.ids.len() + self.accounts.reverse.len()) * std::mem::size_of::<(ShardAccount, u64)>()
            + map_bytes
            + geo_bytes
            + self.visibility.retained_payload_capacity_bytes()
            + peer_bytes
            + scratch_bytes
    }

    fn next_wake_tick(&self, next_pool_tick: u64) -> u64 {
        if !self.players.is_empty() || self.simulate_when_empty() {
            return 0;
        }
        let mut earliest = u64::MAX;
        let tick_ms = u64::from(self.runtime.movement().world().tick_ms().get()).max(1);
        if let Some(ms) = self.archive.as_ref().and_then(|a| a.poll_delay_ms()) {
            earliest = next_pool_tick.saturating_add(ms / tick_ms);
        }
        if let Some(&(when, _)) = self.retire_queue.first() {
            let rem_ms = when.saturating_duration_since(Instant::now()).as_millis() as u64;
            earliest = earliest.min(next_pool_tick.saturating_add(rem_ms / tick_ms));
        }
        if self.application.match_finished() {
            return earliest;
        }
        let app = self.application.map_work();
        if self.deadline_sleep_when_empty {
            let act = self.runtime.activity(app);
            if act.continuous || act.pending {
                return next_pool_tick;
            }
            if let Some(wake) = act.wake_tick {
                let cur = self.runtime.movement().tick();
                let delta = wake.0.saturating_sub(cur.0);
                earliest = earliest.min(next_pool_tick.saturating_add(delta));
            }
        } else {
            if app.pending {
                return next_pool_tick;
            }
            if let Some(due) = app.next_due {
                let wake = due.0.saturating_sub(1);
                let cur = self.runtime.movement().tick();
                let delta = wake.saturating_sub(cur.0);
                earliest = earliest.min(next_pool_tick.saturating_add(delta));
            }
        }
        earliest
    }

    fn step_tick(
        &mut self,
        tick: u64,
        now_ms: u64,
        _work_budget: u32,
    ) -> Result<ShardStepStats, String> {
        let t0 = Instant::now();
        self.delayed_motion_players = 0;
        if let Some(archive) = &mut self.archive {
            archive.check_authority()?;
            if archive.authority.as_ref().is_some_and(|a| !a.ready()) {
                return Ok(ShardStepStats { shard_id:self.shard_id,..Default::default() });
            }
            archive.poll(&mut self.offline);
            self.checkpoint_due(t0);
        }
        let skipped_pool_ticks = tick
            .saturating_sub(self.last_stepped_pool_tick)
            .saturating_sub(1);
        self.last_stepped_pool_tick = tick;

        if self.players.is_empty() && !self.simulate_when_empty() {
            self.retire_expired(t0, IDLE_RETIREMENTS_PER_TURN)?;
            self.runtime.clear_feedback();
            if self.application.match_finished() {
                return Ok(ShardStepStats {
                    shard_id: self.shard_id,
                    live_entities: self.runtime.movement().world().len(),
                    elapsed_ns: t0.elapsed().as_nanos() as u64,
                    ..Default::default()
                });
            }
            let app = self.application.map_work();
            if skipped_pool_ticks > 0 {
                let act = self.runtime.activity(app);
                let cur = self.runtime.movement().tick();
                let wall = infinite_core::Tick(cur.0.saturating_add(skipped_pool_ticks));
                let target = act.wake_tick.map_or(wall, |due| due.min(wall));
                if !act.continuous && !act.pending && target > cur {
                    let _ = self.runtime.sleep_until(target, app);
                }
            }
            let cur = self.runtime.movement().tick();
            let step_due = if self.deadline_sleep_when_empty {
                let act = self.runtime.activity(app);
                act.continuous || act.pending || act.wake_tick.is_some_and(|wake| wake <= cur)
            } else {
                app.pending || app.next_due.is_some_and(|due| due.0.saturating_sub(1) <= cur.0)
            };
            if !step_due {
                return Ok(ShardStepStats {
                    shard_id: self.shard_id,
                    live_entities: self.runtime.movement().world().len(),
                    elapsed_ns: t0.elapsed().as_nanos() as u64,
                    ..Default::default()
                });
            }
        }
        // A due map event or a live observer must never see expired bodies.
        self.retire_expired(t0, usize::MAX)?;
        self.application.before_commands(&mut self.runtime)?;
        while let Some((token,reason))=self.application.take_session_close_with_reason() {
            if let Some(account)=self.session_account(token) {
                if let Some(reason) = reason {
                    if let Some(transport) = self.players.get_mut(&account).and_then(|p| p.transport_lifetime.take()) {
                        let _ = transport.send(Some(reason));
                    }
                }
                self.detach_player_with_grace(account,Some(self.reconnect_grace))?;
            }
        }

        // 1) Drain any direct/test packets submitted through `session_rx` or `inbound_rx`.
        let shared_budget = (self.players.len().saturating_mul(8)).max(512);
        for _ in 0..shared_budget {
            if let Ok((token, packet)) = self.session_rx.try_recv() {
                if let Some(account) = self.session_account(token) {
                    self.process_client_packet(account, &packet, now_ms)?;
                }
                continue;
            }
            let Ok((acc_id, pkt)) = self.inbound_rx.try_recv() else {
                break;
            };
            self.process_client_packet(acc_id, &pkt, now_ms)?;
        }

        // 2) Fair round-robin draining across all per-connection bounded inboxes (`450+` siege scale,
        //    strictly isolating single-client floods to `PER_PEER_TICK_PACKET_CAP` per tick).
        self.peer_keys_scratch.clear();
        self.peer_keys_scratch.extend(self.players.keys().copied());
        let peer_count = self.peer_keys_scratch.len();
        if peer_count > 0 {
            let start = self.input_cursor % peer_count;
            self.input_cursor = (start + 1) % peer_count;
            for offset in 0..peer_count {
                let acc_id = self.peer_keys_scratch[(start + offset) % peer_count];
                self.peer_packets_scratch.clear();
                if let Some(peer) = self.players.get_mut(&acc_id) {
                    if let Some(pending_reply) = peer.deferred_app_reply.take() {
                        if !self.visibility.send_frame(peer.conn_id, pending_reply.as_slice()) {
                            peer.deferred_app_reply = Some(pending_reply);
                        }
                    }
                    let used = peer.early.finish(&mut self.peer_packets_scratch);
                    for _ in used..PER_PEER_TICK_PACKET_CAP {
                        match peer.peer_inbound_rx.try_recv() {
                            Ok(pkt) => self.peer_packets_scratch.push(pkt),
                            Err(_) => break,
                        }
                    }
                }
                for i in 0..self.peer_packets_scratch.len() {
                    let pkt = std::mem::take(&mut self.peer_packets_scratch[i]);
                    self.process_client_packet(acc_id, &pkt, now_ms)?;
                }
            }
        }

        self.player_entities_scratch.clear();
        self.player_entities_scratch
            .extend(self.players.values().map(|p| p.entity));
        let hook = Instant::now();
        self.application
            .before_step(&mut self.runtime, &self.player_entities_scratch)?;
        let simulation_start = Instant::now();
        let step_rep = if let Some(policy) = self.application.interaction_policy() {
            self.runtime.step_with_policy(policy)
        } else {
            self.runtime.step()
        }
        .map_err(|e| format!("battle step: {e:?}"))?;
        let publication_start = Instant::now();
        let sawtooth_penalized = self.runtime.drain_sawtooth_penalties();
        if !sawtooth_penalized.is_empty() {
            if let Some(ref cfg) = self.guard_config {
                for ctrl_id in sawtooth_penalized {
                    let handle = self
                        .account_by_controller
                        .get(&ctrl_id)
                        .copied()
                        .unwrap_or(ctrl_id);
                    let identity = self.accounts.identity_for_handle(handle);
                    cfg.emit_scoped(
                        identity,
                        now_ms,
                        infinite_guard::GuardSignalKind::CheatProbe(
                            infinite_guard::GuardProbeKind::SawtoothLagSwitch,
                        ),
                    );
                }
            }
        }
        self.application.observe(&self.runtime)?;
        for p in self.application.projections() {
            self.runtime
                .set_application_projection(p.entity, p.instance, p.fields)
                .map_err(|e| format!("projection: {e:?}"))?;
        }

        let cur_geo_epoch = self
            .runtime
            .movement()
            .world()
            .collision_map()
            .map_or(1, |m| m.geometry_epoch());
        let map = self.runtime.movement().world().collision_map();
        if self.geometry.epoch != cur_geo_epoch {
            if let Some(map) = map {
                self.geometry = MapVersion { epoch: cur_geo_epoch, bits: map.blocked_bitset().into() };
                self.map_transfers.clear();
            }
        }
        // Correlated delays belong to the host controller. Let the first
        // few ACKs of a shared burst arrive before reducing one receiver's
        // detail, or the resulting drop in egress can hide a capacity alarm.
        let quorum = self.players.len().div_ceil(8).max(3);
        let shared_delay = self.players.values().filter(|p| p.pressure.active(now_ms))
            .nth(quorum - 1).is_some();
        let private_busy = self.private_traffic.update(
            now_ms,
            self.players.len(),
            self.players.values()
                .filter(|p| !p.awaiting_entry && p.pending_map.is_none()
                    && p.geometry.epoch == cur_geo_epoch && p.private_stream.bulk_until > now_ms)
                .map(|p| {
                    let stream = &p.private_stream;
                    (&stream.feedback, stream.unacked.front().and_then(|f| f.first_sent_ms))
                }),
        );
        self.visibility.set_private_stride(self.private_traffic.stride(now_ms));
        self.bulk.begin_tick();
        let mut private_overflow_accounts = Vec::new();
        for (&acc_id, peer) in self.players.iter_mut() {
            let settled = !peer.awaiting_entry && peer.pending_map.is_none()
                && peer.geometry.epoch == cur_geo_epoch && peer.private_stream.acked_seq != 0;
            if !settled {
                peer.private_stream.release_ms = 0;
                peer.private_stream.bulk_until = 0;
            }
            // Drain & reliably stage/retransmit private `IB01` business deltas (`<= 64 KiB`)
            // with bounded `pending` spillover (`1024`) and immediate next-tick backpressure retry!
            peer.private_stream
                .pump_outbound(peer.conn_id, &mut self.visibility, now_ms);
            self.private_delta_scratch.clear();
            self.application
                .drain_private_deltas(acc_id, &mut self.private_delta_scratch);
            let eligible = |env: &PrivateDeltaEnvelope| env.flags == 0 && self.application.private_bulk(env);
            if settled && self.private_delta_scratch.iter().any(eligible) {
                peer.private_stream.bulk_until = now_ms.saturating_add(2_000);
            }
            let bulk = if private_busy && settled && peer.private_stream.bulk_until > now_ms
                && peer.private_stream.pending.is_empty()
            {
                private_traffic::suffix(&self.private_delta_scratch, eligible)
            } else { None };
            let mut staged = None;
            let mut overflowed = false;
            for (i, env) in self.private_delta_scratch.drain(..).enumerate() {
                if let Some((_, bytes)) = bulk.filter(|(start, _)| *start == i) {
                    if i != 0 {
                        peer.private_stream.pump_outbound(peer.conn_id, &mut self.visibility, now_ms);
                    }
                    if peer.private_stream.pending.is_empty() { staged = Some(bytes); }
                }
                let keep = peer.private_stream.release_ms > now_ms && eligible(&env);
                if matches!(
                    peer.private_stream.enqueue(env, keep),
                    Err(PrivateQueueError::PendingOverflow)
                ) {
                    overflowed = true;
                    break;
                }
            }
            if overflowed {
                private_overflow_accounts.push(acc_id);
                continue;
            }
            if let Some(bytes) = staged {
                self.bulk.stage(acc_id, bytes);
            } else {
                peer.private_stream.pump_outbound(peer.conn_id, &mut self.visibility, now_ms);
            }

            if peer.awaiting_entry {
                if !self.entry_gate.as_ref().is_some_and(|ready| ready(acc_id, peer.token)) {
                    self.visibility.set_map_pending(peer.conn_id, true);
                    continue;
                }
                peer.awaiting_entry = false;
                // Geometry still takes precedence. Never accidentally release
                // a spatial baseline ahead of a multi-packet map correction.
                self.visibility.set_map_pending(peer.conn_id, peer.geometry.epoch != cur_geo_epoch);
            }

            // Broadcast `IM\x01` dynamic obstacle delta BEFORE `NB01\x83` Owner state so client
            // prediction & authority acceptance see the exact updated `CollisionMap` on the same tick!
            if peer.geometry.epoch != cur_geo_epoch {
                if peer.pending_map.is_none() {
                    let Some(map) = map else { return Err("missing collision map".into()); };
                    let transfer = match self.map_transfers.entry(peer.geometry.epoch) {
                        std::collections::btree_map::Entry::Occupied(entry) => Arc::clone(entry.get()),
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            map.diff_blocked_cells(&peer.geometry.bits, &mut self.map_diff_scratch);
                            let chunks = self.map_diff_scratch.chunks(infinite_protocol::map_delta::MAX_MAP_DELTA_CELLS)
                                .map(|cells| infinite_protocol::map_delta::encode_map_delta(cur_geo_epoch, self.map_width, cells))
                                .collect::<Result<Vec<_>, _>>()?;
                            Arc::clone(entry.insert(Arc::new(MapTransfer { target: self.geometry.clone(), chunks })))
                        }
                    };
                    peer.pending_map = Some(MapDelivery { transfer, next: 0 });
                }
                let pending = peer.pending_map.as_mut().unwrap();
                if let Some(packet) = pending.transfer.chunks.get(pending.next) {
                    if self.visibility.send_frame(peer.conn_id, packet.as_slice()) {
                        pending.next += 1;
                    }
                }
                if pending.next == pending.transfer.chunks.len() {
                    peer.geometry = pending.transfer.target.clone();
                    peer.pending_map = None;
                }
                let behind = peer.geometry.epoch != cur_geo_epoch;
                self.visibility.set_map_pending(peer.conn_id, behind);
                if behind { continue; }
            }

            if let (Ok(mv_view), Ok(b_view)) = (
                self.runtime.movement().view(peer.token.id),
                self.runtime.view(peer.token.id),
            ) {
                let rect = ViewRect {
                    min: GridPosition {
                        x: mv_view.position.x.saturating_sub(self.view_half_w),
                        y: mv_view.position.y.saturating_sub(self.view_half_h),
                    },
                    max: GridPosition {
                        x: mv_view.position.x.saturating_add(self.view_half_w),
                        y: mv_view.position.y.saturating_add(self.view_half_h),
                    },
                };
                if peer.last_view_rect != Some(rect) {
                    let _ = self.visibility.view(peer.conn_id, rect);
                    peer.last_view_rect = Some(rect);
                }
                if let Some(radius)=self.application.near_motion_radius(){self.visibility.set_near_radius(peer.conn_id,radius);}

                let owner_meta: Owner = b_view.into();
                if shared_delay { peer.pressure.since = now_ms; }
                let protect = !shared_delay && peer.pressure.active(now_ms)
                    && now_ms.saturating_sub(peer.pressure.since) >= 200;
                self.visibility.priorities(peer.conn_id, owner_meta.target,
                    self.application.combat_priorities(acc_id), protect);
                let delayed = self.visibility.motion_delayed(peer.conn_id, now_ms);
                // A high but steady RTT can be enough to thin an individual
                // player's samples. Require extra age before counting that
                // same outstanding window against the entire node.
                if delayed && self.visibility.motion_delayed(
                    peer.conn_id, now_ms.saturating_sub(SHARED_ACK_MARGIN_MS),
                ) {
                    self.delayed_motion_players += 1;
                }
                if peer.owner_gate.due(mv_view, owner_meta, delayed, self.burst_pressure, now_ms) {
                    // Datagram peers already separate time-sensitive state.
                    // Splitting another envelope changes their loss/retry cadence.
                    let priority = !peer.datagram_mode
                        && peer.owner_gate.priority_attack(owner_meta, now_ms);
                    if peer.publish_owner(&self.runtime, &mut self.visibility, mv_view, owner_meta,
                        &mut self.owner_inner_scratch, now_ms)
                        && priority && self.visibility.flush_attack_reply(peer.conn_id)
                    {
                        peer.owner_gate.last_priority_ms = Some(now_ms);
                    }
                }
            }
        }
        self.bulk.schedule(now_ms, |account, release_ms| {
            if let Some(peer) = self.players.get_mut(&account) {
                peer.private_stream.release_ms = release_ms;
                if release_ms <= now_ms {
                    peer.private_stream.pump_outbound(peer.conn_id, &mut self.visibility, now_ms);
                }
            }
        });
        for acc_id in private_overflow_accounts {
            self.detach_player(acc_id)?;
        }

        let mut writes = 0usize;
        if !self.players.is_empty() {
            self.visibility
                .capture_battle(&mut self.runtime, self.application.boss_damage_rates())
                .map_err(|e| format!("visibility capture: {e:?}"))?;
            let mut failed: std::collections::HashSet<ConnectionId> =
                self.visibility.faults().iter().map(|(id, _)| *id).collect();
            self.runtime.clear_feedback();
            let mut net_budget = NetworkBudget {
                work: self.players.len() * 8 + 32,
                bytes: 512 * 1024,
            };
            // Each of the three channels can consume a length and a body
            // write. Keep both the tour count and the shared byte/work caps.
            let full_tour = self.visibility.full_combat_tour();
            let tours = if full_tour { 6 } else { 4 };
            let queued_feedback = self.visibility.fanout().1 != 0;
            for turn in 0..=tours {
                if net_budget.work == 0 || net_budget.bytes == 0 {
                    break;
                }
                let r = if turn == tours {
                    self.visibility.continue_ordered_frames(now_ms, &mut net_budget)
                } else {
                    self.visibility.poll(now_ms, &mut net_budget)
                }.map_err(|e| format!("visibility poll: {e:?}"))?;
                failed.extend(self.visibility.notices().iter().map(|notice| notice.connection));
                writes += r.writes;
                // If the fourth poll wrote a prefix, don't leave its body
                // blocking the next attack for another tick. One bounded
                // continuation only, with no new frames or retries.
                if turn + 1 == tours && (full_tour || !queued_feedback || r.writes == r.packets) {
                    break;
                }
                // Preparing an unchanged component can rotate the cursor
                // without writing. Don't strand a hit behind that empty turn.
                if r.writes == 0 && (r.prepared == 0 || (!full_tour && !queued_feedback)) {
                    break;
                }
            }
            if self.visibility.worker_coalesce() {
                let _ = self.visibility.flush_coalesced();
            }
            if !failed.is_empty() {
                let accounts: Vec<_> = self.players.iter()
                    .filter(|(_, peer)| failed.contains(&peer.conn_id))
                    .map(|(&account, _)| account)
                    .collect();
                for account in accounts {
                    self.detach_player(account)?;
                }
            }
        } else {
            self.runtime.clear_feedback();
        }

        let completed = Instant::now();
        crate::slow_frame::record(self.shard_id, &self.label, self.players.len(),
            self.runtime.movement().world().len(), || self.application.boss_damage_rates().len(),
            [t0, hook, simulation_start, publication_start, completed]);
        self.phase_ns[0] += (simulation_start - t0).as_nanos() as u64;
        self.phase_ns[1] += (publication_start - simulation_start).as_nanos() as u64;
        self.phase_ns[2] += (completed - publication_start).as_nanos() as u64;
        Ok(ShardStepStats {
            shard_id: self.shard_id,
            elapsed_ns: (completed - t0).as_nanos() as u64,
            active_players: self.players.len(),
            live_entities: self.runtime.movement().world().len(),
            navigation_work: step_rep.navigation_work,
            network_writes: writes,
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

struct CompletedStep {
    stats: ShardStepStats,
    delayed: usize,
    sample: crate::ShardSample,
}

#[derive(Default)]
struct StepRecord {
    previous: Option<(u64, Instant)>,
    result: Option<Result<CompletedStep, String>>,
}

struct ShardSlot {
    shard_id: u64,
    work_budget: u32,
    shard: Mutex<Box<dyn ManagedWorldShard>>,
    next_wake_tick: AtomicU64,
    last_elapsed_ns: AtomicU64,
    last_result: Mutex<StepRecord>,
}

struct DispatchState {
    batch_epoch: u64,
    shutdown: bool,
    tick: u64,
    now_ms: u64,
    batch: Option<Arc<[Arc<ShardSlot>]>>,
    // Only helpers holding an actual shard claim can delay completion.
    active_helpers: usize,
}

struct PoolSync {
    state: Mutex<DispatchState>,
    cursor: AtomicUsize,
    wake_helpers: Condvar,
    done_batch: Condvar,
}

#[derive(Clone, Debug, Default)]
pub struct PoolTickReport {
    pub tick: u64,
    pub wall_elapsed_ns: u64,
    pub sum_shard_cpu_ns: u64,
    pub max_single_shard_ns: u64,
    pub active_shards_stepped: usize,
    pub dormant_shards_skipped: usize,
    pub shard_stats: Vec<ShardStepStats>,
}

impl PoolTickReport {
    /// Parallel multi-core speedup ratio (`sum_shard_cpu_ns / wall_elapsed_ns`).
    pub fn parallel_speedup(&self) -> f64 {
        if self.wall_elapsed_ns == 0 {
            1.0
        } else {
            self.sum_shard_cpu_ns as f64 / self.wall_elapsed_ns as f64
        }
    }
}

/// First failed step for a mounted generation. Diagnostic text is for the local operator only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShardFailure {
    pub shard_id: u64,
    pub tick: u64,
    pub reason: String,
}

pub struct MultiWorldWorkerPool {
    failures: BTreeMap<u64, ShardFailure>,
    coordinate_stride: u8,
    motion_headroom: bool,
    motion_quality: crate::MotionQuality,
    tick: u64,
    under_pressure: bool,
    shards: BTreeMap<u64, Arc<ShardSlot>>,
    // (shard, session epoch). A late read from another map must not
    // supersede a newer attachment even before its welcome is delivered.
    last_shard: BTreeMap<ShardAccount, (u64, u64)>,
    shard_accounts: BTreeMap<u64, BTreeSet<ShardAccount>>,
    active_scratch: Vec<Arc<ShardSlot>>,
    motion_feedback: (usize, usize),
    pub(crate) step_peaks: crate::ShardPeaks,
    sync: Arc<PoolSync>,
    helpers: Vec<JoinHandle<()>>,
}

fn execute_shard_slot(slot: &ShardSlot, tick: u64, now_ms: u64) {
    let (res, next_wake) = {
        let mut guard = slot.shard.lock().expect("shard mutex");
        // Keep an unwinding callback from stranding an active helper and its coordinator.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let r = guard.step_tick(tick, now_ms, slot.work_budget).map(|stats| {
                let (visible_entities, combat_deliveries) = guard.combat_fanout();
                CompletedStep {
                    stats,
                    delayed: guard.delayed_motion_players().min(stats.active_players),
                    sample: crate::ShardSample {
                        shard_id: slot.shard_id, players: stats.active_players,
                        work_us: stats.elapsed_ns.div_ceil(1000), gap_us: 0,
                        visible_entities, combat_deliveries,
                    },
                }
            });
            let w = if r.is_ok() {
                guard.next_wake_tick(tick.saturating_add(1))
            } else {
                tick.saturating_add(1)
            };
            (r, w)
        })).unwrap_or_else(|_| (Err("shard step panicked".into()), tick.saturating_add(1)))
    };
    slot.next_wake_tick.store(next_wake, Ordering::Release);
    let mut record = slot.last_result.lock().expect("result mutex");
    let prior = record.previous.take();
    let mut res = res;
    if let Ok(step) = &mut res {
        slot.last_elapsed_ns.store(step.stats.elapsed_ns, Ordering::Relaxed);
        if step.stats.active_players > 0 {
            let now = Instant::now();
            if let Some((_, end)) = prior.filter(|(t, _)| t.checked_add(1) == Some(tick)) {
                step.sample.gap_us = now.duration_since(end).as_micros().min(u64::MAX as u128) as u64;
            }
            record.previous = Some((tick, now));
        }
    }
    record.result = Some(res);
}

impl MultiWorldWorkerPool {
    pub fn new(worker_count: NonZeroUsize) -> Self {
        let workers = worker_count.get().clamp(1, 64);
        let helper_count = workers - 1;
        let sync = Arc::new(PoolSync {
            state: Mutex::new(DispatchState {
                batch_epoch: 0,
                shutdown: false,
                tick: 0,
                now_ms: 0,
                batch: None,
                active_helpers: 0,
            }),
            cursor: AtomicUsize::new(0),
            wake_helpers: Condvar::new(),
            done_batch: Condvar::new(),
        });

        let mut helpers = Vec::with_capacity(helper_count);
        for idx in 0..helper_count {
            let sync_clone = Arc::clone(&sync);
            let handle = thread::Builder::new()
                .name(format!("infinite-world-w{}", idx + 1))
                .spawn(move || {
                    let mut seen_epoch = 0u64;
                    loop {
                        let (local_batch, tick, now_ms, mut claim) = {
                            let mut st = sync_clone.state.lock().expect("pool state");
                            loop {
                                if st.shutdown {
                                    return;
                                }
                                if st.batch_epoch != seen_epoch {
                                    seen_epoch = st.batch_epoch;
                                    // A delayed wakeup can arrive after the coordinator
                                    // finished the entire batch and retired its Arc.
                                    if let Some(batch) = &st.batch {
                                        let first = sync_clone.cursor.fetch_add(1, Ordering::AcqRel);
                                        if first < batch.len() {
                                            let batch = Arc::clone(batch);
                                            st.active_helpers += 1;
                                            break (batch, st.tick, st.now_ms, first);
                                        }
                                    }
                                }
                                st = sync_clone.wake_helpers.wait(st).expect("pool wait");
                            }
                        };

                        while claim < local_batch.len() {
                            execute_shard_slot(&local_batch[claim], tick, now_ms);
                            claim = sync_clone.cursor.fetch_add(1, Ordering::AcqRel);
                        }

                        // Release the old batch before allowing removal of a shard.
                        drop(local_batch);
                        let mut st = sync_clone.state.lock().expect("pool state");
                        st.active_helpers -= 1;
                        if st.active_helpers == 0 {
                            sync_clone.done_batch.notify_one();
                        }
                    }
                })
                .expect("spawn world worker");
            helpers.push(handle);
        }

        Self {
            tick: 0,
            failures: BTreeMap::new(),
            coordinate_stride: 1,
            motion_headroom: true,
            motion_quality: crate::MotionQuality::Balanced,
            shards: BTreeMap::new(),
            last_shard: BTreeMap::new(),
            shard_accounts: BTreeMap::new(),
            active_scratch: Vec::new(),
            motion_feedback: (0, 0),
            step_peaks: Default::default(),
            under_pressure: false,
            sync,
            helpers,
        }
    }

    pub(crate) fn set_motion_schedule(&mut self, ticks: u8, headroom: bool, quality: crate::MotionQuality) {
        if self.coordinate_stride == ticks && self.motion_headroom == headroom && self.motion_quality == quality { return; }
        self.coordinate_stride = ticks;
        self.motion_headroom = headroom;
        self.motion_quality = quality;
        for slot in self.shards.values() {
            if !self.failures.contains_key(&slot.shard_id) {
                let mut shard = slot.shard.lock().expect("shard mutex");
                shard.set_coordinate_stride(ticks);
                shard.set_motion_headroom(headroom);
                shard.set_motion_quality(quality);
            }
        }
    }

    pub(crate) fn set_tick_pressure(&mut self, pressured: bool) {
        if self.under_pressure == pressured {
            return;
        }
        self.under_pressure = pressured;
        for slot in self.shards.values() {
            if !self.failures.contains_key(&slot.shard_id) {
                slot.shard.lock().expect("shard mutex").set_tick_pressure(pressured);
            }
        }
    }

    pub fn worker_count(&self) -> usize {
        1 + self.helpers.len()
    }

    pub fn shard_count(&self) -> usize {
        self.shards.len()
    }

    pub fn current_tick(&self) -> u64 {
        self.tick
    }

    /// Dynamically register a new map/room shard (such as a newly matched *Gem TD* room or split channel).
    pub fn insert_shard(
        &mut self,
        mut shard: Box<dyn ManagedWorldShard>,
        work_budget: u32,
    ) -> Result<u64, String> {
        let id = shard.shard_id();
        if self.shards.contains_key(&id) {
            return Err(format!("duplicate shard_id {id}"));
        }
        shard.notify_mounted(self.tick);
        shard.set_tick_pressure(self.under_pressure);
        shard.set_coordinate_stride(self.coordinate_stride);
        shard.set_motion_headroom(self.motion_headroom);
        shard.set_motion_quality(self.motion_quality);
        let initial_wake = shard.next_wake_tick(self.tick.saturating_add(1));
        self.shards.insert(
            id,
            Arc::new(ShardSlot {
                shard_id: id,
                work_budget,
                shard: Mutex::new(shard),
                next_wake_tick: AtomicU64::new(initial_wake),
                last_elapsed_ns: AtomicU64::new(100_000),
                last_result: Mutex::default(),
            }),
        );
        Ok(id)
    }

    /// Park an unpublished restoration until the control journal accepts it.
    /// Its id is private to the topology change, so no attachment can wake it.
    pub(crate) fn insert_recovering(&mut self, shard: BattleWorldShard) -> Result<u64, String> {
        let id = self.insert_shard(Box::new(shard), 262_144)?;
        self.shards[&id].next_wake_tick.store(u64::MAX, Ordering::Release);
        Ok(id)
    }

    pub(crate) fn activate_recovered(&mut self, id: u64) {
        let slot = &self.shards[&id];
        let mut shard = slot.shard.lock().expect("shard mutex");
        shard.notify_mounted(self.tick);
        slot.next_wake_tick.store(shard.next_wake_tick(self.tick.saturating_add(1)), Ordering::Release);
    }

    pub fn shard_next_wake_tick(&self, shard_id: u64) -> Option<u64> {
        self.shards
            .get(&shard_id)
            .map(|s| s.next_wake_tick.load(Ordering::Acquire))
    }

    /// Lock-free count of shards currently scheduled to sleep past `self.tick + 1`.
    pub fn dormant_shard_count(&self) -> usize {
        let next_tick = self.tick.saturating_add(1);
        self.shards
            .values()
            .filter(|slot| next_tick < slot.next_wake_tick.load(Ordering::Acquire))
            .count()
    }

    /// Sum of `retained_memory_bytes_estimate` across all mounted shards in the pool.
    pub fn total_retained_memory_bytes_estimate(&self) -> usize {
        self.shards
            .values()
            .map(|slot| {
                slot.shard
                    .lock()
                    .expect("shard mutex")
                    .retained_memory_bytes_estimate()
            })
            .sum()
    }

    pub(crate) fn attached_shard(&self, account: ShardAccount) -> Option<(u64, u64)> {
        self.last_shard.get(&account).copied()
    }

    /// Called under the same pool lock as attachment and cutover. Keep an
    /// inverse index so retiring one room never scans unrelated players.
    pub(crate) fn record_attachment(
        &mut self,
        account: ShardAccount,
        shard_id: u64,
        epoch: u64,
    ) -> Option<u64> {
        debug_assert!(self.shards.contains_key(&shard_id));
        let previous = self.last_shard.insert(account, (shard_id, epoch)).map(|(id, _)| id);
        if previous != Some(shard_id) {
            if let Some(old) = previous.and_then(|id| self.shard_accounts.get_mut(&id)) {
                old.remove(&account);
            }
            self.shard_accounts
                .entry(shard_id)
                .or_default()
                .insert(account);
        }
        previous
    }

    /// Transfer the location index to a different pool under the host's
    /// cross-group transaction. Old-room cleanup must not erase a new visit.
    pub(crate) fn forget_attachment(&mut self, account: ShardAccount) -> Option<u64> {
        let (old, _) = self.last_shard.remove(&account)?;
        if let Some(accounts) = self.shard_accounts.get_mut(&old) {
            accounts.remove(&account);
        }
        Some(old)
    }

    // Inspect quarantined slots without invoking simulation or application
    // hooks. Quarantine must not silently turn a dirty archive into a clean one.
    pub(crate) fn ensure_removable(&self, id: u64) -> Result<(), String> {
        let slot = self.shards.get(&id).ok_or("missing shard")?;
        let mut guard = slot.shard.lock().map_err(|_| "shard mutex poisoned")?;
        if let Some(s) = guard.as_any_mut().downcast_mut::<BattleWorldShard>() {
            s.ensure_archive_clean()?;
        }
        Ok(())
    }

    /// A dirty archived shard stays mounted until every image is confirmed.
    pub(crate) fn take_battle_phase_times(&self) -> [u64; 3] {
        let mut total = [0; 3];
        for slot in self.shards.values() {
            let mut shard = slot.shard.lock().expect("shard mutex");
            if let Some(battle) = shard.as_any_mut().downcast_mut::<BattleWorldShard>() {
                for (sum, time) in total.iter_mut().zip(std::mem::take(&mut battle.phase_ns)) {
                    *sum += time;
                }
            }
        }
        total
    }

    pub fn remove_shard(&mut self, shard_id: u64) -> Option<Box<dyn ManagedWorldShard>> {
        self.ensure_removable(shard_id).ok()?;
        let slot = self.shards.remove(&shard_id)?;
        self.failures.remove(&shard_id);
        if let Some(accounts) = self.shard_accounts.remove(&shard_id) {
            for account in accounts {
                self.last_shard.remove(&account);
            }
        }
        Arc::try_unwrap(slot)
            .ok()
            .and_then(|s| s.shard.into_inner().ok())
    }

    pub fn with_shard_mut<R>(
        &self,
        shard_id: u64,
        f: impl FnOnce(&mut dyn ManagedWorldShard) -> R,
    ) -> Option<R> {
        if self.failures.contains_key(&shard_id) {
            return None;
        }
        let slot = self.shards.get(&shard_id)?;
        let mut guard = slot.shard.lock().expect("shard mutex");
        guard.sync_to_pool_tick(self.tick);
        let out = f(guard.as_mut());
        slot.next_wake_tick.store(
            guard.next_wake_tick(self.tick.saturating_add(1)),
            Ordering::Release,
        );
        Some(out)
    }

    /// Advance one authoritative simulation tick across all active shards in parallel using
    /// Longest-Processing-Time-First (LPT) ordering + lock-free work stealing.
    pub fn step_all_once(&mut self, now_ms: u64) -> Result<PoolTickReport, String> {
        let (report, error) = self.step_batch(now_ms, false);
        error.map_or(Ok(report), Err)
    }

    fn fence_failure(failures: &mut BTreeMap<u64, ShardFailure>, tick: u64, slot: &ShardSlot, reason: String) {
        slot.next_wake_tick.store(u64::MAX, Ordering::Release);
        let mut shard = slot.shard.lock().expect("shard mutex");
        if let Some(world) = shard.as_any_mut().downcast_mut::<BattleWorldShard>() {
            for peer in world.players.values_mut() {
                peer.transport_lifetime.take();
                peer.peer_inbound_rx.close();
            }
        }
        failures.insert(slot.shard_id, ShardFailure {
            shard_id: slot.shard_id,
            tick,
            reason: reason.chars().take(512).collect(),
        });
    }

    pub fn failures(&self) -> &BTreeMap<u64, ShardFailure> {
        &self.failures
    }

    /// Keep healthy results and fence failed generations until removal. Never retry a
    /// partially applied simulation step or run application cleanup on a failed map.
    pub fn step_isolated(&mut self, now_ms: u64) -> PoolTickReport {
        self.step_batch(now_ms, true).0
    }

    /// Aggregate counts from the last completed batch, excluding failed and dormant shards.
    pub(crate) fn motion_feedback(&self) -> (usize, usize) {
        self.motion_feedback
    }

    fn step_batch(&mut self, now_ms: u64, isolate: bool) -> (PoolTickReport, Option<String>) {
        self.motion_feedback = (0, 0);
        self.step_peaks = Default::default();
        let wall_t0 = Instant::now();
        self.tick += 1;
        let tick = self.tick;

        // Most resident maps can sleep for long stretches. Allocate only for awake slots.
        let active_slots = &mut self.active_scratch;
        debug_assert!(active_slots.is_empty());
        let mut dormant_skipped = 0usize;
        let mut estimated_total_ns = 0u64;
        for slot in self.shards.values() {
            if tick < slot.next_wake_tick.load(Ordering::Acquire) {
                dormant_skipped += 1;
            } else {
                estimated_total_ns =
                    estimated_total_ns.saturating_add(slot.last_elapsed_ns.load(Ordering::Relaxed));
                active_slots.push(Arc::clone(slot));
            }
        }

        if active_slots.is_empty() {
            return (PoolTickReport {
                tick,
                wall_elapsed_ns: wall_t0.elapsed().as_nanos() as u64,
                sum_shard_cpu_ns: 0,
                max_single_shard_ns: 0,
                active_shards_stepped: 0,
                dormant_shards_skipped: dormant_skipped,
                shard_stats: Vec::new(),
            }, None);
        }

        // LPT (Longest Processing Time first): heavy siege / TD rooms start first so helper cores
        // pack remaining lighter rooms alongside them without tail stragglers!
        active_slots.sort_by_key(|s| std::cmp::Reverse(s.last_elapsed_ns.load(Ordering::Relaxed)));

        // Adaptive micro-batch fastpath: if total work across shards is under 100us, execute inline
        // on Worker #0 to avoid OS Condvar wake overhead!
        if self.helpers.is_empty() || active_slots.len() == 1 || estimated_total_ns < 100_000 {
            for slot in active_slots.iter() {
                execute_shard_slot(slot, tick, now_ms);
            }
        } else {
            let shared_batch: Arc<[Arc<ShardSlot>]> = Arc::from(active_slots.as_slice());
            {
                let mut st = self.sync.state.lock().expect("pool state");
                self.sync.cursor.store(0, Ordering::Release);
                st.tick = tick;
                st.now_ms = now_ms;
                debug_assert_eq!(st.active_helpers, 0);
                st.batch = Some(Arc::clone(&shared_batch));
                st.batch_epoch = st.batch_epoch.wrapping_add(1);
                // The coordinator participates too. Waking idle helpers also
                // costs CPU on oversubscribed hosts, especially for tiny batches.
                if shared_batch.len() > self.helpers.len() {
                    self.sync.wake_helpers.notify_all();
                } else {
                    for _ in 1..shared_batch.len() {
                        self.sync.wake_helpers.notify_one();
                    }
                }
            }

            // Coordinator participates directly as Worker #0!
            loop {
                let claim = self.sync.cursor.fetch_add(1, Ordering::AcqRel);
                if claim >= shared_batch.len() {
                    break;
                }
                execute_shard_slot(&shared_batch[claim], tick, now_ms);
            }

            {
                let mut st = self.sync.state.lock().expect("pool state");
                while st.active_helpers != 0 {
                    st = self.sync.done_batch.wait(st).expect("pool done wait");
                }
                st.batch = None;
            }
        }

        let mut shard_stats = Vec::with_capacity(active_slots.len());
        let mut sum_cpu_ns = 0u64;
        let mut max_single_ns = 0u64;
        let mut error = None;
        // Drain the entire batch even when several shards failed.
        for slot in active_slots.drain(..) {
            let res = slot
                .last_result
                .lock()
                .expect("result mutex")
                .result
                .take()
                .unwrap_or_else(|| Err(format!("missing shard result {}", slot.shard_id)));
            let CompletedStep { stats, delayed, sample } = match res {
                Ok(stats) => stats,
                Err(reason) if isolate => {
                    Self::fence_failure(&mut self.failures, self.tick, &slot, reason);
                    continue;
                }
                Err(reason) => {
                    error.get_or_insert(reason);
                    continue;
                }
            };
            self.step_peaks.record(sample);
            self.motion_feedback.0 = self.motion_feedback.0.saturating_add(stats.active_players);
            self.motion_feedback.1 = self.motion_feedback.1.saturating_add(delayed);
            sum_cpu_ns = sum_cpu_ns.saturating_add(stats.elapsed_ns);
            max_single_ns = max_single_ns.max(stats.elapsed_ns);
            shard_stats.push(stats);
        }
        shard_stats.sort_by_key(|s| s.shard_id);

        (PoolTickReport {
            tick,
            wall_elapsed_ns: wall_t0.elapsed().as_nanos() as u64,
            sum_shard_cpu_ns: sum_cpu_ns,
            max_single_shard_ns: max_single_ns,
            active_shards_stepped: shard_stats.len(),
            dormant_shards_skipped: dormant_skipped,
            shard_stats,
        }, error)
    }

    /// Call after stopping input and ticks. Returns the first outstanding
    /// archive, or None when every archive is confirmed. Keep the pool on error.
    pub fn poll_archive_shutdown(&mut self) -> Result<Option<String>, String> {
        let mut pending = None;
        let mut error = None;
        for (&id, slot) in &self.shards {
            let mut guard = slot.shard.lock().map_err(|_| "shard mutex poisoned")?;
            let Some(s) = guard.as_any_mut().downcast_mut::<BattleWorldShard>() else { continue };
            if s.archive.is_none() { continue; }
            let state = if self.failures.contains_key(&id) {
                s.ensure_archive_clean().map(|_| None)
            } else {
                s.drain_archive_step(true)
            };
            match state {
                Ok(Some(status)) => { pending.get_or_insert(status); }
                Err(e) => { error.get_or_insert_with(|| format!("shard {id}: {e}")); }
                Ok(None) => {}
            }
        }
        error.map_or(Ok(pending), Err)
    }

    pub fn shutdown(mut self) {
        self.stop_workers();
        let mut notice = None;
        loop {
            let (delay, status) = match self.poll_archive_shutdown() {
                Ok(None) => return,
                Ok(Some(status)) => (10, status),
                Err(e) => (1000, e),
            };
            if notice.is_none_or(|at: Instant| at.elapsed().as_secs() >= 30) {
                eprintln!("工作池正在等待归档确认。{status}");
                notice = Some(Instant::now());
            }
            std::thread::sleep(std::time::Duration::from_millis(delay));
        }
    }

    /// Stop the background helpers. Subsequent ticks run on the coordinator.
    pub fn stop_workers(&mut self) {
        if self.helpers.is_empty() {
            return;
        }
        {
            let mut st = self.sync.state.lock().expect("pool state");
            st.shutdown = true;
            self.sync.wake_helpers.notify_all();
        }
        for h in self.helpers.drain(..) {
            let _ = h.join();
        }
    }
}

impl Drop for MultiWorldWorkerPool {
    fn drop(&mut self) {
        self.stop_workers();
    }
}

#[cfg(test)]
mod dispatch_tests {
    use super::*;

    #[test]
    fn owner_latency_protects_one_receiver_only_after_new_queue_growth() {
        let mut slow = OwnerPressure::default();
        let mut distant = OwnerPressure::default();
        for t in (0..=4000).step_by(200) {
            slow.observe(t, 60);
            distant.observe(t, 320);
            assert!(!distant.active(t));
        }
        slow.observe(4200, 160);
        slow.observe(4200, 200);
        assert!(!slow.active(4200));
        slow.observe(4400, 70);
        slow.observe(4600, 165);
        assert!(!slow.active(4600));
        slow.observe(4800, 180);
        assert!(!slow.active(4800));
        slow.observe(5000, 210);
        assert!(slow.active(5000));
        assert!(!distant.active(5000));
        for t in (5200..=7200).step_by(200) { slow.observe(t, 65); }
        assert!(!slow.active(7200));
        slow.observe(7300, 300);
        assert!(!slow.active(7300));
        slow.observe(10_400, 300);
        assert!(!slow.active(10_400));
        slow.observe(10_600, 300);
        assert!(!slow.active(10_600));
    }

    #[test]
    fn moderate_queue_can_renew_but_cannot_start_or_rearm_protection() {
        let mut pressure = OwnerPressure::default();
        for t in (0..=600).step_by(200) { pressure.observe(t, 40); }
        for t in (800..=1600).step_by(200) { pressure.observe(t, 115); }
        assert!(!pressure.active(1600));
        for t in (1800..=2200).step_by(200) { pressure.observe(t, 180); }
        assert!(pressure.active(2200));
        let start = pressure.since;
        pressure.observe(2400, 42);
        for t in (2600..=5000).step_by(200) { pressure.observe(t, 120); }
        assert!(pressure.active(5000));
        assert_eq!(pressure.since, start);
        for t in (5200..=7400).step_by(200) { pressure.observe(t, 55); }
        assert!(!pressure.active(7400));
        for t in (7600..=8600).step_by(200) { pressure.observe(t, 120); }
        assert!(!pressure.active(8600));
    }

    #[test]
    fn hidden_direction_reversal_gets_one_uncongested_position_sample() {
        use infinite_core::Tick;
        let mut view = ActorView {
            controller: 1, entity: EntityId { index: 1, generation: 1 }, epoch: 1,
            received_seq: 1, processed_seq: 1, intent_seq: 1,
            tick: Tick(10), position: GridPosition::default(), phase: Phase::Running, speed: 3200,
            input: Input::Direction { x: 32766, y: 0 }, direction_remainder: Default::default(),
            arrival_radius: 80, lease_left: 20, motion_revision: 0, catchup_backlog_us: 0,
        };
        let owner = Owner { retired: 1, received: 1, intent: 1, target: None, phase: infinite_runtime::BattlePhase::Idle };
        let mut gate = ShardOwnerGate::default();
        gate.published(view, owner, 1000);
        // One unseen step east cancels the first westward step. The direction
        // is acknowledged immediately, but rounding leaves one unit of drift.
        view.tick = Tick(11);
        view.position.x = 80;
        assert!(!gate.due(view, owner, false, false, 1025));
        view.tick = Tick(12);
        view.position.x = 1;
        view.input = Input::Direction { x: -32766, y: 0 };
        view.received_seq = 2;
        view.processed_seq = 2;
        view.intent_seq = 2;
        assert!(gate.due(view, owner, false, false, 1050));
        // Two unseen steps and integer rounding can also leave one whole
        // step to recover after the ACK. Don't spend the follow-up too early.
        let mut behind = ShardOwnerGate::default();
        behind.published(gate.last.unwrap().0, owner, 1000);
        let mut recovering = view;
        recovering.position.x = 81;
        behind.published(recovering, owner, 1050);
        recovering.tick = Tick(13);
        recovering.position.x = 1;
        assert!(!behind.due(recovering, owner, false, true, 1100));
        recovering.tick = Tick(14);
        recovering.position.x = -79;
        assert!(behind.due(recovering, owner, true, true, 1150));
        behind.published(recovering, owner, 1150);
        assert!(behind.reversal_origin.is_none());

        gate.published(view, owner, 1050);
        view.tick = Tick(13);
        assert!(!gate.due(view, owner, false, false, 1075));
        view.position.x = -79;
        assert!(!gate.due(view, owner, true, false, 1075));
        assert!(!gate.due(view, owner, false, true, 1075));
        assert!(gate.due(view, owner, false, true, 1100));
        assert!(!gate.due(view, owner, true, true, 1100));
        assert!(gate.due(view, owner, true, true, 1150));
        gate.last_reversal_ms = Some(1025);
        assert!(!gate.due(view, owner, true, true, 1150));
        assert!(gate.due(view, owner, true, true, 1225));
        assert!(gate.due(view, owner, false, false, 1075));
        assert!(gate.due(view, owner, false, false, 1075));
        gate.published(view, owner, 1075);
        view.tick = Tick(14);
        view.position.x = -160;
        assert!(!gate.due(view, owner, false, false, 1100));
        // A reversal already showing progress needs no extra sample.
        view.input = Input::Direction { x: 32766, y: 0 };
        view.position.x = 0;
        view.received_seq = 3;
        view.processed_seq = 3;
        view.intent_seq = 3;
        gate.published(view, owner, 1100);
        view.tick = Tick(15);
        view.position.x = 80;
        assert!(!gate.due(view, owner, false, false, 1125));
    }

    #[test]
    fn stalled_owner_refresh_waits_for_acceptance_and_keeps_idle_cadence() {
        use infinite_core::Tick;
        let mut view = ActorView {
            controller: 1, entity: EntityId { index: 1, generation: 1 }, epoch: 1,
            received_seq: 1, processed_seq: 1, intent_seq: 1,
            tick: Tick(10), position: GridPosition::default(), phase: Phase::Running, speed: 3200,
            input: Input::Goal(GridPosition { x: 2000, y: 0 }), direction_remainder: Default::default(),
            arrival_radius: 80, lease_left: 0, motion_revision: 0, catchup_backlog_us: 0,
        };
        let owner = Owner { retired: 1, received: 1, intent: 1, target: None, phase: infinite_runtime::BattlePhase::Idle };
        let mut gate = ShardOwnerGate::default();
        gate.published(view, owner, 1000);
        view.tick = Tick(12);
        view.position.x = 320;
        assert!(!gate.due(view, owner, true, true, 1249));
        assert!(gate.due(view, owner, true, true, 1250));
        assert!(gate.due(view, owner, true, true, 1350));
        gate.published(view, owner, 1350);
        view.tick = Tick(13);
        assert!(!gate.due(view, owner, true, true, 1400));
        view.input = Input::Stop;
        view.phase = Phase::Idle;
        assert!(gate.due(view, owner, true, true, 1400));
        gate.published(view, owner, 1400);
        view.tick = Tick(14);
        assert!(!gate.due(view, owner, true, true, 1800));
    }

    #[test]
    fn private_ack_only_retires_enqueued_frames_and_bounds_retry_delay() {
        let mut stream = PeerPrivateStream::new(1, 7);
        let mut visibility = BattleVisibility::new(7, 1).unwrap();
        let (tx, mut rx) = mpsc::channel(1);
        let view = ViewRect {
            min: GridPosition { x: 0, y: 0 },
            max: GridPosition { x: 100, y: 100 },
        };
        let (conn, _) = visibility.attach(view, tx).unwrap();
        for _ in 0..2 {
            stream.queue_envelope(PrivateDeltaEnvelope {
                channel: 2, flags: 0, payload: vec![1],
            }).unwrap();
        }
        stream.pump_outbound(conn, &mut visibility, 50);
        let first = rx.try_recv().unwrap();
        stream.acknowledge(7, 2, 100);
        assert_eq!(stream.unacked.len(), 2);
        stream.pump_outbound(conn, &mut visibility, 100);
        let second = rx.try_recv().unwrap();
        assert_ne!(first, second);
        stream.acknowledge(7, 1, 400);
        assert_eq!(stream.retry_ms, 700);
        stream.pump_outbound(conn, &mut visibility, 799);
        assert!(rx.try_recv().is_err());
        stream.pump_outbound(conn, &mut visibility, 800);
        assert_eq!(rx.try_recv().unwrap(), second);
        stream.acknowledge(7, 2, 900);
        assert_eq!(stream.retry_ms, MAX_PRIVATE_RETRANSMIT_MS);
        assert!(stream.unacked.is_empty());
    }

    struct CountingShard {
        id: u64,
        last: u64,
        fail_at: Option<u64>,
    }

    impl ManagedWorldShard for CountingShard {
        fn shard_id(&self) -> u64 { self.id }
        fn label(&self) -> &str { "counting" }
        fn delayed_motion_players(&self) -> usize { self.id as usize }
        fn combat_fanout(&self) -> (usize, usize) { (16, if self.id == 3 { 20 } else { 0 }) }
        fn is_dormant(&self) -> bool { false }
        fn as_any(&self) -> &dyn Any { self }
        fn as_any_mut(&mut self) -> &mut dyn Any { self }

        fn step_tick(&mut self, tick: u64, now_ms: u64, _: u32) -> Result<ShardStepStats, String> {
            if self.last + 1 != tick || now_ms != tick * 50 {
                return Err(format!("shard {} saw tick {} after {}", self.id, tick, self.last));
            }
            self.last = tick;
            if self.fail_at == Some(tick) {
                return Err("expected shard error".into());
            }
            // Alternate parallel and inline dispatch to exercise late worker wakes.
            let elapsed_ns = if tick % 3 == 0 { 1 } else { 100_000 };
            Ok(ShardStepStats { shard_id: self.id, elapsed_ns, active_players: 4, ..Default::default() })
        }
    }

    #[test]
    fn room_churn_releases_locations_without_forgetting_transferred_players() {
        let mut pool = MultiWorldWorkerPool::new(NonZeroUsize::MIN);
        let shard = |id| {
            Box::new(CountingShard {
                id,
                last: 0,
                fail_at: None,
            })
        };
        pool.insert_shard(shard(0), 1).unwrap();
        let visitor = ShardAccount::from_parts(1, Some(7));
        for id in 1..=1000 {
            pool.insert_shard(shard(id), 1).unwrap();
            for local in 1..=20 {
                assert_eq!(
                    pool.record_attachment(ShardAccount::Local(id * 20 + local), id, 1),
                    None
                );
            }
            pool.record_attachment(visitor, id, id * 2);
            assert_eq!(pool.record_attachment(visitor, 0, id * 2 + 1), Some(id));
            pool.remove_shard(id).unwrap();
            assert_eq!(pool.last_shard.len(), 1);
            assert_eq!(pool.last_shard[&visitor], (0, id * 2 + 1));
            assert_eq!(pool.shard_accounts.len(), 1);
        }
        pool.remove_shard(0).unwrap();
        assert!(pool.last_shard.is_empty() && pool.shard_accounts.is_empty());
    }

    #[test]
    fn motion_feedback_only_counts_successful_live_shards_once() {
        for workers in [1, 3] {
            let mut pool = MultiWorldWorkerPool::new(NonZeroUsize::new(workers).unwrap());
            for id in [1, 9, 3] {
                pool.insert_shard(Box::new(CountingShard {
                    id, last: 0, fail_at: (id == 3).then_some(2),
                }), 1).unwrap();
            }
            pool.step_isolated(50);
            assert_eq!(pool.motion_feedback(), (12, 8));
            assert_eq!(pool.step_peaks.busiest_combat.unwrap().shard_id, 3);
            assert!(pool.step_peaks.longest_gap.is_none());
            pool.step_isolated(100);
            assert_eq!(pool.motion_feedback(), (8, 5));
            assert!(pool.step_peaks.busiest_combat.is_none());
            pool.remove_shard(1).unwrap();
            pool.remove_shard(9).unwrap();
            pool.step_isolated(150);
            assert_eq!(pool.motion_feedback(), (0, 0));
            assert_eq!(pool.step_peaks, crate::ShardPeaks::default());
        }
    }

    #[test]
    fn failed_generations_are_fenced_without_discarding_healthy_work() {
        for workers in [1, 3] {
            let mut pool = MultiWorldWorkerPool::new(NonZeroUsize::new(workers).unwrap());
            for id in 1..=4 {
                pool.insert_shard(Box::new(CountingShard {
                    id, last: 0, fail_at: (id < 3).then_some(1),
                }), 1).unwrap();
            }
            let report = pool.step_isolated(50);
            assert_eq!(report.sum_shard_cpu_ns, 200_000);
            assert_eq!(report.active_shards_stepped, 2);
            assert_eq!(pool.failures().len(), 2);
            assert_eq!(pool.failures()[&1].tick, 1);
            assert_eq!(pool.with_shard_mut(1, |_| ()), None);
            assert_eq!(pool.step_isolated(100).sum_shard_cpu_ns, 200_000);
            let failed = pool.remove_shard(1).unwrap();
            assert_eq!(failed.as_any().downcast_ref::<CountingShard>().unwrap().last, 1);
            pool.insert_shard(Box::new(CountingShard { id: 1, last: 2, fail_at: None }), 1).unwrap();
            assert_eq!(pool.step_isolated(150).active_shards_stepped, 3);
            assert_eq!(pool.failures().len(), 1);
        }
    }

    #[test]
    fn short_batches_retire_without_skipping_ticks_or_holding_shards() {
        for slots in [2, 12] {
            let mut pool = MultiWorldWorkerPool::new(NonZeroUsize::new(6).unwrap());
            for id in 0..slots {
                let shard = CountingShard { id, last: 0, fail_at: (id == 0).then_some(500) };
                pool.insert_shard(Box::new(shard), 1).unwrap();
            }
            for tick in 1..500 {
                let report = pool.step_all_once(tick * 50).unwrap();
                assert_eq!(report.shard_stats.len(), slots as usize);
            }
            assert_eq!(pool.step_all_once(25_000).unwrap_err(), "expected shard error");
            for id in 0..slots {
                let shard = pool.remove_shard(id).unwrap();
                assert_eq!(shard.as_any().downcast_ref::<CountingShard>().unwrap().last, 500);
            }
        }
    }
}
