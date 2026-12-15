//! Bound work before spawning a public transport task. Each accepted open
//! occupies one rolling-window slot. Confirmed violations use a separate
//! bounded table with fixed expiry, independent of pending handshakes.
mod protection;
use protection::Protection;
use std::{
    collections::{HashMap, VecDeque},
    net::IpAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const SOURCE_OPENS: usize = 64;
const WINDOW: Duration = Duration::from_secs(1);

/// Aggregate counters only. Neither source addresses nor credentials are exported.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IngressStats {
    /// Baseline before the temporary pressure adjustment.
    pub opens_per_second: usize,
    pub pending_per_source: usize,
    pub accepted: u64,
    pub rejected_source: u64,
    pub rejected_global: u64,
    pub rejected_capacity: u64,
    pub rejected_suspended: u64,
    pub recent_rejections: u64,
    pub suspended: usize,
    pub suspensions: u64,
    pub invalid_signatures: u64,
    pub rate_disconnects: u64,
    pub untracked: u64,
    pub reduced: bool,
    pub reductions: u64,
}

impl IngressStats {
    pub fn current_limit(&self) -> usize {
        if self.reduced { self.opens_per_second / 2 } else { self.opens_per_second }
    }
}

#[derive(Default)]
struct Source {
    recent: usize,
    pending: usize,
}

struct State {
    opens: VecDeque<(Instant, Option<IpAddr>)>,
    sources: HashMap<IpAddr, Source>,
    protection: Protection,
    stats: IngressStats,
}

impl State {
    fn release(&mut self, key: IpAddr, pending: bool) {
        let source = self.sources.get_mut(&key).expect("registered source");
        if pending { source.pending -= 1; } else { source.recent -= 1; }
        if source.recent == 0 && source.pending == 0 {
            self.sources.remove(&key);
        }
    }

    fn accept(&mut self, now: Instant, key: Option<IpAddr>) -> bool {
        while self.opens.front().is_some_and(|(at, _)| now.duration_since(*at) >= WINDOW) {
            if let Some((_, Some(old))) = self.opens.pop_front() {
                self.release(old, false);
            }
        }
        self.protection.expire(now, &mut self.stats);
        if key.is_some_and(|ip| self.protection.blocked(ip)) {
            self.stats.rejected_suspended += 1;
            self.protection.refuse(now, &mut self.stats);
            return false;
        }
        if self.opens.len() >= self.stats.current_limit() {
            self.stats.rejected_global += 1;
            self.protection.refuse(now, &mut self.stats);
            return false;
        }
        if let Some(key) = key {
            let source = self.sources.entry(key).or_default();
            if source.pending >= self.stats.pending_per_source || source.recent >= SOURCE_OPENS {
                self.stats.rejected_source += 1;
                self.protection.refuse(now, &mut self.stats);
                return false;
            }
            source.recent += 1;
            source.pending += 1;
        }
        self.opens.push_back((now, key));
        self.stats.accepted += 1;
        true
    }
}

fn private(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(a) => a.is_loopback() || a.is_private(),
        IpAddr::V6(a) => a.is_loopback() || a.is_unique_local(),
    }
}

fn source(ip: IpAddr, private_listener: bool) -> Option<IpAddr> {
    // On a private-only listener the immediate peer can be a shared TLS
    // proxy or the session broker. Limit the original address at that proxy.
    // Never infer identity from headers supplied over the public connection.
    if private_listener && private(ip) {
        return None;
    }
    Some(match ip.to_canonical() {
        IpAddr::V4(a) => IpAddr::V4(a),
        IpAddr::V6(a) => IpAddr::V6((a.to_bits() & (u128::MAX << 64)).into()),
    })
}

pub(super) struct Gate(Mutex<State>);

impl Gate {
    pub(super) fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self(Mutex::new(State {
            opens: VecDeque::new(),
            sources: HashMap::new(),
            protection: Protection::default(),
            stats: IngressStats {
                opens_per_second: capacity.clamp(512, 4096),
                pending_per_source: (capacity / 4).clamp(2, 16),
                ..Default::default()
            },
        })))
    }

    pub(super) fn stats(&self) -> IngressStats {
        let mut state = self.0.lock().expect("ingress");
        let State { protection, stats, .. } = &mut *state;
        protection.expire(Instant::now(), stats);
        *stats
    }

    pub(super) fn observe(&self, pressure: bool) {
        // Never make the simulation wait on an ingress lock.
        if let Ok(mut state) = self.0.try_lock() {
            let State { protection, stats, .. } = &mut *state;
            protection.observe(Instant::now(), pressure, stats);
        }
    }

    pub(super) fn full(&self) {
        let mut state = self.0.lock().expect("ingress");
        let State { protection, stats, .. } = &mut *state;
        stats.rejected_capacity += 1;
        protection.refuse(Instant::now(), stats);
    }

    pub(super) fn rate_disconnect(&self, key: Option<IpAddr>) {
        let mut state = self.0.lock().expect("ingress");
        let State { protection, stats, .. } = &mut *state;
        stats.rate_disconnects += 1;
        if let Some(ip) = key { protection.strike(Instant::now(), ip, stats); }
    }

    pub(super) fn open(self: &Arc<Self>, peer: IpAddr, listener: IpAddr) -> Option<Pending> {
        let key = source(peer, private(listener));
        let mut state = self.0.lock().expect("ingress");
        state.accept(Instant::now(), key).then(|| Pending { gate: Arc::clone(self), key })
    }
}

/// Drop on denial, timeout or cancellation. A successful WS/WT admission
/// releases its source immediately. HTTP keeps its lease until socket close.
pub(super) struct Pending {
    gate: Arc<Gate>,
    key: Option<IpAddr>,
}

impl Pending {
    pub(super) fn denied(&self, error: &super::EdgeAdmissionError) {
        use infinite_cluster::TicketVerifyError;
        if matches!(error, super::EdgeAdmissionError::Ticket(TicketVerifyError::InvalidSignature)) {
            let mut state = self.gate.0.lock().expect("ingress");
            let State { protection, stats, .. } = &mut *state;
            stats.invalid_signatures += 1;
            if let Some(ip) = self.key { protection.strike(Instant::now(), ip, stats); }
        }
    }

    /// Consume the pending permit, retaining only the normalized peer key.
    pub(super) fn admitted(self) -> Option<IpAddr> { self.key }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(key) = self.key {
            self.gate.0.lock().expect("ingress").release(key, true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr { s.parse().unwrap() }

    #[test]
    fn websocket_control_and_data_share_the_budget_but_close_is_always_allowed() {
        use super::super::{InboundRateLimitConfig, Message, TokenBucketLimiter};
        let now = Instant::now();
        let mut bucket = TokenBucketLimiter::new(InboundRateLimitConfig {
            burst_packets: 3, packets_per_sec: 1, ..Default::default()
        }, now);
        assert!(bucket.allow_ws(&Message::Ping(Default::default()), now));
        assert!(bucket.allow_ws(&Message::Pong(Default::default()), now));
        assert!(bucket.allow_ws(&Message::Binary(Default::default()), now));
        assert!(!bucket.allow_ws(&Message::Text("test".into()), now));
        assert!(!bucket.allow_ws(&Message::Ping(Default::default()), now));
        assert!(bucket.allow_ws(&Message::Close(None), now));
        assert!(bucket.allow_ws(&Message::Binary(Default::default()), now + WINDOW));
    }

    #[test]
    fn canonical_peers_and_private_proxy_scope() {
        assert_eq!(source(ip("::ffff:192.0.2.3"), false), Some(ip("192.0.2.3")));
        assert_eq!(source(ip("2001:db8:1:2::1"), true), source(ip("2001:db8:1:2::abcd"), false));
        assert_ne!(source(ip("2001:db8:1:3::1"), false), source(ip("2001:db8:1:2::1"), false));
        for addr in ["::1", "127.0.0.1", "10.0.2.1", "fd00::3", "::ffff:172.16.0.1"] {
            assert_eq!(source(ip(addr), true), None);
            assert!(source(ip(addr), false).is_some());
        }
    }

    #[test]
    fn pending_survives_window_and_drops_on_cancel() {
        let gate = Gate::new(8);
        let peer = ip("192.0.2.1");
        let addr = ip("0.0.0.0");
        let first = gate.open(peer, addr).unwrap();
        let second = gate.open(peer, addr).unwrap();
        assert!(gate.open(peer, addr).is_none());
        let mut state = gate.0.lock().unwrap();
        let later = Instant::now() + WINDOW;
        assert!(!state.accept(later, Some(peer)));
        assert!(state.opens.is_empty());
        assert!(state.accept(later, Some(ip("192.0.2.2"))));
        drop(state);
        drop((first, second));
        assert!(!gate.0.lock().unwrap().sources.contains_key(&peer));
        assert_eq!(gate.stats().rejected_source, 2);
    }

    #[test]
    fn rejected_opens_do_not_use_slots_create_entries_or_extend_deadlines() {
        let gate = Gate::new(512);
        let mut state = gate.0.lock().unwrap();
        let now = Instant::now();
        let peer = ip("192.0.2.1");
        for _ in 0..SOURCE_OPENS {
            assert!(state.accept(now, Some(peer)));
            state.release(peer, true);
        }
        assert!(!state.accept(now, Some(peer)));
        for _ in SOURCE_OPENS..512 {
            assert!(state.accept(now, None));
        }
        assert!(!state.accept(now + Duration::from_millis(999), Some(ip("192.0.2.2"))));
        assert_eq!((state.sources.len(), state.opens.len()), (1, 512));
        assert!(state.accept(now + WINDOW, None));
        assert_eq!((state.sources.len(), state.opens.len()), (0, 1));
        assert_eq!(state.stats.rejected_global, 1);
        assert_eq!(state.stats.rejected_source, 1);
    }

    #[tokio::test]
    async fn live_session_keeps_responding_while_new_opens_are_denied() {
        use super::super::{MultiRoomEdgeConfig, MultiRoomEdgeServer, NodeId, TcpStream, WorkloadLeaseWire};
        use futures_util::{SinkExt, StreamExt};
        use infinite_cluster::{ClusterPlacementTicket, GameArchetype};
        use tokio_tungstenite::{client_async, tungstenite::Message};
        let cfg = MultiRoomEdgeConfig::loopback_2c_5m(NodeId(1), [6;32]);
        let host = MultiRoomEdgeServer::start(cfg).await.unwrap();
        host.register_pack_toml("test", include_str!("../../tests/fixtures/lifecycle_map.toml")).unwrap();
        let kind = GameArchetype::OpenWorldGatewayShard;
        host.install_gateway_lease(WorkloadLeaseWire {
            lease_id: 9, target_node_id: 1, archetype_code: kind.to_code(), expected_players: 1,
            cpu_millicores: 1, egress_kbps: 1, memory_mib: 1, migratable: true, lease_epoch: 1,
        }, Some("review"), 0).unwrap();
        let connect = || async {
            let tcp = TcpStream::connect(host.local_addr()).await?;
            client_async(host.ws_endpoint(), tcp).await
        };
        let (mut first, _) = connect().await.unwrap();
        let ticket = ClusterPlacementTicket::issue(&[6;32], 9, NodeId(1), 3, kind, 1, 0, 60_000);
        first.send(Message::Binary(ticket.to_wire().encode().to_vec().into())).await.unwrap();
        async fn ping(ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>, value: u8) {
            ws.send(Message::Ping(vec![value].into())).await.unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                while !matches!(ws.next().await.unwrap().unwrap(), Message::Pong(data) if data[..] == [value]) {}
            }).await.unwrap();
        }
        ping(&mut first, 1).await;
        // Simulate a spent global budget with one additional local connection.
        host.shared.ingress.0.lock().unwrap().stats.opens_per_second = 0;
        assert!(connect().await.is_err());
        assert_eq!(host.ingress_stats().rejected_global, 1);
        ping(&mut first, 2).await;
        assert_eq!(host.admission_stats().accepted, 1);
        host.shared.ingress.0.lock().unwrap().stats.opens_per_second = 512;
        assert!(connect().await.is_ok());
        assert_eq!(host.ingress_stats().accepted, 2);
        host.shutdown().await;
    }
}
