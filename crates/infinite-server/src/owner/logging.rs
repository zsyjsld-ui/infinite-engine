//! Collect from the local supervisors, never from arbitrary management
//! responses. No identities, addresses, maps, free text or credentials.
use super::*;
use crate::diagnostics::RunLog;

pub(super) async fn observe(node: Arc<Node>) {
    let Source::Local(local) = &node.source else {
        return;
    };
    let log = &local.log;
    let mut timer = tokio::time::interval(Duration::from_secs(5));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        timer.tick().await;
        let machine = crate::machine::status();
        let mut lanes = 0;
        if let Some(station) = &local.station {
            for world in station.active_worlds() {
                if let Some(host) = world.host() {
                    let maps = world.checkpoint_health();
                    sample(
                        log,
                        &host,
                        world.archives().first().map_or(0, |a| a.slot as u64),
                        world.epoch(),
                        &maps,
                    );
                    lanes += 1;
                }
            }
        } else if let Ok(Some(a)) = local.active() {
            sample(log, &a.host, 0, a.epoch, &a.checkpoints);
            lanes += 1;
        }
        log.record(
            "machine",
            &[
                ("lanes", lanes),
                ("cpuPressure", machine.cpu_pressure as u64),
                ("memoryPressure", machine.memory_pressure as u64),
                ("diskPressure", machine.disk_pressure as u64),
                ("congested", machine.congested as u64),
                ("foregroundKbps", machine.foreground_kbps as u64),
                ("bulkKbps", machine.bulk_kbps as u64),
                ("ceilingKbps", machine.ceiling_kbps as u64),
            ],
        );
        if let Some(stats) = crate::machine::system::snapshot() {
            let p = stats.protection;
            log.record(
                "transport",
                &[
                    ("steal", p.steal as u64),
                    ("burst", p.burst as u64),
                    ("retransmit", p.retransmit as u64),
                    ("recovering", p.recovering as u64),
                    ("tcpKnown", stats.latest.tcp.is_some() as u64),
                    ("tcpOut", stats.latest.tcp.map_or(0, |v| v.0)),
                    ("tcpRetries", stats.latest.tcp.map_or(0, |v| v.1)),
                ],
            );
        }
    }
}

fn sample(log: &RunLog, host: &Host, lane: u64, epoch: u64, maps: &[CheckpointHealth]) {
    let tick = host.tick_health();
    let net = host.egress_health();
    let q = host.combat_queue_stats();
    let disk = host.storage_health();
    let ingress = host.ingress_stats();
    log.record(
        "lane",
        &[
            ("lane", lane),
            ("epoch", epoch),
            ("players", host.online_sessions() as u64),
            ("workUs", tick.last_work_us),
            ("missed", tick.missed_deadlines),
            ("lateMs", tick.last_lateness_ms),
            ("busy", tick.under_pressure as u64),
            ("outKbps", net.payload_kbps as u64),
            ("targetKbps", net.target_kbps as u64),
            ("saturated", net.saturated as u64),
            ("queueSamples", q.samples as u64),
            (
                "queueAgeMs",
                q.last_sample_age_ms.unwrap_or(u32::MAX as u64),
            ),
            ("queueP95Us", q.p95_us as u64),
            ("queueMaxUs", q.max_us as u64),
            ("pending", disk.pending as u64),
            ("oldestMs", disk.oldest_pending_ms),
            ("writeMs", disk.peak_write_ms),
            ("readMs", disk.peak_read_ms),
            ("diskQueueMs", disk.peak_queue_ms),
            ("failedArchives", disk.failed_archives as u64),
            ("overdue", disk.checkpoint_overdue() as u64),
            ("blocked", disk.memory.blocked as u64),
            (
                "unsafeMaps",
                maps.iter().filter(|m| m.blocks_release()).count() as u64,
            ),
            (
                "checkpointFailures",
                maps.iter().filter(|m| m.consecutive_failures > 0).count() as u64,
            ),
            ("rejected", ingress.recent_rejections as u64),
            ("bans", ingress.suspensions as u64),
        ],
    );
}
