use std::{
    net::SocketAddr,
    sync::Arc,
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use infinite_client::{
    battle::{BattleClient, RedirectNotice, Update},
    replica::Receipt,
};
use infinite_cluster::{
    ChannelId, ClusterPlacementTicket, GameArchetype, GamePackManifest, MapEntryRoute, MapId,
    NodeId, WorkloadDemand,
};
use infinite_core::{EntityId, GridPosition};
use infinite_guard::{DecoyKind, GuardSignal, GuardSignalKind};
use infinite_protocol::{
    cluster::WorkloadLeaseWire,
    security::{SessionKeyMaterial, WireCipher, compute_authority_witness},
};
use infinite_runtime::{BattleInput, Input};
use infinite_server::{
    cluster_edge::HostedWorldMapShard,
    guard_session::ServerGuardConfig,
    multi_room_daemon::{MultiRoomEdgeConfig, MultiRoomEdgeServer},
};
use tokio::{
    net::TcpStream,
    sync::mpsc,
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    client_async,
    tungstenite::{
        Message,
        handshake::client::{Request, generate_key},
    },
};

const SHABAK_PALACE_TOML: &str = r#"
[pack]
id = "shabak_palace_g18"
title = "沙巴克攻城皇宫·单世界"
version = "1.0.0"
archetype = "open_world_map"
min_players = 1
max_players = 450

[map]
width = 32
height = 32
cell_size = 128
rpg_swarm_nav = true
player_spawns = [[8, 8], [9, 8], [10, 8], [11, 8]]

[rules]
persistent_map_id = 701
"#;

async fn dial_ws(ws_url: &str) -> tokio_tungstenite::WebSocketStream<TcpStream> {
    let stripped = ws_url.strip_prefix("ws://").unwrap();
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

fn client_witness(bc: &BattleClient, map_hash: &[u8; 32]) -> u32 {
    if let Some(auth) = bc.movement().authority() {
        compute_authority_witness(
            map_hash,
            auth.epoch,
            auth.tick,
            auth.position,
            auth.intent_seq,
            auth.motion_revision,
        )
    } else {
        0
    }
}

#[tokio::test]
async fn live_vpc_multiplexed_trunk_borrows_relay_5m_bandwidth_with_edge_isg1_crypto_and_decoy_trap() {
    let cluster_secret = [0x77u8; 32];
    let master_key = [0xA5u8; 32];
    let build_salt = [0x3Cu8; 16];

    let (auth_sig_tx, mut auth_sig_rx) = mpsc::channel::<GuardSignal>(64);
    let (relay_sig_tx, mut relay_sig_rx) = mpsc::channel::<GuardSignal>(64);

    let mut auth_guard = ServerGuardConfig::new(master_key, build_salt);
    auth_guard.signal_tx = Some(auth_sig_tx);
    let auth_guard = Arc::new(auth_guard);

    let mut relay_guard = ServerGuardConfig::new(master_key, build_salt);
    relay_guard.signal_tx = Some(relay_sig_tx);
    let relay_guard = Arc::new(relay_guard);

    // 1. Start Authority Node 1 (with internal VPC trunk listener + ISG1 guard) & Sibling Relay Node 2 (with ISG1 guard)!
    let mut cfg1 = MultiRoomEdgeConfig::loopback_2c_5m(NodeId(1), cluster_secret);
    cfg1.vpc_bind_addr = Some(SocketAddr::from(([127, 0, 0, 1], 0)));
    cfg1.tick_interval_ms = 20;
    cfg1.guard_config = Some(Arc::clone(&auth_guard));
    let auth_node = MultiRoomEdgeServer::start(cfg1).await.unwrap();

    let mut cfg2 = MultiRoomEdgeConfig::loopback_2c_5m(NodeId(2), cluster_secret);
    cfg2.tick_interval_ms = 20;
    cfg2.guard_config = Some(Arc::clone(&relay_guard));
    let relay_node = MultiRoomEdgeServer::start(cfg2).await.unwrap();

    // Register Authority Node 1's internal VPC trunk address on Sibling Relay Node 2!
    relay_node.register_vpc_peer(NodeId(1), auth_node.vpc_addr().unwrap());

    auth_node
        .register_pack_toml("shabak.toml", SHABAK_PALACE_TOML)
        .unwrap();
    let manifest = GamePackManifest::parse_toml(SHABAK_PALACE_TOML).unwrap();
    let map_hash = manifest.map_hash();

    // Mount single-world Shabak Palace `(MapId(701), ChannelId(1), map_epoch = 5)` on Authority Node 1!
    auth_node
        .mount_open_world_pack_shard(
            HostedWorldMapShard {
                map_id: MapId(701),
                channel_id: ChannelId::PRIMARY,
                map_epoch: 5,
                demand: WorkloadDemand {
                    archetype: GameArchetype::OpenWorldGatewayShard,
                    expected_players: 150,
                    cpu_millicores: 800,
                    egress_kbps: 3_000,
                    ingress_kbps: 200,
                    memory_mib: 96,
                    migratable: false,
                },
            },
            "shabak_palace_g18",
        )
        .unwrap();

    // Also install a staging gateway lease (`2100`) on Authority Node 1 and a VPC overflow relay gateway lease (`8801`) on Relay Node 2!
    auth_node
        .install_gateway_lease(
            WorkloadLeaseWire {
                lease_id: 2100,
                target_node_id: 1,
                archetype_code: GameArchetype::OpenWorldGatewayShard.to_code(),
                expected_players: 64,
                cpu_millicores: 100,
                egress_kbps: 500,
                memory_mib: 16,
                migratable: true,
                lease_epoch: 1,
            },
            None,
            0,
        )
        .unwrap();
    relay_node
        .install_gateway_lease(
            WorkloadLeaseWire {
                lease_id: 8801,
                target_node_id: 2,
                archetype_code: GameArchetype::OpenWorldGatewayShard.to_code(),
                expected_players: 150,
                cpu_millicores: 200,
                egress_kbps: 2_500,
                memory_mib: 32,
                migratable: true,
                lease_epoch: 1,
            },
            None,
            0,
        )
        .unwrap();

    // Helper: connect a player to staging gateway on Node 1, receive ISG1-encrypted `MapCutoverRedirectWire`
    // (either direct to Node 1 or overflow relay via Node 2), and complete seamless `ISG1` handover!
    let connect_and_cutover = |acc_id: u64,
                               base_keys: SessionKeyMaterial,
                               via_relay: bool| {
        let auth_ws_url = auth_node.ws_endpoint().to_owned();
        let relay_ws_url = relay_node.ws_endpoint().to_owned();
        let auth_ref = &auth_node;
        let manifest_ref = &manifest;
        async move {
            let tkt = ClusterPlacementTicket::issue(
                &cluster_secret,
                2100,
                NodeId(1),
                acc_id,
                GameArchetype::OpenWorldGatewayShard,
                1,
                0,
                60_000,
            );
            let tw = tkt.to_wire();
            let hs_nonce1: [u8; 16] = tw.signature[0..16].try_into().unwrap();
            let mut cipher1 = WireCipher::new_client(base_keys.derive_subsession(&hs_nonce1));

            let mut ws_stage = dial_ws(&auth_ws_url).await;
            ws_stage
                .send(Message::Binary(tw.encode().to_vec().into()))
                .await
                .unwrap();
            sleep(Duration::from_millis(15)).await;

            let route = if via_relay {
                MapEntryRoute {
                    map_id: MapId(701),
                    channel_id: ChannelId::PRIMARY,
                    map_epoch: 5,
                    authority_node: NodeId(1),
                    ingress_gateway_node: NodeId(2),
                    ws_endpoint: relay_ws_url,
                    via_vpc_overflow_relay: true,
                }
            } else {
                MapEntryRoute {
                    map_id: MapId(701),
                    channel_id: ChannelId::PRIMARY,
                    map_epoch: 5,
                    authority_node: NodeId(1),
                    ingress_gateway_node: NodeId(1),
                    ws_endpoint: auth_ws_url,
                    via_vpc_overflow_relay: false,
                }
            };
            auth_ref
                .push_map_cutover_redirect(acc_id, 8801, &route, auth_ref.now_ms(), 15_000)
                .unwrap();

            let Message::Binary(enc_redir) = timeout(Duration::from_secs(2), ws_stage.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
            else {
                panic!("expected encrypted redirect");
            };
            assert!(
                enc_redir.starts_with(b"ISG1"),
                "redirect over public WS must be ISG1-sealed!"
            );
            let opened_redir = cipher1.open(&enc_redir).unwrap();
            let mut bc = BattleClient::new(manifest_ref.build_map_asset().unwrap());
            let mut now_us = 20_000u64;
            let (ups, _) = bc.receive_coalesced(&opened_redir.payload, now_us).unwrap();
            assert!(ups.iter().any(|u| matches!(u, Update::Redirect(RedirectNotice::MapCutover(_)))));
            let handover = bc.prepare_seamless_handover().unwrap().unwrap();
            let _ = ws_stage.close(None).await;

            // Connect to target edge node (`Node 1` direct OR `Node 2` VPC Relay) with zero-master-key subsession KDF!
            let resume_wire = handover.build_resume_hello(acc_id, 8801);
            let hs_nonce2: [u8; 16] = resume_wire.resume_ticket_mac[0..16].try_into().unwrap();
            let mut cipher2 = WireCipher::new_client(base_keys.derive_subsession(&hs_nonce2));

            let mut ws = dial_ws(handover.ws_endpoint()).await;
            ws.send(Message::Binary(resume_wire.encode().to_vec().into()))
                .await
                .unwrap();

            let Message::Binary(enc_welcome) = timeout(Duration::from_secs(2), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
            else {
                panic!("expected ISG1 Welcome");
            };
            assert!(enc_welcome.starts_with(b"ISG1"));
            let opened_welcome = cipher2.open(&enc_welcome).unwrap();
            now_us += 10_000;
            assert!(matches!(
                bc.receive(&opened_welcome.payload, now_us).unwrap(),
                Update::Movement(Receipt::Welcome)
            ));

            // One older client shares the relay with a packing-capable one.
            if acc_id != 1003 {
                let offer = bc.edge_packed_records_ack().unwrap();
                let sealed = cipher2.seal(&offer, 0).unwrap();
                ws.send(Message::Binary(sealed.into())).await.unwrap();
            }
            // Wait for initial Owner + IP reset (with scrambled EntityIds & phantom decoys)
            while bc.movement().authority().is_none() {
                let Message::Binary(enc_pkt) = timeout(Duration::from_secs(2), ws.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap()
                else {
                    continue;
                };
                assert!(enc_pkt.starts_with(b"ISG1"));
                let opened = cipher2.open(&enc_pkt).unwrap();
                now_us += 20_000;
                let (_u, maybe_iack) = bc.receive_coalesced(&opened.payload, now_us).unwrap();
                if let Some(iack) = maybe_iack {
                    let wit = client_witness(&bc, &map_hash);
                    let sealed_ack = cipher2.seal(&iack, wit).unwrap();
                    ws.send(Message::Binary(sealed_ack.into())).await.unwrap();
                }
            }
            (ws, bc, cipher2, now_us)
        }
    };

    // Login server derives 112B bootstrap keys ONCE per account (`master_key` never leaves servers!)
    let keys_p1 = auth_guard.derive_cluster_base_keys(1001);
    let keys_p2 = auth_guard.derive_cluster_base_keys(1002);
    let keys_p3 = auth_guard.derive_cluster_base_keys(1003);

    // Player 1 connects DIRECTLY to Authority Node 1; Players 2 & 3 borrow Relay Node 2's 5M pipe via `IVPC`!
    let (mut ws1, mut bc1, mut cip1, mut now1) = connect_and_cutover(1001, keys_p1, false).await;
    let (mut ws2, mut bc2, mut cip2, mut now2) = connect_and_cutover(1002, keys_p2, true).await;
    let (mut ws3, mut bc3, mut cip3, mut now3) = connect_and_cutover(1003, keys_p3, true).await;

    // Verify SINGLE multiplexed internal VPC TCP trunk (`opened_trunks == 1`) carrying BOTH relayed players (`active_relayed_sessions == 2`)!
    let tel2 = relay_node.vpc_telemetry();
    assert_eq!(
        tel2.opened_trunks, 1,
        "multiple relayed players must multiplex onto ONE internal VPC TCP trunk!"
    );
    assert_eq!(tel2.active_relayed_sessions, 2);
    timeout(Duration::from_secs(2), async {
        while auth_node.packing_stats().negotiated_sessions == 0
            || relay_node.packing_stats().negotiated_sessions == 0
        {
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    assert_eq!(auth_node.packing_stats().negotiated_sessions, 1);
    assert_eq!(relay_node.packing_stats().negotiated_sessions, 1);

    // Verify per-session order-preserving `EntityId` scrambling (`owner.index >= 128` and distinct offsets)
    let own1 = bc1.owner().unwrap();
    let own2 = bc2.owner().unwrap();
    let own3 = bc3.owner().unwrap();
    assert!(own1.index >= 128 && own2.index >= 128 && own3.index >= 128);

    // Player 1 (on Node 1) and Player 2 (on Relay Node 2) both walk east in the SAME single world!
    let p1_start = bc1.movement().authority().unwrap().position;
    let cmd1 = bc1
        .command(
            1,
            BattleInput::Move(Input::RouteGoal(GridPosition {
                x: p1_start.x + 640,
                y: p1_start.y,
            })),
        )
        .unwrap();
    bc1.commit(&cmd1, now1).unwrap();
    let sealed_cmd1 = cip1.seal(&cmd1, client_witness(&bc1, &map_hash)).unwrap();
    ws1.send(Message::Binary(sealed_cmd1.into())).await.unwrap();

    let p2_start = bc2.movement().authority().unwrap().position;
    let cmd2 = bc2
        .command(
            1,
            BattleInput::Move(Input::RouteGoal(GridPosition {
                x: p2_start.x + 640,
                y: p2_start.y + 256,
            })),
        )
        .unwrap();
    bc2.commit(&cmd2, now2).unwrap();
    let sealed_cmd2 = cip2.seal(&cmd2, client_witness(&bc2, &map_hash)).unwrap();
    ws2.send(Message::Binary(sealed_cmd2.into())).await.unwrap();

    // Pump 12 ticks: verify Player 2's authoritative position advances on Node 1 AND Player 1 sees remote entities!
    for _ in 0..12 {
        for (ws, bc, cip, now) in [
            (&mut ws1, &mut bc1, &mut cip1, &mut now1),
            (&mut ws2, &mut bc2, &mut cip2, &mut now2),
            (&mut ws3, &mut bc3, &mut cip3, &mut now3),
        ] {
            while let Ok(Some(Ok(Message::Binary(enc)))) =
                timeout(Duration::from_millis(25), ws.next()).await
            {
                let op = cip.open(&enc).unwrap();
                *now += 20_000;
                let (_, maybe_iack) = bc.receive_coalesced(&op.payload, *now).unwrap();
                if let Some(iack) = maybe_iack {
                    let sealed = cip.seal(&iack, client_witness(bc, &map_hash)).unwrap();
                    ws.send(Message::Binary(sealed.into())).await.unwrap();
                }
            }
        }
    }

    assert!(
        bc2.movement().authority().unwrap().position.x > p2_start.x + 128,
        "VPC-relayed Player 2 must move authoritatively on Node 1!"
    );
    // Player 1 (direct on Node 1) and Player 2 (relayed via Node 2) see all 3 live players in `vitals()`!
    assert!(
        bc1.vitals().len() >= 3 && bc2.vitals().len() >= 3,
        "direct and VPC-relayed players must see each other in the exact same single world!"
    );

    // Verify Edge Anti-Cheat Offload: Player 3 scrapes a phantom HoneypotDecoy from `components` and sends a raw Attack packet!
    // Every `Secured` session injects 2 phantom decoys at real index `65_536` (`DEFAULT_DECOY_INDEX_FLOOR`).
    // Find the highest EntityId index in `bc3.components()` (the scrambled decoy injected into `IP` reset!):
    let decoy_wire_entity: EntityId = bc3
        .components()
        .iter()
        .map(|c| c.entity)
        .max_by_key(|e| e.index)
        .expect("phantom decoy must exist in IP replica");
    assert!(
        decoy_wire_entity.index >= 65_536,
        "highest IP entity must be a phantom decoy, got {decoy_wire_entity:?}"
    );
    let raw_aimbot_attack = infinite_protocol::battle::command(infinite_protocol::battle::Command {
        epoch: bc3.movement().epoch(),
        sequence: 99,
        revision: bc3.movement().authority().unwrap().motion_revision,
        input: BattleInput::Attack(decoy_wire_entity),
    })
    .unwrap();
    let sealed_aimbot = cip3
        .seal(&raw_aimbot_attack, client_witness(&bc3, &map_hash))
        .unwrap();
    ws3.send(Message::Binary(sealed_aimbot.into()))
        .await
        .unwrap();

    // Relay Node 2 MUST catch the HoneypotDecoy trap at the edge (emitting signal on `relay_sig_rx`), while `auth_sig_rx` sees ZERO signals!
    let caught = timeout(Duration::from_secs(1), relay_sig_rx.recv())
        .await
        .expect("Relay Node 2 must emit HoneypotTriggered signal at the edge!")
        .unwrap();
    assert_eq!(caught.account, 1003);
    assert_eq!(
        caught.kind,
        GuardSignalKind::HoneypotTriggered(DecoyKind::InvisibleMonster)
    );

    // Zero WitnessMismatch false positives on either node!
    while let Ok(sig) = auth_sig_rx.try_recv() {
        assert!(
            !matches!(sig.kind, GuardSignalKind::WitnessMismatch),
            "unexpected WitnessMismatch on auth_node: {sig:?}"
        );
    }
    while let Ok(sig) = relay_sig_rx.try_recv() {
        assert!(
            !matches!(sig.kind, GuardSignalKind::WitnessMismatch),
            "unexpected WitnessMismatch on relay_node: {sig:?}"
        );
    }

    // Disconnect Player 3 on Relay Node 2 -> verify `active_relayed_sessions` drops `2 -> 1` and `vpc_bytes` > 0!
    let _ = ws3.close(None).await;
    sleep(Duration::from_millis(50)).await;
    let tel_after = relay_node.vpc_telemetry();
    assert_eq!(tel_after.active_relayed_sessions, 1);
    assert!(tel_after.vpc_bytes_sent > 0 && tel_after.vpc_bytes_rcvd > 0);
    assert!(auth_node.vpc_telemetry().vpc_bytes_sent > 0);

    let _ = ws1.close(None).await;
    timeout(Duration::from_secs(2), relay_node.shutdown()).await.unwrap();
    timeout(Duration::from_secs(1), async {
        while let Some(Ok(frame)) = ws2.next().await {
            if matches!(frame, Message::Close(_)) { break; }
        }
    }).await.expect("relayed client stayed connected after shutdown");
    auth_node.shutdown().await;
}


type TestSocket = tokio_tungstenite::WebSocketStream<TcpStream>;

async fn spawn_stats(ws: &mut TestSocket, manifest: &GamePackManifest) -> (EntityId, (u32, u32, u32, u16)) {
    let mut client = BattleClient::new(manifest.build_map_asset().unwrap());
    let mut now = 0;
    timeout(Duration::from_secs(2), async {
        loop {
            let packet = ws.next().await.unwrap().unwrap().into_data();
            now += 10_000;
            let (_, ack) = client.receive_coalesced(&packet, now).unwrap();
            if let Some(ack) = ack { ws.send(Message::Binary(ack.into())).await.unwrap(); }
            if let (Some(owner), Some(state)) = (client.owner(), client.movement().authority()) {
                let hp = client.vitals().iter().find(|v| v.entity == owner).and_then(|v| v.health);
                let attrs = client.components().iter().find(|c| c.entity == owner && c.record.key.kind == infinite_core::ComponentKind::Attributes);
                if let (Some(hp), Some(attrs)) = (hp, attrs) {
                    let fields = &attrs.record.fields;
                    return (owner, (hp.maximum.get(), fields.get(0).unwrap(), fields.get(2).unwrap(), state.speed));
                }
            }
        }
    }).await.expect("owner vitals, attributes and movement")
}

async fn follow_redirect(ws: &mut TestSocket, realm: Option<u32>, lease: u64) -> TestSocket {
    use infinite_protocol::cluster::{decode_cluster_frame, ClusterWireFrame};
    let notice = timeout(Duration::from_secs(2), async {
        loop {
            let bytes = ws.next().await.unwrap().unwrap().into_data();
            match decode_cluster_frame(&bytes) {
                Ok(ClusterWireFrame::MapCutoverRedirect(w)) => break RedirectNotice::MapCutover(w),
                Ok(ClusterWireFrame::GatewayRedirect(w)) => break RedirectNotice::Gateway(w),
                _ => {}
            }
        }
    }).await.unwrap();
    let mut next = dial_ws(notice.ws_endpoint()).await;
    let resume = notice.build_resume_hello(42, lease).encode_for_realm(realm);
    next.send(Message::Binary(resume.into())).await.unwrap();
    next
}

#[tokio::test]
async fn equal_local_accounts_from_two_realms_remain_distinct_across_vpc_handover() {
    use infinite_cluster::{FederationPeerRegistry, HomeRealmSovereignVault, LeaseId, RealmTrustTier, StatClampEnvelope};
    use infinite_protocol::federation::{CarriedCharacterSummary, CrossRealmMode, RealmId};
    use infinite_server::world_worker_pool::ShardAccount;

    let secret = [23; 32];
    let mut cfg = MultiRoomEdgeConfig::loopback_2c_5m(NodeId(1), secret);
    cfg.vpc_bind_addr = Some(SocketAddr::from(([127,0,0,1],0)));
    let authority = MultiRoomEdgeServer::start(cfg).await.unwrap();
    let relay = MultiRoomEdgeServer::start(MultiRoomEdgeConfig::loopback_2c_5m(NodeId(2),secret)).await.unwrap();
    relay.register_vpc_peer(NodeId(1), authority.vpc_addr().unwrap());
    let pack = SHABAK_PALACE_TOML.replace("min_players = 1", "cross_realm_mode = \"normalized_bracket\"\nmin_players = 1");
    authority.register_pack_toml("map", &pack).unwrap();
    let manifest = GamePackManifest::parse_toml(&pack).unwrap();
    authority.mount_open_world_pack_shard(HostedWorldMapShard {
        map_id: MapId(701), channel_id:ChannelId::PRIMARY, map_epoch:5, demand: manifest.derive_workload_demand(true)
    }, "shabak_palace_g18").unwrap();
    let gateway = WorkloadLeaseWire {
        lease_id:8801, target_node_id:2, archetype_code:GameArchetype::OpenWorldGatewayShard.to_code(),
        expected_players:4, cpu_millicores:100, egress_kbps:200, memory_mib:16, migratable:true, lease_epoch:1,
    };
    relay.install_gateway_lease(gateway, None, 0).unwrap();
    authority.install_pack_room_lease(WorkloadLeaseWire { lease_id: 88, target_node_id: 1,
        migratable: false, ..gateway }, "shabak_palace_g18", 0).unwrap();

    let host = RealmId(20);
    let mut peers = FederationPeerRegistry::new(host, [1;32]);
    for realm in [0,10] { peers.upsert_peer(RealmId(realm), "home", [realm as u8;32], RealmTrustTier::NormalizedMegaEvent); }
    let clamp = StatClampEnvelope::default();
    authority.configure_federation(peers, clamp);
    let direct_route = MapEntryRoute { map_id:MapId(701), channel_id:ChannelId::PRIMARY, map_epoch:5,
        authority_node:NodeId(1), ingress_gateway_node:NodeId(1), ws_endpoint:authority.ws_endpoint().into(),
        via_vpc_overflow_relay:false };
    let relay_route = MapEntryRoute { ingress_gateway_node:NodeId(2), ws_endpoint:relay.ws_endpoint().into(),
        via_vpc_overflow_relay:true, ..direct_route.clone() };
    let mut owners = Vec::new();
    let mut sockets = Vec::new();
    for realm in [Some(0), Some(10), None] {
        let identity = ShardAccount::from_parts(42, realm);
        let mut source = dial_ws(authority.ws_endpoint()).await;
        let mut expected = None;
        let hello = if let Some(r) = realm {
            let mut home = FederationPeerRegistry::new(RealmId(r), [2;32]);
            home.upsert_peer(host, "host", [r as u8;32], RealmTrustTier::NormalizedMegaEvent);
            let mut vault = HomeRealmSovereignVault::new(RealmId(r), Default::default());
            let character = CarriedCharacterSummary { raw_max_hp: 801+r, raw_attack: 51+r, raw_defense: 16+r,
                move_speed_bps: 9000+r as u16*100, ..CarriedCharacterSummary::empty_template() };
            let mode = CrossRealmMode::NormalizedBracket;
            let stats = clamp.sanitize(mode, character);
            expected = Some((stats.effective_max_hp, stats.effective_attack, stats.effective_defense,
                (3200 * u32::from(stats.effective_move_speed_bps) / 10_000) as u16));
            vault.issue_passport(&home, 42, "visitor".into(), host, 88, GameArchetype::OpenWorldGatewayShard,
                mode, 1, 0, character, 0, 60_000).unwrap().encode().unwrap()
        } else {
            ClusterPlacementTicket::issue(&secret, 88, NodeId(1), 42, GameArchetype::OpenWorldGatewayShard,
                1, 0, 60_000).to_wire().encode().to_vec()
        };
        source.send(Message::Binary(hello.into())).await.unwrap();
        let (_, entry) = spawn_stats(&mut source, &manifest).await;
        if let Some(approved) = expected { assert_eq!(entry, approved); }
        authority.push_scoped_map_cutover(identity, 8801, &direct_route, authority.now_ms(), 10_000).unwrap();
        let mut direct = follow_redirect(&mut source, realm, 88).await;
        let (owner, direct_stats) = spawn_stats(&mut direct, &manifest).await;
        assert!(!owners.contains(&owner));
        owners.push(owner);
        assert_eq!(direct_stats, entry, "direct cutover for {realm:?}");
        authority.push_scoped_map_cutover(identity, 8801, &relay_route, authority.now_ms(), 10_000).unwrap();
        let mut remote = follow_redirect(&mut direct, realm, 8801).await;
        assert_eq!(spawn_stats(&mut remote, &manifest).await, (owner, entry), "IVPC for {realm:?}");
        sockets.push((realm, remote, entry));
    }
    assert_eq!(relay.vpc_telemetry().opened_trunks,1);
    assert_eq!(relay.vpc_telemetry().active_relayed_sessions,3);
    authority.install_gateway_lease(WorkloadLeaseWire { target_node_id:1, lease_epoch:2, ..gateway },
        Some("shabak_palace_g18"), 0).unwrap();
    assert_eq!(relay.migrate_gateway_lease(LeaseId(8801), NodeId(1), 2, authority.ws_endpoint(), 10_000, relay.now_ms()), 3);
    for (realm, mut socket, stats) in sockets {
        let mut migrated = follow_redirect(&mut socket, realm, 8801).await;
        assert_eq!(spawn_stats(&mut migrated, &manifest).await.1, stats, "gateway migration for {realm:?}");
    }
    relay.shutdown().await;
    authority.shutdown().await;
}
