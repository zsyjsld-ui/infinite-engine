use futures_util::{SinkExt, StreamExt};
use infinite_cluster::{ChannelId, MapId, NodeId, WorkloadDemand};
use infinite_core::{CollisionMap, EntityId, GridPosition};
use infinite_protocol::asset::MapAsset;
use infinite_runtime::BattleRuntime;
use infinite_server::{
    UnifiedEdgeConfig, UnifiedEdgeHost, WorldShardSpec,
    battle_application::{BattleApplication, OwnerProjection},
    cluster_edge::HostedWorldMapShard,
};
use std::{
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::TcpStream,
    time::{sleep, timeout},
};
use tokio_tungstenite::{WebSocketStream, client_async, tungstenite::Message};

#[derive(Default)]
struct App {
    deny: AtomicBool,
    restore_hp: u32,
    fail: AtomicBool,
    calls: AtomicUsize,
    ticks: Option<std::sync::Mutex<Vec<u64>>>,
    pause: std::sync::Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            std::sync::mpsc::Receiver<()>,
        )>,
    >,
}
struct LocalApp(Arc<App>);
impl BattleApplication for LocalApp {
    fn initialize(&mut self, runtime: &mut BattleRuntime) -> Result<(), String> {
        if self.0.restore_hp != 0 {
            runtime
                .attach(
                    infinite_runtime::ControlToken { id: 89, epoch: 1 },
                    GridPosition { x: 1024, y: 1024 },
                    1000,
                    self.0.restore_hp,
                    NonZeroU32::new(500).unwrap(),
                    world_spec().default_attack,
                )
                .map_err(|e| format!("restore actor {e:?}"))?;
        }
        Ok(())
    }
    fn admit_session(&mut self, runtime: &mut BattleRuntime, _: u64, token: infinite_runtime::ControlToken,
        _: EntityId) -> Result<bool, String> {
        if self.0.deny.load(Ordering::SeqCst) {
            runtime.apply_trusted_damage(token, 20).unwrap();
            return Ok(false);
        }
        Ok(true)
    }
    fn can_spawn(&self, _: usize) -> bool {
        true
    }
    fn born(&mut self, _: &[EntityId]) -> Result<(), String> {
        Ok(())
    }
    fn joined(&mut self, _: u64, _: EntityId) -> Result<(), String> {
        Ok(())
    }
    fn observe(&mut self, _: &BattleRuntime) -> Result<(), String> {
        Ok(())
    }
    fn projections(&self) -> &[OwnerProjection] {
        &[]
    }
    fn before_step(&mut self, runtime: &mut BattleRuntime, _: &[EntityId]) -> Result<(), String> {
        if let Some(ticks) = &self.0.ticks {
            ticks.lock().unwrap().push(runtime.movement().tick().0);
        }
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        if let Some((entered, resume)) = self.0.pause.lock().unwrap().take() {
            let _ = entered.send(());
            resume
                .recv_timeout(Duration::from_secs(3))
                .map_err(|_| "network stalled")?;
        }
        if self.0.fail.load(Ordering::SeqCst) {
            return Err("failed map".into());
        }
        Ok(())
    }
}

fn world_spec() -> WorldShardSpec {
    let n = |v| NonZeroU32::new(v).unwrap();
    let mut spec = WorldShardSpec::new(MapAsset {
        map: CollisionMap::new(GridPosition::default(), n(32), n(32), n(256)).unwrap(),
        hash: [0x11; 32],
    });
    spec.keep_awake_when_empty = true;
    spec
}

fn mount(host: &UnifiedEdgeHost, map_id: u32, epoch: u64, app: &Arc<App>) -> Result<u64, String> {
    host.mount_application_world_shard(
        HostedWorldMapShard {
            map_id: MapId(map_id),
            map_epoch: epoch,
            channel_id: ChannelId::PRIMARY,
            demand: WorkloadDemand::dedicated_open_world_map(30, 20, 80),
        },
        world_spec(),
        Box::new(LocalApp(app.clone())),
    )
}

async fn open(host: &UnifiedEdgeHost, token: Vec<u8>, accept: bool) -> WebSocketStream<TcpStream> {
    let tcp = TcpStream::connect(host.local_addr()).await.unwrap();
    let (mut ws, _) = client_async(host.ws_endpoint(), tcp)
        .await
        .unwrap();
    ws.send(Message::Binary(token.into())).await.unwrap();
    let reply = timeout(Duration::from_secs(2), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        (accept, reply),
        (true, Message::Binary(_)) | (false, Message::Close(_))
    ));
    ws
}

#[tokio::test]
async fn a_failed_map_closes_sessions_rejects_outstanding_grants_and_requires_a_new_epoch() {
    let host = UnifiedEdgeHost::start(UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [7; 32]))
        .await
        .unwrap();
    let broken = Arc::new(App::default());
    let healthy = Arc::new(App::default());
    let bad = mount(&host, 1, 1, &broken).unwrap();
    mount(&host, 2, 1, &healthy).unwrap();
    let grant = |map, account| {
        host.issue_direct_map_entry_session(
            account,
            account + 200,
            MapId(map),
            ChannelId::PRIMARY,
            60000,
        )
        .map(|g| g.token_bytes)
    };
    let delayed = grant(1, 2).unwrap();
    let old = grant(1, 3).unwrap();
    let mut active = open(&host, grant(1, 1).unwrap(), true).await;
    broken.fail.store(true, Ordering::SeqCst);
    timeout(Duration::from_secs(2), async {
        while host.shard_failures().is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
        while let Some(Ok(frame)) = active.next().await {
            if frame.is_close() {
                break;
            }
        }
    })
    .await
    .unwrap();
    let frozen = broken.calls.load(Ordering::SeqCst);
    let running = healthy.calls.load(Ordering::SeqCst);
    assert_eq!(host.shard_failures()[0].shard_id, bad);
    assert!(grant(1, 4).is_err());
    assert!(
        host.with_world_map_shard_mut(MapId(1), ChannelId::PRIMARY, |_| ())
            .is_none()
    );
    let maps = host.control_inventory().unwrap().maps;
    assert_eq!(maps.len(), 1);
    assert_eq!(maps.keys().next().unwrap().map, MapId(2));
    let _rejected = open(&host, delayed, false).await;
    let _other = open(&host, grant(2, 5).unwrap(), true).await;
    timeout(Duration::from_secs(2), async {
        while healthy.calls.load(Ordering::SeqCst) <= running {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(broken.calls.load(Ordering::SeqCst), frozen);
    let fresh = Arc::new(App::default());
    assert!(mount(&host, 1, 1, &fresh).is_err());
    assert!(grant(1, 6).is_err());
    let replacement = mount(&host, 1, 2, &fresh).unwrap();
    assert_ne!(replacement, bad);
    assert_eq!(host.shard_group(bad), None);
    assert!(host.shard_group(replacement).is_some());
    assert!(host.shard_failures().is_empty());
    assert_eq!(host.control_inventory().unwrap().maps.len(), 2);
    let _stale = open(&host, old, false).await;
    let _new = open(&host, grant(1, 7).unwrap(), true).await;
    host.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn http_completes_while_simulation_and_a_new_admission_wait() {
    use infinite_server::{EdgeHttpResponse, sync_http_handler};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut config = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [1; 32]);
    config.http_handler = Some(sync_http_handler(|_| EdgeHttpResponse::text(200, "ok")));
    let host = UnifiedEdgeHost::start(config).await.unwrap();
    let map = Arc::new(App::default());
    mount(&host, 1, 1, &map).unwrap();
    let grant = host
        .issue_direct_map_entry_session(1, 1, MapId(1), ChannelId::PRIMARY, 60000)
        .unwrap();
    let tcp = TcpStream::connect(host.local_addr()).await.unwrap();
    let (mut ws, _) = client_async(host.ws_endpoint(), tcp)
        .await
        .unwrap();
    let (entered, wait) = tokio::sync::oneshot::channel();
    let (resume, hold) = std::sync::mpsc::channel();
    *map.pause.lock().unwrap() = Some((entered, hold));
    timeout(Duration::from_secs(2), wait)
        .await
        .unwrap()
        .unwrap();
    ws.send(Message::Binary(grant.token_bytes.into()))
        .await
        .unwrap();
    // The simulation cannot finish until this executor serves another connection.
    timeout(Duration::from_secs(2), async {
        let mut probe = TcpStream::connect(host.local_addr()).await.unwrap();
        probe
            .write_all(b"GET /probe HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut status = [0; 12];
        probe.read_exact(&mut status).await.unwrap();
        assert_eq!(&status, b"HTTP/1.1 200");
    })
    .await
    .unwrap();
    resume.send(()).unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(2), ws.next()).await.unwrap(),
        Some(Ok(Message::Binary(_)))
    ));
    assert!(host.shard_failures().is_empty());
    host.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_blocked_target_does_not_stop_the_source_world_during_handoff() {
    let mut config = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [5; 32]);
    config.worker_threads = std::num::NonZeroUsize::new(2).unwrap();
    let host = UnifiedEdgeHost::start(config).await.unwrap();
    let tracked = || Arc::new(App { ticks: Some(Default::default()), ..Default::default() });
    let source = tracked();
    let target = tracked();
    let first = mount(&host, 1, 1, &source).unwrap();
    let second = mount(&host, 2, 1, &target).unwrap();
    assert_eq!(host.scheduling_group_count(), 2);
    assert_eq!(host.shard_group(first), Some(0));
    assert_eq!(host.shard_group(second), Some(1));
    let grant = |map, nonce| {
        host.issue_direct_map_entry_session(7, nonce, MapId(map), ChannelId::PRIMARY, 60000)
            .unwrap().token_bytes
    };
    let players = |map| {
        host.with_world_map_shard_mut(MapId(map), ChannelId::PRIMARY, |s| s.player_count())
            .unwrap()
    };
    let _original = open(&host, grant(1, 1001), true).await;
    let resident = host.issue_direct_map_entry_session(8, 1004, MapId(2), ChannelId::PRIMARY, 60000)
        .unwrap();
    let _resident = open(&host, resident.token_bytes, true).await;
    // Establish the target's active population before stalling its callback.
    let joined = target.calls.load(Ordering::SeqCst);
    timeout(Duration::from_secs(1), async {
        while target.calls.load(Ordering::SeqCst) < joined + 2 {
            sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    let transfer = grant(2, 1002);
    let tcp = TcpStream::connect(host.local_addr()).await.unwrap();
    let (mut ws, _) = client_async(host.ws_endpoint(), tcp).await.unwrap();
    let (entered, wait) = tokio::sync::oneshot::channel();
    let (resume, hold) = std::sync::mpsc::channel();
    *target.pause.lock().unwrap() = Some((entered, hold));
    timeout(Duration::from_secs(2), wait).await.unwrap().unwrap();
    let before = source.calls.load(Ordering::SeqCst);
    ws.send(Message::Binary(transfer.into())).await.unwrap();
    // Acquiring the source turn first and holding it while waiting for the
    // target would freeze the entire source group until this test times out.
    timeout(Duration::from_millis(1500), async {
        while source.calls.load(Ordering::SeqCst) < before + 5
            || host.stalled_scheduling_groups().is_empty()
        {
            sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    assert_eq!(host.stalled_scheduling_groups(), vec![1]);
    assert_eq!(host.shard_group(second), Some(1));
    assert!(timeout(Duration::from_millis(20), ws.next()).await.is_err());
    resume.send(()).unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(2), ws.next()).await.unwrap(),
        Some(Ok(Message::Binary(_)))
    ));
    assert_eq!((players(1), players(2)), (0, 2));
    let _returned = open(&host, grant(1, 1003), true).await;
    assert_eq!((players(1), players(2)), (1, 1));
    let resumed = target.calls.load(Ordering::SeqCst);
    timeout(Duration::from_secs(1), async {
        while target.calls.load(Ordering::SeqCst) < resumed + 2
            || !host.stalled_scheduling_groups().is_empty()
        {
            sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    assert!(host.shard_failures().is_empty());
    timeout(Duration::from_secs(2), host.shutdown()).await.unwrap();
    for app in [source, target] {
        let ticks = app.ticks.as_ref().unwrap().lock().unwrap();
        assert!(ticks.len() >= 3 && ticks.windows(2).all(|pair| pair[1] == pair[0] + 1));
    }
}

#[test]
fn initial_replica_waits_only_for_the_matching_admission() {
    use infinite_runtime::ControlToken;
    use infinite_server::world_worker_pool::{BattleWorldShard, ManagedWorldShard};
    let mut s = BattleWorldShard::from_spec(1, "entry", world_spec(), Box::new(LocalApp(Arc::default()))).unwrap();
    let committed = Arc::new(AtomicUsize::new(0));
    let cursor = committed.clone();
    s.set_entry_gate(Arc::new(move |id, token| {
        id == 2 || cursor.load(Ordering::Acquire) as u64 == token.epoch
    })).unwrap();
    let enter = |s: &mut BattleWorldShard, id, epoch| {
        let (tx, rx) = tokio::sync::mpsc::channel(128);
        s.attach_default_player(id, ControlToken { id, epoch }, None, tx).unwrap();
        assert!(s.build_welcome_frame(id, 1).is_ok());
        rx
    };
    let mut first = enter(&mut s, 1, 41);
    let mut other = enter(&mut s, 2, 42);
    assert!(s.set_entry_gate(Arc::new(|_, _| true)).is_err());
    for tick in 1..=32 {
        s.step_tick(tick, tick * 50, 262144).unwrap();
        assert!(first.is_empty());
    }
    assert!(other.try_recv().is_ok());
    committed.store(41, Ordering::Release);
    s.step_tick(33, 1650, 262144).unwrap();
    assert!(first.try_recv().is_ok());
    s.detach_player(1).unwrap();
    let mut replacement = enter(&mut s, 1, 43);
    s.step_tick(34, 1700, 262144).unwrap();
    assert!(replacement.is_empty());
    committed.store(43, Ordering::Release);
    s.step_tick(35, 1750, 262144).unwrap();
    assert!(replacement.try_recv().is_ok());
}

#[test]
fn repeated_reentry_releases_perception_history_and_preserves_offline_state() {
    use infinite_runtime::ControlToken;
    use infinite_server::world_worker_pool::{BattleWorldShard, ManagedWorldShard};
    let n = |v| NonZeroU32::new(v).unwrap();
    let spec = WorldShardSpec::resident_open_world(MapAsset {
        map: CollisionMap::new(GridPosition::default(), n(32), n(32), n(256)).unwrap(),
        hash: [5; 32],
    });
    let attack = spec.default_attack;
    let hp = spec.default_player_max_health;
    let mut shard =
        BattleWorldShard::from_spec(1, "idle", spec, Box::new(LocalApp(Arc::default()))).unwrap();
    let empty = shard.retained_memory_bytes_estimate();
    let mut warm = None;
    let spawn = GridPosition { x: 1024, y: 1024 };
    let home = GridPosition { x: 2048, y: 2048 };
    for epoch in 1..=1024 {
        let token = ControlToken { id: 1, epoch };
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        shard
            .attach_player(1, token, spawn, 3200, hp, attack, tx)
            .unwrap();
        assert_eq!(shard.offline_player_count(), 0);
        if epoch == 1 {
            shard.runtime_mut().relocate(token, home).unwrap();
        }
        assert_eq!(shard.runtime().movement().view(1).unwrap().position, home);
        assert!(
            shard
                .detach_player_with_grace(1, Some(Duration::ZERO))
                .unwrap()
        );
        assert_eq!(shard.offline_player_count(), 1);
        assert!(shard.offline_player_bytes() > 0);
        assert!(shard.retained_memory_bytes_estimate() >= empty + shard.offline_player_bytes());
        let now = shard.runtime().autonomy_retained_payload_bytes();
        if epoch >= 32 {
            assert_eq!(now, *warm.get_or_insert(now));
        }
    }
}

#[path = "shard_isolation/archive.rs"]
mod archive;
#[path = "shard_isolation/retirement.rs"]
mod retirement;

#[path = "shard_isolation/recovery.rs"]
mod recovery;

#[path = "shard_isolation/process.rs"]
mod process;

#[path = "shard_isolation/pressure.rs"]
mod pressure;
