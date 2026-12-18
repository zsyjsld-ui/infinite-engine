use super::*;
use crate::{WorldShardSpec, battle_application::NoApplication, world_worker_pool::ManagedWorldShard};
use infinite_core::{CollisionMap, GridPosition};
use infinite_protocol::asset::MapAsset;
use std::{fs, num::NonZeroU32, sync::Mutex, thread};

const LIMIT: Duration = Duration::from_secs(5);

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("archive-io-{:016x}", getrandom::u64().unwrap()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn mount_pair(&self, host: &crate::UnifiedEdgeHost, writers: &Writers) {
        use crate::cluster_edge::HostedWorldMapShard;
        use infinite_cluster::WorkloadDemand;
        let ch = ChannelId::PRIMARY;
        for map in [1, 2] {
            let n = |n| NonZeroU32::new(n).unwrap();
            let spec = WorldShardSpec::new(MapAsset {
                map: CollisionMap::new(GridPosition::default(), n(16), n(16), n(256)).unwrap(),
                hash: [11; 32],
            });
            let mut archive = OfflineArchive::create(self.0.join(map.to_string()), [map as u8;16],
                MapId(map), ch, [11;32]).unwrap();
            archive.writer = writers.clone();
            host.mount_archived_world_shard(HostedWorldMapShard {
                map_id: MapId(map), channel_id: ch, map_epoch: 1,
                demand: WorkloadDemand::dedicated_open_world_map(30, 20, 80),
            }, spec, Box::new(NoApplication), archive).unwrap();
        }
    }

    fn shard(&self, map: u32, writers: &Writers) -> BattleWorldShard {
        let n = |n| NonZeroU32::new(n).unwrap();
        let spec = WorldShardSpec::new(MapAsset {
            map: CollisionMap::new(GridPosition::default(), n(16), n(16), n(256)).unwrap(),
            hash: [11; 32],
        });
        let mut shard = BattleWorldShard::from_spec(u64::from(map), "io", spec, Box::new(NoApplication)).unwrap();
        let mut archive = OfflineArchive::create(self.0.join(map.to_string()), [map as u8;16],
            MapId(map), ChannelId::PRIMARY, [11;32]).unwrap();
        archive.writer = writers.clone();
        shard.enable_offline_archive(archive).unwrap();
        shard.set_reconnect_grace(Duration::from_secs(2));
        shard
    }
}

impl Drop for Temp {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

fn retire(s: &mut BattleWorldShard, id: u64, epoch: u64) {
    let token = ControlToken { id, epoch };
    s.attach_default_player(id, token, None, tokio::sync::mpsc::channel(1).0).unwrap();
    s.detach_player_with_grace(id, Some(Duration::ZERO)).unwrap();
}

// A deterministic stop inside one worker. The journal, the queue, the actual
// writes and the receipt processing are identical to a normal archive.
fn stalled(threads: usize) -> (Writers, Receiver<()>, mpsc::Sender<()>) {
    let (notify, entered) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let writers = Writers::start(threads, 1, move |batch| {
        if batch.jobs[0].id == 999 {
            notify.send(()).unwrap();
            let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(20));
        }
        batch.save();
    }).unwrap();
    (writers, entered, release)
}

#[test]
fn blocked_map_does_not_serialize_the_other_maps() {
    for threads in [1, 2] {
        let tmp = Temp::new();
        let (writers, entered, release) = stalled(threads);
        let mut slow = tmp.shard(1, &writers);
        let mut healthy = tmp.shard(2, &writers);
        retire(&mut slow, 999, 1);
        retire(&mut healthy, 20, 1);
        slow.step_tick(1, 50, 262144).unwrap();
        entered.recv_timeout(LIMIT).unwrap();
        let start = Instant::now();
        let mut ticks = 0;
        let deadline = if threads == 1 { Duration::from_millis(300) } else { LIMIT / 2 };
        while !healthy.is_dormant() && start.elapsed() < deadline {
            ticks += 1;
            healthy.step_tick(ticks, ticks * 50, 262144).unwrap();
            thread::sleep(Duration::from_millis(1));
        }
        let elapsed = start.elapsed();
        let stats = healthy.offline_archive_stats().unwrap();
        assert_eq!(stats.confirmed, u64::from(threads > 1));
        assert_eq!(slow.offline_archive_stats().unwrap().pending, 1);
        release.send(()).unwrap();
        healthy.flush_offline_archive().unwrap();
        slow.flush_offline_archive().unwrap();
        eprintln!("writers {threads}, healthy confirmations before release {}, observed {elapsed:?}, queue {} ms",
            stats.confirmed, healthy.offline_archive_stats().unwrap().last_queue_ms);
        assert!(healthy.is_dormant() && slow.is_dormant());
    }
}

#[test]
fn full_queue_keeps_residents_and_oldest_first_order_across_generation_replacement() {
    let tmp = Temp::new();
    let (writers, entered, release) = stalled(1);
    let mut slow = tmp.shard(1, &writers);
    let mut waiting = tmp.shard(2, &writers);
    let mut overflow = tmp.shard(3, &writers);
    retire(&mut slow, 999, 1);
    slow.step_tick(1, 50, 262144).unwrap();
    entered.recv_timeout(LIMIT).unwrap();
    retire(&mut waiting, 8, 1);
    waiting.step_tick(1, 50, 262144).unwrap();
    for id in (1..=40).rev() { retire(&mut overflow, id, 1); }
    overflow.step_tick(1, 50, 262144).unwrap();
    retire(&mut overflow, 40, 2);
    let stats = overflow.offline_archive_stats().unwrap();
    assert_eq!((stats.queue_full, stats.pending, stats.resident), (1, 40, 40));
    let a = overflow.archive.as_ref().unwrap();
    assert_eq!(a.order.iter().copied().collect::<Vec<_>>(), (1..=40).rev().collect::<Vec<_>>());
    assert_eq!(a.queued[&40].token.epoch, 2);
    assert!(stats.last_error.is_none());
    release.send(()).unwrap();
    overflow.flush_offline_archive().unwrap();
    let stats = overflow.offline_archive_stats().unwrap();
    assert_eq!((stats.pending, stats.archived, stats.confirmed, stats.oldest_pending_ms), (0, 40, 40, 0));
    waiting.flush_offline_archive().unwrap();
    slow.flush_offline_archive().unwrap();
}

#[test]
fn delayed_read_cannot_replace_a_new_session_that_consumed_the_image() {
    let tmp = Temp::new();
    let mut s = tmp.shard(1, &Writers::shared().unwrap());
    retire(&mut s, 42, 1);
    s.flush_offline_archive().unwrap();
    let Some(ArchiveLookup::Cold(read)) = s.archive_read(ShardAccount::Local(42)) else { panic!() };
    let active = ControlToken { id: 42, epoch: 2 };
    s.attach_default_player(42, active, None, tokio::sync::mpsc::channel(1).0).unwrap();
    let late = ControlToken { id: 42, epoch: 3 };
    assert!(s.attach_prepared_player(late, None, tokio::sync::mpsc::channel(1).0, Some(read.read())).is_err());
    assert!(s.detach_session(active).unwrap());
}

#[tokio::test]
async fn archive_unload_retains_a_stalled_map_and_does_not_hold_the_host_pool_or_topology() {
    use crate::{UnifiedEdgeConfig, UnifiedEdgeHost};
    use infinite_cluster::NodeId;
    let tmp = Temp::new();
    let (writers, entered, release) = stalled(2);
    let cfg = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [37; 32]);
    let host = Arc::new(UnifiedEdgeHost::start(cfg).await.unwrap());
    let ch = ChannelId::PRIMARY;
    tmp.mount_pair(&host, &writers);
    host.with_world_map_shard_mut(MapId(1), ch, |s| {
        s.set_reconnect_grace(Duration::from_secs(1));
        retire(s, 999, 1);
        assert!(!s.poll_offline_archive().unwrap());
    }).unwrap();
    entered.recv_timeout(LIMIT).unwrap();
    let timed = host.flush_world_map_archive(MapId(1), ch, 1, Duration::from_millis(25)).await;
    assert!(timed.unwrap_err().contains("timed out"));
    host.with_world_map_shard_mut(MapId(1), ch, |s| {
        assert_eq!(s.offline_archive_stats().unwrap().resident, 1);
    }).unwrap();
    let original = host.world_map_shard_id(MapId(1), ch).unwrap();
    assert!(!host.unmount_open_world_pack_shard(MapId(1), ch, 1));
    let timed = host.drain_and_unmount_world_map(MapId(1), ch, 1, Duration::from_millis(25)).await;
    assert!(timed.unwrap_err().contains("unconfirmed"));
    assert_eq!(host.world_map_shard_id(MapId(1), ch), Some(original));
    assert!(host.issue_direct_map_entry_session(999, 1, MapId(1), ch, 60000).is_ok());
    let mut removal = Box::pin(host.drain_and_unmount_world_map(MapId(1), ch, 1, LIMIT));
    assert!(futures_util::poll!(&mut removal).is_pending());
    assert!(host.issue_direct_map_entry_session(999, 2, MapId(1), ch, 60000).is_err());
    drop(removal);
    assert!(host.issue_direct_map_entry_session(999, 3, MapId(1), ch, 60000).is_ok());
    let mut removal = Box::pin(host.drain_and_unmount_world_map(MapId(1), ch, 1, LIMIT));
    assert!(futures_util::poll!(&mut removal).is_pending());
    host.with_world_map_shard_mut(MapId(2), ch, |s| {
        s.set_reconnect_grace(Duration::from_secs(1));
        retire(s, 55, 1);
    }).unwrap();
    host.flush_world_map_archive(MapId(2), ch, 1, LIMIT / 2).await.unwrap();
    assert_eq!(host.world_map_shard_id(MapId(1), ch), Some(original));
    release.send(()).unwrap();
    removal.await.unwrap();
    assert_eq!(host.world_map_shard_id(MapId(1), ch), None);
    Arc::try_unwrap(host).ok().unwrap().shutdown().await;
    let reopened = OfflineArchive::open(tmp.0.join("1"), [1;16], MapId(1), ch, [11;32]).unwrap();
    assert_eq!(reopened.next_epoch().unwrap(), 2);
}

#[tokio::test]
async fn storage_stalled_writers_limit_new_placement_and_recover_without_external_polling() {
    use crate::{CapacityPressure, StoragePhase, UnifiedEdgeConfig, UnifiedEdgeHost};
    use infinite_cluster::{ClusterDirector, NodeId, WorkloadDemand};
    use infinite_protocol::cluster::EdgeHeartbeatWire;

    let tmp = Temp::new();
    let mut cfg = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [15;32]);
    let cap = cfg.capacity;
    cfg.worker_threads = std::num::NonZeroUsize::new(2).unwrap();
    let host = UnifiedEdgeHost::start(cfg).await.unwrap();
    let (writers, entered, release) = stalled(2);
    tmp.mount_pair(&host, &writers);
    let ch = ChannelId::PRIMARY;
    for map in [MapId(1), MapId(2)] {
        host.with_world_map_shard_mut(map, ch, |s| {
            s.set_reconnect_grace(Duration::from_secs(1));
            retire(s, 999, 1);
            assert!(!s.poll_offline_archive().unwrap());
        }).unwrap();
        entered.recv_timeout(LIMIT).unwrap();
    }
    // The production coordinators, not the test or heartbeat reader, drive
    // all transitions. Give the five-window capacity report time to warm up.
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            if host.storage_health().phase == StoragePhase::Paused
                && host.capacity_report().is_some_and(|r| r.diagnostics.storage.phase == StoragePhase::Paused) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }).await.unwrap();
    let report = host.capacity_report().unwrap();
    assert_eq!(report.estimate.pressure, Some(CapacityPressure::Storage));
    assert_eq!(report.estimate.additional_players(), Some(0));
    assert_eq!(report.diagnostics.storage.pending, 2);
    assert!(report.diagnostics.storage.oldest_pending_ms >= 1000);
    assert!(host.issue_direct_map_entry_session(123, 5, MapId(1), ch, 60_000).is_err());
    assert!(host.issue_direct_map_entry_session(999, 6, MapId(1), ch, 60_000).is_ok());

    let mut director = ClusterDirector::new(60_000);
    director.register_node(NodeId(1), "ws://a", cap, 90_000);
    director.register_node(NodeId(2), "ws://b", cap, 90_000);
    let hb = host.sample_heartbeat(5000);
    assert_eq!(hb.reserved_cpu_millicores, cap.total_cpu_millicores);
    let wire = EdgeHeartbeatWire::decode(&hb.encode()).unwrap();
    assert!(director.ingest_heartbeat_at(wire, 90_100));
    let demand = WorkloadDemand::hero_defense_athena(4, 600);
    let target = director.schedule_workload_preferring(demand, Some(NodeId(1)), None, 90_200).unwrap().target_node;
    assert_eq!(target, NodeId(2));
    eprintln!("storage protection: {report}, new work assigned to node {}", target.0);

    drop(release);
    for map in [MapId(1), MapId(2)] {
        host.flush_world_map_archive(map, ch, 1, LIMIT).await.unwrap();
    }
    let mut rates = vec![];
    tokio::time::timeout(Duration::from_secs(18), async {
        loop {
            let h = host.storage_health();
            if rates.last() != Some(&h.new_accounts_per_50ms) { rates.push(h.new_accounts_per_50ms); }
            if h.phase == StoragePhase::Healthy { break; }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }).await.unwrap();
    assert_eq!(rates, [Some(0), Some(2), Some(4), Some(8), None]);
    assert_eq!(host.storage_health().pending, 0);
    assert!(host.issue_direct_map_entry_session(123, 7, MapId(1), ch, 60_000).is_ok());
    let recovered = host.sample_heartbeat(20_000);
    assert!(recovered.reserved_cpu_millicores < cap.total_cpu_millicores);
    assert!(director.ingest_heartbeat_at(recovered, 110_000));
    let target = director.schedule_workload_preferring(demand, Some(NodeId(1)), None, 110_100).unwrap().target_node;
    assert_eq!(target, NodeId(1));
    eprintln!("storage recovery: limits {rates:?}, new work assigned to node {}", target.0);
    host.shutdown().await;
}

#[test]
fn storage_memory_stays_bounded_across_write_failures_and_repeated_warm_reentry() {
    let tmp = Temp::new();
    let storage = crate::capacity::Telemetry::for_host(8).storage;
    let mut shard = tmp.shard(1, &Writers::shared().unwrap());
    shard.monitor_archive(&storage);
    let players = tmp.0.join("1").join("players");
    let away = tmp.0.join("1").join("parked");
    fs::rename(&players, &away).unwrap();

    let mut n = 0;
    while !storage.health().memory.blocked {
        n += 1;
        assert!(n <= 16);
        retire(&mut shard, n, 1);
    }
    let full = storage.health().memory;
    assert_eq!((full.budget_bytes, full.reserved_accounts), (1 << 20, n));
    assert!(full.pending_bytes > 0 && n > 1);
    assert_eq!(storage.sample(Instant::now(), false).phase, crate::StoragePhase::Paused);
    for attempt in 2..=9 {
        assert!(shard.flush_offline_archive().is_err());
        for id in 1000..1128 {
            let denied = shard.attach_default_player(id, ControlToken { id, epoch: attempt }, None,
                tokio::sync::mpsc::channel(1).0).unwrap_err();
            assert!(denied.contains("memory budget"));
        }
        // Replacing a queued generation does not grow the queue or its byte charge.
        retire(&mut shard, 1, attempt);
        let m = storage.health().memory;
        assert_eq!((m.reserved_accounts, m.pending_bytes), (n, full.pending_bytes));
        assert_eq!(shard.accounts.ids.len(), n as usize);
        let stats = shard.offline_archive_stats().unwrap();
        assert_eq!((stats.pending, stats.resident, stats.confirmed), (n as usize, n as usize, 0));
    }
    assert_eq!(storage.health().memory.denied, 1024);
    fs::rename(&away, &players).unwrap();
    shard.flush_offline_archive().unwrap();
    let m = storage.health().memory;
    assert_eq!((m.charged_bytes(), m.blocked), (0, false));
    for _ in 0..9 { storage.sample(Instant::now(), false); }
    assert_eq!(storage.health().phase, crate::StoragePhase::Healthy);
    drop(shard);
    let archive = OfflineArchive::open(tmp.0.join("1"), [1;16], MapId(1), ChannelId::PRIMARY, [11;32]).unwrap();
    assert_eq!(archive.cold.len(), n as usize);
    for id in 1..=n {
        let entry = &archive.cold[&id];
        assert_eq!(entry.token().epoch, if id == 1 { 9 } else { 1 });
        entry.read(&archive.dir).unwrap();
    }
    eprintln!("archive memory: {n} dirty accounts, {} pending bytes, {} refused, {n} verified",
        full.pending_bytes, m.denied);
}

#[test]
fn storage_memory_releases_only_on_matching_receipt_and_rolls_back_failed_cold_admission() {
    let tmp = Temp::new();
    let storage = crate::capacity::Telemetry::for_host(1).storage;
    let (writers, entered, release) = stalled(1);
    let mut shard = tmp.shard(1, &writers);
    shard.monitor_archive(&storage);
    retire(&mut shard, 999, 1);
    assert!(!shard.poll_offline_archive().unwrap());
    entered.recv_timeout(LIMIT).unwrap();
    let m = storage.health().memory;
    assert!(m.blocked && m.pending_bytes != 0);
    let attach = |s: &mut BattleWorldShard, epoch| {
        s.attach_default_player(999, ControlToken { id: 999, epoch }, None, tokio::sync::mpsc::channel(1).0)
    };
    attach(&mut shard, 2).unwrap();
    drop(release);
    shard.flush_offline_archive().unwrap();
    // Receipt was for epoch 1. The active generation and its grace own the slot.
    assert_eq!(storage.health().memory.pending_bytes, 0);
    shard.detach_player(999).unwrap();
    assert_eq!(storage.health().memory.reserved_accounts, 1);
    attach(&mut shard, 3).unwrap();
    shard.detach_player_with_grace(999, Some(Duration::ZERO)).unwrap();
    shard.flush_offline_archive().unwrap();
    assert_eq!(storage.health().memory.charged_bytes(), 0);
    assert!(attach(&mut shard, 3).is_err());
    assert_eq!(storage.health().memory.charged_bytes(), 0);
    attach(&mut shard, 4).unwrap();
    assert_eq!(storage.health().memory.reserved_accounts, 1);
    drop(shard);
    assert_eq!(storage.health().memory.charged_bytes(), 0);
}

mod shutdown;

mod checkpoints;

mod replica_restore;

#[test]
fn crowded_retirement_combines_syncs_and_waits_for_durable_confirmation() {
    let tmp = Temp::new();
    let (tx, rx) = mpsc::channel();
    let (resume, next) = mpsc::channel();
    let gate = Mutex::new(next);
    let writers = Writers::start(1, 4, move |batch| {
        if batch.jobs[0].id == 1 {
            tx.send(batch.jobs.len()).unwrap();
            let _ = gate.lock().unwrap().recv_timeout(LIMIT);
        }
        batch.save();
    }).unwrap();
    let mut s = tmp.shard(1, &writers);
    for id in 1..=100 { retire(&mut s, id, 1); }
    s.step_tick(1, 50, 262144).unwrap();
    s.poll_offline_archive().unwrap();
    let count = rx.recv_timeout(LIMIT).unwrap();
    let stats = s.offline_archive_stats().unwrap();
    assert_eq!((stats.pending, stats.confirmed, stats.resident), (100, 0, 100));
    assert!(s.ensure_archive_clean().is_err());
    resume.send(()).unwrap();
    s.flush_offline_archive().unwrap();
    assert_eq!(s.offline_archive_stats().unwrap().confirmed, 100);
    assert_eq!(count, 100);
    assert_eq!(fs::read_dir(tmp.0.join("1/players")).unwrap().count(), 1);
    drop(s);
    let a = OfflineArchive::open(tmp.0.join("1"), [1;16], MapId(1), ChannelId::PRIMARY, [11;32]).unwrap();
    assert_eq!(a.cold.len(), 100);
}

#[test]
fn byte_limited_burst_requeues_the_tail_without_replacing_a_newer_session() {
    let tmp = Temp::new();
    let (tx, rx) = mpsc::channel();
    let (resume, next) = mpsc::channel();
    let gate = Mutex::new(next);
    let writers = Writers::start(1, 4, move |batch| {
        let ids = batch.jobs.iter().map(|j| (j.id, j.token.epoch)).collect::<Vec<_>>();
        tx.send(ids).unwrap();
        let _ = gate.lock().unwrap().recv_timeout(LIMIT);
        batch.save_with_limit(1);
    }).unwrap();
    let mut s = tmp.shard(1, &writers);
    for id in 1..=100 { retire(&mut s, id, 1); }
    s.step_tick(1, 50, 262144).unwrap();
    s.poll_offline_archive().unwrap();
    let first = rx.recv_timeout(LIMIT).unwrap();
    assert_eq!(first.len(), 100);
    retire(&mut s, 88, 2);
    s.step_tick(2, 100, 262144).unwrap();
    resume.send(()).unwrap();
    let start = Instant::now();
    let mut saved = Vec::new();
    loop {
        s.poll_offline_archive().unwrap();
        let st = s.offline_archive_stats().unwrap();
        if let Ok(ids) = rx.try_recv() {
            assert_eq!(st.pending + st.confirmed as usize, 100);
            if saved.is_empty() {
                assert_eq!((st.confirmed, st.resident), (32, 68));
                assert_eq!(ids[0], (33, 1));
            }
            saved.extend(ids.into_iter().take(BATCH));
            resume.send(()).unwrap();
        }
        if st.pending == 0 { break; }
        assert!(start.elapsed() < LIMIT);
        thread::sleep(Duration::from_millis(1));
    }
    assert!(saved.contains(&(88, 2)) && !saved.contains(&(88, 1)));
    let st = s.offline_archive_stats().unwrap();
    assert_eq!((st.confirmed, st.resident, st.archived), (100, 0, 100));
    drop(s);
    let a = OfflineArchive::open(tmp.0.join("1"), [1;16], MapId(1), ChannelId::PRIMARY, [11;32]).unwrap();
    assert_eq!(a.cold[&88].token().epoch, 2);
}
