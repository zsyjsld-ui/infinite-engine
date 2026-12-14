//! Live bandwidth advice and rate-limited, non-blocking operator notices.
use super::MultiRoomEdgeServer;
use crate::{BandwidthNotice, BandwidthState, egress::SHARE_TTL_MS};
use infinite_cluster::{EgressShare, durable::DurableCluster};
use std::sync::{Mutex, atomic::{AtomicBool, Ordering}};
use tokio::sync::broadcast;

#[derive(Default)]
struct Assignment {
    share: Option<EgressShare>,
    cleared_at: Option<u64>,
}

pub(super) struct Bandwidth {
    assignment: Mutex<Assignment>,
    latest: Mutex<Option<BandwidthNotice>>,
    events: broadcast::Sender<BandwidthNotice>,
    logging: AtomicBool,
}

impl Default for Bandwidth {
    fn default() -> Self {
        Self {
            assignment: Mutex::new(Assignment::default()),
            latest: Mutex::new(None),
            events: broadcast::channel(16).0,
            logging: AtomicBool::new(true),
        }
    }
}

impl Bandwidth {
    pub(super) fn logging(&self) -> bool { self.logging.load(Ordering::Relaxed) }

    pub fn current_share(&self) -> Option<EgressShare> {
        self.assignment.lock().expect("bandwidth share").share
    }

    pub fn publish(&self, notice: BandwidthNotice) {
        *self.latest.lock().expect("bandwidth notice") = Some(notice);
        let _ = self.events.send(notice);
        if self.logging.load(Ordering::Relaxed) {
            // A slow console or log collector must not stall the world thread.
            tokio::task::spawn_blocking(move || {
                use std::io::Write;
                let _ = writeln!(std::io::stderr().lock(), "{notice}");
            });
        }
    }
}

impl MultiRoomEdgeServer {
    /// Subscribe to transitions only. Read bandwidth_warning() for initial state.
    pub fn subscribe_bandwidth(&self) -> broadcast::Receiver<BandwidthNotice> {
        self.shared.bandwidth.events.subscribe()
    }

    /// Snapshot from the start of the current incident. For live byte rates
    /// use egress_health(). A recovery clears the warning.
    pub fn bandwidth_warning(&self) -> Option<BandwidthNotice> {
        self.shared.bandwidth.latest.lock().expect("bandwidth notice")
            .filter(|notice| notice.state != BandwidthState::Healthy)
    }

    /// Disable console output when the embedding application handles events.
    pub fn set_bandwidth_logging(&self, enabled: bool) {
        self.shared.bandwidth.logging.store(enabled, Ordering::Relaxed);
    }

    /// Accept only a current assignment from the trusted control channel.
    /// The echoed heartbeat timestamp must use this instance's now_ms().
    pub fn apply_egress_share(&self, share: EgressShare) -> bool {
        let now = self.now_ms();
        if share.node_id != self.node_id() || share.group_id == 0
            || share.report_ms > now || now - share.report_ms > SHARE_TTL_MS
            || share.group_safe_kbps == 0 || share.target_kbps > share.group_safe_kbps
            || share.fair_kbps > share.group_safe_kbps
        {
            return false;
        }
        let mut current = self.shared.bandwidth.assignment.lock().expect("bandwidth share");
        if current.cleared_at.is_some_and(|ms| ms >= share.report_ms)
            || current.share.is_some_and(|old| old.report_ms >= share.report_ms)
        {
            return false;
        }
        current.share = Some(share);
        true
    }

    /// Call after removing this node from a shared link.
    pub fn clear_egress_share(&self) {
        let mut current = self.shared.bandwidth.assignment.lock().expect("bandwidth share");
        current.share = None;
        // Discard replies still in flight when membership was removed.
        current.cleared_at = Some(self.now_ms());
    }

    /// One in-process heartbeat round for a configured shared link. Returns
    /// the number of hosts that received fresh targets. No disk writes.
    pub fn refresh_shared_egress(
        control: &mut DurableCluster,
        group_id: u32,
        hosts: &[&Self],
        received_ms: u64,
    ) -> usize {
        let mut accepted = std::collections::BTreeMap::new();
        for &host in hosts {
            if control.shared_egress(host.node_id()).is_some_and(|s| s.group_id == group_id) {
                accepted.insert(host.node_id(), host);
            }
        }
        // Check the whole membership before invalidating the cached group usage.
        accepted.retain(|_, host| {
            control.ingest_heartbeat_at(host.sample_heartbeat(host.now_ms()), received_ms)
        });
        control.egress_shares(group_id).into_iter().filter(|share| {
            accepted.get(&share.node_id).is_some_and(|host| host.apply_egress_share(*share))
        }).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edge_http::{EdgeHttpResponse, sync_http_handler};
    use crate::multi_room_daemon::MultiRoomEdgeConfig;
    use infinite_cluster::{ClusterDirector, NodeCapacity, NodeId, WorldMapTopologyController};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::TcpStream, time::{sleep, timeout}};

    #[tokio::test]
    async fn one_http_sender_warns_an_idle_sibling_through_the_heartbeat_loop() {
        let path = std::env::temp_dir().join(format!(
            "infinite-egress-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let mut control = DurableCluster::create(
            &path, [11; 16], ClusterDirector::new(10_000), WorldMapTopologyController::default(),
        ).unwrap();
        let start = Instant::now();
        let config = |id| MultiRoomEdgeConfig::loopback_2c_5m(NodeId(id), [7; 32]);
        let a = MultiRoomEdgeServer::start(config(1)).await.unwrap();
        let b = MultiRoomEdgeServer::start(config(2)).await.unwrap();
        let hosts = [&a, &b];
        control.set_shared_egress_mbps(1, 1, &[a.node_id(), b.node_id()]).unwrap();
        for h in hosts {
            h.set_bandwidth_logging(false);
            control.reconcile_node(
                h.node_id(), h.ws_endpoint(), NodeCapacity::default(),
                &h.control_inventory().unwrap(), &[], 0,
            ).unwrap();
        }
        let refresh = |c: &mut DurableCluster| {
            MultiRoomEdgeServer::refresh_shared_egress(c, 1, &hosts, start.elapsed().as_millis() as u64)
        };
        assert_eq!(refresh(&mut control), 2);
        for share in control.egress_shares(1) {
            assert_eq!(share.target_kbps, 440);
            assert!(!a.apply_egress_share(share)); // duplicate or wrong recipient
        }
        let mut events = a.subscribe_bandwidth();
        assert!(a.bandwidth_warning().is_none());
        // Large downloads now yield to the shared clock. Exercise the same
        // 480 kB burst using foreground replies on one keep-alive socket.
        b.set_http_handler(Some(sync_http_handler(|_| EdgeHttpResponse::text(200, "x".repeat(30_000)))));
        let notice = timeout(Duration::from_secs(6), async {
            let mut stream = TcpStream::connect(b.local_addr()).await.unwrap();
            let mut burst = "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n".repeat(15);
            burst.push_str("GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            stream.write_all(burst.as_bytes()).await.unwrap();
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).await.unwrap();
            assert!(bytes.len() >= 480_000);
            loop {
                sleep(Duration::from_millis(200)).await;
                assert_eq!(refresh(&mut control), 2);
                if let Ok(event) = events.try_recv() {
                    break event;
                }
            }
        }).await.unwrap();
        assert_eq!(notice.state, BandwidthState::SharedLimit);
        assert_eq!(notice.health.payload_kbps, 0);
        assert_eq!(notice.health.target_kbps, 220);
        assert!(notice.to_string().contains("共享出口带宽不足"));
        assert_eq!(a.bandwidth_warning(), Some(notice));
        control.remove_shared_egress(1).unwrap();
        a.clear_egress_share();
        b.clear_egress_share();
        assert!(!a.apply_egress_share(notice.shared.unwrap()));
        // Both hosts now share this machine's 5 Mbps automatically.
        // A gets at least its reserve and at most half while idle.
        timeout(Duration::from_secs(3), async {
            while !(275..=2200).contains(&a.egress_health().target_kbps) {
                sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        b.shutdown().await;
        // Once the other host leaves, the full local ceiling returns.
        timeout(Duration::from_secs(3), async {
            while a.egress_health().target_kbps != 4400 {
                sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        a.shutdown().await;
        drop(control);
        std::fs::remove_dir_all(path).unwrap();
    }
}
