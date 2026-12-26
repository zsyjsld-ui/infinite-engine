//! Production-grade Single-Port Multi-Room & Liquid-Gateway Edge Daemon (`MultiRoomEdgeServer`, `G13`).
//!
//! Unifies G8 + G9 + G10 + G11 + G12 behind a single real TCP/WebSocket listener port:
//! - Multiplexes multiple stateful declarative `.toml` War3 RPG rooms (`PackRegistry`, G12 + G10),
//!   persistent Open-World dedicated map channels, and live-migratable liquid gateway slices on ONE port;
//! - Steps all active rooms in parallel on a bounded `MultiWorldWorkerPool` (G11) while streaming
//!   G9 `Bandwidth 2.0` (`ITB2` coalescing + `IS\x03` 24-bit steps + `NB01\x83`/`NM04\x85` + `IACK`);
//! - Admits both local/cluster players (`NC01` `ClientTicketHelloWire` / `ClientRedirectResumeWire`)
//!   and cross-operator federation guests (`NF01` `RealmPassportWire`);
//! - Pushes live `NC01` `GatewayRedirectWire` / `MapCutoverRedirectWire` over active WebSockets for
//!   zero-drop client socket migration, signs post-match `NF01` `FederatedAttestationWire` receipts,
//!   and emits real-time `46B` `EdgeHeartbeatWire` telemetry.

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    num::NonZeroUsize,
    path::Path,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use infinite_cluster::{
    ChannelId, ClusterPlacementTicket, FederationPeerRegistry, LeaseId, MapEntryRoute, MapId,
    MatchSettlementReceipt, NodeCapacity, NodeId, NodeLifecycle, PlayerSettlementReward,
    StatClampEnvelope, NormalizedGuestStats,
};
use infinite_core::{
    GridPosition, MAX_COMBAT_SYNC_PACKET_BYTES, MAX_COMPONENT_PACKET_BYTES,
};
use infinite_protocol::{
    cluster::{
        ClientRedirectResumeWire, ClusterWireFrame, DrainDirectiveWire, EdgeHeartbeatWire, MapCutoverRedirectWire,
        WorkloadLeaseWire, decode_cluster_frame,
    },
    federation::{FEDERATION_MAGIC, FederatedAttestationWire, RealmPassportWire},
    vpc_trunk::{
        VPC_TRUNK_HEADER_BYTES, VpcTrunkFrame, decode_header as decode_vpc_header,
        offer_guest_tunnels, offered_guest_tunnels, sign_negotiated_accept, sign_trunk_hello, verify_negotiated_accept, verify_trunk_hello,
    },
};
use infinite_runtime::ControlToken;
use crate::battle_application::ApplicationClose;
use tokio::{
    net::{
        TcpListener, TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::{Mutex as AsyncMutex, Semaphore, mpsc, oneshot, watch},
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::{
    accept_hdr_async_with_config,
    tungstenite::{
        Message,
        handshake::server::{ErrorResponse, Request, Response},
        protocol::{CloseFrame, WebSocketConfig},
    },
};

use crate::{
    cluster_edge::{EdgeAdmissionError, HostedWorldMapShard, HybridEdgeNode, SettlementBacklog},
    settlement_outbox::{FederatedOutbox, MAX_GUESTS, OutboxError},
    guard_session::{InboundFrameOutcome, ServerGuardConfig, SessionGuardContext},
    pack_loader::{PackInstanceHandle, PackLoaderError, PackMatchOutcome, PackMatchSnapshot, PackRegistry},
    world_worker_pool::{
        BattleWorldShard, DEFAULT_SHARD_VIEW_HALF_HEIGHT, DEFAULT_SHARD_VIEW_HALF_WIDTH,
        MultiWorldWorkerPool,
    },
};

pub mod recovery;
pub(crate) mod admission;
mod ingress;
#[cfg(feature = "webtransport")]
pub(crate) mod assist;
pub use ingress::IngressStats;
mod archive;
mod trunk_opens;
use crate::world_worker_pool::{ArchiveImage, ArchiveLookup};
pub use admission::AdmissionStats;
mod bandwidth;
mod groups;
mod scheduling;
pub(crate) mod combat_queue;
pub use combat_queue::CombatQueueStats;
pub(crate) mod packing;
pub use packing::PackingStats;
pub use crate::adaptive::PackingEffort;

const WS_SEND_TIMEOUT: Duration = Duration::from_millis(500);
const WS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
const OWNER_ACK_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONSUMED_HANDSHAKES: usize = 65_536;

#[derive(Default)]
struct ConsumedHandshakeRegistry {
    by_tag: BTreeMap<[u8; 32], u64>,
    by_expiry: std::collections::BTreeSet<(u64, [u8; 32])>,
}

impl ConsumedHandshakeRegistry {
    fn is_replayed(&mut self, tag: &[u8; 32], now_unix_ms: u64) -> bool {
        self.prune(now_unix_ms);
        self.by_tag.get(tag).is_some_and(|&exp| exp > now_unix_ms)
    }

    fn consume(&mut self, tag: [u8; 32], expire_unix_ms: u64, now_unix_ms: u64) -> bool {
        self.prune(now_unix_ms);
        if self.by_tag.get(&tag).is_some_and(|&exp| exp > now_unix_ms) {
            return false;
        }
        if self.by_tag.len() >= MAX_CONSUMED_HANDSHAKES {
            if let Some(&(exp, oldest)) = self.by_expiry.first() {
                self.by_expiry.remove(&(exp, oldest));
                self.by_tag.remove(&oldest);
            }
        }
        let exp = expire_unix_ms.max(now_unix_ms.saturating_add(1));
        self.by_tag.insert(tag, exp);
        self.by_expiry.insert((exp, tag));
        true
    }

    fn prune(&mut self, now_unix_ms: u64) {
        while let Some(&(exp, tag)) = self.by_expiry.first() {
            if exp > now_unix_ms {
                break;
            }
            self.by_expiry.pop_first();
            self.by_tag.remove(&tag);
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VpcTelemetrySnapshot {
    pub vpc_bytes_sent: u64,
    pub vpc_bytes_rcvd: u64,
    pub active_relayed_sessions: u64,
    pub opened_trunks: u64,
    pub edge_transform_ns: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InboundRateLimitConfig {
    pub burst_packets: u32,
    pub packets_per_sec: u32,
    pub burst_bytes: u32,
    pub bytes_per_sec: u32,
}

impl Default for InboundRateLimitConfig {
    fn default() -> Self {
        Self {
            burst_packets: 128,
            packets_per_sec: 96,
            burst_bytes: 65_536,
            bytes_per_sec: 49_152,
        }
    }
}

struct TokenBucketLimiter {
    cfg: InboundRateLimitConfig,
    pkt_milli: u64,
    byte_milli: u64,
    last_refill: Instant,
}

impl TokenBucketLimiter {
    fn new(cfg: InboundRateLimitConfig, now: Instant) -> Self {
        Self {
            cfg,
            pkt_milli: u64::from(cfg.burst_packets.max(1)) * 1_000,
            byte_milli: u64::from(cfg.burst_bytes.max(64)) * 1_000,
            last_refill: now,
        }
    }

    fn allow_ws(&mut self, message: &Message, now: Instant) -> bool {
        message.is_close() || self.allow(message.len(), now)
    }

    fn allow(&mut self, packet_bytes: usize, now: Instant) -> bool {
        let elapsed_us = now.saturating_duration_since(self.last_refill).as_micros() as u64;
        if elapsed_us > 0 {
            self.last_refill = now;
            let max_pkt = u64::from(self.cfg.burst_packets.max(1)) * 1_000;
            let max_byte = u64::from(self.cfg.burst_bytes.max(64)) * 1_000;
            let add_pkt = (elapsed_us.saturating_mul(u64::from(self.cfg.packets_per_sec))) / 1_000;
            let add_byte = (elapsed_us.saturating_mul(u64::from(self.cfg.bytes_per_sec))) / 1_000;
            self.pkt_milli = self.pkt_milli.saturating_add(add_pkt).min(max_pkt);
            self.byte_milli = self.byte_milli.saturating_add(add_byte).min(max_byte);
        }
        let need_byte = (packet_bytes as u64).saturating_mul(1_000);
        if self.pkt_milli < 1_000 || self.byte_milli < need_byte {
            return false;
        }
        self.pkt_milli -= 1_000;
        self.byte_milli -= need_byte;
        true
    }
}

/// Resolve the transport address from the socket and every value of one header.
pub trait ClientAddressPolicy: Send + Sync {
    fn header(&self) -> &'static str;
    fn resolve(&self, socket: std::net::SocketAddr, values: &mut dyn Iterator<Item = &str>)
        -> Option<std::net::SocketAddr>;
}

/// Optional application policy for locally authenticated accounts. Guest identities use a separate namespace.
pub trait AccountInboundPolicy: Send + Sync {
    fn allow_login(&self, account: u64) -> bool;
    fn allow_login_from(&self,account:u64,_peer:std::net::IpAddr)->bool{self.allow_login(account)}
    fn connection(self: Arc<Self>, account: u64) -> Box<dyn AccountInboundSession>;
}

pub trait AccountInboundSession: Send {
    /// Identifies the accepted transport for the lifetime of this authenticated local session.
    fn authenticated_peer(&mut self, _peer: std::net::IpAddr) {}
    fn budget_exceeded(&mut self);
    /// Runs after transport authentication, before the frame is queued for simulation.
    fn accept(&mut self, frame: &[u8]) -> bool;
}

#[derive(Clone)]
pub struct MultiRoomEdgeConfig {
    pub node_id: NodeId,
    pub bind_addr: SocketAddr,
    #[cfg(feature = "webtransport")]
    /// Optional HTTP/3 `WebTransport` QUIC UDP listener carrying unreliable
    /// datagrams (`ISD1` + confirmed-baseline `IS\x03`) alongside reliable QUIC `BiStream` (`ISG1`).
    pub webtransport_bind_addr: Option<SocketAddr>,
    /// Optional internal Gigabit VPC TCP listener (`Authority Node` side) accepting multiplexed
    /// `IVPC\x01` overflow trunks from sibling Relay Edge Nodes (`G18`).
    pub vpc_bind_addr: Option<SocketAddr>,
    pub capacity: NodeCapacity,
    pub cluster_secret: [u8; 32],
    /// Total simulation threads, including group coordinators. Capped at 64.
    pub worker_threads: NonZeroUsize,
    pub tick_interval_ms: u64,
    pub max_connections: usize,
    pub base_memory_mib: u32,
    pub view_half_width: i32,
    pub view_half_height: i32,
    /// Optional WebSocket `Origin` header allowlist (when `Some`, rejects missing/unlisted origins with HTTP 403).
    pub allowed_origins: Option<Vec<String>>,
    /// Optional application validation of an upgraded connection’s peer.
    pub client_address: Option<Arc<dyn ClientAddressPolicy>>,
    /// Optional per-connection inbound token-bucket rate limiter (`Some(InboundRateLimitConfig::default())` by default).
    pub inbound_rate_limit: Option<InboundRateLimitConfig>,
    pub account_inbound_policy: Option<Arc<dyn AccountInboundPolicy>>,
    /// Optional native anti-cheat & `ISG1` stream cipher gateway (`G18`). When enabled on a Relay
    /// Edge Node, 100% of `ISG1` encryption, `EntityId` Feistel scrambling, `HoneypotDecoy` trapping,
    /// and `SimulationWitness` checks are offloaded onto the Relay Node!
    pub guard_config: Option<Arc<ServerGuardConfig>>,
    /// Optional single-port HTTP/1.1 handler multiplexed alongside WebSocket upgrades (`peek`-based).
    pub http_handler: Option<Arc<dyn crate::edge_http::EdgeHttpHandler>>,
    /// Maximum allowed HTTP request body size in bytes (default `8 MiB`).
    pub http_max_body_bytes: usize,
}

/// One-step session admission bundle returned by `UnifiedEdgeHost::issue_direct_map_entry_session`
/// for `/session`, binding single-use `NC01` direct map-entry credentials + optional `112B` `ISG1`
/// bootstrap keys directly onto `(map_id, channel_id)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectMapSessionGrant {
    pub account_id: u64,
    pub map_id: MapId,
    pub channel_id: ChannelId,
    pub map_epoch: u64,
    pub transfer_lease_id: u64,
    pub ws_endpoint: String,
    /// 79-byte `NC01` `ClientRedirectResumeWire` accepted directly by `BattleClient.hello(token)`.
    pub token_bytes: Vec<u8>,
    /// Optional 112-byte `ISG1` account bootstrap key material (`Some([u8; 112])` when `guard_config` is enabled).
    pub bootstrap_keys: Option<[u8; 112]>,
}

pub type UnifiedEdgeConfig = MultiRoomEdgeConfig;
pub type UnifiedEdgeHost = MultiRoomEdgeServer;

impl std::fmt::Debug for MultiRoomEdgeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MultiRoomEdgeConfig")
            .field("node_id", &self.node_id)
            .field("bind_addr", &self.bind_addr)
            .field("vpc_bind_addr", &self.vpc_bind_addr)
            .field("capacity", &self.capacity)
            .field("worker_threads", &self.worker_threads)
            .field("tick_interval_ms", &self.tick_interval_ms)
            .field("max_connections", &self.max_connections)
            .field("view_half_width", &self.view_half_width)
            .field("view_half_height", &self.view_half_height)
            .field("guard_enabled", &self.guard_config.is_some())
            .field("http_enabled", &self.http_handler.is_some())
            .finish()
    }
}

impl MultiRoomEdgeConfig {
    pub fn loopback_2c_5m(node_id: NodeId, cluster_secret: [u8; 32]) -> Self {
        Self {
            node_id,
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            #[cfg(feature = "webtransport")]
            webtransport_bind_addr: None,
            vpc_bind_addr: None,
            capacity: NodeCapacity::standard_2c_5m(),
            cluster_secret,
            worker_threads: NonZeroUsize::new(2).unwrap(),
            tick_interval_ms: 50,
            max_connections: 512,
            base_memory_mib: 128,
            view_half_width: DEFAULT_SHARD_VIEW_HALF_WIDTH,
            view_half_height: DEFAULT_SHARD_VIEW_HALF_HEIGHT,
            allowed_origins: None,
            client_address: None,
            inbound_rate_limit: Some(InboundRateLimitConfig::default()),
            account_inbound_policy: None,
            guard_config: None,
            http_handler: None,
            http_max_body_bytes: crate::edge_http::DEFAULT_MAX_HTTP_BODY_BYTES,
        }
    }
}

use crate::world_worker_pool::ShardAccount;

struct LiveClientLink {
    guest_stats: Option<NormalizedGuestStats>,
    local_shard: Option<(u64, u64, u64)>,
    order: u64,
    _lifetime: oneshot::Sender<()>,
    _cutover_hold: Option<oneshot::Sender<Option<ApplicationClose>>>,
    pkt_tx: mpsc::Sender<Vec<u8>>,
}

struct ShardJoinInfo {
    guest_stats: Option<NormalizedGuestStats>,
    transport_closed: oneshot::Receiver<Option<ApplicationClose>>,
    internal_account_id: u64,
    welcome: Vec<u8>,
    session_epoch: u64,
    map_hash: [u8; 32],
    owner_pos: GridPosition,
    inbound_tx: combat_queue::Inbox,
}

struct RelayRoute {
    packets: mpsc::Sender<Vec<u8>>,
    // Dropping this sender wakes the WebSocket even if its output queue is full.
    _lifetime: oneshot::Sender<Option<ApplicationClose>>,
}

fn deliver_relay_packet(routes: &mut BTreeMap<u64, RelayRoute>, tunnel: u64, packet: Vec<u8>) {
    if routes.get(&tunnel).is_some_and(|route| route.packets.try_send(packet).is_err()) {
        routes.remove(&tunnel);
    }
}

struct RelayTunnelPending {
    ready_tx: oneshot::Sender<Result<(u64, [u8; 32], GridPosition, Vec<u8>), u8>>,
    route: RelayRoute,
}

#[derive(Clone)]
struct VpcTrunkClientHandle {
    supports_guests: bool,
    next_tunnel_id: Arc<AtomicU64>,
    out_tx: mpsc::Sender<VpcTrunkFrame>,
    pending: Arc<Mutex<BTreeMap<u64, RelayTunnelPending>>>,
    active_routes: Arc<Mutex<BTreeMap<u64, RelayRoute>>>,
}

// Dropping a handshake future can race both the cold read and the ready
// frame. Keep one bounded writer slot for cancellation until the caller
// takes ownership of the tunnel. No detached cleanup task is needed.
struct OpeningTunnel<'a> {
    trunk: &'a VpcTrunkClientHandle,
    tunnel_id: u64,
    account_id: u64,
    close: Option<mpsc::Permit<'a, VpcTrunkFrame>>,
}

impl Drop for OpeningTunnel<'_> {
    fn drop(&mut self) {
        let Some(permit) = self.close.take() else { return };
        if let Ok(mut pending) = self.trunk.pending.lock() { pending.remove(&self.tunnel_id); }
        if let Ok(mut routes) = self.trunk.active_routes.lock() { routes.remove(&self.tunnel_id); }
        permit.send(VpcTrunkFrame::ClosePlayerTunnel {
            tunnel_id: self.tunnel_id, account_id: self.account_id,
        });
    }
}

impl VpcTrunkClientHandle {
    fn is_alive(&self) -> bool {
        !self.out_tx.is_closed()
    }

    async fn open_player_tunnel(
        &self,
        identity: ShardAccount,
        resume: ClientRedirectResumeWire,
        route: RelayRoute,
    ) -> Result<(u64, u64, [u8; 32], GridPosition, Vec<u8>), &'static str> {
        if identity.home_realm().is_some() && !self.supports_guests { return Err("vpc peer does not support guest identities"); }
        let tunnel_id = self.next_tunnel_id.fetch_add(1, Ordering::Relaxed);
        let account_id = identity.account_id();
        let frame = match identity.home_realm() {
            None => VpcTrunkFrame::OpenPlayerTunnel { tunnel_id, account_id, map_id: resume.aux_u32, channel_id: resume.channel_id, map_epoch: resume.epoch },
            Some(home_realm) => VpcTrunkFrame::OpenProfiledGuest { tunnel_id, home_realm, resume },
        };
        let mut permits = timeout(WS_HANDSHAKE_TIMEOUT, self.out_tx.reserve_many(2))
            .await.map_err(|_| "vpc tunnel timeout")?.map_err(|_| "vpc trunk closed")?;
        let (ready_tx, ready_rx) = oneshot::channel();
        {
            let mut pend = self.pending.lock().map_err(|_| "vpc pending lock")?;
            pend.insert(tunnel_id, RelayTunnelPending { ready_tx, route });
        }
        let mut opening = OpeningTunnel { trunk: self, tunnel_id, account_id, close: permits.next() };
        permits.next().expect("reserved open and close").send(frame);
        let response = timeout(WS_HANDSHAKE_TIMEOUT, ready_rx).await
            .map_err(|_| "vpc tunnel timeout")?.map_err(|_| "vpc tunnel dropped")?;
        // Rejection has no live tunnel. Success transfers cleanup to the session.
        opening.close.take();
        let res = response.map_err(|_| "vpc tunnel rejected")?;
        Ok((tunnel_id, res.0, res.1, res.2, res.3))
    }

    fn send_client_to_authority(&self, tunnel_id: u64, payload: Vec<u8>) -> bool {
        self.out_tx
            .try_send(VpcTrunkFrame::ClientToAuthority { tunnel_id, payload })
            .is_ok()
    }

    async fn close_player_tunnel(&self, tunnel_id: u64, account_id: u64) {
        if let Ok(mut routes) = self.active_routes.lock() {
            routes.remove(&tunnel_id);
        }
        let _ = self
            .out_tx
            .send(VpcTrunkFrame::ClosePlayerTunnel {
                tunnel_id,
                account_id,
            }).await;
    }
}

struct HostedPackRoom {
    epoch: u64,
    shard_id: u64,
    handle: PackInstanceHandle,
}

/// Completed simulation window. Durations include the parallel workers' elapsed time.
#[derive(Default, Copy, Clone)]
pub struct TickPressure {
    pub window_ms: u64,
    pub ticks: u64,
    pub wall_ns: u64,
    pub shard_ns: u64,
    pub max_ns: u64,
    pub over_budget: u64,
    pub errors: u64,
    pub battle_phase_ns: [u64; 3],
}

/// Timings of an actual iteration of the authority loop, including the wait for its worker pool.
#[derive(Clone, Copy)]
pub struct TickSample {
    pub sequence: u64,
    pub elapsed_us: u64,
    pub start_late_us: u64,
    pub succeeded: bool,
}

struct EdgeDaemonShared {
    tick_samples: std::sync::OnceLock<tokio::sync::broadcast::Sender<TickSample>>,
    node_id: NodeId,
    instance_id: u64,
    ws_endpoint: String,
    #[cfg(feature = "webtransport")]
    wt_endpoint: Option<String>,
    #[cfg(feature = "webtransport")]
    wt_cert_hash_sha256: Option<[u8; 32]>,
    cluster_secret: [u8; 32],
    guard_config: Option<Arc<ServerGuardConfig>>,
    start_instant: Instant,
    start_unix_ms: u64,
    stopping: watch::Sender<bool>,
    world_fence: Option<Arc<crate::quorum::Fence>>,
    recovery: Option<Arc<crate::quorum::world::reconnect::Gate>>,
    connections: Arc<Semaphore>,
    ingress: Arc<ingress::Gate>,
    #[cfg(feature = "webtransport")]
    assist_offers: assist::Offers,
    reconnect_grace: Duration,
    view_half_width: i32,
    view_half_height: i32,
    allowed_origins: Option<Vec<String>>,
    client_address: Option<Arc<dyn ClientAddressPolicy>>,
    inbound_rate_limit: Option<InboundRateLimitConfig>,
    account_inbound_policy: Option<Arc<dyn AccountInboundPolicy>>,
    http_handler: RwLock<Option<Arc<dyn crate::edge_http::EdgeHttpHandler>>>,
    http_max_body_bytes: usize,
    next_shard_id: AtomicU64,
    next_session_epoch: AtomicU64,
    has_archives: AtomicBool,
    archive_reads: Arc<tokio::sync::Semaphore>,
    last_redirect_expires_ms: AtomicU64,
    consumed_handshakes: Mutex<ConsumedHandshakeRegistry>,
    bytes_sent_total: AtomicU64,
    ws_excess: AtomicU64,
    machine: crate::machine::Meter,
    last_heartbeat_bytes: AtomicU64,
    egress_health: Mutex<crate::egress::EgressSnapshot>,
    admission: admission::Gate,
    packing: packing::Meter,
    bandwidth: bandwidth::Bandwidth,
    assessment: crate::capacity::Telemetry,
    bytes_rcvd_delta: AtomicU64,
    sim_busy_us_delta: AtomicU64,
    tick_health: Mutex<TickWindow>,
    #[cfg(feature = "webtransport")]
    motion_stream_fallbacks: AtomicU64,
    #[cfg(feature = "webtransport")]
    motion_slow_switches: AtomicU64,
    #[cfg(feature = "webtransport")]
    motion_recoveries: AtomicU64,
    tick_pressure: Mutex<Vec<Option<TickPressure>>>,
    vpc_bytes_sent: AtomicU64,
    vpc_bytes_rcvd: AtomicU64,
    active_relayed_sessions: AtomicU64,
    opened_trunks: AtomicU64,
    edge_transform_ns: AtomicU64,
    edge: Mutex<HybridEdgeNode>,
    packs: RwLock<PackRegistry>,
    federation: RwLock<Option<(FederationPeerRegistry, StatClampEnvelope)>>,
    // Transport tasks await their turn before entering the synchronous pool.
    simulation_turn: groups::Turns,
    combat_wakes: Vec<scheduling::CombatWake>,
    combat_queue: Arc<combat_queue::Window>,
    pool: groups::Groups,
    // Mount serialization precedes topology. Network admission never takes
    // this mutex, including while a recovery is waiting on durable storage.
    map_installation: Mutex<recovery::Installations>,
    topology: Mutex<()>,
    migration_pending:AtomicBool,
    gateway_controls:Mutex<BTreeMap<u64,tokio::sync::watch::Sender<Option<Vec<u8>>>>>,
    room_handles: Mutex<BTreeMap<u64, HostedPackRoom>>,
    gateway_backing_shards: Mutex<BTreeMap<u64, u64>>,
    world_map_backing_shards: Mutex<BTreeMap<(MapId, ChannelId), u64>>,
    admitting: std::sync::atomic::AtomicUsize,
    live_clients: Mutex<BTreeMap<ShardAccount, LiveClientLink>>,
    vpc_peer_addrs: RwLock<BTreeMap<NodeId, SocketAddr>>,
    vpc_trunks: AsyncMutex<BTreeMap<NodeId, VpcTrunkClientHandle>>,
}

async fn wait_shutdown(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stopping| *stopping).await;
}

async fn until_shutdown<F: std::future::Future>(stop: &mut watch::Receiver<bool>, work: F) -> Result<F::Output, &'static str> {
    tokio::select! {
        biased;
        _ = wait_shutdown(stop) => Err("edge shutting down"),
        result = work => Ok(result),
    }
}

// Recreated hosts can mount the same maps in the same order. Give each
// host a separate local shard range. Each shard advances the initial stream
// by 10,000, so shifting by triples preserves the original phase modulo 120
// for movement, combat and component scheduling (2..6, 8, 10, 12, 20).
fn first_host_shard() -> Result<u64, String> {
    let salt = getrandom::u32().map_err(|e| format!("shard counter seed: {e}"))?;
    Ok(1 + 3 * u64::from(salt))
}

// Keep the session offset within six varint bytes and reserve headroom
// for subsequent admissions even with a high archived epoch.
fn first_session_epoch(minimum: u64) -> Result<u64, String> {
    let span = (1u64 << 42).min(1 + (u64::MAX - minimum) / 2);
    let salt = getrandom::u64().map_err(|e| format!("wire counter seed: {e}"))?;
    Ok(minimum + salt % span)
}

impl EdgeDaemonShared {
    // A caller can retain the old host while quorum ownership is being revoked.
    // Checking the transport task on wake alone does not cover synchronous APIs.
    fn can_route_players(&self) -> bool {
        !*self.stopping.borrow() && self.world_fence.as_ref().is_none_or(|fence| fence.ready())
    }

    /// Register before spawning so shutdown can also wait for tasks not yet polled.
    fn spawn_transport(&self, task: impl std::future::Future<Output = ()> + Send + 'static) -> JoinHandle<()> {
        let lifetime = self.stopping.subscribe();
        let fence = self.world_fence.clone();
        tokio::spawn(async move {
            if let Some(gate) = fence {
                // Check again on every wake, including after a process pause.
                let mut task = std::pin::pin!(task);
                std::future::poll_fn(|cx| {
                    if !gate.ready() { return std::task::Poll::Ready(()); }
                    task.as_mut().poll(cx)
                }).await;
            } else {
                task.await;
            }
            drop(lifetime);
        })
    }

    fn allocate_shard_id(&self) -> Result<u64, String> {
        self.next_shard_id
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| "local shard ids exhausted".to_owned())
    }

    fn prepare_pack_shard(&self, pack_id: &str, label: String)
        -> Result<(u64, Box<BattleWorldShard>, PackInstanceHandle), String>
    {
        let id = self.allocate_shard_id()?;
        let registry = self.packs.read().map_err(|_| "packs lock")?;
        let (mut shard, handle) = registry.instantiate_battle_shard(pack_id, id, label)
            .map_err(|e| format!("instantiate pack '{pack_id}': {e:?}"))?;
        shard.set_worker_coalesce(true);
        shard.set_reconnect_grace(self.reconnect_grace);
        shard.set_view_half_extents(self.view_half_width, self.view_half_height);
        Ok((id, shard, handle))
    }

    fn room_shard_id(&self, lease_id: u64) -> Result<u64, EdgeAdmissionError> {
        self.room_handles.lock().map_err(|_| EdgeAdmissionError::UnknownLease)?
            .get(&lease_id).map(|room| room.shard_id).ok_or(EdgeAdmissionError::UnknownLease)
    }

    fn now_ms(&self) -> u64 {
        self.start_instant.elapsed().as_millis() as u64
    }

    fn prepare_outbound(&self, guard: &mut SessionGuardContext, packet: Vec<u8>) -> Result<Vec<u8>, &'static str> {
        self.prepare_batch(guard, packet, false, infinite_protocol::bundle::RecordPacking::Off)
    }

    #[cfg(feature = "webtransport")]
    fn prepare_outbound_datagram(&self, guard: &mut SessionGuardContext, packet: Vec<u8>) -> Result<Vec<u8>, &'static str> {
        self.prepare_batch(guard, packet, true, infinite_protocol::bundle::RecordPacking::Off)
    }

    fn prepare_batch(&self, guard: &mut SessionGuardContext, packet: Vec<u8>, datagram: bool, pack: impl Into<infinite_protocol::bundle::PackingPlan>) -> Result<Vec<u8>, &'static str> {
        let pack = pack.into();
        if pack.version == infinite_protocol::bundle::RecordPacking::Off && matches!(guard, SessionGuardContext::Plaintext) { return Ok(packet); }
        let start = Instant::now();
        let result = guard.prepare_edge_outbound_mode(packet, self.now_ms(), datagram, pack);
        self.edge_transform_ns.fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
        let (packet, saved) = result?;
        self.packing.record(saved);
        Ok(packet)
    }

    fn flush_telemetry_deltas(&self, now_ms: u64) {
        let Ok(mut edge) = self.edge.lock() else { return };
        let sent = self.bytes_sent_total.load(Ordering::Relaxed);
        let previous = self.last_heartbeat_bytes.swap(sent, Ordering::Relaxed);
        let tx = sent.wrapping_sub(previous) as usize;
        let rx = self.bytes_rcvd_delta.swap(0, Ordering::Relaxed) as usize;
        let cpu_us = self.sim_busy_us_delta.swap(0, Ordering::Relaxed);
        if tx > 0 || rx > 0 || cpu_us > 0 {
            edge.record_step_metrics(now_ms, cpu_us, tx, rx);
        }
    }

    fn retire_migrations(&self){
        if !self.migration_pending.load(Ordering::Acquire){return;}
        let _change=self.topology.lock().expect("topology lock");
        let mut edge=self.edge.lock().expect("edge lock");
        let retired=edge.finish_gateway_migrations(self.now_ms());
        self.migration_pending.store(edge.has_migrations(),Ordering::Release);
        for (lease,expired) in retired{
            let mut controls=self.gateway_controls.lock().expect("gateway controls");
            for id in expired{controls.remove(&id);}
            if let Some(shard)=self.gateway_backing_shards.lock().expect("gateway backing").remove(&lease.0){
                self.pool.lock().expect("pool lock").remove_shard(shard);
            }
        }
    }
    fn register_live(&self, identity: ShardAccount, link: LiveClientLink) {
        if let Ok(mut live) = self.live_clients.lock() {
            if live.get(&identity).is_none_or(|old| old.order < link.order) {
                if let Some(old)=live.insert(identity, link) {
                    let _=old._lifetime.send(());
                }
            }else{
                let _=link._lifetime.send(());
            }
        }
    }

    fn allocate_session_order(&self) -> Result<u64, &'static str> {
        self.next_session_epoch.fetch_update(Ordering::Relaxed, Ordering::Relaxed,
            |value| value.checked_add(1)).map_err(|_| "session epoch exhausted")
    }

    #[cfg(test)]
    fn attach_to_shard(
        &self, shard_id: u64, identity: ShardAccount,
        guest: Option<infinite_cluster::NormalizedGuestStats>,
        pkt_tx: mpsc::Sender<Vec<u8>>, datagram_mode: bool, image: Option<ArchiveImage>,
    ) -> Result<ShardJoinInfo, String> {
        self.attach_ordered(self.allocate_session_order()?, shard_id, identity, guest, pkt_tx, datagram_mode, image)
    }

    // Allocate the order before archive I/O. Completion order cannot establish
    // ownership when a different map finishes admitting this account first.
    fn attach_ordered(
        &self, epoch: u64,
        shard_id: u64,
        identity: ShardAccount,
        guest: Option<infinite_cluster::NormalizedGuestStats>,
        pkt_tx: mpsc::Sender<Vec<u8>>,
        datagram_mode: bool,
        image: Option<ArchiveImage>,
    ) -> Result<ShardJoinInfo, String> {
        // VPC joins also reach this point after waiting for an archive read.
        if !self.can_route_players() || self.admission.maintenance.load(Ordering::Acquire) {
            return Err("edge not accepting players".into());
        }
        if identity.home_realm().is_some() != guest.is_some() { return Err("guest profile required for guest attachment".into()); }
        let mut pool = self.pool.lock().map_err(|_| "pool mutex poisoned".to_string())?;
        // The pool lock serializes WS, WT and authority-side VPC attachments.
        // Preserve same-host handoffs even after the source entity retires.
        let storage = &self.assessment.storage;
        let previous = pool.attached_shard(identity);
        if previous.is_some_and(|(_, current)| current >= epoch) {
            return Err("superseded player admission".into());
        }
        let check_growth = self.has_archives.load(Ordering::Acquire)
            && storage.health().protecting() && previous.is_none();
        let mut new_account = false;
        let joined = pool
            .with_shard_mut(shard_id, |s| {
                let bs = s
                    .as_any_mut()
                    .downcast_mut::<BattleWorldShard>()
                    .ok_or_else(|| "shard is not BattleWorldShard".to_string())?;
                bs.check_archive_admission(identity)?;
                new_account = check_growth && bs.needs_new_archive_slot(identity);
                if new_account && !storage.allow_new(self.now_ms()) {
                    return Err("archive pressure: retry new account admission later".into());
                }
                let internal_account_id = bs.account_handle(identity);
                let token = ControlToken { id: internal_account_id, epoch };
                let destination = pkt_tx.clone();
                bs.attach_with_handoff(token, guest, pkt_tx, image, || {
                    if !self.can_route_players() { return Err("edge no longer serving".into()); }
                    let Some((old, _)) = previous.filter(|&(id, _)| id != shard_id) else { return Ok(()) };
                    if destination.is_closed() { return Err("destination transport closed".into()); }
                    // All pools are locked. Only visit a distinct source shard,
                    // and propagate cleanup failures to the provisional join.
                    pool.with_shard_mut(old, |s| {
                        let source = s.as_any_mut().downcast_mut::<BattleWorldShard>()
                            .ok_or("missing source world")?;
                        let account = source.account_handle(identity);
                        source.retire_player_for_cutover(account).map(|_| ())
                    }).ok_or("source world unavailable")?
                })?;
                // Install the baseline policy while the shard is still locked. A tick
                // between attachment and configuration could otherwise issue a stream delta.
                if datagram_mode {
                    if let Err(error) = bs.set_peer_datagram_mode(internal_account_id, true) {
                        bs.detach_session(token)?;
                        return Err(error);
                    }
                }
                let welcome = match bs.build_welcome_frame(internal_account_id, self.instance_id) {
                    Ok(frame) => frame,
                    Err(error) => {
                        bs.detach_session(token)?;
                        return Err(error);
                    }
                };
                let map_hash = bs.map_hash();
                let owner_pos = bs
                    .runtime()
                    .movement()
                    .view(token.id)
                    .map(|v| v.position)
                    .unwrap_or(GridPosition { x: 512, y: 512 });
                let inbound_tx = bs
                    .timed_inbox(internal_account_id, &self.combat_queue)
                    .ok_or_else(|| "missing peer inbound queue".to_string())?;
                Ok::<_, String>(ShardJoinInfo {
                    guest_stats: guest,
                    transport_closed: bs.watch_session_closed(internal_account_id)?,
                    internal_account_id,
                    welcome,
                    session_epoch: epoch,
                    map_hash,
                    owner_pos,
                    inbound_tx,
                })
            })
            .ok_or_else(|| format!("unknown shard_id {shard_id}"))??;

        // Publish the location only after the handoff succeeded.
        if new_account { storage.accepted(self.now_ms()); }
        pool.record_attachment(identity, shard_id, epoch);
        Ok(joined)
    }

    async fn detach_from_shard(&self, shard_id: u64, internal_account_id: u64, epoch: u64) {
        let _turn = self.simulation_turn.lock().await;
        if let Ok(pool) = self.pool.lock() {
            let _ = pool.with_shard_mut(shard_id, |s| {
                if let Some(bs) = s.as_any_mut().downcast_mut::<BattleWorldShard>() {
                    let _ = bs.detach_session(ControlToken { id: internal_account_id, epoch });
                }
            });
        }
    }
}

struct SettlementWriter {
    next: u64,
    outbox: Option<FederatedOutbox>,
}

/// Live single-port multi-room & liquid-gateway edge sub-server handle.
pub struct MultiRoomEdgeServer {
    settlement_writer: Mutex<SettlementWriter>,
    host_realm: Option<infinite_protocol::federation::RealmId>,
    local_addr: SocketAddr,
    #[cfg(feature = "webtransport")]
    wt_addr: Option<SocketAddr>,
    vpc_addr: Option<SocketAddr>,
    shared: Arc<EdgeDaemonShared>,
    #[cfg(feature = "webtransport")]
    wt_quinn_endpoint: Mutex<Option<quinn::Endpoint>>,
    accept_task: Option<JoinHandle<()>>,
    #[cfg(feature = "webtransport")]
    wt_accept_task: Option<JoinHandle<()>>,
    vpc_accept_task: Option<JoinHandle<()>>,
    tick_tasks: Vec<std::thread::JoinHandle<()>>,
}

impl MultiRoomEdgeServer {
    /// Bind a single TCP/WebSocket port (plus optional HTTP/3 WebTransport UDP port and internal
    /// Gigabit VPC trunk port) and start the asynchronous edge accept loop + `MultiWorldWorkerPool` tick loop.
    pub async fn start(config: MultiRoomEdgeConfig) -> Result<Self, String> {
        Self::start_with_reconnect_grace(config, crate::world_worker_pool::DEFAULT_RECONNECT_GRACE).await
    }

    /// Configure how long disconnected players retain their live entity on hosted shards.
    pub async fn start_with_reconnect_grace(config: MultiRoomEdgeConfig, reconnect_grace: Duration) -> Result<Self, String> {
        Self::start_inner(config, reconnect_grace, None, groups::MAX_GROUPS, None).await
    }

    /// Restore all pending generations before admitting connections.
    pub async fn start_with_federated_outbox(
        config: MultiRoomEdgeConfig,
        reconnect_grace: Duration,
        outbox: FederatedOutbox,
    ) -> Result<Self, String> {
        Self::start_inner(config, reconnect_grace, Some(outbox), groups::MAX_GROUPS, None).await
    }

    /// Limit independent scheduling groups without changing the worker budget.
    /// A limit of one selects the original shared barrier. Passing no grace
    /// uses the default reconnect grace. Other constructors allow four groups.
    pub async fn start_with_group_limit(
        config: MultiRoomEdgeConfig,
        limit: NonZeroUsize,
        reconnect_grace: Option<Duration>,
        outbox: Option<FederatedOutbox>,
    ) -> Result<Self, String> {
        Self::start_inner(config, reconnect_grace.unwrap_or(crate::world_worker_pool::DEFAULT_RECONNECT_GRACE),
            outbox, limit.get(), None).await
    }

    pub(crate) async fn start_world(config: MultiRoomEdgeConfig, gate: Arc<crate::quorum::Fence>,
        recovery: Arc<crate::quorum::world::reconnect::Gate>) -> Result<Self,String> {
        Self::start_inner(config, crate::world_worker_pool::DEFAULT_RECONNECT_GRACE,
            None, groups::MAX_GROUPS, Some((gate,recovery))).await
    }

    async fn start_inner(
        config: MultiRoomEdgeConfig,
        reconnect_grace: Duration,
        outbox: Option<FederatedOutbox>,
        group_limit: usize,
        world: Option<(Arc<crate::quorum::Fence>,Arc<crate::quorum::world::reconnect::Gate>)>,
    ) -> Result<Self, String> {
        let mut config = config;
        crate::node_limits::constrain(&mut config);
        let listener = TcpListener::bind(config.bind_addr)
            .await
            .map_err(|e| format!("bind {}: {e}", config.bind_addr))?;
        let local_addr = listener
            .local_addr()
            .map_err(|e| format!("local_addr: {e}"))?;
        let ws_endpoint = format!("ws://{local_addr}/ws");

        #[cfg(feature = "webtransport")]
        let opt_wt = if let Some(wt_bind) = config.webtransport_bind_addr {
            let (ep, actual_wt_addr, cert_hash) =
                crate::webtransport_gateway::bind_webtransport_endpoint(wt_bind)?;
            Some((ep, actual_wt_addr, cert_hash))
        } else {
            None
        };
        #[cfg(feature = "webtransport")]
        let wt_addr = opt_wt.as_ref().map(|(_, a, _)| *a);
        #[cfg(feature = "webtransport")]
        let wt_endpoint = wt_addr.map(|a| format!("https://{a}/wt"));
        #[cfg(feature = "webtransport")]
        let wt_cert_hash_sha256 = opt_wt.as_ref().map(|(_, _, h)| *h);

        let opt_vpc_listener = if let Some(vaddr) = config.vpc_bind_addr {
            let vl = TcpListener::bind(vaddr)
                .await
                .map_err(|e| format!("vpc bind {vaddr}: {e}"))?;
            let actual = vl.local_addr().map_err(|e| format!("vpc local_addr: {e}"))?;
            Some((vl, actual))
        } else {
            None
        };
        let vpc_addr = opt_vpc_listener.as_ref().map(|(_, a)| *a);

        let mut edge = HybridEdgeNode::new(
            config.node_id,
            config.capacity,
            config.cluster_secret,
            config.base_memory_mib,
        );
        let host_realm = outbox.as_ref().map(|store| store.host);
        let next = match &outbox {
            Some(store) => store.restore(config.node_id, &mut edge)
                .map_err(|e| format!("restore federated outbox {e:?}"))?,
            None => u64::from(config.node_id.0.max(1)) * 1_000_000,
        };
        let pool = groups::Groups::new(config.worker_threads, group_limit);
        let egress = crate::egress::EgressController::new(config.capacity.safe_egress_ceiling_kbps());

        let shared = Arc::new(EdgeDaemonShared {
            node_id: config.node_id,
            instance_id: u64::from(config.node_id.0.max(1)) * 1_000 + u64::from(local_addr.port()),
            ws_endpoint,
            #[cfg(feature = "webtransport")]
            wt_endpoint,
            #[cfg(feature = "webtransport")]
            wt_cert_hash_sha256,
            cluster_secret: config.cluster_secret,
            guard_config: config.guard_config,
            start_instant: Instant::now(),
            start_unix_ms: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| "system clock before Unix epoch")?.as_millis() as u64,
            stopping: watch::channel(false).0,
            world_fence:world.as_ref().map(|(f,_)|f.clone()),
            recovery:world.map(|(_,r)|r),
            connections:Arc::new(Semaphore::new(config.max_connections.max(8))),
            ingress: ingress::Gate::new(config.max_connections),
            #[cfg(feature = "webtransport")]
            assist_offers: assist::Offers::new(config.max_connections.max(8)),
            reconnect_grace,
            view_half_width: config.view_half_width,
            view_half_height: config.view_half_height,
            allowed_origins: config.allowed_origins,
            client_address: config.client_address,
            inbound_rate_limit: config.inbound_rate_limit,
            account_inbound_policy: config.account_inbound_policy,
            http_handler: RwLock::new(config.http_handler),
            http_max_body_bytes: config.http_max_body_bytes.max(1024),
            next_shard_id: AtomicU64::new(first_host_shard()?),
            next_session_epoch: AtomicU64::new(first_session_epoch(1)?),
            has_archives: AtomicBool::new(false),
            archive_reads: Arc::new(tokio::sync::Semaphore::new(8)),
            last_redirect_expires_ms: AtomicU64::new(0),
            consumed_handshakes: Mutex::new(ConsumedHandshakeRegistry::default()),
            bytes_sent_total: AtomicU64::new(0),
            ws_excess: AtomicU64::new(0),
            machine: crate::machine::Meter::new(config.capacity),
            last_heartbeat_bytes: AtomicU64::new(0),
            egress_health: Mutex::new(egress.snapshot()),
            admission: admission::Gate::default(),
            packing: packing::Meter::default(),
            bandwidth: bandwidth::Bandwidth::default(),
            assessment: crate::capacity::Telemetry::for_host(
                config.capacity.safe_memory_ceiling_mib().saturating_sub(config.base_memory_mib),
            ),
            bytes_rcvd_delta: AtomicU64::new(0),
            sim_busy_us_delta: AtomicU64::new(0),
            tick_health: Mutex::new(TickWindow::default()),
            #[cfg(feature = "webtransport")]
            motion_stream_fallbacks: AtomicU64::new(0),
            #[cfg(feature = "webtransport")]
            motion_slow_switches: AtomicU64::new(0),
            #[cfg(feature = "webtransport")]
            motion_recoveries: AtomicU64::new(0),
            tick_pressure: Mutex::default(),
            tick_samples: std::sync::OnceLock::new(),
            vpc_bytes_sent: AtomicU64::new(0),
            vpc_bytes_rcvd: AtomicU64::new(0),
            active_relayed_sessions: AtomicU64::new(0),
            opened_trunks: AtomicU64::new(0),
            edge_transform_ns: AtomicU64::new(0),
            edge: Mutex::new(edge),
            packs: RwLock::new(PackRegistry::new()),
            federation: RwLock::new(None),
            simulation_turn: groups::Turns::new(pool.len()),
            combat_queue: Arc::default(),
            combat_wakes: (0..pool.len()).map(|_| scheduling::CombatWake::default()).collect(),
            pool,
            map_installation: Mutex::default(),
            topology: Mutex::new(()),
            migration_pending:AtomicBool::new(false),
            gateway_controls:Mutex::new(BTreeMap::new()),
            room_handles: Mutex::new(BTreeMap::new()),
            gateway_backing_shards: Mutex::new(BTreeMap::new()),
            world_map_backing_shards: Mutex::new(BTreeMap::new()),
            admitting: Default::default(),
            live_clients: Mutex::new(BTreeMap::new()),
            vpc_peer_addrs: RwLock::new(BTreeMap::new()),
            vpc_trunks: AsyncMutex::new(BTreeMap::new()),
        });

        let tick_ms = config.tick_interval_ms.max(10);
        let monitor = crate::capacity::Monitor::new(
            config.node_id, tick_ms, config.capacity, config.max_connections,
        );
        let tick_tasks = scheduling::start(&shared, tick_ms, monitor, egress, config.capacity.safe_cpu_ceiling_mcpu())?;

        // Keep HTTP waiters off the pool for established WS/WT sessions.
        // Classify only a bounded number of pending TCP connections.
        let conn_sem = if shared.recovery.is_some() {
            Arc::new(Semaphore::new(config.max_connections.clamp(32,512)))
        } else { shared.connections.clone() };
        #[cfg(feature = "webtransport")]
        let wt_conn_sem = shared.connections.clone();
        let accept_shared = Arc::clone(&shared);
        let accept_task = tokio::spawn(async move {
            let mut stop = accept_shared.stopping.subscribe();
            while let Ok(res) = until_shutdown(&mut stop, listener.accept()).await {
                let Ok((stream, peer_addr)) = res else {
                    continue;
                };
                let Ok(permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
                    accept_shared.ingress.full();
                    drop(stream);
                    continue;
                };
                let Some(pending) = accept_shared.ingress.open(peer_addr.ip(), local_addr.ip()) else {
                    continue;
                };
                let c_shared = Arc::clone(&accept_shared);
                accept_shared.spawn_transport(async move {
                    let _ = handle_edge_tcp_connection(stream, peer_addr, c_shared, permit, pending).await;
                });
            }
        });

        #[cfg(feature = "webtransport")]
        let (wt_quinn_endpoint, wt_accept_task) = if let Some((wt_ep, bound, _)) = opt_wt {
            let accept_ep = wt_ep.clone();
            let wt_shared = Arc::clone(&shared);
            let task = tokio::spawn(async move {
                let mut stop = wt_shared.stopping.subscribe();
                while let Ok(Some(incoming)) = until_shutdown(&mut stop, accept_ep.accept()).await {
                    let Ok(permit) = Arc::clone(&wt_conn_sem).try_acquire_owned() else {
                        wt_shared.ingress.full();
                        incoming.refuse();
                        continue;
                    };
                    let Some(pending) = wt_shared.ingress.open(incoming.remote_address().ip(), bound.ip()) else {
                        incoming.refuse();
                        continue;
                    };
                    let c_shared = Arc::clone(&wt_shared);
                    wt_shared.spawn_transport(async move {
                        let _permit = permit;
                        let _ = handle_edge_wt_connection(incoming, c_shared, pending).await;
                    });
                }
            });
            (Some(wt_ep), Some(task))
        } else {
            (None, None)
        };

        let vpc_accept_task = opt_vpc_listener.map(|(vpc_listener, _)| {
            let v_shared = Arc::clone(&shared);
            tokio::spawn(async move {
                let mut stop = v_shared.stopping.subscribe();
                while let Ok(res) = until_shutdown(&mut stop, vpc_listener.accept()).await {
                    let Ok((stream, _peer)) = res else {
                        continue;
                    };
                    let t_shared = Arc::clone(&v_shared);
                    v_shared.spawn_transport(async move {
                        let _ = handle_authority_vpc_trunk(stream, t_shared).await;
                    });
                }
            })
        });

        Ok(Self {
            settlement_writer: Mutex::new(SettlementWriter { next, outbox }),
            host_realm,
            local_addr,
            #[cfg(feature = "webtransport")]
            wt_addr,
            vpc_addr,
            shared,
            #[cfg(feature = "webtransport")]
            wt_quinn_endpoint: Mutex::new(wt_quinn_endpoint),
            accept_task: Some(accept_task),
            #[cfg(feature = "webtransport")]
            wt_accept_task,
            vpc_accept_task,
            tick_tasks,
        })
    }

    pub fn node_id(&self) -> NodeId {
        self.shared.node_id
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    #[cfg(feature = "webtransport")]
    pub fn webtransport_addr(&self) -> Option<SocketAddr> {
        self.wt_addr
    }

    #[cfg(feature = "webtransport")]
    pub fn webtransport_endpoint(&self) -> Option<&str> {
        self.shared.wt_endpoint.as_deref()
    }

    #[cfg(feature = "webtransport")]
    pub fn webtransport_cert_hash_sha256(&self) -> Option<[u8; 32]> {
        self.shared.wt_cert_hash_sha256
    }

    pub fn vpc_addr(&self) -> Option<SocketAddr> {
        self.vpc_addr
    }

    /// Register the internal Gigabit VPC trunk address of an Authority Node on this Relay Edge Node.
    pub fn register_vpc_peer(&self, authority_node: NodeId, vpc_addr: SocketAddr) {
        if let Ok(mut peers) = self.shared.vpc_peer_addrs.write() {
            peers.insert(authority_node, vpc_addr);
        }
    }

    pub fn vpc_telemetry(&self) -> VpcTelemetrySnapshot {
        VpcTelemetrySnapshot {
            vpc_bytes_sent: self.shared.vpc_bytes_sent.load(Ordering::Relaxed),
            vpc_bytes_rcvd: self.shared.vpc_bytes_rcvd.load(Ordering::Relaxed),
            active_relayed_sessions: self.shared.active_relayed_sessions.load(Ordering::Relaxed),
            opened_trunks: self.shared.opened_trunks.load(Ordering::Relaxed),
            edge_transform_ns: self.shared.edge_transform_ns.load(Ordering::Relaxed),
        }
    }

    pub fn ws_endpoint(&self) -> &str {
        &self.shared.ws_endpoint
    }

    pub fn http_endpoint(&self) -> String {
        format!("http://{}", self.local_addr)
    }

    /// Install or replace the single-port HTTP/1.1 handler multiplexed alongside WebSocket upgrades.
    /// Can be called after `UnifiedEdgeHost::start` so `/session` handlers can capture `Arc<UnifiedEdgeHost>`.
    pub fn set_http_handler(&self, handler: Option<Arc<dyn crate::edge_http::EdgeHttpHandler>>) {
        if let Ok(mut slot) = self.shared.http_handler.write() {
            *slot = handler;
        }
    }

    /// Issue a single-use `NC01` direct map-entry session bundle (`token_bytes` + optional `112B` `ISG1`
    /// `bootstrap_keys`) admitting `account_id` directly onto `(map_id, channel_id)` on WebSocket connect!
    pub fn issue_direct_map_entry_session(
        &self,
        account_id: u64,
        transfer_lease_id: u64,
        map_id: MapId,
        channel_id: ChannelId,
        ttl_ms: u64,
    ) -> Result<DirectMapSessionGrant, String> {
        let now_ms = self.now_ms();
        let base_now_unix = self.shared.start_unix_ms.saturating_add(now_ms);
        let desired_exp = base_now_unix.saturating_add(ttl_ms.max(1));
        let unique_exp = self
            .shared
            .last_redirect_expires_ms
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |prev| {
                Some(desired_exp.max(prev.saturating_add(1)))
            })
            .map(|prev| desired_exp.max(prev.saturating_add(1)))
            .unwrap_or(desired_exp);
        let effective_ttl = unique_exp.saturating_sub(base_now_unix);

        let _change = self.shared.topology.lock().map_err(|_| "topology lock")?;
        if !self.shared.can_route_players() { return Err("edge not serving".into()); }
        let map_epoch = {
            let id = self.world_map_shard_id(map_id, channel_id).ok_or("unmounted world map shard")?;
            {
                let pool = self.shared.pool.lock().map_err(|_| "pool lock")?;
                if pool.failed(id) { return Err("world map shard quarantined".into()); }
                let identity = ShardAccount::Local(account_id);
                let storage = &self.shared.assessment.storage;
                if self.shared.has_archives.load(Ordering::Acquire) {
                    let fresh = pool.with_shard_mut(id, |s| {
                        let Some(bs) = s.as_any_mut().downcast_mut::<BattleWorldShard>() else {
                            return Ok::<_, String>(false);
                        };
                        bs.check_archive_admission(identity)?;
                        Ok(bs.needs_new_archive_slot(identity))
                    }).ok_or("unmounted world map shard")??;
                    if fresh && storage.health().phase == crate::StoragePhase::Paused
                        && pool.attached_shard(identity).is_none() && !storage.allow_new(now_ms) {
                        return Err("archive pressure: new map sessions temporarily paused".into());
                    }
                }
            }
            let edge = self.shared.edge.lock().map_err(|_| "edge lock")?;
            edge.world_map_epoch(map_id, channel_id)
                .ok_or_else(|| format!("unmounted world map shard ({}, {})", map_id.0, channel_id.0))?
        };
        let route = MapEntryRoute {
            map_id,
            channel_id,
            map_epoch,
            authority_node: self.shared.node_id,
            ingress_gateway_node: self.shared.node_id,
            ws_endpoint: self.shared.ws_endpoint.clone(),
            via_vpc_overflow_relay: false,
        };
        let redirect_wire = {
            let edge = self.shared.edge.lock().map_err(|_| "edge lock")?;
            edge.issue_map_cutover_redirect(
                account_id,
                transfer_lease_id,
                &route,
                base_now_unix,
                effective_ttl,
            )
        };
        let resume = ClientRedirectResumeWire {
            is_map_cutover: true,
            channel_id: channel_id.0,
            account_id,
            lease_id: transfer_lease_id,
            epoch: map_epoch,
            target_node_id: self.shared.node_id.0,
            authority_node_id: self.shared.node_id.0,
            aux_u32: map_id.0,
            resume_ticket_mac: redirect_wire.resume_ticket_mac,
            guest_stats: None,
        };
        let bootstrap_keys = self
            .shared
            .guard_config
            .as_ref()
            .map(|g| g.derive_cluster_base_keys(account_id).to_bootstrap_bytes());
        Ok(DirectMapSessionGrant {
            account_id,
            map_id,
            channel_id,
            map_epoch,
            transfer_lease_id,
            ws_endpoint: self.shared.ws_endpoint.clone(),
            token_bytes: resume.encode().to_vec(),
            bootstrap_keys,
        })
    }

    /// Convenience same-node portal cutover helper: immediately retires `account_id` at `0s` on the
    /// source map shard and pushes a signed `NC01` `MapCutoverRedirectWire` to `(target_map, target_channel)`.
    pub fn push_local_map_cutover(
        &self,
        account_id: u64,
        transfer_lease_id: u64,
        target_map: MapId,
        target_channel: ChannelId,
        ttl_ms: u64,
    ) -> Option<MapCutoverRedirectWire> {
        let map_epoch = self
            .shared
            .edge
            .lock()
            .ok()?
            .world_map_epoch(target_map, target_channel)?;
        let route = MapEntryRoute {
            map_id: target_map,
            channel_id: target_channel,
            map_epoch,
            authority_node: self.shared.node_id,
            ingress_gateway_node: self.shared.node_id,
            ws_endpoint: self.shared.ws_endpoint.clone(),
            via_vpc_overflow_relay: false,
        };
        self.push_map_cutover_redirect(account_id, transfer_lease_id, &route, self.now_ms(), ttl_ms)
    }

    pub fn now_ms(&self) -> u64 {
        self.shared.now_ms()
    }

    /// Configure cross-operator federation peers & stat firewall on this edge node.
    pub fn configure_federation(
        &self,
        peer_registry: FederationPeerRegistry,
        clamp_envelope: StatClampEnvelope,
    ) {
        let _ = self.try_configure_federation(peer_registry, clamp_envelope);
    }

    pub fn try_configure_federation(
        &self,
        peer_registry: FederationPeerRegistry,
        clamp_envelope: StatClampEnvelope,
    ) -> Result<(), OutboxError> {
        if self
            .host_realm
            .is_some_and(|host| host != peer_registry.local_realm())
        {
            return Err(OutboxError::IdentityMismatch);
        }
        let mut fed = self
            .shared
            .federation
            .write()
            .map_err(|_| OutboxError::LockPoisoned)?;
        *fed = Some((peer_registry, clamp_envelope));
        Ok(())
    }

    /// Register a declarative `.toml` pack string into this edge server's `PackRegistry`.
    pub fn register_pack_toml(
        &self,
        source_name: &str,
        toml_text: &str,
    ) -> Result<String, PackLoaderError> {
        let mut reg = self
            .shared
            .packs
            .write()
            .map_err(|_| PackLoaderError::RuntimeInit("packs rwlock".into()))?;
        reg.register_toml_str(source_name, toml_text)
            .map(|m| m.pack_id.clone())
    }

    /// Load all `.toml` packs from a directory on disk.
    pub fn load_pack_directory(&self, dir: &Path) -> Result<usize, PackLoaderError> {
        let mut reg = self
            .shared
            .packs
            .write()
            .map_err(|_| PackLoaderError::RuntimeInit("packs rwlock".into()))?;
        reg.load_directory(dir)
    }

    /// Install a `WorkloadLeaseWire` and dynamically instantiate its `.toml` RPG match room onto
    /// the bounded `MultiWorldWorkerPool`!
    pub fn install_pack_room_lease(
        &self,
        lease_wire: WorkloadLeaseWire,
        pack_id: &str,
        now_ms: u64,
    ) -> Result<PackInstanceHandle, String> {
        if lease_wire.migratable {
            return Err("stateful RPG room lease must have migratable=false".into());
        }
        if self.host_realm.is_some() && usize::from(lease_wire.expected_players) > MAX_GUESTS {
            return Err("room exceeds federated outbox transaction limit".into());
        }
        let _change = self.shared.topology.lock().map_err(|_| "topology lock")?;
        let mut edge = self.shared.edge.lock().map_err(|_| "edge lock")?;
        let mut rooms = self.shared.room_handles.lock().map_err(|_| "room handles lock")?;
        let id = lease_wire.lease_id;
        if edge.lease_is_replay(lease_wire, Some(pack_id))? {
            return rooms.get(&id).map(|room| room.handle.clone()).ok_or_else(|| "missing room handle".into());
        }
        let (shard_id, shard, handle) = self.shared.prepare_pack_shard(pack_id, format!("room-{pack_id}-{id}"))?;
        let mut pool = self.shared.pool.lock().map_err(|_| "pool lock")?;
        pool.insert_shard(shard, 262_144)?;
        edge.install_prepared_lease(lease_wire, Some(pack_id), now_ms);
        if let Some(old) = rooms.insert(id, HostedPackRoom { epoch: lease_wire.lease_epoch, shard_id, handle: handle.clone() }) {
            pool.remove_shard(old.shard_id);
        }
        Ok(handle)
    }

    /// Install a liquid Open-World gateway slice (`migratable = true`), optionally backed by a
    /// `.toml` world shard (`backing_pack_id`) so connected clients receive full `NB01 + IS\x03` simulation!
    pub fn install_gateway_lease(
        &self,
        lease_wire: WorkloadLeaseWire,
        backing_pack_id: Option<&str>,
        now_ms: u64,
    ) -> Result<(), String> {
        if !lease_wire.migratable {
            return Err("gateway lease must have migratable=true".into());
        }
        let _change = self.shared.topology.lock().map_err(|_| "topology lock")?;
        let mut edge = self.shared.edge.lock().map_err(|_| "edge lock")?;
        if edge.lease_is_replay(lease_wire, backing_pack_id)? { return Ok(()); }
        let id = lease_wire.lease_id;
        let prepared = backing_pack_id.map(|pack_id| {
            self.shared.prepare_pack_shard(pack_id, format!("gw-{pack_id}-{id}"))
        }).transpose()?;
        let mut backing = self.shared.gateway_backing_shards.lock().map_err(|_| "gateway backing lock")?;
        let mut pool = self.shared.pool.lock().map_err(|_| "pool lock")?;
        let old = if let Some((shard_id, shard, _)) = prepared {
            pool.insert_shard(shard, 131_072)?;
            backing.insert(id, shard_id)
        } else {
            backing.remove(&id)
        };
        if let Some(shard_id) = old {
            pool.remove_shard(shard_id);
        }
        let old_sessions = edge.gateway_session_ids(LeaseId(id));
        edge.install_prepared_lease(lease_wire, backing_pack_id, now_ms);
        let mut controls = self.shared.gateway_controls.lock().expect("gateway controls");
        for session in old_sessions {
            controls.remove(&session);
        }
        Ok(())
    }

    /// Mount an isolated persistent Open-World dedicated map/channel shard from a `.toml` pack!
    pub fn mount_open_world_pack_shard(
        &self,
        shard_meta: HostedWorldMapShard,
        pack_id: &str,
    ) -> Result<PackInstanceHandle, String> {
        if *self.shared.stopping.borrow() { return Err("edge shutting down".into()); }
        // Destroy a retired shard outside the host locks.
        let _retired;
        let mut installs = self.shared.map_installation.lock().map_err(|_| "map installation lock")?;
        installs.check_mount((shard_meta.map_id, shard_meta.channel_id))?;
        let _change = self.shared.topology.lock().map_err(|_| "topology lock")?;
        let (shard_id, shard, handle) = self.shared.prepare_pack_shard(
            pack_id, format!("world-map-{}-ch-{}", shard_meta.map_id.0, shard_meta.channel_id.0),
        )?;
        let key = (shard_meta.map_id, shard_meta.channel_id);
        let mut edge = self.shared.edge.lock().map_err(|_| "edge lock")?;
        let mut backing = self.shared.world_map_backing_shards.lock().map_err(|_| "map backing lock")?;
        let mut pool = self.shared.pool.lock().map_err(|_| "pool lock")?;
        if let Some(&old) = backing.get(&key) { pool.ensure_removable(old)?; }
        pool.insert_shard(shard, 262_144)?;
        if !edge.mount_world_map_shard(shard_meta) {
            pool.remove_shard(shard_id);
            return Err("edge rejected world map shard mount".into());
        }
        installs.forget(key);
        _retired = backing.insert(key, shard_id).and_then(|old| pool.remove_shard(old));
        Ok(handle)
    }

    /// Mount a custom production `BattleApplication` open-world map shard (such as staggered
    /// isometric `IMAP v1.3` + `RealmBusinessService` + natural population/autonomy) onto `UnifiedEdgeHost`!
    pub fn mount_application_world_shard(
        &self,
        shard_meta: HostedWorldMapShard,
        spec: crate::world_worker_pool::WorldShardSpec,
        application: Box<dyn crate::battle_application::BattleApplication>,
    ) -> Result<u64, String> {
        self.mount_world_with_archive(shard_meta, spec, application, None)
    }

    /// Mount an application map with a separately opened, map-bound offline archive.
    pub fn mount_archived_world_shard(
        &self,
        shard_meta: HostedWorldMapShard,
        spec: crate::WorldShardSpec,
        application: Box<dyn crate::battle_application::BattleApplication>,
        archive: crate::OfflineArchive,
    ) -> Result<u64, String> {
        if (archive.map, archive.channel) != (shard_meta.map_id, shard_meta.channel_id) {
            return Err("offline archive map or channel mismatch".into());
        }
        self.mount_world_with_archive(shard_meta, spec, application, Some(archive))
    }

    fn mount_world_with_archive(
        &self,
        shard_meta: HostedWorldMapShard,
        spec: crate::WorldShardSpec,
        application: Box<dyn crate::battle_application::BattleApplication>,
        archive: Option<crate::OfflineArchive>,
    ) -> Result<u64, String> {
        if *self.shared.stopping.borrow() { return Err("edge shutting down".into()); }
        // Destroy a retired shard outside the host locks.
        let _retired;
        let mut installs = self.shared.map_installation.lock().map_err(|_| "map installation lock")?;
        installs.check_mount((shard_meta.map_id, shard_meta.channel_id))?;
        let _change = self.shared.topology.lock().map_err(|_| "topology lock")?;
        let shard_id = self.shared.allocate_shard_id()?;
        let label = format!("app-map-{}-ch-{}", shard_meta.map_id.0, shard_meta.channel_id.0);
        let mut shard = BattleWorldShard::from_spec(shard_id, label, spec, application)?;
        if let Some(archive) = archive {
            if self.shared.assessment.storage.memory.snapshot().budget_bytes == 0 {
                return Err("offline archive requires memory above the host baseline".into());
            }
            // Two owners may restore the same checkpoint. Do not restart both
            // session counters at the identical first unused archive epoch.
            let next = archive.next_epoch()?;
            let next = if next >= self.shared.next_session_epoch.load(Ordering::Relaxed) {
                first_session_epoch(next)?
            } else {
                next
            };
            shard.enable_offline_archive(archive)?;
            shard.monitor_archive(&self.shared.assessment.storage);
            self.shared.next_session_epoch.fetch_max(next, Ordering::Relaxed);
            self.shared.has_archives.store(true, Ordering::Release);
        }
        shard.set_worker_coalesce(true);
        shard.set_guard_config(self.shared.guard_config.clone());
        let key = (shard_meta.map_id, shard_meta.channel_id);
        let mut edge = self.shared.edge.lock().map_err(|_| "edge lock")?;
        let mut backing = self.shared.world_map_backing_shards.lock().map_err(|_| "map backing lock")?;
        let mut pool = self.shared.pool.lock().map_err(|_| "pool lock")?;
        if let Some(&old) = backing.get(&key) { pool.ensure_removable(old)?; }
        pool.insert_shard(Box::new(shard), 262_144)?;
        if !edge.mount_world_map_shard(shard_meta) {
            pool.remove_shard(shard_id);
            return Err("edge rejected world map shard mount".into());
        }
        installs.forget(key);
        _retired = backing.insert(key, shard_id).and_then(|old| pool.remove_shard(old));
        Ok(shard_id)
    }

    /// Restore application-defined state on the assigned node. The caller
    /// returns the stamp to the director only after successful initialization.
    pub fn restore_world_map(
        &self,
        image: &infinite_cluster::durable::MapImage,
        demand: infinite_cluster::WorkloadDemand,
        restore: impl FnOnce(&[u8]) -> Result<(
            crate::world_worker_pool::WorldShardSpec,
            Box<dyn crate::battle_application::BattleApplication>,
        ), String>,
    ) -> Result<infinite_cluster::durable::ImageStamp, String> {
        let owner = image.stamp.authority;
        if owner.node != self.node_id() || !image.verify() {
            return Err("wrong recovery target or invalid map image".into());
        }
        let (spec, application) = restore(&image.bytes)?;
        self.mount_application_world_shard(
            HostedWorldMapShard {
                map_id: owner.key.map,
                channel_id: owner.key.channel,
                map_epoch: owner.epoch,
                demand,
            },
            spec,
            application,
        )?;
        Ok(image.stamp)
    }

    /// Batch-mount 1..N resident Open-World map shards (e.g. all 300 `IMAP v1.3` maps) in a single
    /// topology transaction! Constructs all `BattleWorldShard`s prior to acquiring pool/edge locks
    /// and rolls back cleanly if any `(MapId, ChannelId, map_epoch)` entry is invalid.
    pub fn mount_resident_world_shards<I>(&self, entries: I) -> Result<Vec<u64>, String>
    where
        I: IntoIterator<
            Item = (
                HostedWorldMapShard,
                crate::world_worker_pool::WorldShardSpec,
                Box<dyn crate::battle_application::BattleApplication>,
            ),
        >,
    {
        self.mount_resident_world_shards_with_gates(
            entries.into_iter().map(|(meta, spec, app)| (meta, spec, app, None)),
        )
    }

    /// Mount a batch with optional per-shard checks before a new peer sees
    /// its initial world state. Transport and private channels stay available.
    pub fn mount_resident_world_shards_with_gates<I>(&self, entries: I) -> Result<Vec<u64>, String>
    where
        I: IntoIterator<Item = (
            HostedWorldMapShard,
            crate::world_worker_pool::WorldShardSpec,
            Box<dyn crate::battle_application::BattleApplication>,
            Option<crate::world_worker_pool::EntryGate>,
        )>,
    {
        if *self.shared.stopping.borrow() { return Err("edge shutting down".into()); }
        let mut retired = Vec::new();
        let mut installs = self.shared.map_installation.lock().map_err(|_| "map installation lock")?;
        let _change = self.shared.topology.lock().map_err(|_| "topology lock")?;
        let raw_items: Vec<_> = entries.into_iter().collect();
        let mut prepared = Vec::with_capacity(raw_items.len());
        let mut seen_keys = std::collections::BTreeSet::new();
        for (meta, spec, app, gate) in raw_items {
            let key = (meta.map_id, meta.channel_id);
            installs.check_mount(key)?;
            if !seen_keys.insert(key) {
                return Err(format!(
                    "duplicate world map shard ({}, {}) in batch",
                    meta.map_id.0, meta.channel_id.0
                ));
            }
            let shard_id = self.shared.allocate_shard_id()?;
            let label = format!("app-map-{}-ch-{}", meta.map_id.0, meta.channel_id.0);
            let mut shard = BattleWorldShard::from_spec(shard_id, label, spec, app)?;
            if let Some(gate) = gate { shard.set_entry_gate(gate)?; }
            shard.set_worker_coalesce(true);
            shard.set_guard_config(self.shared.guard_config.clone());
            prepared.push((meta, shard_id, shard));
        }

        let mut edge = self.shared.edge.lock().map_err(|_| "edge lock")?;
        let mut backing = self
            .shared
            .world_map_backing_shards
            .lock()
            .map_err(|_| "map backing lock")?;
        let mut pool = self.shared.pool.lock().map_err(|_| "pool lock")?;

        // Validate the entire batch before publishing even the first new epoch.
        for (meta, _, _) in &prepared {
            let key = (meta.map_id, meta.channel_id);
            if !edge.accepts_map_epoch(key.0, key.1, meta.map_epoch) {
                return Err(format!("edge rejected world map shard ({}, {})", key.0.0, key.1.0));
            }
            if let Some(&old) = backing.get(&key) { pool.ensure_removable(old)?; }
        }
        let mut mounted_ids = Vec::with_capacity(prepared.len());
        let mut mounted_metas: Vec<((MapId, ChannelId), u64, u64)> =
            Vec::with_capacity(prepared.len());
        for (meta, shard_id, shard) in prepared {
            let key = (meta.map_id, meta.channel_id);
            let epoch = meta.map_epoch;
            if !edge.mount_world_map_shard(meta) {
                for (m_key, m_epoch, m_id) in mounted_metas {
                    let _ = edge.unmount_world_map_shard(m_key.0, m_key.1, m_epoch);
                    backing.remove(&m_key);
                    pool.remove_shard(m_id);
                }
                return Err(format!(
                    "edge rejected world map shard ({}, {})",
                    key.0.0, key.1.0
                ));
            }
            pool.insert_shard(Box::new(shard), 262_144)?;
            installs.forget(key);
            if let Some(old) = backing.insert(key, shard_id) {
                retired.extend(pool.remove_shard(old));
            }
            mounted_ids.push(shard_id);
            mounted_metas.push((key, epoch, shard_id));
        }
        Ok(mounted_ids)
    }

    /// Capture the installed generation of every local room, gateway and map.
    pub fn control_inventory(&self) -> Option<infinite_cluster::durable::Inventory> {
        let _change = self.shared.topology.lock().ok()?;
        let mut inventory = self.shared.edge.lock().ok()?.control_inventory()?;
        let maps = self.shared.world_map_backing_shards.lock().ok()?;
        let rooms = self.shared.room_handles.lock().ok()?;
        let gateways = self.shared.gateway_backing_shards.lock().ok()?;
        let pool = self.shared.pool.lock().ok()?;
        inventory.maps.retain(|key, _| maps.get(&(key.map, key.channel))
            .is_some_and(|id| !pool.failed(*id)));
        inventory.leases.retain(|lease, _| {
            rooms.get(&lease.0).map(|room| &room.shard_id).or_else(|| gateways.get(&lease.0))
                .is_none_or(|id| !pool.failed(*id))
        });
        // Bootstrap checks its own inventory before publication. A revoked
        // generation, however, can no longer attest a running installation.
        if self.world_stopping() || self.shared.world_fence.as_ref().is_some_and(|f| !f.valid()) {
            return None;
        }
        Some(inventory)
    }

    /// First error per quarantined generation. Reasons can contain application diagnostics.
    pub fn shard_failures(&self) -> Vec<crate::world_worker_pool::ShardFailure> {
        self.shared.pool.lock().expect("pool lock").failures()
    }

    /// Each scheduling group owns at least one of the configured workers.
    pub fn scheduling_group_count(&self) -> usize { self.shared.pool.len() }

    /// Zero-based group index. This lookup never waits for the shard to step.
    pub fn shard_group(&self, shard_id: u64) -> Option<usize> {
        self.shared.pool.location(shard_id)
    }

    /// Active groups without progress at the last host sample. Requires
    /// at least one group to keep sampling. No callback lock is acquired.
    pub fn stalled_scheduling_groups(&self) -> Vec<usize> {
        self.shared.assessment.stalled_groups()
    }

    pub fn mounted_world_map_count(&self) -> usize {
        self.shared
            .edge
            .lock()
            .map_or(0, |e| e.mounted_world_map_count())
    }

    pub fn world_map_shard_id(&self, map_id: MapId, channel_id: ChannelId) -> Option<u64> {
        self.shared
            .world_map_backing_shards
            .lock()
            .ok()?
            .get(&(map_id, channel_id))
            .copied()
    }

    pub fn with_world_map_shard_mut<R>(
        &self,
        map_id: MapId,
        channel_id: ChannelId,
        f: impl FnOnce(&mut BattleWorldShard) -> R,
    ) -> Option<R> {
        self.with_locked_world_map(map_id, channel_id, |shard| {
            // Only the final checkpoint may run on a drained quorum world.
            // A retry of Drain reuses its result and will not save new edits.
            if self.shared.world_fence.is_some() && self.world_stopping() { return None; }
            Some(f(shard))
        })?
    }

    pub(crate) fn capture_world_checkpoint(
        &self, map_id: MapId, channel_id: ChannelId,
    ) -> Option<Result<Option<Vec<u8>>, String>> {
        self.with_locked_world_map(map_id, channel_id, BattleWorldShard::world_checkpoint)
    }

    fn with_locked_world_map<R>(
        &self, map_id: MapId, channel_id: ChannelId,
        f: impl FnOnce(&mut BattleWorldShard) -> R,
    ) -> Option<R> {
        let shard_id = self.world_map_shard_id(map_id, channel_id)?;
        let pool = self.shared.pool.lock().ok()?;
        pool.with_shard_mut(shard_id, |s| {
            let bs = s.as_any_mut().downcast_mut::<BattleWorldShard>()?;
            // Recheck after waiting for both locks. During orderly shutdown
            // the still-authorized owner needs its final application capture.
            if self.shared.world_fence.as_ref().is_some_and(|f| !f.ready()) { return None; }
            Some(f(bs))
        })
        .flatten()
    }

    /// Drain the engine and confirm archive writes before the host flushes its game journal.
    pub async fn stop_and_drain(&self) -> Result<(), String> {
        self.flush_world_for_stop().await
    }

    pub fn subscribe_tick_samples(&self) -> tokio::sync::broadcast::Receiver<TickSample> {
        self.shared.tick_samples.get_or_init(|| tokio::sync::broadcast::channel(1024).0).subscribe()
    }

    /// Last completed five-second window, live WebSocket sessions and pending outbound packets.
    pub fn runtime_pressure(&self) -> (Option<TickPressure>, usize, usize) {
        let window = self.shared.tick_pressure.lock().expect("tick pressure")
            .iter().flatten().copied().reduce(|mut a, b| {
                a.window_ms = a.window_ms.max(b.window_ms);
                a.ticks = a.ticks.max(b.ticks);
                a.wall_ns = a.wall_ns.max(b.wall_ns);
                a.max_ns = a.max_ns.max(b.max_ns);
                a.shard_ns += b.shard_ns;
                a.errors += b.errors;
                a.over_budget += b.over_budget;
                for (sum, value) in a.battle_phase_ns.iter_mut().zip(b.battle_phase_ns) { *sum += value; }
                a
            });
        let clients = self.shared.live_clients.lock().expect("live clients");
        let pending = clients.values().map(|client| client.pkt_tx.max_capacity() - client.pkt_tx.capacity()).sum();
        (window, clients.len(), pending)
    }

    /// Return `(total_shards, dormant_shards, retained_memory_bytes_estimate)` across `MultiWorldWorkerPool`.
    pub fn pool_memory_and_dormancy_stats(&self) -> (usize, usize, usize) {
        let Ok(pool) = self.shared.pool.lock() else {
            return (0, 0, 0);
        };
        (
            pool.shard_count(),
            pool.dormant_shard_count(),
            pool.total_retained_memory_bytes_estimate(),
        )
    }

    /// Install a liquid gateway lease backed by a custom production `WorldShardSpec` + `BattleApplication`!
    pub fn install_application_gateway_lease(
        &self,
        lease_wire: WorkloadLeaseWire,
        spec: crate::world_worker_pool::WorldShardSpec,
        application: Box<dyn crate::battle_application::BattleApplication>,
        now_ms: u64,
    ) -> Result<u64, String> {
        const CUSTOM_APP_GATEWAY_TAG: &str = "__custom_application__";
        if !lease_wire.migratable {
            return Err("gateway lease must have migratable=true".into());
        }
        let _change = self.shared.topology.lock().map_err(|_| "topology lock")?;
        let mut edge = self.shared.edge.lock().map_err(|_| "edge lock")?;
        let id = lease_wire.lease_id;
        if edge.lease_is_replay(lease_wire, Some(CUSTOM_APP_GATEWAY_TAG))? {
            return self
                .shared
                .gateway_backing_shards
                .lock()
                .map_err(|_| "gateway backing lock")?
                .get(&id)
                .copied()
                .ok_or_else(|| "missing application gateway shard".into());
        }
        let shard_id = self.shared.allocate_shard_id()?;
        let mut shard = BattleWorldShard::from_spec(
            shard_id,
            format!("app-gw-{id}"),
            spec,
            application,
        )?;
        shard.set_worker_coalesce(true);
        let mut backing = self.shared.gateway_backing_shards.lock().map_err(|_| "gateway backing lock")?;
        let mut pool = self.shared.pool.lock().map_err(|_| "pool lock")?;
        pool.insert_shard(Box::new(shard), 262_144)?;
        if let Some(old) = backing.insert(id, shard_id) {
            pool.remove_shard(old);
        }
        let old_sessions = edge.gateway_session_ids(LeaseId(id));
        edge.install_prepared_lease(lease_wire, Some(CUSTOM_APP_GATEWAY_TAG), now_ms);
        let mut controls = self.shared.gateway_controls.lock().expect("gateway controls");
        for session in old_sessions {
            controls.remove(&session);
        }
        Ok(shard_id)
    }

    /// Retire only the specified map generation, even if an earlier handover retries late.
    pub fn unmount_open_world_pack_shard(&self, map: MapId, channel: ChannelId, epoch: u64) -> bool {
        // Check and detach under the same locks as attachment and replacement.
        let _retired;
        let mut installs = self.shared.map_installation.lock().expect("map installation lock");
        let _change = self.shared.topology.lock().expect("topology lock");
        let mut edge = self.shared.edge.lock().expect("edge lock");
        let mut backing = self.shared.world_map_backing_shards.lock().expect("map backing lock");
        let Some(&id) = backing.get(&(map, channel)) else { return false };
        let mut pool = self.shared.pool.lock().expect("pool lock");
        if pool.ensure_removable(id).is_err() { return false; }
        if edge.unmount_world_map_shard(map, channel, epoch).is_none() { return false; }
        installs.forget((map, channel));
        backing.remove(&(map, channel));
        _retired = pool.remove_shard(id);
        true
    }

    pub fn room_snapshot(&self, lease_id: u64) -> Option<PackMatchSnapshot> {
        self.shared
            .room_handles
            .lock()
            .ok()?
            .get(&lease_id)
            .map(|room| room.handle.snapshot())
    }

    /// Live-migrate a liquid gateway slice (`lease_id`) to `target_node` (`target_ws_endpoint`),
    /// pushing signed `NC01` `GatewayRedirectWire` frames directly over all affected clients' active WebSockets!
    pub fn migrate_gateway_lease(
        &self,
        lease_id: LeaseId,
        target_node: NodeId,
        new_lease_epoch: u64,
        target_ws_endpoint: &str,
        grace_deadline_ms: u32,
        now_ms: u64,
    ) -> usize {
        let _change=self.shared.topology.lock().expect("topology lock");
        let directives = {
            let Ok(mut edge) = self.shared.edge.lock() else {
                return 0;
            };
            edge.migrate_out_gateway_lease(
                lease_id,
                target_node,
                new_lease_epoch,
                target_ws_endpoint,
                grace_deadline_ms,
                now_ms,
            )
        };
        self.shared.migration_pending.store(true,Ordering::Release);
        let controls=self.shared.gateway_controls.lock().expect("gateway controls");
        let mut pushed=0;
        for dir in directives{
            if let Some(tx)=controls.get(&dir.session_id){
                if let Ok(raw)=dir.wire.encode(){if tx.send(Some(raw)).is_ok(){pushed+=1;}}
            }
        }
        pushed
    }

    /// Push a signed `NC01` `MapCutoverRedirectWire` (either direct dedicated map cutover or
    /// sibling VPC Overflow Relay bandwidth borrowing) over a connected player's live WebSocket!
    pub fn push_map_cutover_redirect(
        &self,
        account_id: u64,
        transfer_lease_id: u64,
        route: &MapEntryRoute,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Option<MapCutoverRedirectWire> {
        self.push_scoped_map_cutover(ShardAccount::Local(account_id), transfer_lease_id, route, now_ms, ttl_ms)
    }

    pub fn push_scoped_map_cutover(&self, identity: ShardAccount, transfer_lease_id: u64,
        route: &MapEntryRoute, now_ms: u64, ttl_ms: u64) -> Option<MapCutoverRedirectWire> {
        let _change = self.shared.topology.lock().ok()?;
        let local = self.shared.node_id;
        if !self.shared.can_route_players() || ttl_ms == 0
            || now_ms.saturating_add(ttl_ms) <= self.shared.now_ms()
            || route.ws_endpoint.trim().is_empty()
            || route.ws_endpoint.len() > infinite_protocol::cluster::MAX_REDIRECT_ENDPOINT_BYTES
        {
            return None;
        }
        let edge = self.shared.edge.lock().ok()?;
        if (route.authority_node == local || route.ingress_gateway_node == local)
            && (self.in_maintenance() || edge.lifecycle() != NodeLifecycle::Active)
        {
            return None;
        }
        let target = if route.authority_node == local {
            let id = self.world_map_shard_id(route.map_id, route.channel_id)?;
            if edge.world_map_epoch(route.map_id, route.channel_id) != Some(route.map_epoch) {
                return None;
            }
            Some(id)
        } else {
            None
        };
        let (pkt_tx, guest, local_shard, order) = {
            let clients = self.shared.live_clients.lock().ok()?;
            let link = clients.get(&identity)?;
            if link._cutover_hold.is_some() {
                return None;
            }
            let guest = match identity {
                ShardAccount::Local(_) => None,
                ShardAccount::Guest(id) => Some((id.home_realm.0, link.guest_stats?)),
            };
            (link.pkt_tx.clone(), guest, link.local_shard, link.order)
        };

        // Reserve the bounded writer and finish encoding before changing the source.
        // A full/closed queue or invalid route must leave the same session retryable.
        let permit = pkt_tx.try_reserve().ok()?;
        let base_now_unix = self.shared.start_unix_ms.saturating_add(now_ms);
        let desired_exp = base_now_unix.saturating_add(ttl_ms);
        let unique_exp = self
            .shared
            .last_redirect_expires_ms
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |prev| {
                Some(desired_exp.max(prev.saturating_add(1)))
            })
            .map(|prev| desired_exp.max(prev.saturating_add(1)))
            .unwrap_or(desired_exp);
        let effective_ttl = unique_exp.saturating_sub(base_now_unix);
        let wire = edge.issue_scoped_map_redirect(
            identity.account_id(), guest, transfer_lease_id, route, base_now_unix, effective_ttl,
        );
        drop(edge);
        let raw = wire.encode().ok()?;

        // A newer login may already own the shard while its welcome is still being
        // written. Validate the exact controller under the same lock as retirement.
        // Keep the registry unlocked across application session_closed callbacks.
        let mut hold = None;
        let pool = self.shared.pool.lock().ok()?;
        if let Some(id) = target {
            let available = pool.with_shard_mut(id, |s| {
                s.as_any_mut().downcast_mut::<BattleWorldShard>()
                    .is_some_and(|shard| shard.can_receive_cutover(identity))
            })?;
            if !available { return None; }
        }
        if let Some((shard_id, id, epoch)) = local_shard {
            pool.with_shard_mut(shard_id, |s| {
                let shard = s.as_any_mut().downcast_mut::<BattleWorldShard>()?;
                let account = shard.session_account(ControlToken { id, epoch })?;
                if target != Some(shard_id) {
                    let current = self.shared.live_clients.lock().ok()?.get(&identity)?.order;
                    if current != order || pkt_tx.is_closed() || !self.shared.can_route_players() {
                        return None;
                    }
                    hold = Some(shard.retire_player_for_cutover(account).ok()??);
                }
                Some(())
            })??;
        }

        drop(pool);
        let mut clients = self.shared.live_clients.lock().ok()?;
        let link = clients.get_mut(&identity)?;
        if link.order != order || !link.pkt_tx.same_channel(&pkt_tx) || !self.shared.can_route_players() {
            return None;
        }
        if let Some(lifetime) = hold {
            // Let the transport flush the redirect before it closes or is superseded.
            link.local_shard = None;
            link._cutover_hold = Some(lifetime);
        }
        permit.send(raw);
        Some(wire)
    }

    /// Bound active and unacknowledged match rooms together, without evicting existing work.
    pub fn set_settlement_room_limit(&self, limit: NonZeroUsize) {
        self.shared.edge.lock().expect("edge lock").set_settlement_room_limit(limit);
    }

    pub fn settlement_backlog(&self) -> SettlementBacklog {
        self.shared.edge.lock().expect("edge lock").settlement_backlog()
    }

    /// Apply a smooth scale-in `DrainDirectiveWire`.
    pub fn apply_drain_directive(&self, directive: DrainDirectiveWire) -> bool {
        self.shared
            .edge
            .lock()
            .map_or(false, |mut e| e.apply_drain_directive(directive))
    }

    pub fn lifecycle(&self) -> NodeLifecycle {
        self.shared
            .edge
            .lock()
            .map_or(NodeLifecycle::ReadyToTerminate, |e| e.lifecycle())
    }

    /// Complete or replay a room. Use the fallible variant to distinguish I/O
    /// failures from a stale epoch or missing signing peer.
    pub fn complete_federated_room(
        &self,
        lease_id: LeaseId,
        expected_epoch: u64,
        now_ms: u64,
    ) -> Option<Vec<FederatedAttestationWire>> {
        self.try_complete_federated_room(lease_id, expected_epoch, now_ms)
            .ok()
            .flatten()
    }

    /// Blocking control operation. A result is released only after the outbox
    /// commits. Pending rooms retain their original scores, IDs and signing state.
    pub fn try_complete_federated_room(
        &self,
        lease_id: LeaseId,
        expected_epoch: u64,
        now_ms: u64,
    ) -> Result<Option<Vec<FederatedAttestationWire>>, OutboxError> {
        let mut writer = self
            .settlement_writer
            .lock()
            .map_err(|_| OutboxError::LockPoisoned)?;
        let (result, frozen) = {
            let _change = self
                .shared
                .topology
                .lock()
                .map_err(|_| OutboxError::LockPoisoned)?;
            let fed = self
                .shared
                .federation
                .read()
                .map_err(|_| OutboxError::LockPoisoned)?;
            let Some((peers, _)) = fed.as_ref() else {
                return Ok(None);
            };
            let mut edge = self
                .shared
                .edge
                .lock()
                .map_err(|_| OutboxError::LockPoisoned)?;
            let mut rooms = self
                .shared
                .room_handles
                .lock()
                .map_err(|_| OutboxError::LockPoisoned)?;
            let mut pool = self
                .shared
                .pool
                .lock()
                .map_err(|_| OutboxError::LockPoisoned)?;
            let first = writer.next;
            let snap = if edge.has_settlement(lease_id, expected_epoch) {
                None
            } else {
                let Some(room) = rooms
                    .get(&lease_id.0)
                    .filter(|room| room.epoch == expected_epoch)
                else {
                    return Ok(None);
                };
                let Some(count) = edge.federated_settlement_size(lease_id, expected_epoch) else {
                    return Ok(None);
                };
                if writer.outbox.is_some() && count > MAX_GUESTS {
                    return Err(OutboxError::RoomTooLarge);
                }
                let next = first
                    .checked_add(count as u64)
                    .ok_or(OutboxError::SequenceExhausted)?;
                if writer.outbox.is_some() && first >> 32 != next >> 32 {
                    return Err(OutboxError::SequenceExhausted);
                }
                writer.next = next;
                Some(room.handle.snapshot())
            };
            let result = edge.complete_federated_match_attestations(
                peers,
                lease_id,
                expected_epoch,
                first,
                now_ms,
                |_| {
                    let s = snap.as_ref().expect("only live rooms calculate scores");
                    if s.outcome == PackMatchOutcome::Victory {
                        (
                            1,
                            s.current_wave.max(1),
                            150u32.saturating_add(s.creeps_slain.saturating_mul(5)),
                            25,
                        )
                    } else {
                        (
                            2,
                            s.current_wave,
                            40u32.saturating_add(s.creeps_slain.saturating_mul(2)),
                            -10,
                        )
                    }
                },
            );
            let Some(room) = edge
                .settlements
                .get(&lease_id)
                .filter(|s| s.epoch == expected_epoch)
            else {
                return Ok(None);
            };
            if snap.is_some() {
                let retired = rooms.remove(&lease_id.0).expect("matched room generation");
                pool.remove_shard(retired.shard_id);
            }
            (result, writer.outbox.as_ref().map(|_| room.clone()))
        };
        // No topology, federation, edge, room or worker locks across an fsync.
        let next = writer.next;
        if let (Some(outbox), Some(room)) = (&mut writer.outbox, frozen) {
            outbox.persist(lease_id, &room, next)?;
        }
        Ok(result)
    }

    /// Includes partially signed rooms. Retry each generation after peer setup.
    pub fn pending_federated_settlements(&self) -> Result<Vec<(LeaseId, u64)>, OutboxError> {
        let edge = self
            .shared
            .edge
            .lock()
            .map_err(|_| OutboxError::LockPoisoned)?;
        Ok(edge
            .settlements
            .iter()
            .map(|(&id, room)| (id, room.epoch))
            .collect())
    }

    /// Retry a snapshot of the backlog, skipping unavailable peers. The
    /// callback runs without server locks and must return true only for a
    /// whole room whose home credits have all been durably confirmed.
    pub fn replay_federated_settlements(
        &self,
        mut deliver: impl FnMut(LeaseId, u64, &[FederatedAttestationWire]) -> bool,
    ) -> Result<usize, OutboxError> {
        let mut confirmed = 0;
        for (id, epoch) in self.pending_federated_settlements()? {
            if let Some(receipts) = self.try_complete_federated_room(id, epoch, self.now_ms())? {
                if deliver(id, epoch, &receipts)
                    && self.try_acknowledge_federated_settlement(id, epoch)?
                {
                    confirmed += 1;
                }
            }
        }
        Ok(confirmed)
    }

    pub fn acknowledge_federated_settlement(&self, id: LeaseId, epoch: u64) -> bool {
        self.try_acknowledge_federated_settlement(id, epoch)
            .unwrap_or(false)
    }

    /// Call only after every home realm has confirmed its durable credit.
    pub fn try_acknowledge_federated_settlement(
        &self,
        id: LeaseId,
        epoch: u64,
    ) -> Result<bool, OutboxError> {
        let mut writer = self
            .settlement_writer
            .lock()
            .map_err(|_| OutboxError::LockPoisoned)?;
        if let Some(outbox) = &mut writer.outbox {
            let frozen = self
                .shared
                .edge
                .lock()
                .map_err(|_| OutboxError::LockPoisoned)?
                .settlements
                .get(&id)
                .filter(|room| room.epoch == epoch)
                .cloned();
            let Some(room) = frozen else {
                return Ok(false);
            };
            if !outbox.acknowledge(id, &room)? {
                return Ok(false);
            }
        }
        let mut edge = self
            .shared
            .edge
            .lock()
            .map_err(|_| OutboxError::LockPoisoned)?;
        Ok(edge.acknowledge_federated_settlement(id, epoch))
    }

    /// Permanently fence a director-retired prefix. On I/O error the live
    /// fence stays in place. Retry the same watermark after recovery.
    pub fn retire_lease_history_through(&self, last: LeaseId) -> Result<bool, OutboxError> {
        let mut writer = self
            .settlement_writer
            .lock()
            .map_err(|_| OutboxError::LockPoisoned)?;
        if !self
            .shared
            .edge
            .lock()
            .map_err(|_| OutboxError::LockPoisoned)?
            .retire_lease_history_through(last)
        {
            return Ok(false);
        }
        if let Some(outbox) = &mut writer.outbox {
            outbox.compact(last)?;
        }
        Ok(true)
    }

    /// Complete a local/cluster RPG room (`lease_id`), retiring its worker-pool shard and signing
    /// an idempotent `MatchSettlementReceipt`.
    pub fn complete_local_room(
        &self,
        lease_id: LeaseId,
        expected_epoch: u64,
        now_ms: u64,
        rewards: Vec<PlayerSettlementReward>,
    ) -> Option<MatchSettlementReceipt> {
        let _change=self.shared.topology.lock().ok()?;
        let mut edge = self.shared.edge.lock().ok()?;
        let mut rooms = self.shared.room_handles.lock().ok()?;
        let mut pool = self.shared.pool.lock().ok()?;
        let receipt = edge.complete_match_room(lease_id, expected_epoch, now_ms, rewards)?;
        if rooms.get(&lease_id.0).is_some_and(|room| room.epoch == expected_epoch) {
            let room = rooms.remove(&lease_id.0).expect("matched room generation");
            pool.remove_shard(room.shard_id);
        }
        Some(receipt)
    }

    pub fn acknowledge_local_settlement(&self, lease_id: LeaseId, epoch: u64) -> bool {
        self.shared.edge.lock().is_ok_and(|mut edge| edge.acknowledge_local_settlement(lease_id, epoch))
    }

    /// Switches due to sustained excess datagram latency, and successful
    /// returns after any fallback. Counters are cumulative across sessions.
    #[cfg(feature = "webtransport")]
    pub fn motion_path_changes(&self) -> (u64, u64) {
        (self.shared.motion_slow_switches.load(Ordering::Relaxed),
         self.shared.motion_recoveries.load(Ordering::Relaxed))
    }

    /// Number of motion batches moved to a QUIC stream due to datagram feedback.
    #[cfg(feature = "webtransport")]
    pub fn motion_stream_fallbacks(&self) -> u64 {
        self.shared.motion_stream_fallbacks.load(Ordering::Relaxed)
    }

    /// Enabled by default for negotiated sessions. Disable for a downstream
    /// intermediary that parses ITB2 without supporting packed records.
    /// Explicit worker-side packing remains under the application's control.
    pub fn set_adaptive_packing(&self, enabled: bool) {
        self.shared.packing.set_enabled(enabled);
    }

    /// Current CPU ceiling, including recovery holds. Actual packing still
    /// requires a negotiated peer, automatic packing and network pressure.
    pub fn packing_effort(&self) -> PackingEffort {
        self.shared.packing.effort()
    }

    pub fn packing_stats(&self) -> PackingStats {
        self.shared.packing.stats()
    }

    /// Cumulative v2 subset of packing_stats().negotiated_sessions.
    /// Includes reconnects. This does not count live peers or packed batches.
    pub fn packing_v2_sessions(&self) -> u64 {
        self.shared.packing.v2_sessions()
    }

    /// Current public admission budget and observed queue pressure across WS and WT.
    pub fn admission_stats(&self) -> AdmissionStats {
        self.shared.admission.stats(&self.shared)
    }

    /// Last 512 sampled waits from authoritative enqueue to shard validation.
    pub fn combat_queue_stats(&self) -> CombatQueueStats {
        self.shared.combat_queue.snapshot()
    }

    /// New connections before authentication, shared by HTTP, WS and WT.
    pub fn ingress_stats(&self) -> IngressStats {
        self.shared.ingress.stats()
    }

    pub(crate) fn idle_after_pause(&self)->bool {
        self.in_maintenance() && self.shared.admitting.load(Ordering::Acquire)==0 && self.online_sessions()==0
    }

    pub(crate) fn online_sessions(&self)->usize {
        self.shared.live_clients.lock().map(|c|c.len()).unwrap_or(usize::MAX)
    }

    pub(crate) fn in_maintenance(&self) -> bool {
        self.shared.admission.maintenance.load(Ordering::Acquire)
    }

    pub(crate) fn toggle_maintenance(&self, paused:bool) -> Result<(),u16> {
        // Serialize with final ticket validation, including queued connections.
        let _lock=self.shared.topology.lock().map_err(|_|503u16)?;
        self.shared.admission.maintenance.compare_exchange(!paused,paused,Ordering::AcqRel,Ordering::Acquire)
            .map(|_|()).map_err(|_|409)
    }

    pub(crate) fn owner_pacing(&self) -> u64 {
        self.shared.admission.remaining(self.now_ms()).div_ceil(1000)
    }

    pub(crate) fn set_owner_pacing(&self, enable: bool) -> bool {
        self.shared.admission.pace(self.now_ms(), enable)
    }

    pub(crate) fn owner_capacity(&self) -> (Option<crate::CapacityAssessment>, Option<crate::capacity::Planning>, usize) {
        let snapshot = self.shared.assessment.snapshot(self.now_ms());
        (snapshot.map(|v| v.0.estimate), snapshot.and_then(|v| v.1), self.shared.connections.available_permits())
    }

    pub(crate) fn owner_switches(&self) -> [bool; 3] {
        [self.shared.bandwidth.logging(), self.shared.assessment.logging(), self.packing_stats().automatic]
    }

    pub(crate) fn machine_load(&self)->crate::machine::Status { self.shared.machine.machine.status() }

    pub(crate) fn entry_json(&self)->String {
        self.shared.recovery.as_ref().map_or_else(||"null".into(),|g|g.entry_json())
    }

    pub(crate) fn recovery_load(&self) -> (crate::EgressHealth,bool) {
        // Don't feed the temporary thinning of motion back into admission.
        (self.shared.egress_health.lock().expect("egress health").measured,
            self.shared.connections.available_permits()==0)
    }

    /// Node policy for optional motion detail, before per-shard CPU protection.
    pub fn motion_quality(&self) -> crate::MotionQuality {
        self.shared.egress_health.lock().expect("egress health").quality
    }

    pub fn egress_health(&self) -> crate::EgressHealth {
        self.shared.egress_health.lock().expect("egress health").effective
    }

    /// Updated every sampling window even during capacity report warmup.
    pub fn storage_health(&self) -> crate::StorageHealth {
        self.shared.assessment.storage.health()
    }

    /// Five recent measurement windows. No heartbeat polling is required.
    pub fn capacity_assessment(&self) -> Option<crate::CapacityAssessment> {
        self.shared.assessment.latest(self.now_ms())
    }

    /// Same estimate plus recent primary-turn stalls and shard peaks.
    pub fn capacity_report(&self) -> Option<crate::CapacityReport> {
        self.shared.assessment.report(self.now_ms())
    }

    /// Capacity transitions are logged independently from bandwidth incidents.
    pub fn set_capacity_logging(&self, enabled: bool) {
        self.shared.assessment.set_logging(enabled);
    }

    /// Sums cumulative group counters. Lateness and duration are interval
    /// maxima. Pressure is set if any group's pacer reports pressure.
    pub fn tick_health(&self) -> crate::TickHealth {
        self.shared.tick_health.lock().expect("tick health").current
    }

    pub(crate) fn take_log_peaks(&self) -> (crate::TickHealth, crate::StorageHealth) {
        let tick = self.shared.tick_health.lock().expect("tick health").take_peaks();
        (tick, self.shared.assessment.storage.take_log_peaks())
    }

    /// Preserve measured usage. Temporarily reserve the full node during sustained stalls.
    pub fn sample_heartbeat(&self, now_ms: u64) -> EdgeHeartbeatWire {
        self.shared.flush_telemetry_deltas(now_ms);
        let health = self.tick_health();
        let mut edge = self.shared.edge.lock().expect("edge lock");
        let mut hb = edge.build_heartbeat(now_ms);
        let cap = edge.capacity();
        let storage = self.storage_health().reservation(cap.safe_cpu_ceiling_mcpu(), cap.total_cpu_millicores);
        hb.reserved_cpu_millicores = hb.reserved_cpu_millicores.max(storage);
        if self.egress_health().saturated {
            hb.reserved_egress_kbps = hb.reserved_egress_kbps.max(edge.capacity().total_egress_kbps);
        }
        if health.under_pressure || self.capacity_report().is_some_and(|r| r.diagnostics.recurring_stalls()) {
            hb.reserved_cpu_millicores = hb.reserved_cpu_millicores.max(edge.capacity().total_cpu_millicores);
        }
        hb
    }
}

impl MultiRoomEdgeServer {
    // Also used when a revoked world still has outstanding management
    // references. Stop listeners without running any application save hooks.
    pub(crate) fn request_stop(&self) {
        self.shared.stopping.send_replace(true);
        for t in &self.tick_tasks { t.thread().unpark(); }
        #[cfg(feature = "webtransport")]
        if let Some(ep) = self.wt_quinn_endpoint.lock().expect("endpoint lock").take() {
            ep.close(0u32.into(), b"shutdown");
        }
    }
}

impl Drop for MultiRoomEdgeServer {
    fn drop(&mut self) {
        self.request_stop();
        // The last shared owner drops the pool and stops helpers. Never block
        // a socket executor waiting for a slow simulation during implicit drop.
    }
}

enum AdmittedEdgeSession {
    ShardPlayer {
        identity: ShardAccount,
        shard_id: u64,
        join: ShardJoinInfo,
        handshake_nonce: [u8; 16],
    },
    VpcRelayCandidate {
        identity: ShardAccount,
        resume: ClientRedirectResumeWire,
        handshake_nonce: [u8; 16],
    },
    PureGatewayTunnel {
        identity: ShardAccount,
        guest_stats: Option<NormalizedGuestStats>,
        handshake_nonce: [u8; 16],
    },
}

enum InboundRoute {
    LocalShard {
        shard_id: u64,
        token: ControlToken,
        inbound_tx: combat_queue::Inbox,
    },
    VpcTrunk {
        trunk: VpcTrunkClientHandle,
        tunnel_id: u64,
    },
    None,
}

async fn handle_edge_tcp_connection(
    stream: TcpStream,
    peer_addr: SocketAddr,
    shared: Arc<EdgeDaemonShared>,
    permit: tokio::sync::OwnedSemaphorePermit,
    pending: ingress::Pending,
) -> Result<(), &'static str> {
    let opt_http = shared
        .http_handler
        .read()
        .ok()
        .and_then(|slot| slot.clone());
    if let Some(handler) = opt_http {
        let mut stop = shared.stopping.subscribe();
        let is_ws = crate::edge_http::peek_is_websocket_upgrade(&stream, &mut stop).await?;
        if !is_ws {
            let (rx, _) = crate::edge_http::serve_http_connection(
                stream,
                peer_addr,
                handler,
                shared.http_max_body_bytes,
                stop,
                crate::edge_http::Traffic::Game(&shared.machine, &shared.bytes_sent_total),
            )
            .await;
            shared.bytes_rcvd_delta.fetch_add(rx, Ordering::Relaxed);
            return Ok(());
        }
    }
    let _connection = if shared.recovery.is_some() {
        let session = shared.connections.clone().try_acquire_owned().map_err(|_| {
            shared.ingress.full();
            "edge full"
        })?;
        drop(permit);
        session
    } else { permit };
    handle_edge_ws_connection(stream, peer_addr, shared, pending).await
}

async fn handle_edge_ws_connection(
    stream: TcpStream,
    peer_addr: SocketAddr,
    shared: Arc<EdgeDaemonShared>,
    pending: ingress::Pending,
) -> Result<(), &'static str> {
    let _ = stream.set_nodelay(true);
    let allowed_origins = shared.allowed_origins.clone();
    let mut player = peer_addr;
    let verify = |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
        if let Some(policy) = &shared.client_address {
            let forwarded = req.headers().get_all(policy.header());
            player = policy.resolve(peer_addr, &mut forwarded.iter().map(|v| v.to_str().unwrap_or("")))
                .ok_or_else(|| tokio_tungstenite::tungstenite::http::Response::builder()
                    .status(400).body(Some("invalid client address".into())).unwrap())?;
        }
        let path = req.uri().path();
        if path != "/"
            && path != "/ws"
            && path != "/edge"
            && path != "/session"
            && path != "/game"
            && !path.starts_with("/ws/")
        {
            return Err(tokio_tungstenite::tungstenite::http::Response::builder()
                .status(404)
                .body(Some("unknown edge path".into()))
                .unwrap());
        }
        if let Some(origins) = allowed_origins.as_ref() {
            let supplied = req.headers().get("origin").and_then(|h| h.to_str().ok());
            if !supplied.is_some_and(|o| origins.iter().any(|allowed| allowed == o)) {
                return Err(tokio_tungstenite::tungstenite::http::Response::builder()
                    .status(403)
                    .body(Some("origin denied".into()))
                    .unwrap());
            }
        }
        Ok(resp)
    };
    let ws_cfg = WebSocketConfig::default()
        .read_buffer_size(4096)
        .write_buffer_size(0)
        .max_write_buffer_size(MAX_COMBAT_SYNC_PACKET_BYTES.max(MAX_COMPONENT_PACKET_BYTES) * 2)
        .max_message_size(Some(2048))
        .max_frame_size(Some(2048));

    let mut stop = shared.stopping.subscribe();
    let mut ws = until_shutdown(&mut stop, timeout(
        WS_HANDSHAKE_TIMEOUT,
        accept_hdr_async_with_config(stream, verify, Some(ws_cfg)),
    )).await?
    .map_err(|_| "handshake timeout")?
    .map_err(|_| "handshake failed")?;

    let Message::Binary(hello_bytes) = until_shutdown(&mut stop, timeout(WS_HANDSHAKE_TIMEOUT, ws.next())).await?
        .map_err(|_| "hello timeout")?
        .ok_or("hello closed")?
        .map_err(|_| "hello io")?
    else {
        return Err("expected binary admission frame");
    };
    shared
        .bytes_rcvd_delta
        .fetch_add(hello_bytes.len() as u64, Ordering::Relaxed);

    let (pkt_tx, mut pkt_rx) = mpsc::channel::<Vec<u8>>(128);

    let ingress_order = shared.allocate_session_order()?;
    let (control_tx,mut control_rx)=tokio::sync::watch::channel(None);
    let mut gateway = GatewayConnection {shared: &shared, slot: None, seat: None, control:Some(control_tx)};
    let registering=Registering::new(&shared.admitting);
    let admitted = match admit_from(&mut gateway, &shared, &hello_bytes, pkt_tx.clone(), false, player.ip(), ingress_order).await {
        Ok(s) => s,
        Err(err) => {
            drop(gateway);
            pending.denied(&err);
            let busy=shared.recovery.is_some() && matches!(err,EdgeAdmissionError::NodeNotAcceptingNewWorkloads);
            let _ = timeout(
                WS_SEND_TIMEOUT,
                ws.send(Message::Close(Some(CloseFrame {
                    code: if busy { 1013.into() } else { 1008.into() },
                    reason: "edge admission denied".into(),
                }))),
            )
            .await;
            return Err("admission denied");
        }
    };
    let source_key = pending.admitted();

    let mut startup = crate::quorum::world::reconnect::StartBytes::default();
    let mut packing = packing::Session::default();
    let (route_lifetime, mut route_closed) = oneshot::channel();
    let (pub_acc, guest_stats, mut session_guard, inbound_route) = match admitted {
        AdmittedEdgeSession::ShardPlayer {
            identity,
            shard_id,
            join,
            handshake_nonce,
        } => {
            route_closed = join.transport_closed;
            let internal_account_id = join.internal_account_id;
            let mut guard = match SessionGuardContext::from_shard_handshake(
                shared.guard_config.as_ref(),
                identity,
                &handshake_nonce,
            ) {
                Ok(g) => g,
                Err(_) => {
                    shared.detach_from_shard(shard_id, internal_account_id, join.session_epoch).await;
                    return Err("guard admission rejected");
                }
            };
            packing.bind(&join.welcome);
            let sealed_welcome = match guard.prepare_welcome(
                join.session_epoch,
                join.map_hash,
                join.owner_pos,
                join.welcome,
                shared.now_ms(),
            ) {
                Ok(w) => w,
                Err(_) => {
                    shared.detach_from_shard(shard_id, internal_account_id, join.session_epoch).await;
                    return Err("welcome guard seal");
                }
            };
            let w_len = sealed_welcome.len() as u64;
            if !matches!(timeout(WS_SEND_TIMEOUT, ws.send(Message::Binary(sealed_welcome.into()))).await, Ok(Ok(())))
            {
                shared.detach_from_shard(shard_id, internal_account_id, join.session_epoch).await;
                return Err("welcome send io");
            }
            if let Some(seat) = gateway.seat.take() {
                let active = shared.edge.lock().expect("edge lock").finish_seat(seat, true);
                if !active {
                    shared.detach_from_shard(shard_id, internal_account_id, join.session_epoch).await;
                    return Err("room retired during admission");
                }
            }
            startup.record(shared.recovery.as_ref(),w_len);
            shared
                .bytes_sent_total
                .fetch_add(w_len, Ordering::Relaxed);
            (
                identity,
                join.guest_stats,
                guard,
                InboundRoute::LocalShard {
                    shard_id,
                    token: ControlToken { id: internal_account_id, epoch: join.session_epoch },
                    inbound_tx: join.inbound_tx,
                },
            )
        }
        AdmittedEdgeSession::VpcRelayCandidate {
            identity,
            resume,
            handshake_nonce,
        } => {
            let mut guard = SessionGuardContext::from_shard_handshake(
                shared.guard_config.as_ref(),
                identity,
                &handshake_nonce,
            )?;
            let trunk = until_shutdown(&mut stop, get_or_connect_vpc_trunk(&shared, NodeId(resume.authority_node_id))).await??;
            let (tunnel_id, session_epoch, map_hash, owner_pos, raw_welcome) = until_shutdown(&mut stop, trunk.open_player_tunnel(
                    identity,
                    resume,
                    RelayRoute { packets: pkt_tx.clone(), _lifetime: route_lifetime },
                )).await??;
            packing.bind(&raw_welcome);
            let sealed_welcome = match guard.prepare_welcome(
                session_epoch,
                map_hash,
                owner_pos,
                raw_welcome,
                shared.now_ms(),
            ) {
                Ok(w) => w,
                Err(_) => {
                    trunk.close_player_tunnel(tunnel_id, identity.account_id()).await;
                    return Err("relay welcome guard seal");
                }
            };
            let w_len = sealed_welcome.len() as u64;
            if !matches!(timeout(WS_SEND_TIMEOUT, ws.send(Message::Binary(sealed_welcome.into()))).await, Ok(Ok(())))
            {
                trunk.close_player_tunnel(tunnel_id, identity.account_id()).await;
                return Err("relay welcome send io");
            }
            startup.record(shared.recovery.as_ref(),w_len);
            shared
                .bytes_sent_total
                .fetch_add(w_len, Ordering::Relaxed);
            shared
                .active_relayed_sessions
                .fetch_add(1, Ordering::Relaxed);
            (
                identity,
                resume.guest_stats,
                guard,
                InboundRoute::VpcTrunk { trunk, tunnel_id },
            )
        }
        AdmittedEdgeSession::PureGatewayTunnel {
            identity,
            guest_stats,
            handshake_nonce,
        } => {
            let guard = SessionGuardContext::from_shard_handshake(
                shared.guard_config.as_ref(),
                identity,
                &handshake_nonce,
            )?;
            (identity, guest_stats, guard, InboundRoute::None)
        }
    };

    let (lifetime, mut superseded) = oneshot::channel();
    let (order, local_shard) = match &inbound_route {
        InboundRoute::LocalShard {
            shard_id, token, ..
        } => (token.epoch, Some((*shard_id, token.id, token.epoch))),
        _ => (ingress_order, None),
    };
    shared.register_live(pub_acc, LiveClientLink {
        order,
        local_shard,
        guest_stats,
        pkt_tx: pkt_tx.clone(),
        _lifetime: lifetime,
        _cutover_hold: None,
    });

    drop(registering);
    let owner_ack_deadline = tokio::time::Instant::now() + OWNER_ACK_TIMEOUT;
    let mut account_guard = match (&shared.account_inbound_policy, pub_acc) {
        (Some(policy), ShardAccount::Local(account)) => {
            let mut guard = policy.clone().connection(account);
            guard.authenticated_peer(player.ip());
            Some(guard)
        }
        _ => None,
    };
    let mut rate_limiter = shared
        .inbound_rate_limit
        .map(|cfg| TokenBucketLimiter::new(cfg, Instant::now()));
    #[cfg(feature = "webtransport")]
    let mut assist = assist::Session::default();
    let account_close = || Message::Close(Some(CloseFrame {
        code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Policy,
        reason: "request rate exceeded".into(),
    }));
    let mut outbox = crate::edge_outbox::EdgeOutbox::default();

    use crate::quorum::world::reconnect::End;
    let end = loop {
        if *stop.borrow() {
            break End::Shutdown;
        }
        tokio::select! {
            _ = wait_shutdown(&mut stop) => break End::Shutdown,
            _ = tokio::time::sleep_until(owner_ack_deadline),
                if !matches!(&inbound_route, InboundRoute::None) && session_guard.requires_owner_ack() =>
            {
                session_guard.emit_owner_ack_timeout(shared.now_ms());
                let _ = timeout(WS_SEND_TIMEOUT, ws.close(None)).await;
                break End::Timeout;
            }
            changed = control_rx.changed(), if gateway.slot.is_some() => {
                if changed.is_err(){break End::Route;}
                let Some(raw)=control_rx.borrow_and_update().clone() else {break End::Route;};
                let Ok(packet)=shared.prepare_outbound(&mut session_guard,raw) else {break End::Other;};
                let len=packet.len() as u64;
                if !matches!(timeout(WS_SEND_TIMEOUT,ws.send(Message::Binary(packet.into()))).await,Ok(Ok(()))){break End::Send;}
                shared.bytes_sent_total.fetch_add(len,Ordering::Relaxed);
                shared.ws_excess.fetch_add(crate::egress::ws_excess(len), Ordering::Relaxed);
            }
            replaced = &mut superseded => {
                if replaced.is_ok(){
                    let close=CloseFrame {
                        code:tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Policy,
                        reason:"account signed in elsewhere".into(),
                    };
                    let _=timeout(WS_SEND_TIMEOUT,ws.close(Some(close))).await;
                }
                break End::Replaced;
            }
            route_result = &mut route_closed, if !matches!(&inbound_route, InboundRoute::None) => {
                while let Some(pending_pkt) = outbox.drain_one(&mut pkt_rx) {
                    if let Ok(sealed) = shared.prepare_outbound(&mut session_guard, pending_pkt) {
                        let out_len = sealed.len() as u64;
                        if matches!(timeout(WS_SEND_TIMEOUT, ws.send(Message::Binary(sealed.into()))).await, Ok(Ok(()))) {
                            shared.bytes_sent_total.fetch_add(out_len, Ordering::Relaxed);
                            shared.ws_excess.fetch_add(crate::egress::ws_excess(out_len), Ordering::Relaxed);
                        } else {
                            break;
                        }
                    }
                }
                let reason = route_result.ok().map(|application| match application {
                    Some(close) => CloseFrame { code: close.code.into(), reason: close.reason.into() },
                    None => CloseFrame {
                        code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Policy,
                        reason: "account signed in elsewhere".into(),
                    },
                });
                let _ = timeout(WS_SEND_TIMEOUT, ws.close(reason)).await;
                break End::Route;
            }
            maybe_out = outbox.recv(&mut pkt_rx) => {
                let Some(Ok(wire_pkt)) = maybe_out else { break End::Queue };
                let now = shared.now_ms();
                if pkt_rx.len() >= 4 { packing.slow_path(now); }
                let pack = packing.plan(&shared.packing, now, &wire_pkt);
                let Ok(sealed_pkt) = shared.prepare_batch(&mut session_guard, wire_pkt, false, pack)
                else {
                    break End::Other;
                };
                let out_len = sealed_pkt.len() as u64;
                if !matches!(timeout(WS_SEND_TIMEOUT, ws.send(Message::Binary(sealed_pkt.into()))).await, Ok(Ok(())))
                {
                    break End::Send;
                }
                startup.record(shared.recovery.as_ref(),out_len);
                shared.bytes_sent_total.fetch_add(out_len, Ordering::Relaxed);
                shared.ws_excess.fetch_add(crate::egress::ws_excess(out_len), Ordering::Relaxed);
                let sent = shared.now_ms();
                if sent.saturating_sub(now) >= 50 { packing.slow_path(sent); }
            }
            auxiliary = async {
                #[cfg(feature = "webtransport")]
                { assist.next().await }
                #[cfg(not(feature = "webtransport"))]
                { std::future::pending::<Option<Vec<u8>>>().await }
            } => {
                #[cfg(not(feature = "webtransport"))]
                let _ = auxiliary;
                #[cfg(feature = "webtransport")]
                {
                    let Some(raw) = auxiliary else { assist.detach(); continue; };
                    shared.bytes_rcvd_delta.fetch_add(raw.len() as u64, Ordering::Relaxed);
                    if rate_limiter.as_mut().is_some_and(|limit| !limit.allow(raw.len(), Instant::now())) {
                        if let Some(guard) = &mut account_guard { guard.budget_exceeded(); }
                        assist.detach();
                        continue;
                    }
                    let Ok(InboundFrameOutcome::Forward(plain)) =
                        session_guard.open_inbound_datagram(&raw, shared.now_ms()) else {
                        assist.detach();
                        continue;
                    };
                    if let InboundRoute::LocalShard { shard_id, token, inbound_tx } = &inbound_route {
                        if assist.admit(token.epoch, plain, true, &mut account_guard, |pkt| {
                            shared.enqueue_input(*shard_id, *token, inbound_tx, pkt).is_ok()
                        }).is_err() {
                            let _ = timeout(WS_SEND_TIMEOUT, ws.send(account_close())).await;
                            break End::Policy;
                        }
                    }
                }
            }
            maybe_in = ws.next() => {
                if let Some(Ok(message)) = &maybe_in {
                    shared.bytes_rcvd_delta.fetch_add(message.len() as u64, Ordering::Relaxed);
                    if rate_limiter.as_mut().is_some_and(|limiter| !limiter.allow_ws(message, Instant::now())) {
                        if let Some(guard) = &mut account_guard { guard.budget_exceeded(); }
                        shared.ingress.rate_disconnect(source_key);
                        let _ = timeout(
                            WS_SEND_TIMEOUT,
                            ws.send(Message::Close(Some(CloseFrame {
                                code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Policy,
                                reason: "inbound rate limit exceeded".into(),
                            }))),
                        ).await;
                        break End::Policy;
                    }
                }
                match maybe_in {
                    Some(Ok(Message::Binary(bin))) => {
                        match session_guard.open_inbound(&bin, shared.now_ms()) {
                            Ok(InboundFrameOutcome::Forward(plain)) => {
                                if packing.consume(&plain, &shared.packing) { continue; }
                                #[cfg(feature = "webtransport")]
                                if let InboundRoute::LocalShard { shard_id, token, inbound_tx } = &inbound_route {
                                    if plain.starts_with(b"NB01\x02") {
                                        match assist.admit(token.epoch, plain, false, &mut account_guard, |pkt| {
                                            shared.enqueue_input(*shard_id, *token, inbound_tx, pkt).is_ok()
                                        }) {
                                            Ok(true) => continue,
                                            Ok(false) => break End::Queue,
                                            Err(()) => {
                                                let _ = timeout(WS_SEND_TIMEOUT, ws.send(account_close())).await;
                                                break End::Policy;
                                            }
                                        }
                                    }
                                }
                                if account_guard.as_mut().is_some_and(|guard| !guard.accept(&plain)) {
                                    let _ = timeout(WS_SEND_TIMEOUT, ws.send(account_close())).await;
                                    break End::Policy;
                                }
                                #[cfg(feature = "webtransport")]
                                if matches!(inbound_route, InboundRoute::LocalShard { .. })
                                    && !session_guard.requires_owner_ack()
                                    && assist.bind(&shared.assist_offers, &plain) { continue; }
                                // Microsecond-direct I/O `NM04::Ping -> Pong` fastpath: eliminates
                                // 50ms simulation-tick queueing jitter and `IVPC` trunk roundtrips!
                                if plain.starts_with(b"NM04") {
                                    if let Ok(infinite_protocol::wire::ClientFrame::Ping { sent_us }) =
                                        infinite_protocol::wire::decode(&plain)
                                    {
                                        let now_us = shared.start_instant.elapsed().as_micros() as u64;
                                        let raw_pong = infinite_protocol::wire::pong(sent_us, now_us);
                                        let Ok(pong) = session_guard.prepare_pong(raw_pong) else {
                                            break End::Other;
                                        };
                                        let out_len = pong.len() as u64;
                                        if !matches!(
                                            timeout(WS_SEND_TIMEOUT, ws.send(Message::Binary(pong.into()))).await,
                                            Ok(Ok(()))
                                        ) {
                                            break End::Send;
                                        }
                                        shared.bytes_sent_total.fetch_add(out_len, Ordering::Relaxed);
                                        shared.ws_excess.fetch_add(crate::egress::ws_excess(out_len), Ordering::Relaxed);
                                        continue;
                                    }
                                }
                                match &inbound_route {
                                    InboundRoute::LocalShard { shard_id, token, inbound_tx } => {
                                        let ok = shared.enqueue_input(*shard_id, *token, inbound_tx, plain).is_ok();
                                        if !ok { break End::Queue; }
                                    }
                                    InboundRoute::VpcTrunk { trunk, tunnel_id } => {
                                        if !trunk.send_client_to_authority(*tunnel_id, plain) { break End::Queue; }
                                    }
                                    InboundRoute::None => {}
                                }
                            }
                            Ok(InboundFrameOutcome::DroppedDecoyTrap) => {
                                // Phantom HoneypotDecoy aimbot trap triggered: dropped at the edge!
                            }
                            Err(_) => break End::Policy,
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        let _ = timeout(WS_SEND_TIMEOUT, ws.send(Message::Pong(p))).await;
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) => break End::Peer,
                    None | Some(Err(_)) => break End::Read,
                    _ => {}
                }
            }
        }
    };
    if let Some(gate)=&shared.recovery {
        let local=pub_acc.home_realm().is_none().then(||pub_acc.account_id());
        gate.finished(local,end);
    }

    if *stop.borrow() {
        let _ = timeout(WS_SEND_TIMEOUT, ws.close(None)).await;
    }
    if let Ok(mut live) = shared.live_clients.lock() {
        if live
            .get(&pub_acc)
            .is_some_and(|l| l.pkt_tx.same_channel(&pkt_tx))
        {
            live.remove(&pub_acc);
        }
    }
    match inbound_route {
        InboundRoute::LocalShard {
            shard_id,
            token,
            ..
        } => {
            shared.detach_from_shard(shard_id, token.id, token.epoch).await;
        }
        InboundRoute::VpcTrunk { trunk, tunnel_id } => {
            shared
                .active_relayed_sessions
                .fetch_sub(1, Ordering::Relaxed);
            trunk.close_player_tunnel(tunnel_id, pub_acc.account_id()).await;
        }
        InboundRoute::None => {}
    }
    Ok(())
}

#[cfg(feature = "webtransport")]
async fn handle_edge_wt_connection(
    incoming: quinn::Incoming,
    shared: Arc<EdgeDaemonShared>,
    pending: ingress::Pending,
) -> Result<(), &'static str> {
    use crate::webtransport_gateway::{
        SAFE_WT_DATAGRAM_PAYLOAD_BYTES, decode_h3_datagram, encode_h3_datagram,
        read_wt_bistream_frame, write_wt_bistream_frame,
    };
    use h3::quic::BidiStream as _;
    use h3_webtransport::server::{AcceptedBi, WebTransportSession};

    let mut stop = shared.stopping.subscribe();
    let quinn_conn = until_shutdown(&mut stop, timeout(WS_HANDSHAKE_TIMEOUT, incoming))
        .await?
        .map_err(|_| "wt quic handshake timeout")?
        .map_err(|_| "wt quic handshake failed")?;

    let mut builder = h3::server::builder();
    builder
        .enable_webtransport(true)
        .enable_extended_connect(true)
        .enable_datagram(true)
        .max_webtransport_sessions(4)
        .send_grease(false);

    let mut h3_conn = until_shutdown(
        &mut stop,
        timeout(
            WS_HANDSHAKE_TIMEOUT,
            builder.build::<_, bytes::Bytes>(h3_quinn::Connection::new(quinn_conn.clone())),
        ),
    )
    .await?
    .map_err(|_| "wt h3 settings timeout")?
    .map_err(|_| "wt h3 build failed")?;

    let resolver = until_shutdown(&mut stop, timeout(WS_HANDSHAKE_TIMEOUT, h3_conn.accept()))
        .await?
        .map_err(|_| "wt connect request timeout")?
        .map_err(|_| "wt connect accept failed")?
        .ok_or("wt h3 closed before connect")?;

    let (req, req_stream) = until_shutdown(
        &mut stop,
        timeout(WS_HANDSHAKE_TIMEOUT, resolver.resolve_request()),
    )
    .await?
    .map_err(|_| "wt resolve request timeout")?
    .map_err(|_| "wt resolve request failed")?;

    let path = req.uri().path();
    if path != "/"
        && path != "/wt"
        && path != "/ws"
        && path != "/edge"
        && path != "/session"
        && path != "/game"
        && !path.starts_with("/wt/")
    {
        return Err("unknown wt path");
    }
    if let Some(origins) = shared.allowed_origins.as_ref() {
        let supplied = req.headers().get("origin").and_then(|h| h.to_str().ok());
        if !supplied.is_some_and(|o| origins.iter().any(|allowed| allowed == o)) {
            return Err("wt origin denied");
        }
    }

    let quarter_stream_id = req_stream.send_id().into_inner() / 4;
    let wt_session = until_shutdown(
        &mut stop,
        timeout(
            WS_HANDSHAKE_TIMEOUT,
            WebTransportSession::accept(req, req_stream, h3_conn),
        ),
    )
    .await?
    .map_err(|_| "wt session accept timeout")?
    .map_err(|_| "wt session accept failed")?;

    let accepted_bi = until_shutdown(
        &mut stop,
        timeout(WS_HANDSHAKE_TIMEOUT, wt_session.accept_bi()),
    )
    .await?
    .map_err(|_| "wt bistream accept timeout")?
    .map_err(|_| "wt bistream accept failed")?
    .ok_or("wt closed before bistream")?;

    let AcceptedBi::BidiStream(_, bi_stream) = accepted_bi else {
        return Err("expected wt bidi control stream");
    };
    let (mut bi_tx, mut bi_rx) = bi_stream.split();

    let hello_bytes = until_shutdown(
        &mut stop,
        timeout(WS_HANDSHAKE_TIMEOUT, read_wt_bistream_frame(&mut bi_rx, 2048)),
    )
    .await?
    .map_err(|_| "wt hello timeout")??;
    shared
        .bytes_rcvd_delta
        .fetch_add(hello_bytes.len() as u64, Ordering::Relaxed);

    if hello_bytes == b"WTA1" {
        // The grant is returned only over this WT stream. Claiming it requires
        // a live authenticated WS session handled by this exact edge.
        let _slot = shared.assist_offers.admit(shared.connections.available_permits())?;
        let mut offer = shared.assist_offers.create()?;
        let challenge = [b"WTA1".as_slice(), &offer.key].concat();
        until_shutdown(&mut stop, timeout(WS_SEND_TIMEOUT,
            write_wt_bistream_frame(&mut bi_tx, &challenge))).await?
            .map_err(|_| "assist challenge timeout")??;
        let link = until_shutdown(&mut stop, timeout(Duration::from_secs(4), &mut offer.bound))
            .await?.map_err(|_| "assist bind timeout")?.map_err(|_| "assist closed")?;
        drop(offer);
        let _source = pending.admitted();
        until_shutdown(&mut stop, timeout(WS_SEND_TIMEOUT,
            write_wt_bistream_frame(&mut bi_tx, b"WTA2"))).await?
            .map_err(|_| "assist ready timeout")??;
        shared.bytes_sent_total.fetch_add(40, Ordering::Relaxed);
        let mut window = Instant::now();
        let mut count = 0u8;
        loop {
            let packet = tokio::select! {
                _ = wait_shutdown(&mut stop) => break,
                _ = link.closed() => break,
                read = timeout(Duration::from_secs(35), quinn_conn.read_datagram()) => {
                    let Ok(Ok(packet)) = read else { break };
                    packet
                }
            };
            shared.bytes_rcvd_delta.fetch_add(packet.len() as u64, Ordering::Relaxed);
            if window.elapsed() >= Duration::from_secs(1) {
                window = Instant::now();
                count = 0;
            }
            count += 1;
            let Some((qid, payload)) = decode_h3_datagram(&packet) else { break };
            if count > 12 || qid != quarter_stream_id || !matches!(payload.len(), 40 | 68) { break; }
            // A full input path always leaves the original WS delivery intact.
            if link.try_send(payload.to_vec()).is_err() { break; }
        }
        quinn_conn.close(0u32.into(), b"assist ended");
        return Ok(());
    }

    let (pkt_tx, mut pkt_rx) = mpsc::channel::<Vec<u8>>(128);
    let ingress_order = shared.allocate_session_order()?;
    let (control_tx, mut control_rx) = tokio::sync::watch::channel(None);
    let mut gateway = GatewayConnection {
        shared: &shared,
        slot: None,
        seat: None,
        control: Some(control_tx),
    };
    let registering=Registering::new(&shared.admitting);
    // Bind the same address to admission and the session, even if a QUIC path migrates.
    let peer_ip = quinn_conn.remote_address().ip();
    let admitted = match admit_from(&mut gateway, &shared, &hello_bytes, pkt_tx.clone(), true, peer_ip, ingress_order).await
    {
        Ok(s) => s,
        Err(err) => {
            drop(gateway);
            pending.denied(&err);
            let busy=shared.recovery.is_some() && matches!(err,EdgeAdmissionError::NodeNotAcceptingNewWorkloads);
            let code=if busy { 1013u32 } else { 4003u32 };
            quinn_conn.close(code.into(), b"edge admission denied");
            return Err("wt admission denied");
        }
    };
    let source_key = pending.admitted();

    let mut startup = crate::quorum::world::reconnect::StartBytes::default();
    let mut packing = packing::Session::default();
    let (route_lifetime, mut route_closed) = oneshot::channel();
    let (pub_acc, guest_stats, mut session_guard, inbound_route) = match admitted {
        AdmittedEdgeSession::ShardPlayer {
            identity,
            shard_id,
            join,
            handshake_nonce,
        } => {
            route_closed = join.transport_closed;
            let internal_account_id = join.internal_account_id;
            let mut guard = match SessionGuardContext::from_shard_handshake(
                shared.guard_config.as_ref(),
                identity,
                &handshake_nonce,
            ) {
                Ok(g) => g,
                Err(_) => {
                    shared.detach_from_shard(shard_id, internal_account_id, join.session_epoch).await;
                    return Err("wt guard admission rejected");
                }
            };
            packing.bind(&join.welcome);
            let sealed_welcome = match guard.prepare_welcome(
                join.session_epoch,
                join.map_hash,
                join.owner_pos,
                join.welcome,
                shared.now_ms(),
            ) {
                Ok(w) => w,
                Err(_) => {
                    shared.detach_from_shard(shard_id, internal_account_id, join.session_epoch).await;
                    return Err("wt welcome guard seal");
                }
            };
            let w_len = sealed_welcome.len() as u64;
            if !matches!(
                timeout(WS_SEND_TIMEOUT, write_wt_bistream_frame(&mut bi_tx, &sealed_welcome)).await,
                Ok(Ok(()))
            ) {
                shared.detach_from_shard(shard_id, internal_account_id, join.session_epoch).await;
                return Err("wt welcome send io");
            }
            if let Some(seat) = gateway.seat.take() {
                let active = shared.edge.lock().expect("edge lock").finish_seat(seat, true);
                if !active {
                    shared.detach_from_shard(shard_id, internal_account_id, join.session_epoch).await;
                    return Err("room retired during wt admission");
                }
            }
            startup.record(shared.recovery.as_ref(),w_len);
            shared
                .bytes_sent_total
                .fetch_add(w_len, Ordering::Relaxed);
            (
                identity,
                join.guest_stats,
                guard,
                InboundRoute::LocalShard {
                    shard_id,
                    token: ControlToken {
                        id: internal_account_id,
                        epoch: join.session_epoch,
                    },
                    inbound_tx: join.inbound_tx,
                },
            )
        }
        AdmittedEdgeSession::VpcRelayCandidate {
            identity,
            resume,
            handshake_nonce,
        } => {
            let mut guard = SessionGuardContext::from_shard_handshake(
                shared.guard_config.as_ref(),
                identity,
                &handshake_nonce,
            )?;
            let trunk = until_shutdown(
                &mut stop,
                get_or_connect_vpc_trunk(&shared, NodeId(resume.authority_node_id)),
            )
            .await??;
            let (tunnel_id, session_epoch, map_hash, owner_pos, raw_welcome) = until_shutdown(
                &mut stop,
                trunk.open_player_tunnel(
                    identity,
                    resume,
                    RelayRoute {
                        packets: pkt_tx.clone(),
                        _lifetime: route_lifetime,
                    },
                ),
            )
            .await??;
            packing.bind(&raw_welcome);
            let sealed_welcome = match guard.prepare_welcome(
                session_epoch,
                map_hash,
                owner_pos,
                raw_welcome,
                shared.now_ms(),
            ) {
                Ok(w) => w,
                Err(_) => {
                    trunk
                        .close_player_tunnel(tunnel_id, identity.account_id())
                        .await;
                    return Err("wt relay welcome guard seal");
                }
            };
            let w_len = sealed_welcome.len() as u64;
            if !matches!(
                timeout(WS_SEND_TIMEOUT, write_wt_bistream_frame(&mut bi_tx, &sealed_welcome)).await,
                Ok(Ok(()))
            ) {
                trunk
                    .close_player_tunnel(tunnel_id, identity.account_id())
                    .await;
                return Err("wt relay welcome send io");
            }
            shared.bytes_sent_total.fetch_add(w_len, Ordering::Relaxed);
            shared
                .active_relayed_sessions
                .fetch_add(1, Ordering::Relaxed);
            (
                identity,
                resume.guest_stats,
                guard,
                InboundRoute::VpcTrunk { trunk, tunnel_id },
            )
        }
        AdmittedEdgeSession::PureGatewayTunnel {
            identity,
            guest_stats,
            handshake_nonce,
        } => {
            let guard = SessionGuardContext::from_shard_handshake(
                shared.guard_config.as_ref(),
                identity,
                &handshake_nonce,
            )?;
            (identity, guest_stats, guard, InboundRoute::None)
        }
    };

    let (lifetime, mut superseded) = oneshot::channel();
    let (order, local_shard) = match &inbound_route {
        InboundRoute::LocalShard {
            shard_id, token, ..
        } => (token.epoch, Some((*shard_id, token.id, token.epoch))),
        _ => (ingress_order, None),
    };
    shared.register_live(
        pub_acc,
        LiveClientLink {
            order,
            local_shard,
            guest_stats,
            pkt_tx: pkt_tx.clone(),
            _lifetime: lifetime,
            _cutover_hold: None,
        },
    );

    drop(registering);
    let owner_ack_deadline = tokio::time::Instant::now() + OWNER_ACK_TIMEOUT;
    // Both the reliable stream and datagrams belong to this one connection.
    let mut account_guard = match (&shared.account_inbound_policy, pub_acc) {
        (Some(policy), ShardAccount::Local(account)) => {
            let mut guard = policy.clone().connection(account);
            guard.authenticated_peer(peer_ip);
            Some(guard)
        }
        _ => None,
    };
    let mut rate_limiter = shared
        .inbound_rate_limit
        .map(|cfg| TokenBucketLimiter::new(cfg, Instant::now()));
    let mut outbox = crate::edge_outbox::EdgeOutbox::default();
    // Keep partially received length prefixes and payloads alive across select!
    // iterations, including when outbound traffic or datagrams win the race.
    let bi_frames = crate::webtransport_gateway::bistream_frames(bi_rx, 2048);
    tokio::pin!(bi_frames);
    let mut attack_copies = scheduling::AttackCopies::default();
    let mut datagram_health = crate::datagram_health::DatagramHealth::default();
    let mut sampler = crate::capacity::PathSampler::default();
    let mut consecutive_dgram_bad_mac: u8 = 0;
    let mut invalid_dgram_channel_probes: u8 = 0;

    use crate::quorum::world::reconnect::End;
    let end = loop {
        if *stop.borrow() {
            break End::Shutdown;
        }
        tokio::select! {
            _ = wait_shutdown(&mut stop) => break End::Shutdown,
            _ = tokio::time::sleep_until(owner_ack_deadline),
                if !matches!(&inbound_route, InboundRoute::None) && session_guard.requires_owner_ack() =>
            {
                session_guard.emit_owner_ack_timeout(shared.now_ms());
                quinn_conn.close(4008u32.into(), b"owner ack timeout");
                break End::Timeout;
            }
            changed = control_rx.changed(), if gateway.slot.is_some() => {
                if changed.is_err() { break End::Route; }
                let Some(raw) = control_rx.borrow_and_update().clone() else { break End::Route; };
                let Ok(packet) = shared.prepare_outbound(&mut session_guard, raw) else { break End::Other; };
                let len = packet.len() as u64;
                if !matches!(timeout(WS_SEND_TIMEOUT, write_wt_bistream_frame(&mut bi_tx, &packet)).await, Ok(Ok(()))) {
                    break End::Send;
                }
                shared.bytes_sent_total.fetch_add(len, Ordering::Relaxed);
            }
            _ = &mut superseded => break End::Replaced,
            route_result = &mut route_closed, if !matches!(&inbound_route, InboundRoute::None) => {
                while let Some(pending_pkt) = outbox.drain_one(&mut pkt_rx) {
                    if let Ok(sealed) = shared.prepare_outbound(&mut session_guard, pending_pkt) {
                        let out_len = sealed.len() as u64;
                        if matches!(timeout(WS_SEND_TIMEOUT, write_wt_bistream_frame(&mut bi_tx, &sealed)).await, Ok(Ok(()))) {
                            shared.bytes_sent_total.fetch_add(out_len, Ordering::Relaxed);
                        } else {
                            break;
                        }
                    }
                }
                if let Ok(Some(reason)) = route_result {
                    quinn_conn.close(u32::from(reason.code).into(), reason.reason.as_bytes());
                } else {
                    quinn_conn.close(0u32.into(), b"route closed");
                }
                break End::Route;
            }
            // Drive HTTP/3 control stream & keep `wt_session.connect_stream` alive!
            uni_res = wt_session.accept_uni() => {
                if !matches!(uni_res, Ok(Some(_))) {
                    break End::Read;
                }
            }
            maybe_out = outbox.recv(&mut pkt_rx) => {
                let Some(Ok(packet)) = maybe_out else { break End::Queue };
                let now = shared.now_ms();
                if pkt_rx.len() >= 4 { packing.slow_path(now); }
                if sampler.due(now) && matches!(inbound_route, InboundRoute::LocalShard { .. }) {
                    shared.assessment.record(&mut sampler, now, quinn_conn.stats().path);
                }
                // Relay authorities use chained deltas. Never reorder those.
                let (reliable, datagram) = if matches!(inbound_route, InboundRoute::LocalShard { .. })
                    && !packet.starts_with(b"NC01")
                {
                    let max_dgram = quinn_conn.max_datagram_size().unwrap_or(0)
                        .saturating_sub(16).min(SAFE_WT_DATAGRAM_PAYLOAD_BYTES);
                    let Ok((parts, fallback)) = datagram_health.split(packet, max_dgram, now) else { break End::Other };
                    if fallback {
                        packing.slow_path(now);
                        shared.motion_stream_fallbacks.fetch_add(1, Ordering::Relaxed);
                    }
                    (parts.reliable, parts.datagram)
                } else {
                    (Some(packet), None)
                };

                if let Some(wire_pkt) = reliable {
                    let pack = packing.plan(&shared.packing, now, &wire_pkt);
                    let Ok(sealed) = shared.prepare_batch(&mut session_guard, wire_pkt, false, pack) else { break End::Other };
                    let out_len = sealed.len() as u64;
                    if !matches!(timeout(WS_SEND_TIMEOUT, write_wt_bistream_frame(&mut bi_tx, &sealed)).await, Ok(Ok(()))) {
                        break End::Send;
                    }
                    startup.record(shared.recovery.as_ref(),out_len);
                    shared.bytes_sent_total.fetch_add(out_len, Ordering::Relaxed);
                    let sent = shared.now_ms();
                    if sent.saturating_sub(now) >= 50 { packing.slow_path(sent); }
                }

                if let Some(unrel_pkt) = datagram {
                    let pack = packing.plan(&shared.packing, now, &unrel_pkt);
                    let Ok(sealed_dgram) = shared.prepare_batch(&mut session_guard, unrel_pkt, true, pack) else {
                        break End::Other;
                    };
                    let framed = encode_h3_datagram(quarter_stream_id, &sealed_dgram);
                    let out_len = framed.len() as u64;
                    if quinn_conn.send_datagram(framed).is_ok() {
                        startup.record(shared.recovery.as_ref(),out_len);
                        shared.bytes_sent_total.fetch_add(out_len, Ordering::Relaxed);
                    } else {
                        packing.slow_path(shared.now_ms());
                        datagram_health.failed(shared.now_ms());
                    }
                }
            }
            bi_in = bi_frames.next() => {
                let Some(Ok(bin)) = bi_in else { break End::Read };
                shared.bytes_rcvd_delta.fetch_add(bin.len() as u64, Ordering::Relaxed);
                if let Some(limiter) = rate_limiter.as_mut() {
                    if !limiter.allow(bin.len(), Instant::now()) {
                        if let Some(guard) = &mut account_guard { guard.budget_exceeded(); }
                        shared.ingress.rate_disconnect(source_key);
                        quinn_conn.close(4029u32.into(), b"inbound rate limit exceeded");
                        break End::Policy;
                    }
                }
                match session_guard.open_inbound(&bin, shared.now_ms()) {
                    Ok(InboundFrameOutcome::Forward(plain)) => {
                        if packing.consume(&plain, &shared.packing) { continue; }
                        if account_guard.as_mut().is_some_and(|guard| !guard.accept(&plain)) {
                            quinn_conn.close(4029u32.into(), b"request rate exceeded");
                            break End::Policy;
                        }
                        datagram_health.observe(&plain, false, shared.now_ms());
                        if plain.starts_with(b"NM04") {
                            if let Ok(infinite_protocol::wire::ClientFrame::Ping { sent_us }) =
                                infinite_protocol::wire::decode(&plain)
                            {
                                let now_us = shared.start_instant.elapsed().as_micros() as u64;
                                let raw_pong = infinite_protocol::wire::pong(sent_us, now_us);
                                let Ok(pong) = session_guard.prepare_pong(raw_pong) else { break End::Other; };
                                let out_len = pong.len() as u64;
                                if !matches!(timeout(WS_SEND_TIMEOUT, write_wt_bistream_frame(&mut bi_tx, &pong)).await, Ok(Ok(()))) {
                                    break End::Send;
                                }
                                shared.bytes_sent_total.fetch_add(out_len, Ordering::Relaxed);
                                continue;
                            }
                        }
                        if !attack_copies.forward(plain, |plain| match &inbound_route {
                            InboundRoute::LocalShard { shard_id, token, inbound_tx } =>
                                shared.enqueue_input(*shard_id, *token, inbound_tx, plain).is_ok(),
                            InboundRoute::VpcTrunk { trunk, tunnel_id } =>
                                trunk.send_client_to_authority(*tunnel_id, plain),
                            InboundRoute::None => true,
                        }) { break End::Queue; }
                    }
                    Ok(InboundFrameOutcome::DroppedDecoyTrap) => {}
                    Err(_) => break End::Policy,
                }
            }
            dgram_in = quinn_conn.read_datagram() => {
                let Ok(raw_dgram) = dgram_in else { break End::Read };
                shared.bytes_rcvd_delta.fetch_add(raw_dgram.len() as u64, Ordering::Relaxed);
                let Some((qid, payload)) = decode_h3_datagram(&raw_dgram) else {
                    invalid_dgram_channel_probes = invalid_dgram_channel_probes.saturating_add(1);
                    if invalid_dgram_channel_probes >= 8 {
                        session_guard.emit_probe(
                            infinite_guard::GuardProbeKind::DatagramChannelScan,
                            shared.now_ms(),
                        );
                        quinn_conn.close(4009u32.into(), b"protocol probe detected");
                        break End::Policy;
                    }
                    continue;
                };
                if qid != quarter_stream_id || payload.len() > 2048 {
                    invalid_dgram_channel_probes = invalid_dgram_channel_probes.saturating_add(1);
                    if invalid_dgram_channel_probes >= 8 {
                        session_guard.emit_probe(
                            infinite_guard::GuardProbeKind::DatagramChannelScan,
                            shared.now_ms(),
                        );
                        quinn_conn.close(4009u32.into(), b"protocol probe detected");
                        break End::Policy;
                    }
                    continue;
                }
                if let Some(limiter) = rate_limiter.as_mut() {
                    if !limiter.allow(payload.len(), Instant::now()) {
                        if let Some(guard) = &mut account_guard { guard.budget_exceeded(); }
                        continue;
                    }
                }
                match session_guard.open_inbound_datagram(payload, shared.now_ms()) {
                    Ok(InboundFrameOutcome::Forward(plain)) => {
                        consecutive_dgram_bad_mac = 0;
                        if plain.starts_with(infinite_protocol::bundle::PACKED_ACK_PREFIX) { continue; }
                        if account_guard.as_mut().is_some_and(|guard| !guard.accept(&plain)) {
                            quinn_conn.close(4029u32.into(), b"request rate exceeded");
                            break End::Policy;
                        }
                        use crate::datagram_health::Transition;
                        match datagram_health.observe(&plain, true, shared.now_ms()) {
                            Transition::Slower => { shared.motion_slow_switches.fetch_add(1, Ordering::Relaxed); }
                            Transition::Recovered => { shared.motion_recoveries.fetch_add(1, Ordering::Relaxed); }
                            Transition::None => {}
                        }
                        if plain.starts_with(b"NM04") {
                            if let Ok(infinite_protocol::wire::ClientFrame::Ping { sent_us }) =
                                infinite_protocol::wire::decode(&plain)
                            {
                                let now_us = shared.start_instant.elapsed().as_micros() as u64;
                                let raw_pong = infinite_protocol::wire::pong(sent_us, now_us);
                                if let Ok(pong) = shared.prepare_outbound_datagram(&mut session_guard, raw_pong) {
                                    let framed = encode_h3_datagram(quarter_stream_id, &pong);
                                    let out_len = framed.len() as u64;
                                    if quinn_conn.send_datagram(framed).is_ok() {
                                        shared.bytes_sent_total.fetch_add(out_len, Ordering::Relaxed);
                                    }
                                }
                                continue;
                            }
                        }
                        let _ = attack_copies.forward(plain, |plain| match &inbound_route {
                            InboundRoute::LocalShard { shard_id, token, inbound_tx } =>
                                shared.enqueue_input(*shard_id, *token, inbound_tx, plain).is_ok(),
                            InboundRoute::VpcTrunk { trunk, tunnel_id } =>
                                trunk.send_client_to_authority(*tunnel_id, plain),
                            InboundRoute::None => true,
                        });
                    }
                    Ok(InboundFrameOutcome::DroppedDecoyTrap) => {
                        consecutive_dgram_bad_mac = 0;
                    }
                    // Single corrupted Wi-Fi UDP datagram is tolerated without tearing down the session;
                    // sustained consecutive authentication/probe failures (>= 12) trip `DatagramChannelScan` & close!
                    Err(reason) => {
                        consecutive_dgram_bad_mac = consecutive_dgram_bad_mac.saturating_add(1);
                        if reason == "guard revoked" || consecutive_dgram_bad_mac >= 12 {
                            if consecutive_dgram_bad_mac >= 12 {
                                session_guard.emit_probe(
                                    infinite_guard::GuardProbeKind::DatagramChannelScan,
                                    shared.now_ms(),
                                );
                            }
                            quinn_conn.close(4009u32.into(), b"datagram tamper threshold");
                            break End::Policy;
                        }
                    }
                }
            }
        }
    };
    if let Some(gate)=&shared.recovery {
        let local=pub_acc.home_realm().is_none().then(||pub_acc.account_id());
        gate.finished(local,end);
    }

    if *stop.borrow() {
        quinn_conn.close(0u32.into(), b"server stopping");
    }
    if let Ok(mut live) = shared.live_clients.lock() {
        if live
            .get(&pub_acc)
            .is_some_and(|l| l.pkt_tx.same_channel(&pkt_tx))
        {
            live.remove(&pub_acc);
        }
    }
    match inbound_route {
        InboundRoute::LocalShard {
            shard_id, token, ..
        } => {
            shared.detach_from_shard(shard_id, token.id, token.epoch).await;
        }
        InboundRoute::VpcTrunk { trunk, tunnel_id } => {
            shared
                .active_relayed_sessions
                .fetch_sub(1, Ordering::Relaxed);
            trunk.close_player_tunnel(tunnel_id, pub_acc.account_id()).await;
        }
        InboundRoute::None => {}
    }
    Ok(())
}

struct GatewayConnection<'a> {
    shared: &'a EdgeDaemonShared,
    slot: Option<u64>,
    seat: Option<crate::cluster_edge::SeatClaim>,
    control: Option<tokio::sync::watch::Sender<Option<Vec<u8>>>>,
}
impl GatewayConnection<'_> {
    fn track(&mut self, admission: crate::cluster_edge::EdgeAdmission) {
        if let crate::cluster_edge::EdgeAdmission::Gateway(id) = admission {
            self.shared.gateway_controls.lock().expect("gateway controls").insert(id,self.control.take().expect("one admission"));
            self.slot=Some(id);
        }
    }
}
impl Drop for GatewayConnection<'_> {
    fn drop(&mut self) {
        if let Some(seat) = self.seat.take() {
            self.shared.edge.lock().expect("edge lock").finish_seat(seat, false);
        }
        if let Some(id)=self.slot {
            if let Ok(mut edge)=self.shared.edge.lock(){
                edge.close_gateway_session(id);
                self.shared.gateway_controls.lock().expect("gateway controls").remove(&id);
            }
        }
    }
}
// Cover the interval between final admission and live link registration.
// A cancelled handshake also relinquishes its reservation.
struct Registering<'a>(&'a std::sync::atomic::AtomicUsize);
impl<'a> Registering<'a> {
    fn new(count:&'a std::sync::atomic::AtomicUsize)->Self {
        count.fetch_add(1,Ordering::AcqRel);
        Self(count)
    }
}
impl Drop for Registering<'_> {
    fn drop(&mut self){self.0.fetch_sub(1,Ordering::AcqRel);}
}

#[cfg(test)]
async fn admit_handshake(gateway: &mut GatewayConnection<'_>, shared: &EdgeDaemonShared, hello: &[u8],
    pkt_tx: mpsc::Sender<Vec<u8>>, datagram_mode: bool) -> Result<AdmittedEdgeSession, EdgeAdmissionError> {
    let order = shared.allocate_session_order().map_err(|_| EdgeAdmissionError::UnknownLease)?;
    admit_from(gateway,shared,hello,pkt_tx,datagram_mode,std::net::Ipv4Addr::LOCALHOST.into(),order).await
}
async fn admit_from(
    gateway: &mut GatewayConnection<'_>,
    shared: &EdgeDaemonShared,
    hello: &[u8],
    pkt_tx: mpsc::Sender<Vec<u8>>,
    datagram_mode: bool, peer_ip: std::net::IpAddr, ingress_order: u64,
) -> Result<AdmittedEdgeSession, EdgeAdmissionError> {
    if shared.admission.maintenance.load(Ordering::Acquire) { return Err(EdgeAdmissionError::UnknownLease); }
    let image = shared.prefetch_hello(hello).await?;
    shared.admission.run(shared, |now_ms| {
        admit_ready(gateway, shared, hello, now_ms, pkt_tx, datagram_mode, image, peer_ip, ingress_order)
    }).await
}

fn admit_ready(
    gateway: &mut GatewayConnection<'_>,
    shared: &EdgeDaemonShared,
    hello: &[u8],
    now_ms: u64,
    pkt_tx: mpsc::Sender<Vec<u8>>,
    datagram_mode: bool,
    image: Option<ArchiveImage>,
    peer_ip:std::net::IpAddr,
    ingress_order: u64,
) -> Result<AdmittedEdgeSession, EdgeAdmissionError> {
    // Branch 1: Cross-Operator Federation Passport (`NF01`)!
    if hello.starts_with(&FEDERATION_MAGIC) {
        let passport =
            RealmPassportWire::decode(hello).map_err(|_| EdgeAdmissionError::UnknownLease)?;
        {
            let mut reg = shared
                .consumed_handshakes
                .lock()
                .map_err(|_| EdgeAdmissionError::UnknownLease)?;
            if reg.is_replayed(&passport.home_to_host_mac, now_ms) {
                return Err(EdgeAdmissionError::Ticket(
                    infinite_cluster::TicketVerifyError::Expired,
                ));
            }
        }
        let stats = {
            let fed_guard = shared
                .federation
                .read()
                .map_err(|_| EdgeAdmissionError::UnknownLease)?;
            let (peer_reg, clamp) = fed_guard
                .as_ref()
                .ok_or(EdgeAdmissionError::UnknownLease)?;
            let mut edge = shared
                .edge
                .lock()
                .map_err(|_| EdgeAdmissionError::UnknownLease)?;
            let (stats, seat) = edge.prepare_federated_passport(peer_reg, clamp, &passport, now_ms)?;
            gateway.seat = seat;
            stats
        };
        let shard_id = shared.room_shard_id(passport.target_lease_id)?;
        let identity = ShardAccount::Guest(passport.player);
        let handshake_nonce: [u8; 16] = passport.home_to_host_mac[0..16].try_into().unwrap();
        let join = shared
            .attach_ordered(
                ingress_order, shard_id,
                identity,
                Some(stats),
                pkt_tx,
                datagram_mode,
                None,
            )
            .map_err(|_| EdgeAdmissionError::UnknownLease)?;
        if let Ok(mut reg) = shared.consumed_handshakes.lock() {
            reg.consume(
                passport.home_to_host_mac,
                passport.expires_ms.max(now_ms.saturating_add(60_000)),
                now_ms,
            );
        }
        return Ok(AdmittedEdgeSession::ShardPlayer {
            identity,
            shard_id,
            join,
            handshake_nonce,
        });
    }

    // Branch 2 & 3: Cluster Ticket Hello (`NC01` kind=6) or Seamless Redirect Resume (`NC01` kind=7)!
    let frame = decode_cluster_frame(hello).map_err(|_| EdgeAdmissionError::UnknownLease)?;
    let home_realm = match &frame {
        ClusterWireFrame::GuestRedirectResume { home_realm, .. } => Some(*home_realm),
        _ => None,
    };
    match frame {
        ClusterWireFrame::ClientTicketHello(tw) => {
            {
                let mut reg = shared
                    .consumed_handshakes
                    .lock()
                    .map_err(|_| EdgeAdmissionError::UnknownLease)?;
                if reg.is_replayed(&tw.signature, now_ms) {
                    return Err(EdgeAdmissionError::Ticket(
                        infinite_cluster::TicketVerifyError::Expired,
                    ));
                }
            }
            let handshake_nonce: [u8; 16] = tw.signature[0..16].try_into().unwrap();
            let ticket = ClusterPlacementTicket::from_wire(tw);
            let is_gateway = {
                let mut edge = shared
                    .edge
                    .lock()
                    .map_err(|_| EdgeAdmissionError::UnknownLease)?;
                let (admission, seat) = edge.prepare_player_ticket(&ticket, now_ms)?;
                gateway.seat = seat;
                gateway.track(admission);
                matches!(admission, crate::cluster_edge::EdgeAdmission::Gateway(_))
            };
            let consume_ticket = || {
                if let Ok(mut reg) = shared.consumed_handshakes.lock() {
                    reg.consume(
                        tw.signature,
                        tw.expires_ms.max(now_ms.saturating_add(1)),
                        now_ms,
                    );
                }
            };
            if shared.account_inbound_policy.as_ref().is_some_and(|p| !p.allow_login_from(ticket.account_id,peer_ip)) {
                return Err(EdgeAdmissionError::UnknownLease);
            }
            if is_gateway {
                let opt_backing = shared
                    .gateway_backing_shards
                    .lock()
                    .unwrap()
                    .get(&ticket.lease_id)
                    .copied();
                if let Some(shard_id) = opt_backing {
                    let join = shared
                        .attach_ordered(ingress_order, shard_id, ShardAccount::Local(ticket.account_id), None, pkt_tx, datagram_mode, None)
                        .map_err(|_| EdgeAdmissionError::UnknownLease)?;
                    consume_ticket();
                    return Ok(AdmittedEdgeSession::ShardPlayer {
                        identity: ShardAccount::Local(ticket.account_id),
                        shard_id,
                        join,
                        handshake_nonce,
                    });
                }
                consume_ticket();
                return Ok(AdmittedEdgeSession::PureGatewayTunnel {
                    guest_stats: None,
                    identity: ShardAccount::Local(ticket.account_id),
                    handshake_nonce,
                });
            }

            let shard_id = shared.room_shard_id(ticket.lease_id)?;
            let join = shared
                .attach_ordered(ingress_order, shard_id, ShardAccount::Local(ticket.account_id), None, pkt_tx, datagram_mode, None)
                .map_err(|_| EdgeAdmissionError::UnknownLease)?;
            consume_ticket();
            Ok(AdmittedEdgeSession::ShardPlayer {
                identity: ShardAccount::Local(ticket.account_id),
                shard_id,
                join,
                handshake_nonce,
            })
        }
        ClusterWireFrame::ClientRedirectResume(rw) | ClusterWireFrame::GuestRedirectResume { resume: rw, .. } => {
            {
                let mut reg = shared
                    .consumed_handshakes
                    .lock()
                    .map_err(|_| EdgeAdmissionError::UnknownLease)?;
                if reg.is_replayed(&rw.resume_ticket_mac, now_ms) {
                    return Err(EdgeAdmissionError::Ticket(
                        infinite_cluster::TicketVerifyError::Expired,
                    ));
                }
            }
            let identity = ShardAccount::from_parts(rw.account_id, home_realm);
            let handshake_nonce: [u8; 16] = rw.resume_ticket_mac[0..16].try_into().unwrap();
            {
                let mut edge = shared
                    .edge
                    .lock()
                    .map_err(|_| EdgeAdmissionError::UnknownLease)?;
                gateway.track(edge.admit_scoped_identity(&rw, home_realm)?);
            }
            if let ShardAccount::Local(account) = identity {
                if shared.account_inbound_policy.as_ref().is_some_and(|p| !p.allow_login_from(account,peer_ip)) {
                    return Err(EdgeAdmissionError::UnknownLease);
                }
            }
            let consume_resume = || {
                let utc_exp = u64::from_le_bytes(rw.resume_ticket_mac[24..32].try_into().unwrap());
                let cur_utc = shared.start_unix_ms.saturating_add(now_ms);
                let rem = utc_exp.saturating_sub(cur_utc).clamp(1, 300_000);
                if let Ok(mut reg) = shared.consumed_handshakes.lock() {
                    reg.consume(rw.resume_ticket_mac, now_ms.saturating_add(rem), now_ms);
                }
            };
            if rw.is_map_cutover {
                if rw.authority_node_id == shared.node_id.0 {
                    let key = (MapId(rw.aux_u32), ChannelId(rw.channel_id));
                    if let Some(shard_id) = shared
                        .world_map_backing_shards
                        .lock()
                        .unwrap()
                        .get(&key)
                        .copied()
                    {
                        let join = shared
                            .attach_ordered(ingress_order, shard_id, identity, rw.guest_stats, pkt_tx, datagram_mode, image)
                            .map_err(|_| EdgeAdmissionError::UnknownLease)?;
                        consume_resume();
                        return Ok(AdmittedEdgeSession::ShardPlayer {
                            identity,
                            shard_id,
                            join,
                            handshake_nonce,
                        });
                    }
                } else {
                    let auth_node = NodeId(rw.authority_node_id);
                    let has_vpc_peer = shared
                        .vpc_peer_addrs
                        .read()
                        .map_or(false, |m| m.contains_key(&auth_node));
                    if has_vpc_peer {
                        consume_resume();
                        return Ok(AdmittedEdgeSession::VpcRelayCandidate {
                            identity,
                            resume: rw,
                            handshake_nonce,
                        });
                    }
                }
                return Err(EdgeAdmissionError::UnknownLease);
            }
            if let Some(shard_id) = shared
                .gateway_backing_shards
                .lock()
                .unwrap()
                .get(&rw.lease_id)
                .copied()
            {
                let join = shared
                    .attach_ordered(ingress_order, shard_id, identity, rw.guest_stats, pkt_tx, datagram_mode, None)
                    .map_err(|_| EdgeAdmissionError::UnknownLease)?;
                consume_resume();
                return Ok(AdmittedEdgeSession::ShardPlayer {
                    identity,
                    shard_id,
                    join,
                    handshake_nonce,
                });
            }
            consume_resume();
            Ok(AdmittedEdgeSession::PureGatewayTunnel {
                guest_stats: rw.guest_stats,
                identity,
                handshake_nonce,
            })
        }
        _ => Err(EdgeAdmissionError::UnknownLease),
    }
}

// ============================================================================
// `IVPC\x01` Internal Gigabit VPC Multiplexed TCP Relay Trunk I/O (`G18`)
// ============================================================================

async fn tcp_read_exact(rx: &OwnedReadHalf, buf: &mut [u8]) -> Result<(), &'static str> {
    let mut off = 0usize;
    while off < buf.len() {
        rx.readable().await.map_err(|_| "vpc read wait")?;
        match rx.try_read(&mut buf[off..]) {
            Ok(0) => return Err("vpc eof"),
            Ok(n) => off += n,
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(_) => return Err("vpc read io"),
        }
    }
    Ok(())
}

async fn tcp_write_all(tx: &OwnedWriteHalf, buf: &[u8]) -> Result<(), &'static str> {
    let mut off = 0usize;
    while off < buf.len() {
        tx.writable().await.map_err(|_| "vpc write wait")?;
        match tx.try_write(&buf[off..]) {
            Ok(0) => return Err("vpc write zero"),
            Ok(n) => off += n,
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(_) => return Err("vpc write io"),
        }
    }
    Ok(())
}

async fn read_vpc_frame(
    rx: &OwnedReadHalf,
    body_buf: &mut Vec<u8>,
    rcvd_counter: &AtomicU64,
) -> Result<VpcTrunkFrame, &'static str> {
    let mut hdr = [0u8; VPC_TRUNK_HEADER_BYTES];
    tcp_read_exact(rx, &mut hdr).await?;
    let (kind, body_len) = decode_vpc_header(&hdr).map_err(|_| "vpc bad header")?;
    body_buf.resize(body_len, 0);
    if body_len > 0 {
        tcp_read_exact(rx, body_buf).await?;
    }
    rcvd_counter.fetch_add((VPC_TRUNK_HEADER_BYTES + body_len) as u64, Ordering::Relaxed);
    VpcTrunkFrame::decode_body(kind, body_buf).map_err(|_| "vpc bad body")
}

async fn run_vpc_trunk_writer(
    writer: OwnedWriteHalf,
    mut out_rx: mpsc::Receiver<VpcTrunkFrame>,
    sent_counter: Arc<EdgeDaemonShared>,
) {
    let mut frame_scratch = Vec::with_capacity(512);
    let mut batch_buf = Vec::with_capacity(8192);
    let mut stop = sent_counter.stopping.subscribe();
    while let Ok(Some(first)) = until_shutdown(&mut stop, out_rx.recv()).await {
        batch_buf.clear();
        if first.encode_into(&mut frame_scratch).is_err() { return; }
        batch_buf.extend_from_slice(&frame_scratch);
        for _ in 0..63 {
            let Ok(more) = out_rx.try_recv() else { break };
            if more.encode_into(&mut frame_scratch).is_err() { return; }
            batch_buf.extend_from_slice(&frame_scratch);
        }
        if !batch_buf.is_empty() {
            if !matches!(timeout(WS_SEND_TIMEOUT, tcp_write_all(&writer, &batch_buf)).await, Ok(Ok(()))) { break; }
            sent_counter.vpc_bytes_sent.fetch_add(batch_buf.len() as u64, Ordering::Relaxed);
        }
    }
}

async fn get_or_connect_vpc_trunk(
    shared: &Arc<EdgeDaemonShared>,
    authority_node: NodeId,
) -> Result<VpcTrunkClientHandle, &'static str> {
    let mut trunks = shared.vpc_trunks.lock().await;
    if let Some(existing) = trunks.get(&authority_node) {
        if existing.is_alive() {
            return Ok(existing.clone());
        }
    }

    let vpc_addr = shared
        .vpc_peer_addrs
        .read()
        .ok()
        .and_then(|m| m.get(&authority_node).copied())
        .ok_or("unknown authority vpc peer")?;

    let stream = timeout(WS_HANDSHAKE_TIMEOUT, TcpStream::connect(vpc_addr))
        .await
        .map_err(|_| "vpc dial timeout")?
        .map_err(|_| "vpc dial io")?;
    let _ = stream.set_nodelay(true);
    let (reader, writer) = stream.into_split();

    let mut nonce = [0u8; 16];
    offer_guest_tunnels(&mut nonce, shared.node_id.0);
    let now_ns = shared.start_instant.elapsed().as_nanos() as u64;
    nonce[8..16].copy_from_slice(&now_ns.to_le_bytes());

    let hello_mac = sign_trunk_hello(
        &shared.cluster_secret,
        shared.node_id.0,
        authority_node.0,
        &nonce,
    );
    let hello_bytes = VpcTrunkFrame::TrunkHello {
        relay_node_id: shared.node_id.0,
        authority_node_id: authority_node.0,
        nonce,
        mac: hello_mac,
    }
    .encode()
    .map_err(|_| "vpc hello encode")?;

    shared
        .vpc_bytes_sent
        .fetch_add(hello_bytes.len() as u64, Ordering::Relaxed);
    timeout(WS_HANDSHAKE_TIMEOUT, tcp_write_all(&writer, &hello_bytes))
        .await
        .map_err(|_| "vpc hello send timeout")??;

    let mut body_buf = Vec::with_capacity(256);
    let accept_frame = timeout(
        WS_HANDSHAKE_TIMEOUT,
        read_vpc_frame(&reader, &mut body_buf, &shared.vpc_bytes_rcvd),
    ).await
    .map_err(|_| "vpc accept timeout")??;
    let VpcTrunkFrame::TrunkAccept {
        authority_node_id: ack_auth,
        mac: accept_mac,
    } = accept_frame
    else {
        return Err("expected vpc TrunkAccept");
    };
    let supports_guests = verify_negotiated_accept(
        &shared.cluster_secret,
        shared.node_id.0,
        authority_node.0,
        ack_auth,
        &nonce,
        &accept_mac,
    )
    .map_err(|_| "vpc mutual auth failed")?;

    let (out_tx, out_rx) = mpsc::channel::<VpcTrunkFrame>(2048);
    let pending: Arc<Mutex<BTreeMap<u64, RelayTunnelPending>>> =
        Arc::new(Mutex::new(BTreeMap::new()));
    let active_routes: Arc<Mutex<BTreeMap<u64, RelayRoute>>> =
        Arc::new(Mutex::new(BTreeMap::new()));

    let mut trunk_writer = shared.spawn_transport(run_vpc_trunk_writer(writer, out_rx, Arc::clone(shared)));

    let r_pending = Arc::clone(&pending);
    let r_routes = Arc::clone(&active_routes);
    let r_shared = Arc::clone(shared);
    shared.spawn_transport(async move {
        let mut stop = r_shared.stopping.subscribe();
        let mut r_buf = Vec::with_capacity(4096);
        loop {
            let Ok(frame) = (tokio::select! { _ = wait_shutdown(&mut stop) => break, result = read_vpc_frame(&reader, &mut r_buf, &r_shared.vpc_bytes_rcvd) => result, _ = &mut trunk_writer => break })
            else {
                break;
            };
            match frame {
                VpcTrunkFrame::PlayerTunnelReady {
                    tunnel_id,
                    session_epoch,
                    map_hash,
                    owner_pos,
                    welcome,
                } => {
                    // Serialize the move from pending to active with cancellation.
                    let Ok(mut pending) = r_pending.lock() else { break };
                    if let Some(pend) = pending.remove(&tunnel_id) {
                        if let Ok(mut routes) = r_routes.lock() {
                            routes.insert(tunnel_id, pend.route);
                        }
                        if pend.ready_tx.send(Ok((session_epoch, map_hash, owner_pos, welcome))).is_err() {
                            if let Ok(mut routes) = r_routes.lock() {
                                routes.remove(&tunnel_id);
                            }
                        }
                    }
                }
                VpcTrunkFrame::PlayerTunnelRejected { tunnel_id, reason } => {
                    let maybe_pend = r_pending.lock().ok().and_then(|mut m| m.remove(&tunnel_id));
                    if let Some(pend) = maybe_pend {
                        let _ = pend.ready_tx.send(Err(reason));
                    }
                }
                VpcTrunkFrame::AuthorityToClient { tunnel_id, payload } => {
                    if let Ok(mut routes) = r_routes.lock() {
                        deliver_relay_packet(&mut routes, tunnel_id, payload);
                    }
                }
                VpcTrunkFrame::ClosePlayerTunnel { tunnel_id, .. } => {
                    if let Ok(mut routes) = r_routes.lock() {
                        routes.remove(&tunnel_id);
                    }
                }
                _ => {}
            }
        }
        trunk_writer.abort();
        if let Ok(mut routes) = r_routes.lock() {
            routes.clear();
        }
        if let Ok(mut pend) = r_pending.lock() {
            pend.clear();
        }
    });

    shared.opened_trunks.fetch_add(1, Ordering::Relaxed);
    let handle = VpcTrunkClientHandle {
        supports_guests,
        next_tunnel_id: Arc::new(AtomicU64::new(1)),
        out_tx,
        pending,
        active_routes,
    };
    trunks.insert(authority_node, handle.clone());
    Ok(handle)
}

struct AuthorityTunnelEntry {
    token: ControlToken,
    shard_id: u64,
    identity: ShardAccount,
    player_out_tx: mpsc::Sender<Vec<u8>>,
    inbound_tx: combat_queue::Inbox,
    pump_task: JoinHandle<()>,
}

async fn handle_authority_vpc_trunk(
    stream: TcpStream,
    shared: Arc<EdgeDaemonShared>,
) -> Result<(), &'static str> {
    let _ = stream.set_nodelay(true);
    let (reader, writer) = stream.into_split();

    let mut body_buf = Vec::with_capacity(4096);
    let mut stop = shared.stopping.subscribe();
    let hello = until_shutdown(&mut stop, timeout(
        WS_HANDSHAKE_TIMEOUT,
        read_vpc_frame(&reader, &mut body_buf, &shared.vpc_bytes_rcvd),
    )).await?
    .map_err(|_| "vpc server hello timeout")??;
    let VpcTrunkFrame::TrunkHello {
        relay_node_id,
        authority_node_id,
        nonce,
        mac,
    } = hello
    else {
        return Err("expected vpc TrunkHello");
    };
    verify_trunk_hello(
        &shared.cluster_secret,
        shared.node_id.0,
        relay_node_id,
        authority_node_id,
        &nonce,
        &mac,
    )
    .map_err(|_| "vpc server hello auth")?;

    let profiled_guests = offered_guest_tunnels(&nonce, relay_node_id);
    let accept_mac = sign_negotiated_accept(
        &shared.cluster_secret,
        relay_node_id,
        shared.node_id.0,
        &nonce,
    );
    let accept_bytes = VpcTrunkFrame::TrunkAccept {
        authority_node_id: shared.node_id.0,
        mac: accept_mac,
    }
    .encode()
    .map_err(|_| "vpc accept encode")?;
    shared
        .vpc_bytes_sent
        .fetch_add(accept_bytes.len() as u64, Ordering::Relaxed);
    timeout(WS_HANDSHAKE_TIMEOUT, tcp_write_all(&writer, &accept_bytes))
        .await
        .map_err(|_| "vpc accept send timeout")??;

    let (out_tx, out_rx) = mpsc::channel::<VpcTrunkFrame>(2048);
    let mut writer_task = shared.spawn_transport(run_vpc_trunk_writer(
        writer,
        out_rx,
        Arc::clone(&shared),
    ));

    let mut tunnels: BTreeMap<u64, AuthorityTunnelEntry> = BTreeMap::new();
    let mut pending = trunk_opens::Pending::default();
    let frames = trunk_opens::frames(reader, body_buf, &shared.vpc_bytes_rcvd);
    tokio::pin!(frames);
    loop {
        let (frame, prepared) = tokio::select! {
            _ = wait_shutdown(&mut stop) => break,
            _ = &mut writer_task => break,
            result = frames.next() => match result {
                Some(Ok(frame)) => (frame, None),
                _ => break,
            },
            result = pending.next(), if !pending.is_empty() => match result {
                Some((_, frame, Ok(image))) => (frame, Some(image)),
                Some((tunnel_id, _, Err(_))) => {
                    let _ = out_tx.try_send(VpcTrunkFrame::PlayerTunnelRejected { tunnel_id, reason: 1 });
                    continue;
                }
                None => continue,
            },
        };
        let opening = match &frame {
            VpcTrunkFrame::OpenPlayerTunnel { tunnel_id, account_id, map_id, channel_id, map_epoch } =>
                Some((*tunnel_id, ShardAccount::Local(*account_id), None, *map_id, *channel_id, *map_epoch)),
            VpcTrunkFrame::OpenProfiledGuest { tunnel_id, home_realm, resume } => {
                let valid = profiled_guests && resume.is_map_cutover && resume.authority_node_id == shared.node_id.0
                    && resume.guest_stats.is_some()
                    && infinite_cluster::ClusterPlacementTicket::verify_scoped_redirect_at(
                        &shared.cluster_secret, NodeId(relay_node_id), resume, Some(*home_realm),
                        shared.start_unix_ms.saturating_add(shared.now_ms())).is_ok();
                if !valid {
                    let _ = out_tx.send(VpcTrunkFrame::PlayerTunnelRejected { tunnel_id: *tunnel_id, reason: 1 }).await;
                    continue;
                }
                Some((*tunnel_id, ShardAccount::from_parts(resume.account_id, Some(*home_realm)),
                    resume.guest_stats, resume.aux_u32, resume.channel_id, resume.epoch))
            }
            VpcTrunkFrame::OpenGuestTunnel { tunnel_id, .. } => {
                let _ = out_tx.send(VpcTrunkFrame::PlayerTunnelRejected { tunnel_id: *tunnel_id, reason: 1 }).await;
                continue;
            }
            _ => None,
        };
        if let Some((tunnel_id, identity, guest_stats, map_id, channel_id, map_epoch)) = opening {
            let key = (MapId(map_id), ChannelId(channel_id));
            if tunnels.contains_key(&tunnel_id) || pending.conflicts(tunnel_id, identity) {
                let _ = out_tx.try_send(VpcTrunkFrame::PlayerTunnelRejected { tunnel_id, reason: 1 });
                continue;
            }
            let (ingress_order, image) = if let Some((order, image)) = prepared {
                (order, Some(image))
            } else {
                let order = shared.allocate_session_order()?;
                let image = match shared.lookup_player(key.0, key.1, map_epoch, identity) {
                    Ok(None) => None,
                    Ok(Some(ArchiveLookup::Warm(warm))) => Some(warm),
                    Ok(Some(ArchiveLookup::Cold(read))) => {
                        if !pending.start(&shared, tunnel_id, identity, key, frame, read, order) {
                            let _ = out_tx.try_send(VpcTrunkFrame::PlayerTunnelRejected { tunnel_id, reason: 1 });
                        }
                        continue;
                    }
                    Err(_) => {
                        let _ = out_tx.try_send(VpcTrunkFrame::PlayerTunnelRejected { tunnel_id, reason: 1 });
                        continue;
                    }
                };
                (order, image)
            };
            let account_id = identity.account_id();
            let (player_out_tx, mut player_out_rx) = mpsc::channel::<Vec<u8>>(128);
            let joined = {
                let _turn = shared.simulation_turn.lock().await;
                let _change = shared.topology.lock().expect("topology lock");
                let ticket_valid = match &frame {
                    VpcTrunkFrame::OpenProfiledGuest { home_realm, resume, .. } =>
                        ClusterPlacementTicket::verify_scoped_redirect_at(&shared.cluster_secret,
                            NodeId(relay_node_id), resume, Some(*home_realm),
                            shared.start_unix_ms.saturating_add(shared.now_ms())).is_ok(),
                    _ => true,
                };
                let valid = ticket_valid && shared.edge.lock().expect("edge lock").world_map_shard(key.0, key.1)
                    .is_some_and(|shard| shard.map_epoch == map_epoch);
                let backing = shared.world_map_backing_shards.lock().expect("map backing lock");
                backing.get(&key).copied().filter(|_| valid).ok_or(1).and_then(|shard_id| {
                    shared.attach_ordered(ingress_order, shard_id, identity, guest_stats, player_out_tx.clone(), false, image)
                        .map(|join| (shard_id, join)).map_err(|_| 2)
                })
            };
            match joined {
                Ok((shard_id, join)) => {
                    let (lifetime, mut superseded) = oneshot::channel();
                    shared.register_live(identity, LiveClientLink {
                        guest_stats: join.guest_stats,
                        local_shard: Some((shard_id, join.internal_account_id, join.session_epoch)),
                        order: join.session_epoch,
                        pkt_tx: player_out_tx.clone(),
                        _lifetime: lifetime,
                        _cutover_hold: None,
                    });
                    let _ = out_tx
                        .send(VpcTrunkFrame::PlayerTunnelReady {
                            tunnel_id,
                            session_epoch: join.session_epoch,
                            map_hash: join.map_hash,
                            owner_pos: join.owner_pos,
                            welcome: join.welcome,
                        })
                        .await;
                    let pump_tx = out_tx.clone();
                    let mut session_closed = join.transport_closed;
                    let pump_task = shared.spawn_transport(async move {
                        loop {
                            let payload = tokio::select! {
                                _ = &mut session_closed => {
                                    let _ = pump_tx.send(VpcTrunkFrame::ClosePlayerTunnel { tunnel_id, account_id }).await;
                                    break;
                                }
                                _ = &mut superseded => {
                                    let _ = pump_tx.send(VpcTrunkFrame::ClosePlayerTunnel { tunnel_id, account_id }).await;
                                    break;
                                }
                                next = player_out_rx.recv() => match next { Some(p) => p, None => break },
                            };
                            if pump_tx
                                .send(VpcTrunkFrame::AuthorityToClient { tunnel_id, payload })
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    });
                    if let Some(old) = tunnels.insert(
                        tunnel_id,
                        AuthorityTunnelEntry {
                            token: ControlToken { id: join.internal_account_id, epoch: join.session_epoch },
                            shard_id,
                            identity,
                            player_out_tx,
                            inbound_tx: join.inbound_tx,
                            pump_task,
                        },
                    ) {
                        old.pump_task.abort();
                        shared.detach_from_shard(old.shard_id, old.token.id, old.token.epoch).await;
                    }
                }
                Err(reason) => {
                    let _ = out_tx.try_send(VpcTrunkFrame::PlayerTunnelRejected {
                        tunnel_id,
                        reason,
                    });
                }
            }
            continue;
        }
        match frame {
            VpcTrunkFrame::ClientToAuthority { tunnel_id, payload } => {
                if let Some(entry) = tunnels.get(&tunnel_id) {
                    if shared.enqueue_input(entry.shard_id, entry.token, &entry.inbound_tx, payload).is_err() {
                        let _ = out_tx.send(VpcTrunkFrame::ClosePlayerTunnel { tunnel_id, account_id: entry.identity.account_id() }).await;
                    }
                }
            }
            VpcTrunkFrame::ClosePlayerTunnel { tunnel_id, .. } => {
                pending.cancel(tunnel_id);
                if let Some(entry) = tunnels.remove(&tunnel_id) {
                    entry.pump_task.abort();
                    if let Ok(mut live) = shared.live_clients.lock() {
                        if live
                            .get(&entry.identity)
                            .is_some_and(|l| l.pkt_tx.same_channel(&entry.player_out_tx))
                        {
                            live.remove(&entry.identity);
                        }
                    }
                    shared.detach_from_shard(entry.shard_id, entry.token.id, entry.token.epoch).await;
                }
            }
            _ => {}
        }
    }

    writer_task.abort();
    for (_, entry) in tunnels {
        entry.pump_task.abort();
        if let Ok(mut live) = shared.live_clients.lock() {
            if live
                .get(&entry.identity)
                .is_some_and(|l| l.pkt_tx.same_channel(&entry.player_out_tx))
            {
                live.remove(&entry.identity);
            }
        }
        shared.detach_from_shard(entry.shard_id, entry.token.id, entry.token.epoch).await;
    }
    Ok(())
}

#[cfg(test)]
mod cutover_tests;

#[cfg(test)]
mod relay_delivery_tests {
    use super::*;
    #[test]
    fn full_route_closes_only_the_lagging_client() {
        let mut routes = BTreeMap::new();
        let mut receivers = Vec::new();
        for id in [1,2] {
            let (tx, rx) = mpsc::channel(1);
            let (lifetime, closed) = oneshot::channel();
            routes.insert(id, RelayRoute { packets: tx, _lifetime: lifetime });
            receivers.push((rx, closed));
        }
        deliver_relay_packet(&mut routes, 1, vec![1]);
        deliver_relay_packet(&mut routes, 1, vec![2]);
        deliver_relay_packet(&mut routes, 2, vec![3]);
        assert_eq!(receivers[0].1.try_recv(), Err(oneshot::error::TryRecvError::Closed));
        assert_eq!(receivers[1].1.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert_eq!(receivers[1].0.try_recv().unwrap(), [3]);
    }
}

#[cfg(test)]
mod tick_clock_tests {
    use super::*;
    use crate::world_worker_pool::{ManagedWorldShard, ShardStepStats};
    use std::any::Any;

    struct ObservedShard(mpsc::UnboundedSender<(u64, u64)>);

    impl ManagedWorldShard for ObservedShard {
        fn shard_id(&self) -> u64 { 1 }
        fn label(&self) -> &str { "clock probe" }
        fn is_dormant(&self) -> bool { false }
        fn as_any(&self) -> &dyn Any { self }
        fn as_any_mut(&mut self) -> &mut dyn Any { self }
        fn step_tick(&mut self, tick: u64, now_ms: u64, _: u32) -> Result<ShardStepStats, String> {
            self.0.send((tick, now_ms)).unwrap();
            Ok(ShardStepStats::default())
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn skipped_intervals_keep_snapshots_on_the_transport_clock() {
        let mut config = MultiRoomEdgeConfig::loopback_2c_5m(NodeId(1), [9; 32]);
        config.tick_interval_ms = 10;
        let server = MultiRoomEdgeServer::start(config).await.unwrap();
        let (send, mut frames) = mpsc::unbounded_channel();
        server.shared.pool.lock().unwrap().insert_shard(Box::new(ObservedShard(send)), 1).unwrap();
        let mut previous = timeout(Duration::from_secs(5), frames.recv()).await.unwrap().unwrap();
        // The new scheduler owns a native worker per group. Block that group, not
        // Tokio. Its first timestamp may recover one slot before the latest due tick.
        let turn = server.shared.simulation_turn.lock().await;
        while let Ok(frame) = frames.try_recv() {
            previous = frame;
        }
        tokio::time::sleep(Duration::from_millis(90)).await;
        assert!(frames.try_recv().is_err());
        let resumed_at = server.now_ms().saturating_sub(19);
        drop(turn);
        let (tick, sampled_at) = timeout(Duration::from_secs(5), frames.recv()).await.unwrap().unwrap();
        assert_eq!(tick, previous.0 + 1);
        assert!(sampled_at >= resumed_at, "snapshot {sampled_at} ms, clock {resumed_at} ms");
        server.shutdown().await;
    }
}

#[derive(Default)]
struct TickWindow {
    current: crate::TickHealth,
    work_us: u64,
    late_ms: u64,
    busy: bool,
}

impl TickWindow {
    fn publish(&mut self, tick: crate::TickHealth) {
        self.current = tick;
        self.work_us = self.work_us.max(tick.last_work_us);
        self.late_ms = self.late_ms.max(tick.last_lateness_ms);
        self.busy |= tick.under_pressure;
    }

    fn take_peaks(&mut self) -> crate::TickHealth {
        crate::TickHealth {
            last_work_us: std::mem::take(&mut self.work_us),
            last_lateness_ms: std::mem::take(&mut self.late_ms),
            under_pressure: std::mem::take(&mut self.busy),
            ..self.current
        }
    }
}

#[cfg(test)]
mod migration_pressure_tests {
    #[test]
    fn log_window_cannot_hide_or_repeat_a_short_tick_stall() {
        let mut window = super::TickWindow::default();
        window.publish(crate::TickHealth { last_lateness_ms: 400, under_pressure: true, ..Default::default() });
        window.publish(crate::TickHealth { last_work_us: 90000, ..Default::default() });
        window.publish(crate::TickHealth { missed_deadlines: 3, ..Default::default() });
        let peak = window.take_peaks();
        assert_eq!((peak.last_lateness_ms, peak.last_work_us, peak.missed_deadlines), (400, 90000, 3));
        assert!(peak.under_pressure);
        assert!(!window.current.under_pressure);
        assert_eq!(window.take_peaks(), window.current);
    }
    use super::*;
    use infinite_cluster::{ClusterPlacementTicket,GameArchetype};
    #[tokio::test]
    async fn repeated_short_blocks_reserve_cpu_even_when_instantaneous_pressure_clears() {
        use crate::capacity::{Monitor, Turn};
        let config = MultiRoomEdgeConfig::loopback_2c_5m(NodeId(1), [6; 32]);
        let cap = config.capacity;
        let srv = MultiRoomEdgeServer::start(config).await.unwrap();
        srv.set_capacity_logging(false);
        let turn = srv.shared.simulation_turn.lock().await;
        let mut monitor = Monitor::new(NodeId(1), 50, cap, 512);
        let mut tick = crate::TickHealth { last_work_us: 1000, ..Default::default() };
        for slot in 1..=200u64 {
            if slot <= 100 && matches!(slot % 20, 6 | 7) { continue; }
            if slot <= 100 && slot % 20 == 8 { tick.missed_deadlines += 2; }
            let now = slot * 50;
            monitor.observe(Turn {
                now, tick, shards: Default::default(), worker_us: 1000, players: 64,
                delayed: 0, bytes: now * 100, share: None,
                egress: crate::egress::EgressController::new(4400).health,
            }, &srv.shared.assessment);
            if slot == 100 {
                assert!(srv.capacity_report().unwrap().diagnostics.recurring_stalls());
                assert_eq!(srv.capacity_assessment().unwrap().additional_players(), Some(0));
                assert_eq!(srv.sample_heartbeat(now).reserved_cpu_millicores, cap.total_cpu_millicores);
            }
        }
        assert!(!srv.capacity_report().unwrap().diagnostics.recurring_stalls());
        assert_eq!(srv.sample_heartbeat(10_000).reserved_cpu_millicores, 0);
        drop(turn);
        srv.shutdown().await;
    }

    #[tokio::test]
    async fn pressure_heartbeat_redirects_new_work_and_recovers_without_migration() {
        use infinite_cluster::{ClusterDirector, WorkloadDemand};
        let config = MultiRoomEdgeConfig::loopback_2c_5m(NodeId(1), [6; 32]);
        let cap = config.capacity;
        let srv = MultiRoomEdgeServer::start(config).await.unwrap();
        let mut director = ClusterDirector::new(10_000);
        let a = NodeId(1);
        let b = NodeId(2);
        director.register_node(a, "ws://a", cap, 90_000);
        director.register_node(b, "ws://b", cap, 90_000);
        let gateway = WorkloadDemand::open_world_gateway_slice(25);
        assert_eq!(director.schedule_workload(gateway, 90_000).unwrap().target_node, a);
        // Keep the live coordinator from publishing another sample between
        // the injected pressure and the heartbeat that is supposed to read it.
        let turn = srv.shared.simulation_turn.lock().await;
        srv.shared.tick_health.lock().unwrap().current.under_pressure = true;
        let hb = srv.sample_heartbeat(100);
        assert_eq!(hb.reserved_cpu_millicores, cap.total_cpu_millicores);
        let wire = EdgeHeartbeatWire::decode(&hb.encode()).unwrap();
        assert!(director.ingest_heartbeat_at(wire, 90_100));
        let room = WorkloadDemand::hero_defense_athena(4, 600);
        let decision = director.schedule_workload_preferring(room, Some(a), None, 90_110).unwrap();
        assert_eq!(decision.target_node, b);
        assert_eq!(director.node_snapshot(a).unwrap().active_gateway_slices, 1);
        assert!(director.ingest_heartbeat_at(EdgeHeartbeatWire { node_id: 2, ..wire }, 90_120));
        assert!(director.schedule_workload(room, 90_130).is_err());
        assert!(director.expire_stale_nodes(90_200).is_empty());

        srv.shared.tick_health.lock().unwrap().current.under_pressure = false;
        assert!(director.ingest_heartbeat_at(srv.sample_heartbeat(200), 90_210));
        assert!(!director.ingest_heartbeat_at(wire, 90_220));
        assert_eq!(director.node_snapshot(a).unwrap().reserved_cpu_millicores, gateway.cpu_millicores);
        assert_eq!(director.schedule_workload(room, 90_230).unwrap().target_node, a);
        drop(turn);
        srv.shutdown().await;
    }

    #[tokio::test]
    async fn shared_ack_delay_can_open_a_second_channel_below_the_advertised_rate() {
        use infinite_cluster::{
            ChannelId, ClusterDirector, MapChannelObservation, MapId, MapScalingMode,
            WorldMapTopologyController,
        };
        let config = MultiRoomEdgeConfig::loopback_2c_5m(NodeId(1), [7; 32]);
        let cap = config.capacity;
        let server = MultiRoomEdgeServer::start(config).await.unwrap();
        let turn = server.shared.simulation_turn.lock().await;
        let mut meter = crate::egress::EgressController::new(cap.safe_egress_ceiling_kbps());
        let mut director = ClusterDirector::new(10_000);
        for node in 1..=2 {
            director.register_node(NodeId(node), format!("ws://edge{node}"), cap, 0);
        }
        let mut topology = WorldMapTopologyController::default();
        let map = MapId(7);
        topology.register_map(map, "valley", MapScalingMode::default_dynamic_channels(), NodeId(1), 4);
        for i in 1..=8 {
            for _ in 0..10 {
                meter.record_motion(48, if i <= 2 { 37 } else { 0 });
            }
            let now = i * 500;
            meter.sample(now, now * 200);
            *server.shared.egress_health.lock().unwrap() = meter.snapshot();
            let hb = server.sample_heartbeat(now);
            assert!(hb.measured_egress_kbps < cap.safe_egress_ceiling_kbps());
            assert_eq!(hb.reserved_egress_kbps == cap.total_egress_kbps, (2..8).contains(&i));
            let wire = EdgeHeartbeatWire::decode(&hb.encode()).unwrap();
            assert!(director.ingest_heartbeat_at(wire, now));
            let changes = topology.reconcile_auto(&mut director, &[MapChannelObservation {
                map_id: map, channel_id: ChannelId::PRIMARY, active_players: 48,
                active_monsters: 4, measured_cpu_mcpu: 100,
            }], now);
            assert_eq!(changes.len(), usize::from(i == 2));
            if i == 2 {
                let entry = topology.route_player_to_map(&director, map, None).unwrap();
                assert_eq!(entry.authority_node, NodeId(2));
            }
        }
        drop(turn);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn sleeping_pack_room_can_replay_its_final_settlement() {
        let mut config = MultiRoomEdgeConfig::loopback_2c_5m(NodeId(1), [6; 32]);
        config.tick_interval_ms = 10;
        let srv = MultiRoomEdgeServer::start(config).await.unwrap();
        let manifest = include_str!("../tests/fixtures/gem_td.toml").replace("vip_core_hp = 500", "vip_core_hp = 1");
        srv.register_pack_toml("gem", &manifest).unwrap();
        let handle = srv.install_pack_room_lease(WorkloadLeaseWire { lease_id: 19, target_node_id: 1,
            archetype_code: GameArchetype::HeroDefense.to_code(), expected_players: 1, cpu_millicores: 1,
            egress_kbps: 1, memory_mib: 1, migratable: false, lease_epoch: 2 }, "gem_td_maze", 0).unwrap();
        let shard = srv.shared.room_shard_id(19).unwrap();
        timeout(Duration::from_secs(3), async {
            loop {
                if srv.shared.pool.lock().unwrap().with_shard_mut(shard, |s| s.is_dormant()) == Some(true) { break; }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        let end = handle.snapshot();
        assert_eq!(end.outcome, PackMatchOutcome::DefeatVipDestroyed);
        let first = srv.complete_local_room(LeaseId(19), 2, srv.now_ms(), vec![]).unwrap();
        assert_eq!(srv.complete_local_room(LeaseId(19), 2, srv.now_ms(), vec![]), Some(first));
        // The room is gone, but its receipt still prevents termination. The
        // director must wait even when it has no local lease for this room.
        let mut director = infinite_cluster::ClusterDirector::new(5000);
        let id = srv.node_id();
        director.register_node(id, srv.ws_endpoint(), NodeCapacity::default(), 0);
        assert!(!director.remove_terminated_node(id));
        assert!(srv.apply_drain_directive(DrainDirectiveWire {
            target_node_id: id.0, drain_epoch: 1, hard_deadline_ms: 10_000,
        }));
        let now = srv.now_ms();
        assert!(director.ingest_heartbeat(srv.sample_heartbeat(now)));
        assert_eq!(director.node_snapshot(id).unwrap().lifecycle, NodeLifecycle::Draining);
        director.begin_draining_node(id, now);
        assert!(!director.remove_terminated_node(id));

        assert!(srv.acknowledge_local_settlement(LeaseId(19), 2));
        assert!(director.ingest_heartbeat(srv.sample_heartbeat(now + 1)));
        assert_eq!(director.node_snapshot(id).unwrap().lifecycle, NodeLifecycle::ReadyToTerminate);
        assert!(director.remove_terminated_node(id));
        assert_eq!(handle.snapshot(), end);
        srv.shutdown().await;
    }

    #[tokio::test]
    async fn admission_rechecks_ticket_after_wait_and_cancels_on_shutdown() {
        let secret = [9; 32];
        let config = MultiRoomEdgeConfig::loopback_2c_5m(NodeId(1), secret);
        let srv = MultiRoomEdgeServer::start(config).await.unwrap();
        let shared = &srv.shared;
        {
            let mut gateway = GatewayConnection { shared, slot: None, seat: None, control: None };
            let turn = shared.simulation_turn.lock().await;
            let started = shared.now_ms();
            let ticket = ClusterPlacementTicket::issue(
                &secret, 9, NodeId(1), 1, GameArchetype::HeroDefense, 1, started, 20,
            );
            ticket.verify(&secret, NodeId(1), started).unwrap();
            let hello = ticket.to_wire().encode();
            let (tx, _rx) = mpsc::channel(1);
            let pending = admit_handshake(&mut gateway, shared, &hello, tx, false);
            tokio::pin!(pending);
            tokio::select! {
                biased;
                _ = &mut pending => panic!("admission bypassed a held turn"),
                _ = tokio::time::sleep(Duration::from_millis(35)) => {}
            }
            drop(turn);
            assert!(matches!(pending.await, Err(EdgeAdmissionError::Ticket(
                infinite_cluster::TicketVerifyError::Expired
            ))));
        }
        {
            let _turn = shared.simulation_turn.lock().await;
            let pending = shared.admission.run(shared, |_| Ok(()));
            tokio::pin!(pending);
            tokio::select! {
                biased;
                _ = &mut pending => panic!("admission bypassed a held turn"),
                _ = tokio::task::yield_now() => {}
            }
            shared.stopping.send_replace(true);
            assert!(timeout(Duration::from_secs(1), pending).await.unwrap().is_err());
        }
        assert_eq!(srv.admission_stats().accepted, 0);
        assert_eq!(srv.admission_stats().timed_out, 0);
        srv.shutdown().await;
    }

    #[tokio::test]
    async fn failed_room_attachment_releases_only_a_new_participant() {
        let secret = [9; 32];
        let srv = MultiRoomEdgeServer::start(MultiRoomEdgeConfig::loopback_2c_5m(NodeId(1), secret)).await.unwrap();
        srv.register_pack_toml("review", include_str!("../tests/fixtures/lifecycle_map.toml")).unwrap();
        let kind = GameArchetype::HeroDefense;
        srv.install_pack_room_lease(WorkloadLeaseWire { lease_id: 9, target_node_id: 1,
            archetype_code: kind.to_code(), expected_players: 1, cpu_millicores: 1, egress_kbps: 1,
            memory_mib: 1, migratable: false, lease_epoch: 1 }, "review", 0).unwrap();
        let shard_id = srv.shared.room_shard_id(9).unwrap();
        let route = |id| srv.shared.room_handles.lock().unwrap().get_mut(&9).unwrap().shard_id = id;
        let join = |account| {
            let server = &srv;
            async move {
                let tcp = TcpStream::connect(server.local_addr()).await.unwrap();
                let (mut ws, _) = tokio_tungstenite::client_async(server.ws_endpoint(), tcp).await.unwrap();
                let ticket = ClusterPlacementTicket::issue(&secret, 9, NodeId(1), account, kind, 1, 0, 60_000);
                ws.send(Message::Binary(ticket.to_wire().encode().to_vec().into())).await.unwrap();
                let reply = timeout(Duration::from_secs(2), ws.next()).await.unwrap().unwrap().unwrap();
                (ws, reply)
            }
        };
        route(u64::MAX);
        assert!(matches!(join(7).await.1, Message::Close(_)));
        route(shard_id);
        let (_admitted, welcome) = join(8).await;
        assert!(matches!(welcome, Message::Binary(_)));
        route(u64::MAX);
        assert!(matches!(join(8).await.1, Message::Close(_)));
        route(shard_id);
        assert!(matches!(join(7).await.1, Message::Close(_)));
        assert!(matches!(join(8).await.1, Message::Binary(_)));
        assert_eq!(srv.admission_stats().accepted, 2);
        srv.shutdown().await;
    }

    #[tokio::test]
    async fn migration_survives_a_full_data_queue_and_retires_at_deadline(){
        let secret=[6;32];
        let srv=MultiRoomEdgeServer::start(MultiRoomEdgeConfig::loopback_2c_5m(NodeId(1),secret)).await.unwrap();
        srv.register_pack_toml("review", include_str!("../tests/fixtures/lifecycle_map.toml")).unwrap();
        let kind=GameArchetype::OpenWorldGatewayShard;
        srv.install_gateway_lease(WorkloadLeaseWire{lease_id:9,target_node_id:1,archetype_code:kind.to_code(),expected_players:1,cpu_millicores:1,egress_kbps:1,memory_mib:1,migratable:true,lease_epoch:1},Some("review"),0).unwrap();
        let tcp=TcpStream::connect(srv.local_addr()).await.unwrap();
        let (mut ws,_)=tokio_tungstenite::client_async(srv.ws_endpoint(),tcp).await.unwrap();
        let ticket=ClusterPlacementTicket::issue(&secret,9,NodeId(1),3,kind,1,0,60_000);
        ws.send(Message::Binary(ticket.to_wire().encode().to_vec().into())).await.unwrap();
        ws.send(Message::Ping(vec![1].into())).await.unwrap();
        timeout(Duration::from_secs(2), async {
            while !matches!(ws.next().await.unwrap().unwrap(), Message::Pong(_)) {}
        }).await.unwrap();
        {
            let clients=srv.shared.live_clients.lock().unwrap();
            let tx=&clients[&ShardAccount::Local(3)].pkt_tx;
            while tx.capacity() > 0 {tx.try_send(infinite_protocol::wire::pong(1,2)).unwrap();}
            assert_eq!(tx.capacity(),0);
        }
        assert!(srv.apply_drain_directive(DrainDirectiveWire{target_node_id:1,drain_epoch:1,hard_deadline_ms:10_000}));
        assert_eq!(srv.migrate_gateway_lease(LeaseId(9),NodeId(2),2,"ws://127.0.0.1:1/ws",500,srv.now_ms()),1);
        assert_eq!(srv.lifecycle(),NodeLifecycle::Draining);
        assert_eq!(srv.shared.pool.lock().unwrap().shard_count(), 1);
        assert_eq!(srv.sample_heartbeat(srv.now_ms()).reserved_cpu_millicores, 1);
        timeout(Duration::from_secs(2),async{
            loop{if let Message::Binary(b)=ws.next().await.unwrap().unwrap(){
                if matches!(decode_cluster_frame(&b),Ok(ClusterWireFrame::GatewayRedirect(_))){break;}
            }}
        }).await.unwrap();
        timeout(Duration::from_secs(2),async{
            while srv.lifecycle()!=NodeLifecycle::ReadyToTerminate{tokio::time::sleep(Duration::from_millis(5)).await;}
        }).await.unwrap();
        assert_eq!(srv.sample_heartbeat(srv.now_ms()).active_gateway_conns,0);
        assert_eq!(srv.shared.pool.lock().unwrap().shard_count(), 0);
        assert_eq!(srv.sample_heartbeat(srv.now_ms()).reserved_cpu_millicores, 0);
        srv.shutdown().await;
    }
}

#[cfg(test)]
mod shutdown_tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_releases_idle_trunks_from_either_end() {
        for stop_relay_first in [true, false] {
            let key = [4; 32];
            let mut cfg = MultiRoomEdgeConfig::loopback_2c_5m(NodeId(1), key);
            cfg.vpc_bind_addr = Some("127.0.0.1:0".parse().unwrap());
            let authority = MultiRoomEdgeServer::start(cfg).await.unwrap();
            let relay = MultiRoomEdgeServer::start(MultiRoomEdgeConfig::loopback_2c_5m(NodeId(2), key)).await.unwrap();
            relay.register_vpc_peer(NodeId(1), authority.vpc_addr().unwrap());
            let trunk = get_or_connect_vpc_trunk(&relay.shared, NodeId(1)).await.unwrap();
            assert!(trunk.is_alive());
            let (first, second) = if stop_relay_first { (relay, authority) } else { (authority, relay) };
            let weak = Arc::downgrade(&first.shared);
            timeout(Duration::from_secs(1), first.shutdown()).await.unwrap();
            assert!(weak.upgrade().is_none(), "transport tasks retained the stopped node");
            timeout(Duration::from_secs(1), trunk.out_tx.closed()).await.unwrap();
            timeout(Duration::from_secs(1), second.shutdown()).await.unwrap();
        }
    }
}
