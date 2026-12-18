use std::{
    fs,
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use futures_util::{SinkExt, StreamExt};
use infinite_client::{
    battle::{BattleClient, RedirectNotice, Update},
    replica::Receipt,
};
use infinite_cluster::{
    ChannelId, ClusterPlacementTicket, FederationPeerRegistry, GameArchetype, GamePackManifest,
    HomeRewardPolicy, LeaseId, MapEntryRoute, MapId, NodeId, NodeLifecycle, RealmTrustTier,
    StatClampEnvelope, WorkloadDemand,
};
use infinite_core::GridPosition;
use infinite_protocol::{
    cluster::{DrainDirectiveWire, WorkloadLeaseWire},
    federation::{CarriedCharacterSummary, CrossRealmMode, RealmId},
};
use infinite_runtime::{BattleInput, Input};
use infinite_server::{
    cluster_edge::HostedWorldMapShard,
    multi_room_daemon::{MultiRoomEdgeConfig, MultiRoomEdgeServer},
    pack_loader::PackMatchOutcome,
    settlement_outbox::FederatedOutbox,
    sovereign_store::DurableSovereignLedger,
};
use tokio::{
    net::TcpStream,
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    client_async,
    tungstenite::{
        Message,
        handshake::client::{Request, generate_key},
    },
};

async fn dial_edge_ws(ws_url: &str) -> tokio_tungstenite::WebSocketStream<TcpStream> {
    let stripped = ws_url.strip_prefix("ws://").expect("ws:// url");
    let host_port = stripped.split('/').next().unwrap();
    let req = Request::builder()
        .method("GET")
        .uri(ws_url)
        .header("Host", host_port)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", generate_key())
        .body(())
        .unwrap();
    let tcp = TcpStream::connect(host_port).await.unwrap();
    tcp.set_nodelay(true).unwrap();
    let (ws, _) = client_async(req, tcp).await.unwrap();
    ws
}

fn temp_dir(tag: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.local/g13-test-tmp");
    fs::create_dir_all(&base).unwrap();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = base.join(format!("{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

const GEM_TD_FAST_TOML: &str = r#"
[pack]
id = "gem_td_fast"
title = "宝石迷宫TD·极速联调包"
version = "1.0.0"
archetype = "maze_td"
cross_realm_mode = "fair_template"
min_players = 1
max_players = 4

[map]
width = 20
height = 16
cell_size = 128
rpg_swarm_nav = true
static_blocked_rects = [[0, 0, 19, 0], [0, 15, 19, 15]]
player_spawns = [[3, 3], [3, 12]]
shared_goals = [[10, 8], [17, 8]]

[rules]
vip_core_hp = 500
vip_core_cell = [17, 8]
starting_gold = 400
allow_dynamic_maze_towers = true
tower_footprint = 2
fair_player_hp = 1200
fair_player_attack = 45
fair_player_defense = 10
fair_player_speed = 2800

[[lanes]]
name = "main"
spawn_cell = [2, 8]
waypoints = [[10, 8], [17, 8]]

[[waves]]
wave = 1
count = 4
spawn_interval_ticks = 1
prep_ticks = 6
hp = 70
speed = 2400
attack = 20
bounty_gold = 35

[[towers]]
id = 1
name = "闪电弹射塔"
cost_gold = 120
range_units = 2400
cooldown_ms = 150
damage = 75
priority = "most_progress"
chain_bounces = 4
chain_retention_bps = 9000
"#;

const ATHENA_COHOST_TOML: &str = r#"
[pack]
id = "athena_cohost"
title = "守护雅典娜·混跑包"
version = "1.0.0"
archetype = "hero_defense"
cross_realm_mode = "fair_template"
min_players = 1
max_players = 4

[map]
width = 20
height = 16
cell_size = 128
rpg_swarm_nav = true
player_spawns = [[9, 8], [10, 8]]
shared_goals = [[10, 8]]

[rules]
vip_core_hp = 20000
vip_core_cell = [10, 8]
starting_gold = 300

[[lanes]]
name = "north"
spawn_cell = [10, 1]
waypoints = [[10, 8]]

[[waves]]
wave = 1
count = 6
spawn_interval_ticks = 4
prep_ticks = 10
hp = 150
speed = 1600
attack = 15
bounty_gold = 20
"#;

const OPEN_MEADOW_TOML: &str = r#"
[pack]
id = "meadow_world"
title = "银杏新手村"
version = "1.0.0"
archetype = "open_world_map"
min_players = 1
max_players = 200

[map]
width = 24
height = 24
cell_size = 128
player_spawns = [[4, 4], [6, 6], [8, 8]]

[rules]
persistent_map_id = 701
scaling_mode = "single_world_fanout"
"#;

#[tokio::test]
async fn single_port_multi_room_edge_hosts_federated_toml_gem_td_over_live_ws_and_settles_store_ledger() {
    settle_victory(false).await;
}

#[tokio::test]
async fn guest_cutover_before_settlement_survives_lost_ack_and_both_restarts() {
    settle_victory(true).await;
}

async fn settle_victory(cutover: bool) {
    use infinite_server::{OfflineArchive, WorldShardSpec, battle_application::{BattleApplication, OwnerProjection},
        cluster_edge::HybridEdgeNode, world_worker_pool::ShardAccount};
    use infinite_runtime::ControlToken;
    use infinite_protocol::cluster::{ClusterWireFrame, decode_cluster_frame};

    struct Destination;
    impl BattleApplication for Destination {
        fn can_spawn(&self, _: usize) -> bool { true }
        fn born(&mut self, _: &[infinite_core::EntityId]) -> Result<(), String> { Ok(()) }
        fn joined(&mut self, _: u64, _: infinite_core::EntityId) -> Result<(), String> { Ok(()) }
        fn observe(&mut self, _: &infinite_runtime::BattleRuntime) -> Result<(), String> { Ok(()) }
        fn projections(&self) -> &[OwnerProjection] { &[] }
    }

    let store_dir = temp_dir(if cutover { "g13-cutover-ledger" } else { "g13-fed-ledger" });
    let cluster_secret = [0x42; 32];
    let pair_secret = [0x99; 32];
    let home_realm = RealmId(10);
    let host_realm = RealmId(20);

    let mut home_peers = FederationPeerRegistry::new(home_realm, [0x10; 32]);
    home_peers.upsert_peer(
        host_realm,
        "HostEdge20",
        pair_secret,
        RealmTrustTier::NormalizedMegaEvent,
    );
    let mut host_peers = FederationPeerRegistry::new(host_realm, [0x20; 32]);
    host_peers.upsert_peer(
        home_realm,
        "HomeRealm10",
        pair_secret,
        RealmTrustTier::NormalizedMegaEvent,
    );

    // 1. Start single-port `MultiRoomEdgeServer` hosting BOTH `gem_td_fast` AND `athena_cohost`!
    let mut edge_cfg = MultiRoomEdgeConfig::loopback_2c_5m(NodeId(1), cluster_secret);
    edge_cfg.tick_interval_ms = 20; // accelerate test wall-clock while keeping 50ms logical step
    let outbox_dir = store_dir.with_extension("host");
    let outbox = FederatedOutbox::create(&outbox_dir, [0x14; 16], NodeId(1), host_realm).unwrap();
    let reopen = || FederatedOutbox::open(
        &outbox_dir, [0x14; 16], NodeId(1), host_realm, Duration::from_secs(1),
    ).unwrap();
    let grace = Duration::from_secs(30);
    let server = MultiRoomEdgeServer::start_with_federated_outbox(edge_cfg.clone(), grace, outbox).await.unwrap();
    server.try_configure_federation(host_peers, StatClampEnvelope::default()).unwrap();
    server
        .register_pack_toml("gem_td.toml", GEM_TD_FAST_TOML)
        .unwrap();
    server
        .register_pack_toml("athena.toml", ATHENA_COHOST_TOML)
        .unwrap();

    let gem_manifest = GamePackManifest::parse_toml(GEM_TD_FAST_TOML).unwrap();
    let gem_demand = gem_manifest.derive_workload_demand(true);
    let gem_lease = WorkloadLeaseWire {
        lease_id: 1001,
        target_node_id: 1,
        archetype_code: gem_demand.archetype.to_code(),
        expected_players: 4,
        cpu_millicores: gem_demand.cpu_millicores,
        egress_kbps: gem_demand.egress_kbps,
        memory_mib: gem_demand.memory_mib,
        migratable: false,
        lease_epoch: 1,
    };
    assert!(server.install_pack_room_lease(
        WorkloadLeaseWire { expected_players: u16::MAX, ..gem_lease }, "gem_td_fast", 0,
    ).is_err());
    server
        .install_pack_room_lease(
            gem_lease,
            "gem_td_fast",
            0,
        )
        .unwrap();

    let athena_manifest = GamePackManifest::parse_toml(ATHENA_COHOST_TOML).unwrap();
    let athena_demand = athena_manifest.derive_workload_demand(true);
    server
        .install_pack_room_lease(
            WorkloadLeaseWire {
                lease_id: 1002,
                target_node_id: 1,
                archetype_code: athena_demand.archetype.to_code(),
                expected_players: 4,
                cpu_millicores: athena_demand.cpu_millicores,
                egress_kbps: athena_demand.egress_kbps,
                memory_mib: athena_demand.memory_mib,
                migratable: false,
                lease_epoch: 1,
            },
            "athena_cohost",
            0,
        )
        .unwrap();

    // 2. Home Server issues persistent `NF01` `RealmPassportWire` via `DurableSovereignLedger`!
    let mut ledger = DurableSovereignLedger::open_or_create(
        &store_dir,
        [0x13; 16],
        home_realm,
        HomeRewardPolicy::default(),
    )
    .unwrap();
    let (_, passport) = ledger
        .stage_issue_passport(
            &home_peers,
            77,
            "[十服]清风".into(),
            host_realm,
            1001,
            GameArchetype::MazeTowerDefense,
            CrossRealmMode::FairTemplate,
            1,
            CarriedCharacterSummary {
                profession_code: 2,
                level: 99,
                raw_max_hp: 999_999,
                raw_attack: 88_888,
                raw_defense: 77_777,
                move_speed_bps: 15_000,
            },
            0,
            60_000,
        )
        .unwrap();
    ledger.flush_batches().unwrap();
    while ledger.poll_confirmed().unwrap().is_empty() {
        sleep(Duration::from_millis(1)).await;
    }

    // 3. Real `BattleClient` connects over TCP/WebSocket to the single edge port & presents `NF01` passport!
    let mut ws = dial_edge_ws(server.ws_endpoint()).await;
    ws.send(Message::Binary(passport.encode().unwrap().into()))
        .await
        .unwrap();

    let mut client = BattleClient::new(gem_manifest.build_map_asset().unwrap());
    let mut now_us = 10_000u64;

    // Receive `NB01::Welcome`!
    let Message::Binary(w_bin) = timeout(Duration::from_secs(2), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    else {
        panic!("expected binary Welcome");
    };
    let u0 = client.receive(&w_bin, now_us).unwrap();
    assert!(matches!(u0, Update::Movement(Receipt::Welcome)));

    // Wait for first `NB01\x83` Owner state so `client.movement().authority()` is populated!
    while client.movement().authority().is_none() {
        let Message::Binary(pkt) = timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        else {
            continue;
        };
        now_us += 20_000;
        let (_ups, maybe_iack) = client.receive_coalesced(&pkt, now_us).unwrap();
        if let Some(iack) = maybe_iack {
            ws.send(Message::Binary(iack.into())).await.unwrap();
        }
    }

    assert_eq!(client.movement().authority().unwrap().speed, 2800);

    // 4. Send `NB01` movement command AND `NA01` dynamic `2x2` tower build commands over the live WebSocket!
    let move_cmd = client
        .command(
            1,
            BattleInput::Move(Input::RouteGoal(GridPosition { x: 1024, y: 512 })),
        )
        .unwrap();
    ws.send(Message::Binary(move_cmd.clone().into()))
        .await
        .unwrap();
    client.commit(&move_cmd, now_us).unwrap();

    let pack_tower_arg = |tid: u16, cx: u8, cy: u8| -> u32 {
        (u32::from(tid) << 16) | (u32::from(cx) << 8) | u32::from(cy)
    };
    // Tower #1 at (6, 6) -> legal (`status == 0`)!
    let app1 = client
        .application_command(1, 100, pack_tower_arg(1, 6, 6))
        .unwrap();
    ws.send(Message::Binary(app1.clone().into())).await.unwrap();
    client.commit_application(&app1).unwrap();

    let mut app_replies = Vec::new();
    while app_replies.len() < 1 {
        let Message::Binary(pkt) = timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        else {
            continue;
        };
        now_us += 20_000;
        let (ups, maybe_iack) = client.receive_coalesced(&pkt, now_us).unwrap();
        if let Some(iack) = maybe_iack {
            ws.send(Message::Binary(iack.into())).await.unwrap();
        }
        for u in ups {
            if let Update::Application { reply, duplicate: false } = u {
                app_replies.push(reply.status);
            }
        }
    }
    assert_eq!(app_replies, vec![0]);

    // Tower #2 at (12, 9) -> legal (`status == 0`), then illegal Tower #3 on spawn `(2, 8)` -> rejected (`status == 1`)!
    for (seq, arg) in [(2u64, pack_tower_arg(1, 12, 9)), (3u64, pack_tower_arg(1, 2, 8))] {
        let cmd_bytes = client.application_command(seq, 100, arg).unwrap();
        ws.send(Message::Binary(cmd_bytes.clone().into()))
            .await
            .unwrap();
        client.commit_application(&cmd_bytes).unwrap();
        loop {
            let Message::Binary(pkt) = timeout(Duration::from_secs(2), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
            else {
                continue;
            };
            now_us += 20_000;
            let (ups, maybe_iack) = client.receive_coalesced(&pkt, now_us).unwrap();
            if let Some(iack) = maybe_iack {
                ws.send(Message::Binary(iack.into())).await.unwrap();
            }
            let mut got = false;
            for u in ups {
                if let Update::Application { reply, duplicate: false } = u {
                    app_replies.push(reply.status);
                    got = true;
                }
            }
            if got {
                break;
            }
        }
    }
    assert_eq!(
        app_replies,
        vec![0, 0, 1],
        "2 valid 2x2 towers must succeed (0) and spawn-blocking tower must reject (1) over live WS"
    );

    // 5. Pump live `Bandwidth 2.0` (`ITB2` + `IS\x03`) frames until the 2x2 towers clear Wave 1 (`Victory`)!
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < deadline {
        if server
            .room_snapshot(1001)
            .is_some_and(|s| s.outcome == PackMatchOutcome::Victory)
        {
            break;
        }
        if let Ok(Some(Ok(Message::Binary(pkt)))) =
            timeout(Duration::from_millis(40), ws.next()).await
        {
            now_us += 20_000;
            let (_ups, maybe_iack) = client.receive_coalesced(&pkt, now_us).unwrap();
            if let Some(iack) = maybe_iack {
                let _ = ws.send(Message::Binary(iack.into())).await;
            }
        }
    }
    let final_snap = server.room_snapshot(1001).unwrap();
    assert_eq!(final_snap.outcome, PackMatchOutcome::Victory);
    assert_eq!(final_snap.creeps_slain, 4);

    // Switch the winner to a persistent map before settling the source.
    // The target role and the reward receipt have independent journals.
    let archive_dir = store_dir.with_extension("roles");
    let guest = ShardAccount::Guest(passport.player);
    let map = MapId(701);
    let channel = ChannelId::PRIMARY;
    let mount = |host: &MultiRoomEdgeServer, restored: bool| {
        let asset = GamePackManifest::parse_toml(OPEN_MEADOW_TOML).unwrap().build_map_asset().unwrap();
        let archive = if restored {
            OfflineArchive::open(&archive_dir, [15; 16], map, channel, asset.hash)
        } else {
            OfflineArchive::create(&archive_dir, [15; 16], map, channel, asset.hash)
        }.unwrap();
        host.mount_archived_world_shard(HostedWorldMapShard {
            map_id: map, channel_id: channel, map_epoch: if restored { 2 } else { 1 },
            demand: WorkloadDemand::dedicated_open_world_map(16, 0, 16),
        }, WorldShardSpec::new(asset), Box::new(Destination), archive).unwrap();
    };
    let route = |host: &MultiRoomEdgeServer, map_epoch| MapEntryRoute {
        map_id: map, channel_id: channel, map_epoch, authority_node: NodeId(1),
        ingress_gateway_node: NodeId(1), ws_endpoint: host.ws_endpoint().to_owned(),
        via_vpc_overflow_relay: false,
    };
    let health = |host: &MultiRoomEdgeServer, damage| {
        host.with_world_map_shard_mut(map, channel, |s| {
            assert_eq!(s.player_count(), 1);
            let id = s.account_handle(guest);
            let epoch = s.runtime().movement().view(id).unwrap().epoch;
            let token = ControlToken { id, epoch };
            if damage != 0 { s.runtime_mut().apply_trusted_damage(token, damage).unwrap(); }
            s.runtime().snapshot_player(token).unwrap().health.current
        }).unwrap()
    };
    let mut destination = None;
    if cutover {
        mount(&server, false);
        server.push_scoped_map_cutover(guest, 9901, &route(&server, 1), server.now_ms(), 15_000).unwrap();
        let wire = timeout(Duration::from_secs(2), async {
            loop {
                let data = ws.next().await.unwrap().unwrap().into_data();
                if let Ok(ClusterWireFrame::MapCutoverRedirect(wire)) = decode_cluster_frame(&data) {
                    break wire;
                }
            }
        }).await.unwrap();
        let profile = wire.guest_stats.unwrap();
        let hello = RedirectNotice::MapCutover(wire).build_resume_hello(77, 1001)
            .encode_for_realm(Some(home_realm.0));
        let mut next = dial_edge_ws(server.ws_endpoint()).await;
        next.send(Message::Binary(hello.into())).await.unwrap();
        assert!(matches!(timeout(Duration::from_secs(2), next.next()).await.unwrap(),
            Some(Ok(Message::Binary(_)))));
        let hp = health(&server, 37);
        assert_eq!(hp, profile.effective_max_hp - 37);
        destination = Some((next, profile, hp));
        assert!(server.complete_local_room(LeaseId(1001), 1, 59_998, vec![]).is_none());
        assert!(server.install_pack_room_lease(WorkloadLeaseWire {
            lease_epoch: 2, ..gem_lease
        }, "gem_td_fast", 59_999).is_err());
    }

    // 6. Check real telemetry heartbeat, complete federated room -> sign `NF01` attestation -> commit to `DurableSovereignLedger`!
    let hb = server.sample_heartbeat(server.now_ms().max(250));
    // The heartbeat includes mounted world shards alongside match rooms.
    assert_eq!(hb.active_match_rooms, 2 + u16::from(cutover));

    assert!(server.complete_federated_room(LeaseId(1001), 0, 59_999).is_none());
    assert!(server.room_snapshot(1001).is_some());
    let attestations = server
        .complete_federated_room(LeaseId(1001), 1, 60_000)
        .unwrap();
    assert_eq!(attestations.len(), 1);
    assert_eq!(attestations[0].placement_rank, 1);
    assert_eq!(attestations[0].outbound_grant_id, passport.outbound_grant_id);
    assert_eq!(attestations[0].raw_honor_points, 170);
    if let Some((_, _, hp)) = &destination { assert_eq!(health(&server, 0), *hp); }
    assert!(server.room_snapshot(1001).is_none());
    assert_eq!(server.complete_federated_room(LeaseId(1001), 1, 61_000).unwrap(), attestations);

    ledger
        .stage_redeem_attestation(&home_peers, &attestations[0])
        .unwrap();
    let _ = ledger.shutdown().unwrap();

    // Simulate a lost acknowledgement after the home ledger committed.
    let _ = ws.close(None).await;
    server.shutdown().await;
    let mut reopened = DurableSovereignLedger::open_or_create(
        &store_dir,
        [0x13; 16],
        home_realm,
        HomeRewardPolicy::default(),
    )
    .unwrap();
    assert_eq!(reopened.confirmed_redeemed_count(), 1);
    assert!(reopened.confirmed_balance(77).total_currency > 0);
    let balance = reopened.confirmed_balance(77);
    let server = MultiRoomEdgeServer::start_with_federated_outbox(edge_cfg.clone(), grace, reopen()).await.unwrap();
    assert_eq!(server.pending_federated_settlements().unwrap(), [(LeaseId(1001), 1)]);
    let mut resumed = None;
    if let Some((old, profile, hp)) = destination {
        drop(old);
        mount(&server, true);
        let issuer = HybridEdgeNode::new(NodeId(1), edge_cfg.capacity, cluster_secret, 0);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
        let wire = issuer.issue_scoped_map_redirect(77, Some((home_realm.0, profile)),
            9902, &route(&server, 2), now, 15_000);
        let hello = RedirectNotice::MapCutover(wire).build_resume_hello(77, 1001)
            .encode_for_realm(Some(home_realm.0));
        let mut next = dial_edge_ws(server.ws_endpoint()).await;
        next.send(Message::Binary(hello.into())).await.unwrap();
        assert!(matches!(timeout(Duration::from_secs(2), next.next()).await.unwrap(),
            Some(Ok(Message::Binary(_)))));
        assert_eq!(health(&server, 0), hp);
        resumed = Some((next, hp));
    }
    assert!(!server.retire_lease_history_through(LeaseId(1001)).unwrap());
    assert!(!server.acknowledge_federated_settlement(LeaseId(1001), 2));
    assert!(server.try_configure_federation(
        FederationPeerRegistry::new(home_realm, [0x10; 32]), StatClampEnvelope::default()
    ).is_err());
    let mut signing = FederationPeerRegistry::new(host_realm, [0x20; 32]);
    signing.upsert_peer(home_realm, "home", pair_secret, RealmTrustTier::NormalizedMegaEvent);
    let mut changed = attestations[0];
    changed.raw_honor_points += 1;
    signing.sign_outbound_attestation(&mut changed).unwrap();
    assert!(!reopened.confirms_redemption(&home_peers, &changed));
    server.try_configure_federation(signing, StatClampEnvelope::default()).unwrap();
    assert_eq!(server.replay_federated_settlements(|_, _, receipts| {
        assert_eq!(receipts, attestations);
        assert!(reopened.stage_redeem_attestation(&home_peers, &receipts[0]).is_err());
        false
    }).unwrap(), 0);
    assert_eq!(server.replay_federated_settlements(|_, _, receipts| {
        receipts.iter().all(|r| reopened.confirms_redemption(&home_peers, r))
    }).unwrap(), 1);
    assert_eq!(reopened.confirmed_balance(77), balance);
    if let Some((_, hp)) = &resumed { assert_eq!(health(&server, 0), *hp); }
    let _ = reopened.shutdown().unwrap();
    server.shutdown().await;

    let server = MultiRoomEdgeServer::start_with_federated_outbox(edge_cfg, grace, reopen()).await.unwrap();
    assert!(server.pending_federated_settlements().unwrap().is_empty());
    server.configure_federation(FederationPeerRegistry::new(host_realm, [0x20; 32]), StatClampEnvelope::default());
    server.register_pack_toml("gem_td.toml", GEM_TD_FAST_TOML).unwrap();
    assert!(server.install_pack_room_lease(gem_lease, "gem_td_fast", 61_400).is_err());
    server.install_pack_room_lease(WorkloadLeaseWire { lease_epoch: 2, ..gem_lease }, "gem_td_fast", 61_500).unwrap();
    assert!(server.complete_federated_room(LeaseId(1001), 1, 62_000).is_none());
    assert!(server.room_snapshot(1001).is_some(), "old federation retry retired the replacement");

    server.shutdown().await;
    let _ = fs::remove_dir_all(&store_dir);
    let _ = fs::remove_dir_all(&outbox_dir);
    if cutover { fs::remove_dir_all(&archive_dir).unwrap(); }
}

#[tokio::test]
async fn offline_gateway_reissues_tickets_only_after_installing_the_new_generation() {
    let secret = [0x39; 32];
    let a = NodeId(1);
    let b = NodeId(2);
    let cfg = |id| MultiRoomEdgeConfig::loopback_2c_5m(id, secret);
    let first = MultiRoomEdgeServer::start(cfg(a)).await.unwrap();
    let second = MultiRoomEdgeServer::start(cfg(b)).await.unwrap();
    let mut director = infinite_cluster::ClusterDirector::new(1_000);
    director.register_node(a, first.ws_endpoint(), cfg(a).capacity, 0);
    let original = director
        .schedule_workload(WorkloadDemand::open_world_gateway_slice(5), 1)
        .unwrap();
    let id = original.lease_id;
    let old = director.current_lease(id).unwrap().to_wire();
    first
        .register_pack_toml("meadow.toml", OPEN_MEADOW_TOML)
        .unwrap();
    first
        .install_gateway_lease(old, Some("meadow_world"), 1)
        .unwrap();
    let ticket = |node, epoch| {
        ClusterPlacementTicket::issue(
            &secret,
            id.0,
            node,
            77,
            GameArchetype::OpenWorldGatewayShard,
            epoch,
            0,
            60_000,
        )
        .to_wire()
        .encode()
        .to_vec()
    };
    let mut ws = dial_edge_ws(first.ws_endpoint()).await;
    ws.send(Message::Binary(ticket(a, old.lease_epoch).into()))
        .await
        .unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(2), ws.next()).await.unwrap(),
        Some(Ok(Message::Binary(_)))
    ));
    first.shutdown().await;
    director.register_node(b, second.ws_endpoint(), cfg(b).capacity, 1_001);
    assert_eq!(director.expire_stale_nodes(1_001), [a]);
    let install = |lease: &infinite_cluster::HostedLease| {
        second
            .install_gateway_lease(lease.to_wire(), Some("meadow_world"), lease.placed_at_ms)
            .is_ok()
    };
    // A missing backing pack must leave ownership untouched.
    assert!(
        director
            .recover_offline_gateways(1, 1_002, install)
            .is_empty()
    );
    assert_eq!(director.current_lease(id).unwrap().node_id, a);
    second
        .register_pack_toml("meadow.toml", OPEN_MEADOW_TOML)
        .unwrap();
    let moves = director.recover_offline_gateways(1, 1_003, install);
    assert_eq!(moves.len(), 1);
    assert!(moves[0].new_lease_epoch > old.lease_epoch);
    let ep = director
        .node_endpoint(director.current_lease(id).unwrap().node_id)
        .unwrap();
    let mut stale = dial_edge_ws(ep).await;
    stale
        .send(Message::Binary(ticket(b, old.lease_epoch).into()))
        .await
        .unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(2), stale.next()).await.unwrap(),
        None | Some(Ok(Message::Close(_))) | Some(Err(_))
    ));
    let mut fresh = dial_edge_ws(ep).await;
    fresh
        .send(Message::Binary(ticket(b, moves[0].new_lease_epoch).into()))
        .await
        .unwrap();
    let Some(Ok(Message::Binary(msg))) =
        timeout(Duration::from_secs(2), fresh.next()).await.unwrap()
    else {
        panic!("missing welcome after failover");
    };
    let manifest = GamePackManifest::parse_toml(OPEN_MEADOW_TOML).unwrap();
    let mut client = BattleClient::new(manifest.build_map_asset().unwrap());
    assert!(matches!(
        client.receive(&msg, 10_000).unwrap(),
        Update::Movement(Receipt::Welcome)
    ));
    second.shutdown().await;
}

#[tokio::test]
async fn live_liquid_gateway_displacement_and_map_cutover_perform_zero_drop_ws_handover() {
    let cluster_secret = [0x77; 32];

    let mut cfg1 = MultiRoomEdgeConfig::loopback_2c_5m(NodeId(1), cluster_secret);
    cfg1.tick_interval_ms = 20;
    let node1 = MultiRoomEdgeServer::start(cfg1).await.unwrap();
    node1
        .register_pack_toml("meadow.toml", OPEN_MEADOW_TOML)
        .unwrap();

    let mut cfg2 = MultiRoomEdgeConfig::loopback_2c_5m(NodeId(2), cluster_secret);
    cfg2.tick_interval_ms = 20;
    let node2 = MultiRoomEdgeServer::start(cfg2).await.unwrap();
    node2
        .register_pack_toml("meadow.toml", OPEN_MEADOW_TOML)
        .unwrap();

    // Install liquid gateway slice `lease_id = 2001` (`epoch = 1`) on Node 1, and stage target
    // `lease_id = 2001` (`epoch = 2`) + isolated dedicated map `(MapId(701), ChannelId(1), map_epoch = 3)` on Node 2!
    let gw_demand = WorkloadDemand::open_world_gateway_slice(25);
    node1
        .install_gateway_lease(
            WorkloadLeaseWire {
                lease_id: 2001,
                target_node_id: 1,
                archetype_code: gw_demand.archetype.to_code(),
                expected_players: 25,
                cpu_millicores: gw_demand.cpu_millicores,
                egress_kbps: gw_demand.egress_kbps,
                memory_mib: gw_demand.memory_mib,
                migratable: true,
                lease_epoch: 1,
            },
            Some("meadow_world"),
            0,
        )
        .unwrap();

    node2
        .install_gateway_lease(
            WorkloadLeaseWire {
                lease_id: 2001,
                target_node_id: 2,
                archetype_code: gw_demand.archetype.to_code(),
                expected_players: 25,
                cpu_millicores: gw_demand.cpu_millicores,
                egress_kbps: gw_demand.egress_kbps,
                memory_mib: gw_demand.memory_mib,
                migratable: true,
                lease_epoch: 2,
            },
            Some("meadow_world"),
            0,
        )
        .unwrap();

    node2
        .mount_open_world_pack_shard(
            HostedWorldMapShard {
                map_id: MapId(701),
                channel_id: ChannelId::PRIMARY,
                map_epoch: 3,
                demand: WorkloadDemand::dedicated_open_world_map(80, 20, 80),
            },
            "meadow_world",
        )
        .unwrap();

    // Verify forged ticket is rejected on Node 1!
    let mut bad_ticket = ClusterPlacementTicket::issue(
        &cluster_secret,
        2001,
        NodeId(1),
        5001,
        GameArchetype::OpenWorldGatewayShard,
        1,
        0,
        60_000,
    )
    .to_wire();
    bad_ticket.signature[0] ^= 0xFF;
    {
        let mut bad_ws = dial_edge_ws(node1.ws_endpoint()).await;
        bad_ws
            .send(Message::Binary(bad_ticket.encode().to_vec().into()))
            .await
            .unwrap();
        let closed = timeout(Duration::from_secs(1), bad_ws.next()).await.unwrap();
        assert!(
            matches!(closed, Some(Ok(Message::Close(_))) | None | Some(Err(_))),
            "forged placement ticket must be rejected at handshake"
        );
    }

    // 1. Connect real `BattleClient` (`account_id = 5001`) to Node 1!
    let meadow_manifest = GamePackManifest::parse_toml(OPEN_MEADOW_TOML).unwrap();
    let mut client = BattleClient::new(meadow_manifest.build_map_asset().unwrap());
    let mut now_us = 10_000u64;

    let ticket1 = ClusterPlacementTicket::issue(
        &cluster_secret,
        2001,
        NodeId(1),
        5001,
        GameArchetype::OpenWorldGatewayShard,
        1,
        0,
        60_000,
    );
    let mut ws1 = dial_edge_ws(node1.ws_endpoint()).await;
    ws1.send(Message::Binary(ticket1.to_wire().encode().to_vec().into()))
        .await
        .unwrap();

    let Message::Binary(w1) = timeout(Duration::from_secs(2), ws1.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    else {
        panic!("expected Welcome from Node 1");
    };
    assert!(matches!(
        client.receive(&w1, now_us).unwrap(),
        Update::Movement(Receipt::Welcome)
    ));

    // Give connection coroutine a brief moment to register in `live_clients`, then trigger live liquid gateway drain -> Node 2!
    sleep(Duration::from_millis(30)).await;
    assert!(node1.apply_drain_directive(DrainDirectiveWire {
        target_node_id: 1,
        drain_epoch: 1,
        hard_deadline_ms: 30_000,
    }));
    let pushed = node1.migrate_gateway_lease(
        LeaseId(2001),
        NodeId(2),
        2,
        node2.ws_endpoint(),
        5_000,
        node1.now_ms(),
    );
    assert_eq!(pushed, 1);
    assert_eq!(
        node1.lifecycle(),
        NodeLifecycle::Draining,
        "source must stay alive while the redirect is outstanding"
    );

    // 2. Client receives `Update::Redirect(RedirectNotice::Gateway)` over `ws1` and seamlessly swaps to `ws2` (`Node 2`)!
    let mut gw_redirect: Option<RedirectNotice> = None;
    while gw_redirect.is_none() {
        let Message::Binary(pkt) = timeout(Duration::from_secs(2), ws1.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        else {
            continue;
        };
        now_us += 20_000;
        let (ups, _) = client.receive_coalesced(&pkt, now_us).unwrap();
        for u in ups {
            if let Update::Redirect(r) = u {
                gw_redirect = Some(r);
            }
        }
    }
    let handover1 = client.prepare_seamless_handover().unwrap().unwrap();
    assert_eq!(handover1.target_node_id(), 2);
    assert_eq!(handover1.ws_endpoint(), node2.ws_endpoint());
    let _ = ws1.close(None).await;
    timeout(Duration::from_secs(2),async{while node1.lifecycle()!=NodeLifecycle::ReadyToTerminate{sleep(Duration::from_millis(5)).await;}}).await.unwrap();

    let mut ws2 = dial_edge_ws(handover1.ws_endpoint()).await;
    let resume_wire1 = handover1.build_resume_hello(5001, 2001);
    ws2.send(Message::Binary(resume_wire1.encode().to_vec().into()))
        .await
        .unwrap();

    let Message::Binary(w2) = timeout(Duration::from_secs(2), ws2.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    else {
        panic!("expected seamless Welcome from Node 2");
    };
    now_us += 10_000;
    assert!(matches!(
        client.receive(&w2, now_us).unwrap(),
        Update::Movement(Receipt::Welcome)
    ));

    // 3. Now trigger a live `MapCutoverRedirectWire` on Node 2 -> moving Player 5001 onto dedicated `(MapId(701), ChannelId(1), epoch=3)`!
    sleep(Duration::from_millis(30)).await;
    let route = MapEntryRoute {
        map_id: MapId(701),
        channel_id: ChannelId::PRIMARY,
        map_epoch: 3,
        authority_node: NodeId(2),
        ingress_gateway_node: NodeId(2),
        ws_endpoint: node2.ws_endpoint().to_owned(),
        via_vpc_overflow_relay: false,
    };
    node2
        .push_map_cutover_redirect(5001, 9_901, &route, node2.now_ms(), 15_000)
        .unwrap();

    let mut cutover_notice: Option<RedirectNotice> = None;
    while cutover_notice.is_none() {
        let Message::Binary(pkt) = timeout(Duration::from_secs(2), ws2.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        else {
            continue;
        };
        now_us += 20_000;
        let (ups, _) = client.receive_coalesced(&pkt, now_us).unwrap();
        for u in ups {
            if let Update::Redirect(r) = u {
                cutover_notice = Some(r);
            }
        }
    }
    let handover2 = client.prepare_seamless_handover().unwrap().unwrap();
    assert!(matches!(handover2, RedirectNotice::MapCutover(_)));
    let _ = ws2.close(None).await;

    let mut ws3 = dial_edge_ws(handover2.ws_endpoint()).await;
    let resume_wire2 = handover2.build_resume_hello(5001, 2001);
    ws3.send(Message::Binary(resume_wire2.encode().to_vec().into()))
        .await
        .unwrap();

    let Message::Binary(w3) = timeout(Duration::from_secs(2), ws3.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    else {
        panic!("expected seamless Welcome from dedicated map shard");
    };
    now_us += 10_000;
    assert!(matches!(
        client.receive(&w3, now_us).unwrap(),
        Update::Movement(Receipt::Welcome)
    ));

    // Walk on the dedicated map shard and confirm authoritative position updates!
    while client.movement().authority().is_none() {
        let Message::Binary(pkt) = timeout(Duration::from_secs(2), ws3.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        else {
            continue;
        };
        now_us += 20_000;
        let _ = client.receive_coalesced(&pkt, now_us).unwrap();
    }
    let start_pos = client.movement().authority().unwrap().position;
    let walk_cmd = client
        .command(
            1,
            BattleInput::Move(Input::RouteGoal(GridPosition {
                x: start_pos.x + 768,
                y: start_pos.y,
            })),
        )
        .unwrap();
    ws3.send(Message::Binary(walk_cmd.clone().into()))
        .await
        .unwrap();
    client.commit(&walk_cmd, now_us).unwrap();

    for _ in 0..8 {
        if let Ok(Some(Ok(Message::Binary(pkt)))) =
            timeout(Duration::from_millis(60), ws3.next()).await
        {
            now_us += 20_000;
            let (_, maybe_iack) = client.receive_coalesced(&pkt, now_us).unwrap();
            if let Some(iack) = maybe_iack {
                let _ = ws3.send(Message::Binary(iack.into())).await;
            }
        }
    }
    assert!(
        client.movement().authority().unwrap().position.x > start_pos.x,
        "player must seamlessly walk on dedicated map shard after 2 live WS handovers"
    );

    let _ = ws3.close(None).await;
    node1.shutdown().await;
    node2.shutdown().await;
}

#[tokio::test]
async fn cold_director_restores_a_live_world_on_another_host_before_issuing_routes() {
    use infinite_cluster::durable::writer::{MapSubmitError, MapSubmitter, MapWrite, MapWriter};
    use infinite_cluster::durable::{DurableCluster, ImageStamp, Inventory, MapEdit};

    // The simulation hands off an immutable request after releasing the shard
    // lock. Only a successful ticket advances its confirmed revision.
    async fn persist(client: &MapSubmitter, write: &MapWrite) -> ImageStamp {
        timeout(Duration::from_secs(5), async {
            let ticket = loop {
                match client.try_submit(write) {
                    Ok(ticket) => break ticket,
                    Err(MapSubmitError::Busy | MapSubmitError::Full | MapSubmitError::InFlight) => {
                        sleep(Duration::from_millis(1)).await
                    }
                    Err(e) => panic!("map admission failed {e:?}"),
                }
            };
            loop {
                match ticket.try_recv() {
                    Ok(result) => return result.unwrap(),
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        sleep(Duration::from_millis(1)).await
                    }
                    Err(e) => panic!("map commit outcome unknown {e:?}"),
                }
            }
        })
        .await
        .unwrap()
    }
    use infinite_cluster::{ClusterDirector, MapScalingMode, WorldMapTopologyController};
    use infinite_core::EntityId;
    use infinite_runtime::{BattleRuntime, ControlToken, TargetedAttack};
    use infinite_server::{
        WorldShardSpec,
        battle_application::{BattleApplication, OwnerProjection},
    };

    // Synthetic application state, captured under the world lock and persisted
    // outside it. The new application initializes from these bytes.
    struct SampleWorld {
        position: GridPosition,
        health: u32,
        profile: TargetedAttack,
    }
    impl BattleApplication for SampleWorld {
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
        fn initialize(&mut self, runtime: &mut BattleRuntime) -> Result<(), String> {
            runtime
                .attach(
                    ControlToken { id: 89, epoch: 1 },
                    self.position,
                    1000,
                    self.health,
                    std::num::NonZeroU32::new(500).unwrap(),
                    self.profile,
                )
                .map_err(|e| format!("restore actor {e:?}"))?;
            Ok(())
        }
    }
    let config = |id| MultiRoomEdgeConfig::loopback_2c_5m(id, [0x47; 32]);
    let src = NodeId(11);
    let dst = NodeId(12);
    let first = MultiRoomEdgeServer::start(config(src)).await.unwrap();
    let second = MultiRoomEdgeServer::start(config(dst)).await.unwrap();
    let dir = temp_dir("director");
    let journal = dir.join("assignments");
    let history = [0x48; 16];
    let mut control = DurableCluster::create(
        &journal,
        history,
        ClusterDirector::new(1000),
        WorldMapTopologyController::default(),
    )
    .unwrap();
    let manifest = GamePackManifest::parse_toml(OPEN_MEADOW_TOML).unwrap();
    let app = |position, health| {
        let spec = WorldShardSpec::new(manifest.build_map_asset().unwrap());
        let profile = spec.default_attack;
        let instance: Box<dyn BattleApplication> = Box::new(SampleWorld {
            position,
            health,
            profile,
        });
        (spec, instance)
    };
    let map = MapId(18);
    let channel = ChannelId::PRIMARY;
    let owner = control
        .register_map(
            map,
            "meadow",
            MapScalingMode::default_dynamic_channels(),
            src,
            0,
        )
        .unwrap();
    let (spec, instance) = app(GridPosition { x: 1280, y: 1280 }, 137);
    first
        .mount_application_world_shard(
            HostedWorldMapShard {
                map_id: map,
                channel_id: channel,
                map_epoch: owner.epoch,
                demand: WorkloadDemand::dedicated_open_world_map(16, 0, 16),
            },
            spec,
            instance,
        )
        .unwrap();
    let live = first.control_inventory().unwrap();
    control
        .reconcile_node(
            src,
            first.ws_endpoint(),
            config(src).capacity,
            &live,
            &[],
            0,
        )
        .unwrap();
    let capture = |host: &MultiRoomEdgeServer| {
        host.with_world_map_shard_mut(map, channel, |shard| {
            let movement = shard.runtime().movement();
            let actor = movement.view(89).unwrap();
            let hp = movement.world().health(actor.entity).unwrap().current;
            [
                actor.position.x.to_le_bytes(),
                actor.position.y.to_le_bytes(),
                hp.to_le_bytes(),
            ]
            .concat()
        })
        .unwrap()
    };
    let original = capture(&first);
    let writer = MapWriter::start(control, 1, Default::default()).unwrap();
    let client = writer.submitter();
    let base = persist(
        &client,
        &MapWrite::initial(owner, 36, original.as_slice().into()).unwrap(),
    )
    .await;
    first
        .with_world_map_shard_mut(map, channel, |shard| {
            shard
                .runtime_mut()
                .apply_trusted_damage(ControlToken { id: 89, epoch: 1 }, 44)
                .unwrap();
        })
        .unwrap();
    let bytes = capture(&first);
    assert_eq!(bytes[8..], 93u32.to_le_bytes());
    let event = [MapEdit {
        offset: 8,
        expected: &original[8..],
        replacement: &bytes[8..],
    }];
    let request = MapWrite::event(base, &event).unwrap();
    let latest = persist(&client, &request).await;
    assert_eq!(persist(&client, &request).await, latest);
    assert_eq!(client.stats().transactions, 2);
    let heartbeat = first.sample_heartbeat(first.now_ms().max(1));
    let reports = client.clone();
    let confirmed = tokio::task::spawn_blocking(move || {
        let timeout = Duration::from_secs(2);
        assert!(
            reports
                .try_heartbeat(heartbeat)
                .unwrap()
                .recv_timeout(timeout)
                .unwrap()
        );
        reports
            .try_route(map, Some(channel))
            .unwrap()
            .recv_timeout(timeout)
            .unwrap()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(confirmed.authority_node, src);
    assert_eq!(confirmed.map_epoch, owner.epoch);
    let old_ticket = first
        .issue_direct_map_entry_session(33, 500, map, channel, 60_000)
        .unwrap();
    first.shutdown().await;
    tokio::task::spawn_blocking(move || drop(writer.shutdown().unwrap()))
        .await
        .unwrap();
    let reopen = || DurableCluster::open(&journal, history, Duration::from_secs(1)).unwrap();
    let mut control = reopen();
    assert!(control.route(map, None, 0).is_none());
    control
        .reconcile_node(
            dst,
            second.ws_endpoint(),
            config(dst).capacity,
            &second.control_inventory().unwrap(),
            &[],
            0,
        )
        .unwrap();
    let next = control.reassign_fenced_map(owner, Some(dst), 1).unwrap();
    assert_eq!(next.stamp.authority.node, dst);
    assert_eq!(next.stamp.revision, 37);
    assert_eq!(next.stamp.digest, latest.digest);
    assert_eq!(next.bytes, bytes);
    let demand = control.map_lease(owner.key).unwrap().demand;
    assert!(
        second
            .restore_world_map(&next, demand, |_| Err("pack unavailable".into()))
            .is_err()
    );
    assert!(control.route(map, None, 2).is_none());
    assert_eq!(second.control_inventory().unwrap(), Inventory::empty(dst));
    let restored = second
        .restore_world_map(&next, demand, |b| {
            let x = i32::from_le_bytes(b[..4].try_into().unwrap());
            let y = i32::from_le_bytes(b[4..8].try_into().unwrap());
            let hp = u32::from_le_bytes(b[8..12].try_into().unwrap());
            Ok(app(GridPosition { x, y }, hp))
        })
        .unwrap();
    assert_eq!(capture(&second), bytes);
    drop(control);
    let mut control = reopen();
    assert!(control.route(map, None, 0).is_none());
    let inventory = second.control_inventory().unwrap();
    assert!(
        control
            .reconcile_node(
                dst,
                second.ws_endpoint(),
                config(dst).capacity,
                &inventory,
                &[ImageStamp {
                    authority: next.stamp.authority,
                    ..base
                }],
                1
            )
            .is_err()
    );
    control
        .reconcile_node(
            dst,
            second.ws_endpoint(),
            config(dst).capacity,
            &inventory,
            &[restored],
            2,
        )
        .unwrap();
    let route = control.route(map, None, 3).unwrap();
    assert_eq!(route.authority_node, dst);
    assert!(route.map_epoch > owner.epoch);
    let mut stale = dial_edge_ws(&route.ws_endpoint).await;
    stale
        .send(Message::Binary(old_ticket.token_bytes.into()))
        .await
        .unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(2), stale.next()).await.unwrap(),
        None | Some(Err(_)) | Some(Ok(Message::Close(_)))
    ));
    let grant = second
        .issue_direct_map_entry_session(33, 501, map, channel, 60_000)
        .unwrap();
    let mut fresh = dial_edge_ws(&route.ws_endpoint).await;
    fresh
        .send(Message::Binary(grant.token_bytes.into()))
        .await
        .unwrap();
    let Some(Ok(Message::Binary(frame))) =
        timeout(Duration::from_secs(2), fresh.next()).await.unwrap()
    else {
        panic!("no welcome after map recovery");
    };
    let mut client = BattleClient::new(manifest.build_map_asset().unwrap());
    assert!(matches!(
        client.receive(&frame, 10_000).unwrap(),
        Update::Movement(Receipt::Welcome)
    ));
    second.shutdown().await;
    drop(control);
    fs::remove_dir_all(dir).unwrap();
}
