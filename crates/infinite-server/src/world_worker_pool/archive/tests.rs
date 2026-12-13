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
            let _ = wait.lock().unwrap().recv_timeout(LIMIT);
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
async fn draining_a_removed_map_does_not_hold_the_host_pool_or_topology() {
    use crate::{UnifiedEdgeConfig, UnifiedEdgeHost, cluster_edge::HostedWorldMapShard};
    use infinite_cluster::{NodeId, WorkloadDemand};
    let tmp = Temp::new();
    let (writers, entered, release) = stalled(2);
    let cfg = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [37; 32]);
    let host = Arc::new(UnifiedEdgeHost::start(cfg).await.unwrap());
    let ch = ChannelId::PRIMARY;
    for map in [1, 2] {
        let n = |n| NonZeroU32::new(n).unwrap();
        let spec = WorldShardSpec::new(MapAsset {
            map: CollisionMap::new(GridPosition::default(), n(16), n(16), n(256)).unwrap(),
            hash: [11; 32],
        });
        let mut archive = OfflineArchive::create(tmp.0.join(map.to_string()), [map as u8;16],
            MapId(map), ch, [11;32]).unwrap();
        archive.writer = writers.clone();
        host.mount_archived_world_shard(HostedWorldMapShard {
            map_id: MapId(map), channel_id: ch, map_epoch: 1,
            demand: WorkloadDemand::dedicated_open_world_map(30, 20, 80),
        }, spec, Box::new(NoApplication), archive).unwrap();
    }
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
    let retiring = host.clone();
    let removal = thread::spawn(move || retiring.unmount_open_world_pack_shard(MapId(1), ch, 1));
    let start = Instant::now();
    while host.world_map_shard_id(MapId(1), ch).is_some() {
        assert!(start.elapsed() < LIMIT / 2);
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    host.with_world_map_shard_mut(MapId(2), ch, |s| {
        s.set_reconnect_grace(Duration::from_secs(1));
        retire(s, 55, 1);
    }).unwrap();
    host.flush_world_map_archive(MapId(2), ch, 1, LIMIT / 2).await.unwrap();
    assert!(!removal.is_finished());
    release.send(()).unwrap();
    assert!(removal.join().unwrap());
    Arc::try_unwrap(host).ok().unwrap().shutdown().await;
    let reopened = OfflineArchive::open(tmp.0.join("1"), [1;16], MapId(1), ch, [11;32]).unwrap();
    assert_eq!(reopened.next_epoch().unwrap(), 2);
}
