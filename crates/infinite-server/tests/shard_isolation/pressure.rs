//! Real loopback sessions and shard failure, with deterministic resource
//! samples so the drill does not depend on the test machine's scheduling.
use super::*;
use infinite_cluster::{
    ClusterDirector, MapChannelObservation, MapScalingMode, NodeCapacity,
    WorldMapTopologyController,
    durable::{Authority, ChannelAdvice, ControlError, DurableCluster, ImageStamp, MapImage, RecoveryPhase},
};
use infinite_protocol::cluster::EdgeHeartbeatWire;
use infinite_server::multi_room_daemon::recovery::{RecoveryError, recover_world_maps};

fn reconcile(
    control: &mut DurableCluster,
    host: &UnifiedEdgeHost,
    images: &[ImageStamp],
    now: u64,
) {
    let live = host.control_inventory().unwrap();
    control.reconcile_node(
        host.node_id(), host.ws_endpoint(), NodeCapacity::default(), &live, images, now,
    ).unwrap();
}

enum Load {
    CpuStall,
    EgressStall,
    Traffic(u32),
}

fn report(control: &mut DurableCluster, host: &UnifiedEdgeHost, now: u64, load: Load) {
    let mut hb = host.sample_heartbeat(now);
    // Keep the actual room and lease data, but model the host's protection
    // signals independently of this machine's CPU and loopback throughput.
    hb.measured_cpu_millicores = 0;
    hb.measured_egress_kbps = 0;
    let cap = NodeCapacity::default();
    match load {
        Load::CpuStall => hb.reserved_cpu_millicores = cap.total_cpu_millicores,
        Load::EgressStall => hb.reserved_egress_kbps = cap.total_egress_kbps,
        Load::Traffic(kbps) => hb.measured_egress_kbps = kbps,
    }
    let wire = EdgeHeartbeatWire::decode(&hb.encode()).unwrap();
    assert!(control.ingest_heartbeat_at(wire, now));
}

fn tickets(host: &UnifiedEdgeHost, owner: Authority, base: u64, count: u64) -> Vec<Vec<u8>> {
    (base..base + count).map(|account| {
        host.issue_direct_map_entry_session(
            account, account + 1000, owner.key.map, owner.key.channel, 60000,
        ).unwrap().token_bytes
    }).collect()
}

fn restore(image: &MapImage) -> Result<(WorldShardSpec, Box<dyn BattleApplication>), String> {
    let hp = u32::from_le_bytes(image.bytes.as_slice().try_into().unwrap());
    Ok((world_spec(), Box::new(LocalApp(Arc::new(App {
        restore_hp: hp, ..Default::default()
    })))))
}

#[tokio::test]
async fn three_nodes_share_capacity_across_early_split_failure_and_reentry() {
    three_nodes(false).await;
}

#[tokio::test]
async fn shared_egress_on_healthy_hosts_triggers_split_and_delays_recovery() {
    three_nodes(true).await;
}

async fn three_nodes(shared: bool) {
    let path = std::env::temp_dir().join(format!(
        "infinite-three-{shared}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    let config = |id| UnifiedEdgeConfig::loopback_2c_5m(NodeId(id), [5; 32]);
    let a = UnifiedEdgeHost::start(config(1)).await.unwrap();
    let b = UnifiedEdgeHost::start(config(2)).await.unwrap();
    let c = UnifiedEdgeHost::start(config(3)).await.unwrap();
    let hosts = [&a, &b, &c];
    let mut control = DurableCluster::create(
        &path, [41; 16], ClusterDirector::new(10_000), WorldMapTopologyController::default(),
    ).unwrap();
    if shared {
        control.set_shared_egress(1, 4400, &[a.node_id(), b.node_id()]).unwrap();
    }
    let map = MapId(9);
    let owner = control.register_map(
        map, "ridge", MapScalingMode::default_dynamic_channels(), a.node_id(), 0,
    ).unwrap();
    let app = Arc::new(App { restore_hp: 137, ..Default::default() });
    mount(&a, map.0, owner.epoch, &app).unwrap();
    for host in hosts {
        reconcile(&mut control, host, &[], 0);
    }
    let original = process::burst(a.ws_endpoint(), tickets(&a, owner, 100, 40), true).await;
    let stale = tickets(&a, owner, 200, 40);
    let players = a.with_world_map_shard_mut(map, ChannelId::PRIMARY, |s| s.player_count()).unwrap();
    assert_eq!(players, 40);
    control.observe_map(owner, MapChannelObservation {
        map_id: map, channel_id: ChannelId::PRIMARY, active_players: players as u16,
        active_monsters: 0, measured_cpu_mcpu: 200,
    }, 1).unwrap();
    let saved = control.save_map_image(owner, 1, &137u32.to_le_bytes(), 1).unwrap();

    // Either both hosts have individual alarms, or neither is locally
    // busy but their combined traffic saturates a common uplink.
    if shared {
        report(&mut control, &a, 2, Load::Traffic(2200));
        report(&mut control, &b, 2, Load::Traffic(2200));
        assert_eq!(control.shared_egress(b.node_id()).unwrap().remaining_kbps(), 0);
    } else {
        report(&mut control, &a, 2, Load::CpuStall);
        report(&mut control, &b, 2, Load::EgressStall);
    }
    // C has space for precisely one more 40-player reservation at 3 Mbps.
    report(&mut control, &c, 2, Load::Traffic(3000));
    assert_eq!(
        control.channel_advice(map, 2).unwrap(),
        ChannelAdvice::Open { node: c.node_id(), early: true },
    );
    let extra = control.open_channel_if_needed(map, 2).unwrap().unwrap();
    assert_eq!(control.channel_advice(map, 2).unwrap(), ChannelAdvice::AwaitAuthority);
    assert_eq!(extra.node, c.node_id());
    let demand = control.map_lease(extra.key).unwrap().demand;
    report(&mut control, &c, 3, Load::Traffic(3000));
    assert!(matches!(control.schedule(demand, None, 3), Err(ControlError::Unavailable)));
    assert_eq!(control.route(map, None, 3).unwrap().authority_node, a.node_id());
    c.mount_application_world_shard(HostedWorldMapShard {
        map_id: map, channel_id: extra.key.channel, map_epoch: extra.epoch, demand,
    }, world_spec(), Box::new(LocalApp(Arc::new(App::default())))).unwrap();
    reconcile(&mut control, &c, &[], 4);
    assert_eq!(control.route(map, None, 4).unwrap().channel_id, extra.key.channel);
    // Keep consuming and acknowledging live frames during recovery. At
    // the end, require a fresh pong on each original sibling connection.
    let (probe, _) = tokio::sync::watch::channel(());
    let mut sibling = tokio::task::JoinSet::new();
    for token in tickets(&c, extra, 300, 8) {
        let (mut ws, client) = timeout(
            Duration::from_secs(5),
            process::connect(c.ws_endpoint(), token, true),
        ).await.unwrap();
        let mut client = client.unwrap();
        let mut signal = probe.subscribe();
        sibling.spawn(async move {
            let mut sent = false;
            let mut now = 1_000_000;
            loop {
                tokio::select! {
                    result = signal.changed(), if !sent => {
                        result.unwrap();
                        ws.send(Message::Ping(b"alive".to_vec().into())).await.unwrap();
                        sent = true;
                    }
                    msg = ws.next() => match msg.unwrap().unwrap() {
                        Message::Binary(data) => {
                            now += 50_000;
                            if let Some(ack) = client.receive_coalesced(&data, now).unwrap().1 {
                                ws.send(Message::Binary(ack.into())).await.unwrap();
                            }
                        }
                        Message::Pong(bytes) if sent && bytes.as_ref() == b"alive" => return ws,
                        Message::Close(_) => panic!("healthy sibling disconnected"),
                        _ => {}
                    }
                }
            }
        });
    }

    // Losing a shard does not make a hot destination eligible.
    recovery::fail(&a, &app).await;
    drop(original);
    report(&mut control, &c, 5, Load::EgressStall);
    let outcomes = recover_world_maps(&mut control, &hosts, || 5, |_| Ok(()), restore).unwrap();
    assert_eq!(outcomes.len(), 1);
    assert!(matches!(outcomes[0].result, Err(RecoveryError::Control(ControlError::Unavailable))));
    assert_eq!(control.map_recoveries().unwrap(), [(owner, RecoveryPhase::Isolated)]);
    assert_eq!(control.route(map, None, 5).unwrap().channel_id, extra.key.channel);

    // B recovers long enough to prepare the image, then loses bandwidth
    // before activation. A positive cancellation is required before moving on.
    report(&mut control, &b, 6, Load::Traffic(200));
    let image = control.plan_map_recovery(owner, 6, |_, _| true).unwrap();
    let parked = image.stamp.authority;
    assert_eq!(parked.node, b.node_id());
    let demand = control.map_lease(owner.key).unwrap().demand;
    let stamp = b.prepare_world_recovery(&image, demand, |_| Ok(()), restore).unwrap();
    if shared {
        // Only A changes. B still has 200 kbps of measured traffic and
        // ample local capacity, yet 3300 + 200 + 1025 exceeds 4400.
        report(&mut control, &a, 7, Load::Traffic(3300));
        assert_eq!(control.shared_egress(b.node_id()).unwrap().used_kbps, 4525);
    } else {
        report(&mut control, &b, 7, Load::EgressStall);
    }
    assert!(matches!(control.authorize_map_activation(stamp, b.ws_endpoint(), 7),
        Err(ControlError::Unavailable)));
    assert!(b.issue_direct_map_entry_session(200, 1000, map, ChannelId::PRIMARY, 60000).is_err());
    assert!(b.cancel_world_recovery(stamp));
    control.fence_map(parked).unwrap();
    assert!(b.activate_world_recovery(stamp).is_err());

    report(&mut control, &c, 8, Load::Traffic(1000));
    let result = recover_world_maps(&mut control, &hosts, || 8, |_| Ok(()), restore).unwrap();
    let active = result[0].result.as_ref().unwrap();
    assert_eq!(active.authority.node, c.node_id());
    assert!(active.authority.epoch > parked.epoch);
    assert_eq!(active.digest, saved.digest);
    assert!(control.map_recoveries().unwrap().is_empty());
    let primary = control.route(map, Some(ChannelId::PRIMARY), 8).unwrap();
    assert_eq!(primary.map_epoch, active.authority.epoch);
    assert_eq!(primary.authority_node, c.node_id());
    assert!(control.save_map_image(owner, 2, b"obsolete", 8).is_err());
    let rejected = process::burst(c.ws_endpoint(), stale, false).await;
    let rejoined = process::burst(c.ws_endpoint(), tickets(&c, active.authority, 100, 40), true).await;
    let hp = c.with_world_map_shard_mut(map, ChannelId::PRIMARY, |shard| {
        assert_eq!(shard.player_count(), 40);
        let movement = shard.runtime().movement();
        movement.world().health(movement.view(89).unwrap().entity).unwrap().current
    }).unwrap();
    assert_eq!(hp, 137);
    probe.send(()).unwrap();
    let sibling = timeout(Duration::from_secs(5), sibling.join_all()).await.unwrap();
    assert_eq!(sibling.len(), 8);
    assert_eq!(c.with_world_map_shard_mut(map, extra.key.channel, |s| s.player_count()), Some(8));
    assert_eq!(c.control_inventory().unwrap().maps.len(), 2);
    eprintln!("three nodes shared={shared}: {} rejoined, {} stale refused, {} sibling sessions",
        rejoined.len(), rejected.len(), sibling.len());
    drop((rejoined, rejected, sibling));
    for host in [a, b, c] {
        host.shutdown().await;
    }
    drop(control);
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn capacity_tracks_live_players_without_control_polling_or_invented_quic_data() {
    let mut config = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [8; 32]);
    config.max_connections = 12;
    let host = UnifiedEdgeHost::start(config).await.unwrap();
    mount(&host, 3, 1, &Arc::new(App::default())).unwrap();
    assert!(host.capacity_assessment().is_none());
    let mut sessions = tokio::task::JoinSet::new();
    for id in 1..=12 {
        let token = host.issue_direct_map_entry_session(
            id, 1000 + id, MapId(3), ChannelId::PRIMARY, 60_000,
        ).unwrap().token_bytes;
        let endpoint = host.ws_endpoint().to_owned();
        sessions.spawn(async move {
            let (mut ws, client) = process::connect(&endpoint, token, true).await;
            let mut client = client.unwrap();
            let mut now = 1_000_000;
            while let Some(Ok(Message::Binary(data))) = ws.next().await {
                now += 50_000;
                if let Some(ack) = client.receive_coalesced(&data, now).unwrap().1 {
                    ws.send(Message::Binary(ack.into())).await.unwrap();
                }
            }
        });
    }
    let report = timeout(Duration::from_secs(15), async {
        loop {
            if let Some(a) = host.capacity_assessment().filter(|a| {
                a.players == 12 && a.recommended_players.is_some()
                    && a.pressure == Some(infinite_server::CapacityPressure::Connections)
            }) {
                break a;
            }
            sleep(Duration::from_millis(100)).await;
        }
    }).await.unwrap();
    assert_eq!(report.additional_players(), Some(0));
    assert!(report.recommended_players.unwrap() <= 9);
    assert_eq!(report.quic, None);
    assert!(report.to_string().contains("连接数上限"));
    assert_eq!(sessions.len(), 12);
    sessions.shutdown().await;
    host.shutdown().await;
}
