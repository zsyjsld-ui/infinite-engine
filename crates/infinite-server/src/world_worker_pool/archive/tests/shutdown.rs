use super::*;
use crate::{UnifiedEdgeConfig, UnifiedEdgeHost, cluster_edge::HostedWorldMapShard};
use infinite_cluster::{NodeId, WorkloadDemand};

const CH: ChannelId = ChannelId::PRIMARY;
const FIRST: MapId = MapId(1);
const SECOND: MapId = MapId(2);

async fn start(tmp: &Temp, writers: Writers) -> UnifiedEdgeHost {
    let cfg = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [64;32]);
    let host = UnifiedEdgeHost::start_with_reconnect_grace(cfg, Duration::from_secs(600)).await.unwrap();
    tmp.mount_pair(&host, &writers);
    host
}

fn attach(s: &mut BattleWorldShard, id: u64, epoch: u64) {
    s.attach_default_player(id, ControlToken { id, epoch }, None, tokio::sync::mpsc::channel(32).0).unwrap();
}

fn reopen(tmp: &Temp) -> Result<OfflineArchive, String> {
    OfflineArchive::open(tmp.0.join("1"), [1;16], FIRST, CH, [11;32])
}

#[tokio::test]
async fn shutdown_timeout_keeps_the_writer_and_retries_the_latest_generation() {
    let tmp = Temp::new();
    let (writers, entered, release) = stalled(2);
    let mut host = start(&tmp, writers).await;
    host.with_world_map_shard_mut(FIRST, CH, |s| {
        retire(s, 999, 1);
        assert!(!s.poll_offline_archive().unwrap());
        attach(s, 999, 2);
        attach(s, 7, 3);
        s.detach_player(7).unwrap();
    }).unwrap();
    entered.recv_timeout(LIMIT).unwrap();
    host.with_world_map_shard_mut(SECOND, CH, |s| retire(s, 5, 1)).unwrap();
    // Cancellation of the original attempt must not detach a writer or lose the handle.
    let mut stop = Box::pin(host.try_shutdown(LIMIT));
    assert!(futures_util::poll!(&mut stop).is_pending());
    drop(stop);
    let error = host.try_shutdown(Duration::from_millis(500)).await.unwrap_err();
    assert!(error.contains("unconfirmed"), "{error}");
    assert_eq!(host.mounted_world_map_count(), 2);
    assert!(!host.unmount_open_world_pack_shard(FIRST, CH, 1));
    assert!(host.issue_direct_map_entry_session(999, 2, FIRST, CH, 60000).is_err());
    assert!(reopen(&tmp).is_err());
    host.with_world_map_shard_mut(FIRST, CH, |s| {
        let a = s.offline_archive_stats().unwrap();
        assert_eq!((a.resident, a.pending), (2, 3));
    }).unwrap();
    host.with_world_map_shard_mut(SECOND, CH, |s| {
        assert_eq!(s.offline_archive_stats().unwrap().confirmed, 1);
    }).unwrap();
    drop(release);
    host.try_shutdown(LIMIT).await.unwrap();
    assert_eq!(host.mounted_world_map_count(), 0);
    assert_eq!(host.storage_health().memory.charged_bytes(), 0);
    // No sleep or drop of the old handle is required before reopening.
    let a = reopen(&tmp).unwrap();
    assert_eq!(a.cold.len(), 2);
    assert_eq!(a.cold[&999].token().epoch, 2);
    assert_eq!(a.cold[&7].token().epoch, 3);
    assert_eq!(a.next_epoch().unwrap(), 4);
    for e in a.cold.values() { e.read(&a.dir).unwrap(); }
    host.try_shutdown(LIMIT).await.unwrap();
}

#[tokio::test]
async fn shutdown_waits_through_real_io_failure_without_a_manual_flush() {
    let tmp = Temp::new();
    let mut host = start(&tmp, Writers::shared().unwrap()).await;
    let players = tmp.0.join("1").join("players");
    let parked = tmp.0.join("1").join("parked");
    fs::rename(&players, &parked).unwrap();
    host.with_world_map_shard_mut(FIRST, CH, |s| {
        for id in 1..=95 {
            attach(s, id, id);
            s.detach_player(id).unwrap();
        }
    }).unwrap();
    let err = host.try_shutdown(Duration::from_millis(400)).await.unwrap_err();
    assert!(err.contains("offline archive I/O"), "{err}");
    assert_eq!(host.storage_health().memory.reserved_accounts, 95);
    fs::rename(&parked, &players).unwrap();
    tokio::time::timeout(LIMIT, host.shutdown()).await.unwrap();
    let a = reopen(&tmp).unwrap();
    assert_eq!(a.cold.len(), 95);
    for id in 1..=95 {
        assert_eq!(a.cold[&id].token().epoch, id);
        a.cold[&id].read(&a.dir).unwrap();
    }
}

fn replacement(map: MapId) -> (HostedWorldMapShard, WorldShardSpec, Box<dyn crate::battle_application::BattleApplication>) {
    let n = |n| NonZeroU32::new(n).unwrap();
    let spec = WorldShardSpec::new(MapAsset {
        map: CollisionMap::new(GridPosition::default(), n(16), n(16), n(256)).unwrap(),
        hash: [11;32],
    });
    (HostedWorldMapShard {
        map_id: map, channel_id: CH, map_epoch: 2,
        demand: WorkloadDemand::dedicated_open_world_map(30, 20, 80),
    }, spec, Box::new(NoApplication))
}

#[tokio::test]
async fn shutdown_guards_all_replacement_paths_and_unloads_grace_only_at_the_right_epoch() {
    let tmp = Temp::new();
    let host = start(&tmp, Writers::shared().unwrap()).await;
    let ids = || [FIRST, SECOND].map(|m| host.world_map_shard_id(m, CH).unwrap());
    let before = ids();
    host.with_world_map_shard_mut(FIRST, CH, |s| attach(s, 7, 10)).unwrap();
    assert!(host.drain_and_unmount_world_map(FIRST, CH, 1, LIMIT).await.is_err());
    assert!(!host.unmount_open_world_pack_shard(FIRST, CH, 1));
    host.with_world_map_shard_mut(FIRST, CH, |s| {
        assert_eq!(s.player_count(), 1);
        s.detach_player(7).unwrap();
    }).unwrap();
    assert!(!host.unmount_open_world_pack_shard(FIRST, CH, 1));
    let (meta, spec, app) = replacement(FIRST);
    assert!(host.mount_application_world_shard(meta, spec, app).is_err());
    host.register_pack_toml("shutdown", include_str!("../../../../tests/fixtures/lifecycle_map.toml")).unwrap();
    assert!(host.mount_open_world_pack_shard(replacement(FIRST).0, "shutdown").is_err());
    assert!(host.mount_resident_world_shards([replacement(SECOND), replacement(FIRST)]).is_err());
    assert_eq!(ids(), before);
    assert!(host.drain_and_unmount_world_map(FIRST, CH, 2, LIMIT).await.is_err());
    host.drain_and_unmount_world_map(FIRST, CH, 1, LIMIT).await.unwrap();
    assert_eq!(reopen(&tmp).unwrap().cold[&7].token().epoch, 10);
    let (meta, spec, app) = replacement(FIRST);
    host.mount_application_world_shard(meta, spec, app).unwrap();
    assert!(!host.unmount_open_world_pack_shard(FIRST, CH, 1));
    assert!(host.unmount_open_world_pack_shard(FIRST, CH, 2));
    assert!(host.unmount_open_world_pack_shard(SECOND, CH, 1));
    host.shutdown().await;
}

#[tokio::test]
async fn shutdown_live_websocket_and_restart_restore_the_last_position_and_health() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{client_async, tungstenite::Message};
    let tmp = Temp::new();
    let position = GridPosition { x: 1536, y: 2048 };
    let mut expected = None;
    for generation in 1..=2 {
        let current = if generation == 1 {
            start(&tmp, Writers::shared().unwrap()).await
        } else {
            let next = UnifiedEdgeHost::start(UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [64;32])).await.unwrap();
            let (meta, spec, app) = replacement(FIRST);
            next.mount_archived_world_shard(meta, spec, app, reopen(&tmp).unwrap()).unwrap();
            next
        };
        let grant = current.issue_direct_map_entry_session(81, generation, FIRST, CH, 60000).unwrap();
        let tcp = tokio::net::TcpStream::connect(current.local_addr()).await.unwrap();
        let (mut ws, _) = client_async(current.ws_endpoint(), tcp).await.unwrap();
        ws.send(Message::Binary(grant.token_bytes.into())).await.unwrap();
        assert!(matches!(tokio::time::timeout(LIMIT, ws.next()).await.unwrap(), Some(Ok(Message::Binary(_)))));
        current.with_world_map_shard_mut(FIRST, CH, |s| {
            let token = s.players[&81].token;
            if generation == 1 {
                s.runtime_mut().relocate(token, position).unwrap();
                s.runtime_mut().apply_trusted_damage(token, 7).unwrap();
            }
            let actor = s.runtime().movement().view(81).unwrap();
            let health = s.runtime().movement().world().health(actor.entity).unwrap().current;
            assert_eq!(actor.position, position);
            if let Some((epoch, hp)) = expected {
                assert!(token.epoch > epoch);
                assert_eq!(health, hp);
                assert_eq!(s.offline_archive_stats().unwrap().restored, 1);
            }
            expected = Some((token.epoch, health));
        }).unwrap();
        tokio::time::timeout(LIMIT, current.shutdown()).await.unwrap();
        drop(ws);
    }
    assert_eq!(reopen(&tmp).unwrap().cold[&81].token().epoch, expected.unwrap().0);
}

#[test]
fn shutdown_uncertain_publication_blocks_removal_and_is_never_blindly_replayed() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let tmp = Temp::new();
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = attempts.clone();
    let writers = Writers::start(1, 1, move |batch| {
        // Simulate a published-but-unconfirmed transaction. Unlike a failed
        // pack creation, the index must be inspected before attempting repair.
        count.fetch_add(1, Ordering::Relaxed);
        let Batch { mut disk, jobs, reply } = batch;
        disk.retryable = false;
        let _ = reply.send(Receipt {
            disk, jobs, result: Err("uncertain index publication".into()),
            wait: Duration::ZERO, elapsed: Duration::ZERO,
        });
    }).unwrap();
    let mut shard = tmp.shard(1, &writers);
    retire(&mut shard, 5, 1);
    for _ in 0..2 {
        assert!(shard.flush_offline_archive().unwrap_err().contains("uncertain"));
    }
    let mut pool = crate::world_worker_pool::MultiWorldWorkerPool::new(std::num::NonZeroUsize::MIN);
    pool.insert_shard(Box::new(shard), 262144).unwrap();
    assert!(pool.poll_archive_shutdown().unwrap_err().contains("uncertain"));
    assert!(pool.remove_shard(1).is_none());
    pool.with_shard_mut(1, |s| {
        let s = s.as_any_mut().downcast_mut::<BattleWorldShard>().unwrap();
        let stats = s.offline_archive_stats().unwrap();
        assert_eq!((stats.resident, stats.pending, stats.confirmed), (1, 1, 0));
    }).unwrap();
    drop(pool);
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
}
