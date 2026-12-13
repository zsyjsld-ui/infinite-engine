use super::*;
use crate::{UnifiedEdgeConfig, UnifiedEdgeHost, cluster_edge::HostedWorldMapShard};
use infinite_cluster::{NodeId, WorkloadDemand};

const MAP: MapId = MapId(1);
const CH: ChannelId = ChannelId::PRIMARY;
const POS: GridPosition = GridPosition { x: 1536, y: 2048 };

fn spec() -> WorldShardSpec {
    let n = |n| NonZeroU32::new(n).unwrap();
    WorldShardSpec::new(MapAsset {
        map: CollisionMap::new(GridPosition::default(), n(16), n(16), n(256)).unwrap(),
        hash: [11;32],
    })
}

fn enter(s: &mut BattleWorldShard, id: u64, epoch: u64) -> ControlToken {
    let token = ControlToken { id, epoch };
    s.attach_default_player(id, token, None, tokio::sync::mpsc::channel(32).0).unwrap();
    token
}

#[tokio::test]
async fn checkpoint_restart_waits_only_for_a_writer_and_never_resets_a_bad_archive() {
    let tmp = Temp::new();
    let dir = tmp.0.join("1");
    let open = |history, limit| OfflineArchive::open_after_restart(&dir, history, MAP, CH, [11;32], limit);
    assert!(open([1;16], LIMIT).await.is_err());
    assert!(!dir.exists());
    let writer = OfflineArchive::create(&dir, [1;16], MAP, CH, [11;32]).unwrap();
    let error = open([1;16], Duration::from_millis(150)).await.err().unwrap();
    assert!(error.contains("timed out"));
    let release = async { tokio::time::sleep(Duration::from_millis(40)).await; drop(writer); };
    let (_, result) = tokio::join!(release, open([1;16], LIMIT));
    drop(result.unwrap());
    let error = open([2;16], LIMIT).await.err().unwrap();
    assert!(error.contains("mismatch"), "{error}");
    assert!(open([1;16], LIMIT).await.is_ok());
}

// The child exits with a live player. No detach, shutdown or Rust Drop runs.
// Use the real stale-writer interval, independent of the fast unit tests.
#[tokio::test]
#[ignore = "uses the production 30-second writer lease after a child process exits"]
async fn checkpoint_recovers_after_unclean_exit() {
    const ROOT: &str = "INFINITE_TEST_CHECKPOINT_CHILD_DIR";
    if let Some(root) = std::env::var_os(ROOT) {
        let dir = PathBuf::from(root).join("1");
        let host = UnifiedEdgeHost::start(UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [12;32])).await.unwrap();
        let a = OfflineArchive::create(&dir, [1;16], MAP, CH, [11;32]).unwrap();
        host.mount_archived_world_shard(HostedWorldMapShard {
            map_id: MAP, channel_id: CH, map_epoch: 1,
            demand: WorkloadDemand::dedicated_open_world_map(30, 20, 80),
        }, spec(), Box::new(NoApplication), a).unwrap();
        let token = ControlToken { id: 42, epoch: 77 };
        let (tx, _rx) = tokio::sync::mpsc::channel(4096);
        host.with_world_map_shard_mut(MAP, CH, |s| {
            s.attach_default_player(42, token, None, tx).unwrap();
            s.runtime_mut().relocate(token, POS).unwrap();
            s.runtime_mut().apply_trusted_damage(token, 7).unwrap();
        }).unwrap();
        let start = Instant::now();
        loop {
            let ready = host.with_world_map_shard_mut(MAP, CH, |s| {
                let stats = s.offline_archive_stats().unwrap();
                if stats.checkpoints_written == 0 { return false; }
                assert_eq!((s.player_count(), stats.awaiting_checkpoint, stats.confirmed), (1, 0, 0));
                let hp = s.runtime().snapshot_player(token).unwrap().health.current;
                fs::write(dir.join("expected-hp"), hp.to_le_bytes()).unwrap();
                eprintln!("first live checkpoint at {:?}, hp {hp}", start.elapsed());
                // The next change has not reached a checkpoint and must not
                // be mistaken for confirmed state by the recovering process.
                s.runtime_mut().apply_trusted_damage(token, 1).unwrap();
                true
            }).unwrap();
            if ready { std::process::exit(83); }
            assert!(start.elapsed() < Duration::from_secs(12));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    let tmp = Temp::new();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--nocapture", "checkpoint_recovers_after_unclean_exit"])
        .env(ROOT, &tmp.0).status().unwrap();
    assert_eq!(status.code(), Some(83));
    let dir = tmp.0.join("1");
    assert!(dir.join("index").join("writer.lock").exists());
    let start = Instant::now();
    let a = OfflineArchive::open_after_restart(&dir, [1;16], MAP, CH, [11;32], Duration::from_secs(45))
        .await.unwrap();
    assert_eq!(a.next_epoch().unwrap(), 78);
    let mut s = BattleWorldShard::from_spec(1, "restart", spec(), Box::new(NoApplication)).unwrap();
    s.enable_offline_archive(a).unwrap();
    let token = enter(&mut s, 42, 78);
    let image = s.runtime().snapshot_player(token).unwrap();
    assert_eq!(image.position, POS);
    assert_eq!(image.health.current.to_le_bytes(), fs::read(dir.join("expected-hp")).unwrap().as_slice());
    eprintln!("recovered after {:?}, epoch {}, position {:?}, hp {}", start.elapsed(), token.epoch,
        image.position, image.health.current);
}

fn save_due(s: &mut BattleWorldShard, when: Instant) -> OfflineArchiveStats {
    s.checkpoint_due(when);
    s.flush_offline_archive().unwrap();
    s.offline_archive_stats().unwrap()
}

#[test]
fn checkpoint_skips_unchanged_records_and_keeps_shared_files_until_the_last_reference() {
    let tmp = Temp::new();
    let mut s = tmp.shard(1, &Writers::shared().unwrap());
    for id in 1..=32 { enter(&mut s, id, 5); }
    let start = Instant::now();
    let dir = tmp.0.join("1").join("players");
    let files = || fs::read_dir(&dir).unwrap().map(|r| r.unwrap().path()).collect::<BTreeSet<_>>();
    let saved = save_due(&mut s, start + Duration::from_secs(6));
    assert_eq!((saved.checkpoints_written, saved.awaiting_checkpoint, saved.archived), (32, 0, 0));
    assert_eq!((saved.confirmed, s.player_count()), (0, 32));
    let original = files();
    assert_eq!(original.len(), 1);
    let quiet = save_due(&mut s, start + Duration::from_secs(21));
    assert_eq!((quiet.checkpoints_written, quiet.checkpoints_unchanged), (32, 32));
    assert_eq!(files(), original);
    let token = ControlToken { id: 7, epoch: 5 };
    s.runtime_mut().relocate(token, POS).unwrap();
    let changed = save_due(&mut s, start + Duration::from_secs(36));
    assert_eq!((changed.checkpoints_written, changed.checkpoints_unchanged), (33, 63));
    assert_eq!(files().len(), 2);
    assert!(original.is_subset(&files()));
    assert!(s.archive_read(ShardAccount::Local(7)).is_none());
    // Same live epoch is allowed only inside the original exclusive writer.
    drop(s);
    let a = OfflineArchive::open(tmp.0.join("1"), [1;16], MAP, CH, [11;32]).unwrap();
    assert_eq!(a.cold.len(), 32);
    for (&id, e) in &a.cold {
        let image = e.read(&a.dir).unwrap();
        if id == 7 { assert_eq!(image.position, POS); }
    }
    let mut next = BattleWorldShard::from_spec(1, "reopen", spec(), Box::new(NoApplication)).unwrap();
    next.enable_offline_archive(a).unwrap();
    assert!(next.attach_default_player(7, token, None, tokio::sync::mpsc::channel(8).0).is_err());
    assert_eq!(enter(&mut next, 7, 6).epoch, 6);
}

#[test]
fn checkpoint_late_receipt_cannot_publish_or_free_same_epoch_retirement() {
    let tmp = Temp::new();
    let storage = crate::capacity::Telemetry::for_host(4).storage;
    let (writers, entered, release) = stalled(1);
    let mut s = tmp.shard(1, &writers);
    s.monitor_archive(&storage);
    let token = enter(&mut s, 999, 22);
    let now = Instant::now();
    s.checkpoint_due(now + Duration::from_secs(6));
    entered.recv_timeout(LIMIT).unwrap();
    // Even a long stall creates no additional periodic jobs.
    s.checkpoint_due(now + Duration::from_secs(600));
    assert_eq!(s.offline_archive_stats().unwrap().pending, 1);
    s.runtime_mut().relocate(token, POS).unwrap();
    s.detach_player_with_grace(999, Some(Duration::ZERO)).unwrap();
    release.send(()).unwrap();
    loop {
        assert!(now.elapsed() < LIMIT);
        s.poll_offline_archive().unwrap();
        if s.offline_archive_stats().unwrap().checkpoints_written == 1 { break; }
        thread::sleep(Duration::from_millis(1));
    }
    entered.recv_timeout(LIMIT).unwrap();
    let a = s.offline_archive_stats().unwrap();
    assert_eq!((a.pending, a.resident, a.archived, a.confirmed), (1, 1, 0, 0));
    assert_eq!(storage.health().memory.reserved_accounts, 1);
    drop(release);
    s.flush_offline_archive().unwrap();
    assert_eq!(storage.health().memory.charged_bytes(), 0);
    let a = s.archive.as_ref().unwrap();
    assert_eq!(a.cold[&999].read(&a.dir).unwrap().position, POS);
}

#[test]
fn checkpoint_batches_spread_login_waves_and_include_grace_without_starving_retirement() {
    let tmp = Temp::new();
    let mut s = tmp.shard(1, &Writers::shared().unwrap());
    for id in 1..=64 { enter(&mut s, id, 1); }
    let t = Instant::now();
    assert_eq!(save_due(&mut s, t).awaiting_checkpoint, 64);
    let early = save_due(&mut s, t + Duration::from_secs(3));
    assert!(early.checkpoints_written > 0 && early.checkpoints_written <= 32);
    assert!(early.awaiting_checkpoint > 0);
    s.set_tick_pressure(true);
    let pressure = save_due(&mut s, t + Duration::from_secs(6));
    assert_eq!(pressure.checkpoints_written - early.checkpoints_written, 8);
    s.set_tick_pressure(false);
    for i in 7..=9 { save_due(&mut s, t + Duration::from_secs(i)); }
    assert_eq!(s.offline_archive_stats().unwrap().awaiting_checkpoint, 0);
    s.set_reconnect_grace(Duration::from_secs(60));
    for id in 1..=64 { s.detach_player(id).unwrap(); }
    assert!(s.next_wake_tick(1) < 600);
    let grace = save_due(&mut s, t + Duration::from_secs(30));
    assert!(grace.checkpoints_unchanged > 0);
    assert_eq!(s.pending_retirement_count(), 64);
    assert_eq!(grace.confirmed, 0);
}

#[test]
fn checkpoint_overdue_is_visible_even_while_writers_cannot_complete() {
    let tmp = Temp::new();
    let storage = crate::capacity::Telemetry::for_host(32).storage;
    let mut s = tmp.shard(1, &Writers::shared().unwrap());
    s.monitor_archive(&storage);
    enter(&mut s, 8, 1);
    let now = Instant::now();
    let fresh = storage.sample(now, false);
    assert_eq!(fresh.awaiting_checkpoint, 1);
    assert!(!fresh.checkpoint_overdue());
    let overdue = storage.sample(now + Duration::from_secs(31), false);
    assert!(overdue.checkpoint_overdue());
    assert_eq!(overdue.slow_archives, 1);
    assert!(storage.sample(now + Duration::from_secs(32), false).protecting());
    save_due(&mut s, now + Duration::from_secs(32));
    let current = storage.sample(Instant::now(), false);
    assert!(!current.checkpoint_overdue());
    assert_eq!(current.awaiting_checkpoint, 0);
    s.detach_player_with_grace(8, Some(Duration::ZERO)).unwrap();
    s.flush_offline_archive().unwrap();
    assert_eq!(storage.sample(now + Duration::from_secs(64), false).oldest_checkpoint_ms, 0);
}
