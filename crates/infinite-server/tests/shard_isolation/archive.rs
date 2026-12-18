use super::*;
use infinite_runtime::ControlToken;
use infinite_server::{OfflineArchive, world_worker_pool::{BattleWorldShard, ManagedWorldShard, ShardAccount}};
use std::{fs, path::PathBuf, time::{Instant, SystemTime}};
use tokio::sync::mpsc;

const MAP: MapId = MapId(7);
const CH: ChannelId = ChannelId::PRIMARY;
const HASH: [u8; 32] = [0x11; 32];
const HISTORY: [u8; 16] = [3; 16];
const HOME: GridPosition = GridPosition { x: 1536, y: 2048 };

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let t = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("infinite-archive-{}-{t}-{}",
            std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn dir(&self) -> PathBuf { self.0.join("archive") }
    fn create(&self) -> OfflineArchive { OfflineArchive::create(self.dir(), HISTORY, MAP, CH, HASH).unwrap() }
    fn reopen(&self) -> OfflineArchive { OfflineArchive::open(self.dir(), HISTORY, MAP, CH, HASH).unwrap() }
}
impl Drop for Scratch {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

fn spec() -> WorldShardSpec {
    let mut spec = world_spec();
    spec.keep_awake_when_empty = false;
    spec.reconnect_grace = Duration::ZERO;
    spec.max_connections = 128;
    spec.max_controllers = 256;
    spec
}

fn mount_shard(a: OfflineArchive, app: Arc<App>) -> BattleWorldShard {
    let mut s = BattleWorldShard::from_spec(1, "archive", spec(), Box::new(LocalApp(app))).unwrap();
    s.enable_offline_archive(a).unwrap();
    s
}

fn enter(s: &mut BattleWorldShard, id: u64, epoch: u64) -> Result<ControlToken, String> {
    let token = ControlToken { id, epoch };
    s.attach_default_player(id, token, None, mpsc::channel(4).0)?;
    Ok(token)
}

fn check(s: &BattleWorldShard, id: u64) {
    let actor = s.runtime().movement().view(id).unwrap();
    assert_eq!(actor.position, HOME);
    assert_eq!(s.runtime().movement().world().health(actor.entity).unwrap().current, 63);
}

#[test]
fn churn_reclaims_resident_images_and_reopens_only_the_requested_player() {
    let tmp = Scratch::new();
    let mut s = mount_shard(tmp.create(), Arc::default());
    assert!(OfflineArchive::open(tmp.dir(), HISTORY, MAP, CH, HASH).is_err());
    let mut memory_only = BattleWorldShard::from_spec(2, "baseline", spec(), Box::new(LocalApp(Arc::default()))).unwrap();
    for wave in 0..8 {
        for id in wave*128+1..=wave*128+128 {
            enter(&mut memory_only, id, 71).unwrap();
        }
        for id in wave*128+1..=wave*128+128 {
            memory_only.detach_player(id).unwrap();
        }
        memory_only.step_tick(wave+1, (wave+1)*50, 262144).unwrap();
    }
    let baseline = memory_only.retained_memory_bytes_estimate();
    let mut bytes = 0;
    let started = Instant::now();
    for wave in 0..8 {
        let mut tokens = Vec::new();
        for id in wave*128+1..=wave*128+128 {
            let token = enter(&mut s, id, 71).unwrap();
            if id == 1024 {
                s.runtime_mut().relocate(token, HOME).unwrap();
                s.runtime_mut().apply_trusted_damage(token, 37).unwrap();
            }
            tokens.push(token);
        }
        for t in tokens { assert!(s.detach_session(t).unwrap()); }
        s.step_tick(wave+1, (wave+1)*50, 262144).unwrap();
        assert_eq!(s.offline_player_count(), 128);
        bytes += s.offline_player_bytes();
        s.flush_offline_archive().unwrap();
        assert!(s.is_dormant());
        assert_eq!(s.offline_player_bytes(), 0);
    }
    let stats = s.offline_archive_stats().unwrap();
    assert_eq!((stats.archived, stats.pending, stats.confirmed), (1024, 0, 1024));
    assert_eq!(memory_only.offline_player_bytes(), bytes);
    assert!(s.retained_memory_bytes_estimate() < baseline);
    // Each of the eight simultaneous 128-player waves fits in one pack.
    assert_eq!(fs::read_dir(tmp.dir().join("players")).unwrap().count(), 8);
    eprintln!("1024 retired, image bytes {bytes} -> {}, idle estimate {baseline} -> {}, time {:?}",
        s.offline_player_bytes(), s.retained_memory_bytes_estimate(), started.elapsed());
    drop(s);
    assert!(OfflineArchive::create(tmp.dir(), HISTORY, MAP, CH, HASH).is_err());
    assert!(OfflineArchive::open(tmp.dir(), [6;16], MAP, CH, HASH).is_err());
    assert!(OfflineArchive::open(tmp.dir(), HISTORY, MAP, ChannelId(9), HASH).is_err());
    assert!(OfflineArchive::open(tmp.dir(), HISTORY, MAP, CH, [8;32]).is_err());
    let mut s = mount_shard(tmp.reopen(), Arc::default());
    assert!(enter(&mut s, 1024, 71).is_err());
    enter(&mut s, 1024, 72).unwrap();
    check(&s, 1024);
    let stats = s.offline_archive_stats().unwrap();
    assert_eq!((stats.archived, stats.resident, stats.restored), (1023, 0, 1));
}

#[test]
fn late_receipt_cannot_evict_a_newer_image_and_idle_polling_finishes() {
    let tmp = Scratch::new();
    let mut s = mount_shard(tmp.create(), Arc::default());
    s.set_reconnect_grace(Duration::from_secs(3));
    let retire = |s: &mut BattleWorldShard| assert!(s.detach_player_with_grace(8, Some(Duration::ZERO)).unwrap());
    enter(&mut s, 8, 1).unwrap();
    retire(&mut s);
    s.step_tick(1, 50, 262144).unwrap();
    assert_eq!(s.offline_archive_stats().unwrap().pending, 1);
    let t = enter(&mut s, 8, 2).unwrap();
    s.runtime_mut().relocate(t, HOME).unwrap();
    s.runtime_mut().apply_trusted_damage(t, 37).unwrap();
    retire(&mut s);
    assert_eq!(s.offline_archive_stats().unwrap().pending, 2);
    let start = Instant::now();
    let mut tick = 2;
    while !s.is_dormant() {
        assert!(start.elapsed() < Duration::from_secs(5));
        s.step_tick(tick, tick*50, 262144).unwrap();
        tick += 1;
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(s.offline_archive_stats().unwrap().confirmed, 2);
    assert_eq!(fs::read_dir(tmp.dir().join("players")).unwrap().count(), 1);
    enter(&mut s, 8, 3).unwrap();
    check(&s, 8);
}

#[test]
fn write_failure_corrupt_body_and_denied_admission_never_replace_a_player() {
    let tmp = Scratch::new();
    let app = Arc::new(App::default());
    let mut s = mount_shard(tmp.create(), app.clone());
    let t = enter(&mut s, 9, 10).unwrap();
    s.runtime_mut().relocate(t, HOME).unwrap();
    s.runtime_mut().apply_trusted_damage(t, 37).unwrap();
    s.detach_session(t).unwrap();
    s.step_tick(1, 50, 262144).unwrap();
    let players = tmp.dir().join("players");
    let parked = tmp.dir().join("parked");
    fs::rename(&players, &parked).unwrap();
    assert!(s.flush_offline_archive().is_err());
    let stats = s.offline_archive_stats().unwrap();
    assert_eq!((stats.resident, stats.pending, stats.archived), (1, 1, 0));
    assert!(stats.last_error.is_some());
    fs::rename(&parked, &players).unwrap();
    s.flush_offline_archive().unwrap();
    drop(s);

    let path = fs::read_dir(players).unwrap().next().unwrap().unwrap().path();
    let bytes = fs::read(&path).unwrap();
    let mut broken = bytes.clone();
    *broken.last_mut().unwrap() ^= 1;
    fs::write(&path, broken).unwrap();
    let mut s = mount_shard(tmp.reopen(), app.clone());
    assert!(enter(&mut s, 9, 11).is_err());
    assert_eq!(s.offline_archive_stats().unwrap().read_errors, 1);
    assert_eq!(s.runtime().movement().world().len(), 0);
    fs::write(&path, bytes).unwrap();
    app.deny.store(true, Ordering::SeqCst);
    assert!(enter(&mut s, 9, 11).is_err());
    assert_eq!(s.runtime().movement().world().len(), 0);
    assert_eq!(s.pending_retirement_count(), 0);
    assert_eq!(s.offline_archive_stats().unwrap().archived, 1);
    app.deny.store(false, Ordering::SeqCst);
    enter(&mut s, 9, 12).unwrap();
    check(&s, 9);
}

#[tokio::test]
async fn archived_map_restores_through_direct_ws_and_vpc_and_keeps_guest_handles() {
    let tmp = Scratch::new();
    let mut s = mount_shard(tmp.create(), Arc::default());
    let guest = ShardAccount::from_parts(9, Some(16));
    let other = s.account_handle(guest);
    assert_ne!(other, 9);
    let t = enter(&mut s, 9, 9999).unwrap();
    let visitor = enter(&mut s, other, 8888).unwrap();
    s.runtime_mut().relocate(t, HOME).unwrap();
    s.runtime_mut().apply_trusted_damage(t, 37).unwrap();
    s.detach_session(t).unwrap();
    s.detach_session(visitor).unwrap();
    s.step_tick(1, 50, 262144).unwrap();
    s.flush_offline_archive().unwrap();
    drop(s);

    let mut cfg = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [7; 32]);
    cfg.vpc_bind_addr = Some(([127, 0, 0, 1], 0).into());
    let host = UnifiedEdgeHost::start(cfg).await.unwrap();
    host.mount_archived_world_shard(HostedWorldMapShard {
        map_id: MAP, map_epoch: 2, channel_id: CH,
        demand: WorkloadDemand::dedicated_open_world_map(30, 20, 80),
    }, spec(), Box::new(LocalApp(Arc::default())), tmp.reopen()).unwrap();
    let grant = host.issue_direct_map_entry_session(9, 101, MAP, CH, 60000).unwrap();
    let mut ws = open(&host, grant.token_bytes, true).await;
    host.with_world_map_shard_mut(MAP, CH, |s| {
        assert_eq!(s.account_handle(guest), other);
        assert_eq!(s.offline_archive_stats().unwrap().restored, 1);
        check(s, 9);
    }).unwrap();
    ws.close(None).await.unwrap();
    drop(ws);
    timeout(Duration::from_secs(4), async {
        loop {
            let state = host.with_world_map_shard_mut(MAP, CH, |s| s.offline_archive_stats().unwrap()).unwrap();
            assert_eq!(state.last_error, None);
            if state.archived == 2 && state.pending == 0 { break; }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    // Return to the same archived player through a separate relay node.
    use infinite_cluster::{ClusterPlacementTicket, GameArchetype};
    use infinite_protocol::cluster::{ClientRedirectResumeWire, WorkloadLeaseWire};
    let relay = UnifiedEdgeHost::start(UnifiedEdgeConfig::loopback_2c_5m(NodeId(2), [7; 32])).await.unwrap();
    relay.register_vpc_peer(NodeId(1), host.vpc_addr().unwrap());
    relay.install_gateway_lease(WorkloadLeaseWire {
        lease_id: 1001, target_node_id: 2, lease_epoch: 1,
        archetype_code: GameArchetype::OpenWorldGatewayShard.to_code(),
        expected_players: 16, cpu_millicores: 100, egress_kbps: 500, memory_mib: 16, migratable: true,
    }, None, 0).unwrap();
    let until = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() as u64 + 60000;
    let resume = ClientRedirectResumeWire {
        is_map_cutover: true, channel_id: CH.0, account_id: 9, lease_id: 1001, epoch: 2,
        target_node_id: 2, authority_node_id: 1, aux_u32: MAP.0, guest_stats: None,
        resume_ticket_mac: ClusterPlacementTicket::sign_timed_redirect(
            &[7; 32], true, CH.0, 9, 1001, 2, 2, 1, MAP.0, until),
    };
    let mut via_relay = open(&relay, resume.encode().to_vec(), true).await;
    host.with_world_map_shard_mut(MAP, CH, |s| {
        assert_eq!(s.offline_archive_stats().unwrap().restored, 2);
        check(s, 9);
    }).unwrap();
    via_relay.close(None).await.unwrap();
    drop(via_relay);
    relay.shutdown().await;
    host.shutdown().await;
}

#[test]
fn mixed_batch_isolates_corruption_and_keeps_shared_files_until_last_replacement() {
    let tmp = Scratch::new();
    let mut s = mount_shard(tmp.create(), Arc::default());
    for id in 1..=2 {
        let t = enter(&mut s, id, 1).unwrap();
        s.runtime_mut().relocate(t, HOME).unwrap();
        s.runtime_mut().apply_trusted_damage(t, 37).unwrap();
    }
    for id in 1..=2 { s.detach_player(id).unwrap(); }
    s.step_tick(1, 50, 262144).unwrap();
    s.flush_offline_archive().unwrap();
    let shared = fs::read_dir(tmp.dir().join("players")).unwrap().next().unwrap().unwrap().path();
    let bytes = fs::read(&shared).unwrap();
    let mut damaged = bytes.clone();
    damaged[0] ^= 1;
    fs::write(&shared, damaged).unwrap();
    assert!(enter(&mut s, 1, 2).is_err());
    let t = enter(&mut s, 2, 2).unwrap();
    check(&s, 2);
    s.detach_session(t).unwrap();
    s.step_tick(2, 100, 262144).unwrap();
    s.flush_offline_archive().unwrap();
    assert!(shared.is_file());
    drop(s);
    fs::write(&shared, bytes).unwrap();
    let mut s = mount_shard(tmp.reopen(), Arc::default());
    let t = enter(&mut s, 1, 2).unwrap();
    check(&s, 1);
    s.detach_session(t).unwrap();
    s.step_tick(1, 50, 262144).unwrap();
    s.flush_offline_archive().unwrap();
    assert!(!shared.exists());
    enter(&mut s, 2, 3).unwrap();
    check(&s, 2);
}

#[test]
fn transient_failure_schedules_a_delayed_retry_without_admin_intervention() {
    let tmp = Scratch::new();
    let mut s = mount_shard(tmp.create(), Arc::default());
    let t = enter(&mut s, 5, 1).unwrap();
    s.detach_session(t).unwrap();
    s.step_tick(1, 50, 262144).unwrap();
    let players = tmp.dir().join("players");
    let parked = tmp.dir().join("parked");
    fs::rename(&players, &parked).unwrap();
    assert!(s.flush_offline_archive().is_err());
    let mut tick = s.next_wake_tick(2);
    assert!(tick > 2 && tick < u64::MAX);
    fs::rename(&parked, &players).unwrap();
    let start = Instant::now();
    while !s.is_dormant() {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(25));
        s.step_tick(tick, tick*50, 262144).unwrap();
        tick += 1;
    }
    let stats = s.offline_archive_stats().unwrap();
    assert_eq!(stats.last_error, None);
    assert_eq!((stats.pending, stats.archived, stats.resident), (0, 1, 0));
}
