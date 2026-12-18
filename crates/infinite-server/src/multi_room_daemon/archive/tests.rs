use super::*;
use crate::{OfflineArchive, WorldShardSpec, battle_application::NoApplication, cluster_edge::HostedWorldMapShard};
use infinite_cluster::WorkloadDemand;
use infinite_core::CollisionMap;
use infinite_protocol::asset::MapAsset;
use std::{fs, num::NonZeroU32, path::PathBuf};

const CH: ChannelId = ChannelId::PRIMARY;
const EPOCH: u64 = 7;
const LIMIT: Duration = Duration::from_secs(2);

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("map-reads-{:016x}", getrandom::u64().unwrap()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    async fn mount(&self, host: &UnifiedEdgeHost, map: MapId) -> Arc<tokio::sync::Semaphore> {
        let n = |n| NonZeroU32::new(n).unwrap();
        let spec = WorldShardSpec::new(MapAsset {
            map: CollisionMap::new(GridPosition::default(), n(16), n(16), n(256)).unwrap(),
            hash: [11; 32],
        });
        let archive = OfflineArchive::create(self.0.join(map.0.to_string()),
            [map.0 as u8;16], map, CH, [11;32]).unwrap();
        host.mount_archived_world_shard(HostedWorldMapShard {
            map_id: map, channel_id: CH, map_epoch: EPOCH,
            demand: WorkloadDemand::dedicated_open_world_map(30, 20, 80),
        }, spec, Box::new(NoApplication), archive).unwrap();
        host.with_world_map_shard_mut(map, CH, |s| {
            s.set_reconnect_grace(Duration::from_secs(1));
            for id in 1..=34 {
                s.attach_default_player(id, ControlToken { id, epoch: host.shared.allocate_session_order().unwrap() }, None, mpsc::channel(8).0).unwrap();
                s.detach_player_with_grace(id, Some(Duration::ZERO)).unwrap();
            }
        }).unwrap();
        assert!(host.flush_world_map_archive(map, CH, EPOCH + 1, LIMIT).await.is_err());
        host.flush_world_map_archive(map, CH, EPOCH, LIMIT).await.unwrap();
        match host.shared.lookup_player(map, CH, EPOCH, ShardAccount::Local(1)).unwrap().unwrap() {
            ArchiveLookup::Cold(read) => read.limit,
            ArchiveLookup::Warm(_) => panic!("flush left a warm image"),
        }
    }
}

impl Drop for Temp {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

#[tokio::test]
async fn single_map_read_backlog_does_not_reserve_host_permits() {
    let tmp = Temp::new();
    let host = UnifiedEdgeHost::start(UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [24;32])).await.unwrap();
    let local = tmp.mount(&host, MapId(1)).await;
    assert_eq!(local.available_permits(), 2);
    let blocked = local.clone().acquire_many_owned(2).await.unwrap();
    for id in 1..=34 {
        let Some(ArchiveLookup::Cold(read)) = host.shared.lookup_player(MapId(1), CH, EPOCH,
            ShardAccount::Local(id)).unwrap() else { panic!("expected cold record") };
        let work = host.shared.read_archive(read);
        tokio::pin!(work);
        assert!(futures_util::poll!(&mut work).is_pending());
        assert_eq!(host.shared.archive_reads.available_permits(), 8);
    }
    drop(blocked);
    assert_eq!(local.available_permits(), 2);
    host.shutdown().await;
}

async fn opening(trunk: &VpcTrunkClientHandle, map: MapId, account_id: u64)
    -> Result<u64, &'static str> {
    let (packets, _rx) = mpsc::channel(32);
    let (lifetime, _closed) = oneshot::channel();
    let route = RelayRoute { packets, _lifetime: lifetime };
    let resume = ClientRedirectResumeWire {
        is_map_cutover: true, channel_id: CH.0, account_id, lease_id: 9, epoch: EPOCH,
        target_node_id: 2, authority_node_id: 1, aux_u32: map.0, guest_stats: None,
        resume_ticket_mac: [0;32],
    };
    timeout(LIMIT, trunk.open_player_tunnel(ShardAccount::Local(account_id), resume, route))
        .await.expect("another map blocked this trunk").map(|r| r.0)
}

#[tokio::test]
async fn same_trunk_keeps_serving_other_maps_and_close_cancels_cold_admission() {
    let tmp = Temp::new();
    let mut cfg = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [24;32]);
    cfg.vpc_bind_addr = Some(([127,0,0,1],0).into());
    let host = UnifiedEdgeHost::start(cfg).await.unwrap();
    let limit = tmp.mount(&host, MapId(1)).await;
    tmp.mount(&host, MapId(2)).await;
    let relay = UnifiedEdgeHost::start(UnifiedEdgeConfig::loopback_2c_5m(NodeId(2), [24;32])).await.unwrap();
    relay.register_vpc_peer(NodeId(1), host.vpc_addr().unwrap());
    let trunk = get_or_connect_vpc_trunk(&relay.shared, NodeId(1)).await.unwrap();
    let blocked = limit.clone().acquire_many_owned(2).await.unwrap();
    for id in 1..=32 {
        trunk.out_tx.send(VpcTrunkFrame::OpenPlayerTunnel {
            tunnel_id: 100 + id, account_id: id, map_id: 1, channel_id: CH.0, map_epoch: EPOCH,
        }).await.unwrap();
    }
    assert_eq!(opening(&trunk, MapId(1), 33).await, Err("vpc tunnel rejected"));
    let start = Instant::now();
    let healthy = opening(&trunk, MapId(2), 34).await.unwrap();
    eprintln!("healthy cold restore with 32 blocked opens on one trunk: {:?}", start.elapsed());
    assert!(host.flush_world_map_archive(MapId(2), CH, EPOCH, LIMIT).await.is_err());
    trunk.close_player_tunnel(healthy, 34).await;
    for id in 1..=32 { trunk.close_player_tunnel(100 + id, id).await; }
    // A following open is an ordered barrier for all the close frames.
    let barrier = opening(&trunk, MapId(2), 50).await.unwrap();
    drop(blocked);
    let recovered = opening(&trunk, MapId(1), 33).await.unwrap();
    host.with_world_map_shard_mut(MapId(1), CH, |s| {
        assert_eq!(s.player_count(), 1);
        assert_eq!(s.offline_archive_stats().unwrap().restored, 1);
        assert!(s.runtime().movement().view(33).is_ok());
    }).unwrap();
    trunk.close_player_tunnel(barrier, 50).await;
    trunk.close_player_tunnel(recovered, 33).await;
    relay.shutdown().await;
    host.shutdown().await;
}

#[tokio::test]
async fn interrupted_trunk_poll_preserves_partial_header_and_body() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
    let (server, _) = listener.accept().await.unwrap();
    let (_, tx) = client.into_split();
    let (rx, _) = server.into_split();
    let bytes = VpcTrunkFrame::ClosePlayerTunnel { tunnel_id: 11, account_id: 22 }.encode().unwrap();
    let count = AtomicU64::new(0);
    let stream = trunk_opens::frames(rx, Vec::new(), &count);
    tokio::pin!(stream);
    for split in [2, VPC_TRUNK_HEADER_BYTES + 2] {
        tcp_write_all(&tx, &bytes[..split]).await.unwrap();
        assert!(timeout(Duration::from_millis(10), stream.next()).await.is_err());
        tcp_write_all(&tx, &bytes[split..]).await.unwrap();
        assert!(matches!(timeout(LIMIT, stream.next()).await.unwrap(),
            Some(Ok(VpcTrunkFrame::ClosePlayerTunnel { tunnel_id: 11, account_id: 22 }))));
    }
    assert_eq!(count.load(Ordering::Relaxed), (bytes.len()*2) as u64);
}

async fn join(host: &UnifiedEdgeHost, ticket: Vec<u8>, accepted: bool) -> tokio_tungstenite::WebSocketStream<TcpStream> {
    use tokio_tungstenite::{client_async, tungstenite::Message};
    let stream = TcpStream::connect(host.local_addr()).await.unwrap();
    let (mut socket, _) = client_async(host.ws_endpoint(), stream).await.unwrap();
    socket.send(Message::Binary(ticket.into())).await.unwrap();
    let first = timeout(LIMIT, socket.next()).await.unwrap().unwrap().unwrap();
    assert!(matches!((first, accepted), (Message::Binary(_), true) | (Message::Close(_), false)));
    socket
}

#[tokio::test]
async fn lost_cutover_after_enqueue_restores_the_source_from_disk() {
    let tmp = Temp::new();
    let cfg = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [31; 32]);
    let host = UnifiedEdgeHost::start(cfg).await.unwrap();
    let source = MapId(1);
    let target = MapId(2);
    tmp.mount(&host, source).await;
    tmp.mount(&host, target).await;
    let player = ShardAccount::Local(4001);
    let ticket = |nonce| host.issue_direct_map_entry_session(
        player.account_id(), nonce, source, CH, 60_000,
    ).unwrap().token_bytes;
    async fn controller(host: &UnifiedEdgeHost, player: ShardAccount) -> ControlToken {
        timeout(LIMIT, async {
            loop {
                let link = host.shared.live_clients.lock().unwrap().get(&player).and_then(|l| l.local_shard);
                if let Some((_, id, epoch)) = link { return ControlToken { id, epoch }; }
                tokio::task::yield_now().await;
            }
        }).await.unwrap()
    }

    let ws = join(&host, ticket(1), true).await;
    let old = controller(&host, player).await;
    let remaining = host.with_world_map_shard_mut(source, CH, |s| {
        let before = s.runtime().snapshot_player(old).unwrap().health.current;
        s.runtime_mut().apply_trusted_damage(old, 7).unwrap();
        before - 7
    }).unwrap();
    host.push_local_map_cutover(player.account_id(), 2, target, CH, 10_000).unwrap();
    drop(ws); // Do not read or redeem the redirect.
    timeout(LIMIT, async {
        while host.online_sessions() != 0 { tokio::task::yield_now().await; }
    }).await.unwrap();
    host.flush_world_map_archive(source, CH, EPOCH, LIMIT).await.unwrap();
    assert!(matches!(host.shared.lookup_player(source, CH, EPOCH, player).unwrap(),
        Some(ArchiveLookup::Cold(_))));

    let resumed = join(&host, ticket(3), true).await;
    let current = controller(&host, player).await;
    assert!(current.epoch > old.epoch);
    host.with_world_map_shard_mut(source, CH, |s| {
        assert_eq!(s.player_count(), 1);
        assert_eq!(s.runtime().snapshot_player(current).unwrap().health.current, remaining);
        assert!(s.runtime().snapshot_player(old).is_err());
    }).unwrap();
    assert_eq!(host.with_world_map_shard_mut(target, CH, |s| s.player_count()), Some(0));
    drop(resumed);
    host.shutdown().await;
}

#[tokio::test]
async fn storage_pauses_fresh_ws_and_vpc_entries_but_preserves_reconnect_and_handoff() {
    use crate::StoragePhase;

    let temp = Temp::new();
    let mut config = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [31;32]);
    config.vpc_bind_addr = Some(([127,0,0,1],0).into());
    let host = UnifiedEdgeHost::start(config).await.unwrap();
    host.set_capacity_logging(false);
    temp.mount(&host, MapId(1)).await;
    temp.mount(&host, MapId(2)).await;
    let ticket = |id, map, nonce| host.issue_direct_map_entry_session(id, nonce, MapId(map), CH, 60000)
        .map(|g| g.token_bytes);
    let outstanding = ticket(4001, 1, 1).unwrap();
    let active = join(&host, ticket(4002, 1, 2).unwrap(), true).await;

    // Clock the evidence directly. Real ticket verification, application
    // attachment, transport admission and the shared map pool remain live.
    let storage = &host.shared.assessment.storage;
    let a = storage.register();
    let b = storage.register();
    a.update(10, Some(Instant::now()), true);
    b.update(10, Some(Instant::now()), true);
    for _ in 0..4 { storage.sample(Instant::now(), false); }
    assert_eq!(host.storage_health().phase, StoragePhase::Paused);
    assert!(ticket(4003, 1, 3).is_err());
    let _rejected = join(&host, outstanding.clone(), false).await;
    host.with_world_map_shard_mut(MapId(1), CH, |s| {
        assert_eq!(s.player_count(), 1);
        assert!(s.runtime().movement().view(4002).is_ok());
        assert!(s.runtime().movement().view(4001).is_err());
    }).unwrap();
    let resumed = join(&host, ticket(4002, 1, 4).unwrap(), true).await;
    let moved = join(&host, ticket(4002, 2, 5).unwrap(), true).await;
    let cold = join(&host, ticket(4, 1, 6).unwrap(), true).await;
    let relay = UnifiedEdgeHost::start(UnifiedEdgeConfig::loopback_2c_5m(NodeId(2), [31;32])).await.unwrap();
    relay.register_vpc_peer(NodeId(1), host.vpc_addr().unwrap());
    let trunk = get_or_connect_vpc_trunk(&relay.shared, NodeId(1)).await.unwrap();
    assert_eq!(opening(&trunk, MapId(1), 4004).await, Err("vpc tunnel rejected"));
    let returning = opening(&trunk, MapId(2), 5).await.unwrap();
    assert_eq!(host.storage_health().denied, 3);
    assert_eq!(host.admission_stats().accepted, 4);
    drop((a, b));
    for _ in 0..9 { storage.sample(Instant::now(), false); }
    assert_eq!(host.storage_health().phase, StoragePhase::Healthy);
    // Refusal before successful attachment did not consume the direct ticket.
    let retried = join(&host, outstanding, true).await;
    trunk.close_player_tunnel(returning, 5).await;
    drop((active, resumed, moved, cold, retried));
    relay.shutdown().await;
    host.shutdown().await;
}

#[tokio::test]
async fn storage_memory_is_shared_and_checks_cold_reads_tickets_and_map_handoffs() {
    let temp = Temp::new();
    let mut cfg = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [12;32]);
    cfg.vpc_bind_addr = Some(([127,0,0,1],0).into());
    cfg.base_memory_mib = cfg.capacity.safe_memory_ceiling_mib() - 20;
    let cap = cfg.capacity;
    let host = UnifiedEdgeHost::start(cfg).await.unwrap();
    host.set_capacity_logging(false);
    temp.mount(&host, MapId(1)).await;
    let reads = temp.mount(&host, MapId(2)).await;
    let ticket = |id, map, nonce| host.issue_direct_map_entry_session(id, nonce, MapId(map), CH, 60000)
        .map(|g| g.token_bytes);
    let outstanding = ticket(1, 2, 1).unwrap();
    let prefetched = host.shared.prefetch_hello(&outstanding).await.unwrap().unwrap();
    let active = join(&host, ticket(4001, 1, 2).unwrap(), true).await;
    // Keep the simulated peers online. A dropped receiver is a real
    // disconnect as soon as the worker attempts its first visibility write.
    let mut peers = Vec::new();
    host.with_world_map_shard_mut(MapId(1), CH, |s| {
        for id in 101..=139 {
            let epoch = host.shared.allocate_session_order().unwrap();
            let (tx, rx) = mpsc::channel(128);
            s.attach_default_player(id, ControlToken { id, epoch }, None, tx).unwrap();
            peers.push(rx);
        }
    }).unwrap();
    // Exercise at least one outbound turn before checking the reservation.
    timeout(LIMIT, peers[0].recv()).await.unwrap().unwrap();
    let full = host.storage_health();
    assert_eq!((full.memory.budget_bytes, full.memory.reserved_accounts), (20 * 131072, 40));
    assert!(full.memory.blocked);
    assert_eq!(full.phase, crate::StoragePhase::Paused);
    assert_eq!(host.sample_heartbeat(1000).reserved_cpu_millicores, cap.total_cpu_millicores);
    assert!(ticket(4001, 2, 3).is_err()); // already here, but would grow a second map
    assert!(ticket(5000, 2, 4).is_err());
    let target = host.world_map_shard_id(MapId(2), CH).unwrap();
    assert!(host.shared.attach_to_shard(target, ShardAccount::Local(1), None, mpsc::channel(8).0,
        false, Some(prefetched)).is_err());
    let held = reads.acquire_many_owned(2).await.unwrap();
    let rejected = join(&host, outstanding.clone(), false).await;
    let relay = UnifiedEdgeHost::start(UnifiedEdgeConfig::loopback_2c_5m(NodeId(2), [12;32])).await.unwrap();
    relay.register_vpc_peer(NodeId(1), host.vpc_addr().unwrap());
    let trunk = get_or_connect_vpc_trunk(&relay.shared, NodeId(1)).await.unwrap();
    assert_eq!(opening(&trunk, MapId(2), 2).await, Err("vpc tunnel rejected"));
    drop(held);
    let resumed = join(&host, ticket(4001, 1, 5).unwrap(), true).await;
    assert_eq!(host.storage_health().memory.denied, 5);
    host.with_world_map_shard_mut(MapId(2), CH, |s| {
        assert_eq!(s.offline_archive_stats().unwrap().archived, 34);
        assert_eq!(s.player_count(), 0);
    }).unwrap();
    host.with_world_map_shard_mut(MapId(1), CH, |s| {
        assert_eq!(s.player_count(), 40);
        for id in 101..=139 {
            s.detach_player_with_grace(id, Some(Duration::ZERO)).unwrap();
        }
    }).unwrap();
    timeout(LIMIT, async {
        while host.storage_health().memory.reserved_accounts > 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    assert!(!host.storage_health().memory.blocked);
    let recovered = join(&host, outstanding, true).await;
    assert_eq!(host.storage_health().memory.reserved_accounts, 2);
    drop((active, resumed, recovered, rejected, peers));
    relay.shutdown().await;
    host.shutdown().await;
}

#[tokio::test]
async fn late_cold_opens_cannot_move_a_newer_direct_session_back_to_the_old_map() {
    let tmp = Temp::new();
    let mut cfg = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [24;32]);
    cfg.vpc_bind_addr = Some(([127,0,0,1],0).into());
    let host = UnifiedEdgeHost::start(cfg).await.unwrap();
    let limit = tmp.mount(&host, MapId(1)).await;
    tmp.mount(&host, MapId(2)).await;
    let relay = UnifiedEdgeHost::start(UnifiedEdgeConfig::loopback_2c_5m(NodeId(2), [24;32])).await.unwrap();
    relay.register_vpc_peer(NodeId(1), host.vpc_addr().unwrap());
    let trunk = get_or_connect_vpc_trunk(&relay.shared, NodeId(1)).await.unwrap();
    let ticket = |id, map, nonce| host.issue_direct_map_entry_session(id, nonce, MapId(map), CH, 60_000).unwrap().token_bytes;
    let shared = &host.shared.clone();
    let gateway = || GatewayConnection { shared, slot: None, seat: None, control: None };
    let blocked = limit.clone().acquire_many_owned(2).await.unwrap();

    let (tx, _rx) = mpsc::channel(128);
    let mut old_guard = gateway();
    let first = ticket(1, 1, 100);
    let old = admit_handshake(&mut old_guard, shared, &first, tx.clone(), false);
    tokio::pin!(old);
    assert!(futures_util::poll!(&mut old).is_pending());
    let slow_relay = opening(&trunk, MapId(1), 2);
    tokio::pin!(slow_relay);
    assert!(futures_util::poll!(&mut slow_relay).is_pending());
    // A later ready frame on this trunk proves that the authority received the slow open.
    let barrier = opening(&trunk, MapId(2), 50).await.unwrap();
    trunk.close_player_tunnel(barrier, 50).await;

    let mut current = Vec::new();
    for id in [1,2] {
        // Before live link publication, the shard already owns the newer session.
        let joined = admit_handshake(&mut gateway(), shared, &ticket(id, 2, 100 + id), tx.clone(), true).await.unwrap();
        let AdmittedEdgeSession::ShardPlayer {join,..} = joined else { panic!() };
        let token = ControlToken {id:join.internal_account_id, epoch:join.session_epoch};
        host.with_world_map_shard_mut(MapId(2), CH, |s| {
            s.runtime_mut().apply_trusted_damage(token, 23).unwrap();
        }).unwrap();
        current.push((token,join));
    }

    drop(blocked);
    let (late, relay_result) = tokio::join!(old, slow_relay);
    assert!(late.is_err() && relay_result.is_err(), "stale direct accepted={}, stale relay accepted={}",late.is_ok(),relay_result.is_ok());
    host.with_world_map_shard_mut(MapId(1), CH, |s| {
        assert_eq!(s.player_count(),0);
        assert_eq!(s.offline_archive_stats().unwrap().restored,0);
    }).unwrap();
    host.with_world_map_shard_mut(MapId(2), CH, |s| {
        assert_eq!(s.player_count(),2);
        for (token,_) in &current {
            assert!(s.session_account(*token).is_some());
            assert_eq!(s.runtime().snapshot_player(*token).unwrap().health.current,77);
        }
    }).unwrap();
    host.toggle_maintenance(true).unwrap();
    assert_eq!(opening(&trunk, MapId(1), 3).await, Err("vpc tunnel rejected"));
    host.toggle_maintenance(false).unwrap();
    let recovered = opening(&trunk, MapId(1), 3).await.unwrap();
    trunk.close_player_tunnel(recovered, 3).await;
    relay.shutdown().await;
    host.shutdown().await;
}

#[tokio::test]
async fn draining_destination_leaves_source_online_until_it_reopens() {
    let tmp = Temp::new();
    let host = UnifiedEdgeHost::start(UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [31;32])).await.unwrap();
    tmp.mount(&host, MapId(1)).await;
    tmp.mount(&host, MapId(2)).await;
    let ticket = host.issue_direct_map_entry_session(4001, 1, MapId(1), CH, 60_000).unwrap();
    let ws = join(&host, ticket.token_bytes, true).await;
    timeout(LIMIT, async {
        while host.online_sessions() != 1 { tokio::task::yield_now().await; }
    }).await.unwrap();
    let lease = host.with_world_map_shard_mut(MapId(2), CH, |s| s.begin_archive_unload().unwrap()).unwrap();
    let go = || host.push_local_map_cutover(4001, 2, MapId(2), CH, 10_000);
    assert!(go().is_none());
    assert_eq!(host.with_world_map_shard_mut(MapId(1), CH, |s| s.player_count()), Some(1));
    drop(lease);
    assert!(go().is_some());
    drop(ws);
    host.shutdown().await;
}

#[tokio::test]
async fn cancelled_relay_open_releases_the_authority_even_without_a_welcome() {
    let tmp = Temp::new();
    let mut cfg = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [24;32]);
    cfg.vpc_bind_addr = Some(([127,0,0,1],0).into());
    let host = UnifiedEdgeHost::start(cfg).await.unwrap();
    let limit = tmp.mount(&host, MapId(1)).await;
    tmp.mount(&host, MapId(2)).await;
    let relay = UnifiedEdgeHost::start(UnifiedEdgeConfig::loopback_2c_5m(NodeId(2), [24;32])).await.unwrap();
    relay.register_vpc_peer(NodeId(1), host.vpc_addr().unwrap());
    let trunk = get_or_connect_vpc_trunk(&relay.shared, NodeId(1)).await.unwrap();
    let blocked = limit.clone().acquire_many_owned(2).await.unwrap();
    {
        let lost = opening(&trunk, MapId(1), 2);
        tokio::pin!(lost);
        assert!(futures_util::poll!(&mut lost).is_pending());
        let other = opening(&trunk, MapId(2), 51).await.unwrap();
        trunk.close_player_tunnel(other,51).await;
    }
    let barrier = opening(&trunk, MapId(2), 52).await.unwrap();
    assert!(trunk.pending.lock().unwrap().is_empty());
    drop(blocked);
    let retry = opening(&trunk, MapId(1), 2).await.unwrap();
    assert_eq!(host.with_world_map_shard_mut(MapId(1), CH, |s| s.offline_archive_stats().unwrap().restored),Some(1));
    trunk.close_player_tunnel(barrier,52).await;
    trunk.close_player_tunnel(retry,2).await;
    relay.shutdown().await;
    host.shutdown().await;
}
