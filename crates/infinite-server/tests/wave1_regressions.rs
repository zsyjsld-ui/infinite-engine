use std::{
    collections::BTreeSet,
    num::NonZeroU32,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use infinite_client::battle::{BattleClient, RedirectNotice, Update};
use infinite_cluster::{
    ChannelId, ClusterPlacementTicket, GameArchetype, GamePackManifest, MapEntryRoute, MapId,
    NodeId, WorkloadDemand,
};
use infinite_core::{CadenceGrace, CadenceTiming, CollisionMap, EntityId, GridPosition};
use infinite_guard::{GuardSignal, GuardSignalKind, WireCipher};
use infinite_protocol::{
    application::{self, Command as AppCommand, Reply as AppReply},
    battle::{self, Owner as BattleOwner, Welcome as BattleWelcome},
    cluster::WorkloadLeaseWire,
    security::compute_authority_witness,
};
use infinite_runtime::{
    BattlePhase, BattleRuntime, ChasePolicy, Config as MovementConfig, ControlToken,
    MovementRuntime, TargetedAttack,
};
use infinite_server::{
    battle_application::{BattleApplication, OwnerProjection},
    cluster_edge::HostedWorldMapShard,
    guard_session::{InboundFrameOutcome, ServerGuardConfig, SessionGuardContext},
    multi_room_daemon::{MultiRoomEdgeConfig, MultiRoomEdgeServer},
    world_worker_pool::{BattleWorldShard, ManagedWorldShard},
};
use tokio::{net::TcpStream, sync::mpsc, time::timeout};
use tokio_tungstenite::{
    client_async,
    tungstenite::{
        Message,
        handshake::client::{Request, generate_key},
    },
};

const OPEN_WORLD_MAP_701_TOML: &str = r#"
[pack]
id = "wave1_map_701"
title = "Wave1 Open World 701"
version = "1.0.0"
archetype = "open_world_map"
min_players = 1
max_players = 128

[map]
width = 32
height = 32
cell_size = 128
rpg_swarm_nav = true
player_spawns = [[8, 8], [9, 8], [10, 8], [11, 8]]

[rules]
persistent_map_id = 701
"#;

const OPEN_WORLD_MAP_702_TOML: &str = r#"
[pack]
id = "wave1_map_702"
title = "Wave1 Open World 702"
version = "1.0.0"
archetype = "open_world_map"
min_players = 1
max_players = 128

[map]
width = 32
height = 32
cell_size = 128
rpg_swarm_nav = true
player_spawns = [[8, 8], [9, 8], [10, 8], [11, 8]]

[rules]
persistent_map_id = 702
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
async fn ticket_hello_replay_is_rejected_without_kicking_live_player_and_nonces_never_collide() {
    let cluster_secret = [0x44u8; 32];
    let master_key = [0xA9u8; 32];
    let build_salt = [0x5Cu8; 16];

    // 1. Two tickets issued in the exact same millisecond for the same `(lease_id, account_id)`
    //    must carry distinct `ICLTKT02` signatures and `ISG1` handshake nonces (P0-3 ChaCha8 fix).
    let tkt_a = ClusterPlacementTicket::issue(
        &cluster_secret,
        2701,
        NodeId(1),
        5001,
        GameArchetype::OpenWorldGatewayShard,
        1,
        1_000,
        60_000,
    );
    let tkt_b = ClusterPlacementTicket::issue(
        &cluster_secret,
        2701,
        NodeId(1),
        5001,
        GameArchetype::OpenWorldGatewayShard,
        1,
        1_000,
        60_000,
    );
    assert_ne!(
        &tkt_a.signature[0..16],
        &tkt_b.signature[0..16],
        "same-millisecond tickets must produce distinct 16B handshake nonces"
    );

    let guard = Arc::new(ServerGuardConfig::new(master_key, build_salt));
    let mut cfg = MultiRoomEdgeConfig::loopback_2c_5m(NodeId(1), cluster_secret);
    cfg.tick_interval_ms = 20;
    cfg.guard_config = Some(Arc::clone(&guard));
    let node = MultiRoomEdgeServer::start(cfg).await.unwrap();

    node.register_pack_toml("m701.toml", OPEN_WORLD_MAP_701_TOML)
        .unwrap();
    let manifest = GamePackManifest::parse_toml(OPEN_WORLD_MAP_701_TOML).unwrap();
    let map_hash = manifest.map_hash();
    node.install_gateway_lease(
        WorkloadLeaseWire {
            lease_id: 2701,
            target_node_id: 1,
            archetype_code: GameArchetype::OpenWorldGatewayShard.to_code(),
            expected_players: 32,
            cpu_millicores: 200,
            egress_kbps: 1_000,
            memory_mib: 32,
            migratable: true,
            lease_epoch: 1,
        },
        Some("wave1_map_701"),
        0,
    )
    .unwrap();

    let live_tkt = ClusterPlacementTicket::issue(
        &cluster_secret,
        2701,
        NodeId(1),
        5001,
        GameArchetype::OpenWorldGatewayShard,
        1,
        node.now_ms(),
        60_000,
    );
    let tw = live_tkt.to_wire();
    let wire_hello = tw.encode();
    let hs_nonce: [u8; 16] = tw.signature[0..16].try_into().unwrap();
    let base_keys = guard.derive_cluster_base_keys(5001);
    let mut cipher = WireCipher::new_client(base_keys.derive_subsession(&hs_nonce));

    // 2. Legitimate player connects and receives ISG1 Welcome + Owner state.
    let mut ws_live = dial_ws(node.ws_endpoint()).await;
    ws_live
        .send(Message::Binary(wire_hello.to_vec().into()))
        .await
        .unwrap();

    let mut bc = BattleClient::new(manifest.build_map_asset().unwrap());
    let mut now_us = 20_000u64;
    for _ in 0..10 {
        let Message::Binary(frame) = timeout(Duration::from_secs(2), ws_live.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        else {
            continue;
        };
        let opened = cipher.open(&frame).unwrap();
        now_us += 20_000;
        let (_, maybe_iack) = bc.receive_coalesced(&opened.payload, now_us).unwrap();
        if let Some(iack) = maybe_iack {
            let w = client_witness(&bc, &map_hash);
            ws_live
                .send(Message::Binary(cipher.seal(&iack, w).unwrap().into()))
                .await
                .unwrap();
        }
        if bc.owner().is_some() && bc.movement().authority().is_some() {
            break;
        }
    }
    assert!(bc.owner().is_some(), "live player must attach cleanly");

    // 3. Attacker opens a second TCP/WS connection and replays the exact 83-byte `ClientTicketHelloWire`.
    let mut ws_attacker = dial_ws(node.ws_endpoint()).await;
    ws_attacker
        .send(Message::Binary(wire_hello.to_vec().into()))
        .await
        .unwrap();
    let attacker_next = timeout(Duration::from_secs(1), ws_attacker.next())
        .await
        .unwrap();
    assert!(
        matches!(
            attacker_next,
            None | Some(Ok(Message::Close(_))) | Some(Err(_))
        ),
        "replayed 83B ClientTicketHelloWire must be rejected immediately, got: {attacker_next:?}"
    );

    // 4. Verify the legitimate player (`ws_live`) was NEVER kicked by the replay!
    let w = client_witness(&bc, &map_hash);
    let app_cmd = bc.application_command(1, 1, 0).unwrap();
    bc.commit_application(&app_cmd).unwrap();
    ws_live
        .send(Message::Binary(cipher.seal(&app_cmd, w).unwrap().into()))
        .await
        .unwrap();

    let mut still_receiving = false;
    for _ in 0..8 {
        if let Ok(Some(Ok(Message::Binary(frame)))) =
            timeout(Duration::from_millis(250), ws_live.next()).await
        {
            let opened = cipher.open(&frame).unwrap();
            now_us += 20_000;
            let _ = bc.receive_coalesced(&opened.payload, now_us).unwrap();
            still_receiving = true;
            break;
        }
    }
    assert!(
        still_receiving,
        "live player's WebSocket session must stay active after attacker's 83B ticket replay"
    );

    node.shutdown().await;
}

#[tokio::test]
async fn active_map_cutover_retires_source_shard_entity_at_0s_preventing_dual_live_character() {
    let cluster_secret = [0x66u8; 32];
    let master_key = [0xB7u8; 32];
    let build_salt = [0x2Eu8; 16];
    let guard = Arc::new(ServerGuardConfig::new(master_key, build_salt));

    let mut cfg = MultiRoomEdgeConfig::loopback_2c_5m(NodeId(1), cluster_secret);
    cfg.tick_interval_ms = 20;
    cfg.guard_config = Some(Arc::clone(&guard));
    let node = MultiRoomEdgeServer::start(cfg).await.unwrap();

    node.register_pack_toml("m701.toml", OPEN_WORLD_MAP_701_TOML)
        .unwrap();
    node.register_pack_toml("m702.toml", OPEN_WORLD_MAP_702_TOML)
        .unwrap();
    let manifest_701 = GamePackManifest::parse_toml(OPEN_WORLD_MAP_701_TOML).unwrap();
    let manifest_702 = GamePackManifest::parse_toml(OPEN_WORLD_MAP_702_TOML).unwrap();
    let hash_701 = manifest_701.map_hash();

    // Gateway lease `2701` backed by Map 701, plus mounted destination shard Map 702 + gateway lease `8802`.
    node.install_gateway_lease(
        WorkloadLeaseWire {
            lease_id: 2701,
            target_node_id: 1,
            archetype_code: GameArchetype::OpenWorldGatewayShard.to_code(),
            expected_players: 32,
            cpu_millicores: 200,
            egress_kbps: 1_000,
            memory_mib: 32,
            migratable: true,
            lease_epoch: 1,
        },
        Some("wave1_map_701"),
        0,
    )
    .unwrap();
    node.install_gateway_lease(
        WorkloadLeaseWire {
            lease_id: 8802,
            target_node_id: 1,
            archetype_code: GameArchetype::OpenWorldGatewayShard.to_code(),
            expected_players: 32,
            cpu_millicores: 200,
            egress_kbps: 1_000,
            memory_mib: 32,
            migratable: true,
            lease_epoch: 1,
        },
        None,
        0,
    )
    .unwrap();
    node.mount_open_world_pack_shard(
        HostedWorldMapShard {
            map_id: MapId(702),
            channel_id: ChannelId::PRIMARY,
            map_epoch: 1,
            demand: WorkloadDemand {
                archetype: GameArchetype::OpenWorldGatewayShard,
                expected_players: 32,
                cpu_millicores: 200,
                egress_kbps: 1_000,
                ingress_kbps: 100,
                memory_mib: 32,
                migratable: false,
            },
        },
        "wave1_map_702",
    )
    .unwrap();

    // Connect traveler (`6001`) and observer (`6002`) onto Map 701 (`lease_id = 2701`).
    let connect_on_701 = |acc_id: u64| {
        let ws_url = node.ws_endpoint().to_owned();
        let now_ms = node.now_ms();
        let map_asset = manifest_701.build_map_asset().unwrap();
        let base = guard.derive_cluster_base_keys(acc_id);
        async move {
            let tkt = ClusterPlacementTicket::issue(
                &cluster_secret,
                2701,
                NodeId(1),
                acc_id,
                GameArchetype::OpenWorldGatewayShard,
                1,
                now_ms,
                60_000,
            );
            let tw = tkt.to_wire();
            let hs_nonce: [u8; 16] = tw.signature[0..16].try_into().unwrap();
            let mut cipher = WireCipher::new_client(base.derive_subsession(&hs_nonce));
            let mut ws = dial_ws(&ws_url).await;
            ws.send(Message::Binary(tw.encode().to_vec().into()))
                .await
                .unwrap();
            let mut bc = BattleClient::new(map_asset);
            let mut now_us = 20_000u64;
            for _ in 0..12 {
                let Message::Binary(frame) = timeout(Duration::from_secs(2), ws.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap()
                else {
                    continue;
                };
                let opened = cipher.open(&frame).unwrap();
                now_us += 20_000;
                let (_, maybe_iack) = bc.receive_coalesced(&opened.payload, now_us).unwrap();
                if let Some(iack) = maybe_iack {
                    let w = client_witness(&bc, &hash_701);
                    ws.send(Message::Binary(cipher.seal(&iack, w).unwrap().into()))
                        .await
                        .unwrap();
                }
                if bc.owner().is_some() && bc.movement().authority().is_some() {
                    break;
                }
            }
            (ws, bc, base, cipher, now_us)
        }
    };

    let (mut ws_traveler, mut bc_traveler, base_traveler, mut cipher_traveler, mut traveler_us) =
        connect_on_701(6001).await;
    let (mut ws_observer, mut bc_observer, _, mut cipher_observer, mut observer_us) =
        connect_on_701(6002).await;

    // Advance observer until it sees both live players (`vitals().len() >= 2`) on Map 701.
    for _ in 0..12 {
        if bc_observer.vitals().len() >= 2 {
            break;
        }
        if let Ok(Some(Ok(Message::Binary(frame)))) =
            timeout(Duration::from_millis(200), ws_observer.next()).await
        {
            let opened = cipher_observer.open(&frame).unwrap();
            observer_us += 20_000;
            let (_, maybe_iack) = bc_observer
                .receive_coalesced(&opened.payload, observer_us)
                .unwrap();
            if let Some(iack) = maybe_iack {
                let w = client_witness(&bc_observer, &hash_701);
                ws_observer
                    .send(Message::Binary(
                        cipher_observer.seal(&iack, w).unwrap().into(),
                    ))
                    .await
                    .unwrap();
            }
        }
    }
    assert!(
        bc_observer.vitals().len() >= 2,
        "observer on Map 701 must see traveler before map cutover"
    );

    // Trigger active map cutover for traveler (`6001`) from Map 701 -> Map 702!
    let route_702 = MapEntryRoute {
        map_id: MapId(702),
        channel_id: ChannelId::PRIMARY,
        map_epoch: 1,
        authority_node: NodeId(1),
        ingress_gateway_node: NodeId(1),
        ws_endpoint: node.ws_endpoint().to_owned(),
        via_vpc_overflow_relay: false,
    };
    node.push_map_cutover_redirect(6001, 8802, &route_702, node.now_ms(), 15_000)
        .unwrap();

    // Traveler must still receive the ISG1-encrypted `MapCutoverRedirectWire` cleanly!
    let mut handover_opt = None;
    for _ in 0..10 {
        let Some(Ok(Message::Binary(frame))) =
            timeout(Duration::from_secs(2), ws_traveler.next()).await.unwrap()
        else {
            break;
        };
        let opened = cipher_traveler.open(&frame).unwrap();
        traveler_us += 20_000;
        let (ups, _) = bc_traveler
            .receive_coalesced(&opened.payload, traveler_us)
            .unwrap();
        if ups
            .iter()
            .any(|u| matches!(u, Update::Redirect(RedirectNotice::MapCutover(_))))
        {
            handover_opt = bc_traveler.prepare_seamless_handover().unwrap();
            break;
        }
    }
    let handover = handover_opt.expect("traveler must receive ISG1 MapCutoverRedirectWire");

    // Resume traveler onto Map 702 (`target_lease_id = 8802`).
    let resume_wire = handover.build_resume_hello(6001, 8802);
    let hs_nonce2: [u8; 16] = resume_wire.resume_ticket_mac[0..16].try_into().unwrap();
    let mut cipher_702 = WireCipher::new_client(base_traveler.derive_subsession(&hs_nonce2));
    let mut ws_702 = dial_ws(handover.ws_endpoint()).await;
    ws_702
        .send(Message::Binary(resume_wire.encode().to_vec().into()))
        .await
        .unwrap();

    let mut bc_702 = BattleClient::new(manifest_702.build_map_asset().unwrap());
    let mut us_702 = 20_000u64;
    for _ in 0..10 {
        let Message::Binary(frame) = timeout(Duration::from_secs(2), ws_702.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        else {
            continue;
        };
        let opened = cipher_702.open(&frame).unwrap();
        us_702 += 20_000;
        let _ = bc_702.receive_coalesced(&opened.payload, us_702).unwrap();
        if bc_702.owner().is_some() {
            break;
        }
    }
    assert!(
        bc_702.owner().is_some(),
        "traveler must spawn on destination Map 702"
    );

    // Decision #3 verification: on source Map 701, traveler's entity MUST be retired at 0s
    // (NOT held alive for the 60s `reconnect_grace`), so observer sees only itself (`1` entity in `vitals()`)!
    for _ in 0..15 {
        if bc_observer.vitals().len() == 1 {
            break;
        }
        if let Ok(Some(Ok(Message::Binary(frame)))) =
            timeout(Duration::from_millis(200), ws_observer.next()).await
        {
            let opened = cipher_observer.open(&frame).unwrap();
            observer_us += 20_000;
            let (_, maybe_iack) = bc_observer
                .receive_coalesced(&opened.payload, observer_us)
                .unwrap();
            if let Some(iack) = maybe_iack {
                let w = client_witness(&bc_observer, &hash_701);
                ws_observer
                    .send(Message::Binary(
                        cipher_observer.seal(&iack, w).unwrap().into(),
                    ))
                    .await
                    .unwrap();
            }
        }
    }
    assert_eq!(
        bc_observer.vitals().len(),
        1,
        "source shard Map 701 must immediately retire cutover player's entity at 0s (no 60s dual-live ghost)"
    );

    node.shutdown().await;
}

struct RecordAccountsApp {
    seen_accounts: Arc<Mutex<BTreeSet<u64>>>,
    total_commands: Arc<AtomicUsize>,
}

impl BattleApplication for RecordAccountsApp {
    fn can_spawn(&self, _: usize) -> bool {
        true
    }
    fn born(&mut self, _: &[EntityId]) -> Result<(), String> {
        Ok(())
    }
    fn joined(&mut self, _: u64, _: EntityId) -> Result<(), String> {
        Ok(())
    }
    fn command(
        &mut self,
        _: &mut BattleRuntime,
        token: ControlToken,
        cmd: AppCommand,
    ) -> Result<AppReply, String> {
        self.seen_accounts.lock().unwrap().insert(token.id);
        self.total_commands.fetch_add(1, Ordering::Relaxed);
        AppReply::new(cmd, 0, &[token.id as u32]).map_err(str::to_string)
    }
    fn observe(&mut self, _: &BattleRuntime) -> Result<(), String> {
        Ok(())
    }
    fn projections(&self) -> &[OwnerProjection] {
        &[]
    }
}

#[test]
fn per_peer_bounded_inbox_prevents_single_peer_flood_from_starving_other_peers_in_one_tick() {
    let n = |v| NonZeroU32::new(v).unwrap();
    let map = CollisionMap::new(GridPosition::default(), n(64), n(64), n(128)).unwrap();
    let movement = MovementRuntime::new(map, MovementConfig::default()).unwrap();
    let runtime = BattleRuntime::new(
        movement,
        64,
        CadenceGrace {
            maximum: 80,
            divisor: n(10),
        },
        ChasePolicy::default(),
    )
    .unwrap();
    let epoch = 1u64;

    let seen_accounts = Arc::new(Mutex::new(BTreeSet::new()));
    let total_commands = Arc::new(AtomicUsize::new(0));
    let app = Box::new(RecordAccountsApp {
        seen_accounts: Arc::clone(&seen_accounts),
        total_commands: Arc::clone(&total_commands),
    });

    let mut shard = BattleWorldShard::new(1, "fairness-test", runtime, app, 32, true).unwrap();
    assert_eq!(
        shard.view_half_extents(),
        (16_384, 12_288),
        "default shard view half extents must match 16384x12288 single-screen baseline"
    );

    let attack = TargetedAttack {
        skill: 0,
        timing_ms: CadenceTiming {
            cooldown: 200,
            recovery: None,
        },
        windup_ms: 50,
        range: 512,
        damage: n(10),
        require_sight: false,
    };

    let mut peer_senders = Vec::new();
    let mut out_rxs = Vec::new();
    for i in 0..20u64 {
        let acc = 1000 + i;
        let (out_tx, out_rx) = mpsc::channel(64);
        shard
            .attach_player(
                acc,
                ControlToken { id: acc, epoch: 1 },
                GridPosition {
                    x: 1024 + (i as i32) * 128,
                    y: 1024,
                },
                3200,
                n(100),
                attack,
                out_tx,
            )
            .unwrap();
        peer_senders.push((acc, shard.peer_inbound_sender(acc).unwrap()));
        out_rxs.push(out_rx);
    }

    // Peer #0 (`1000`) floods 100 packets BEFORE any other peer sends a packet!
    // Per-peer bounded channel (`64`) caps memory at 64, and `step_tick` drains at most 16 from peer #0.
    let mut accepted_flood = 0usize;
    for seq in 1..=100u64 {
        let frame = application::command(AppCommand {
            epoch,
            sequence: seq,
            kind: 1,
            argument: seq as u32,
        })
        .unwrap();
        if peer_senders[0].1.try_send(frame).is_ok() {
            accepted_flood += 1;
        }
    }
    assert_eq!(
        accepted_flood, 64,
        "per-peer inbound queue must enforce PER_PEER_INBOUND_QUEUE_CAP = 64"
    );

    // All 19 normal peers (`1001..=1019`) send 1 command AFTER peer #0's flood.
    for (acc, tx) in peer_senders.iter().skip(1) {
        let frame = application::command(AppCommand {
            epoch,
            sequence: 1,
            kind: 1,
            argument: *acc as u32,
        })
        .unwrap();
        tx.try_send(frame).unwrap();
    }

    // Step ONE single tick: under the old shared 256-slot channel, a 300-packet flood starved everyone else.
    // With per-peer bounded queues + 16 pkt/tick cap, peer #0 runs 16 commands and ALL 19 normal peers run in tick 1!
    shard.step_tick(1, 50, 256).unwrap();

    let seen = seen_accounts.lock().unwrap().clone();
    assert_eq!(
        seen.len(),
        20,
        "all 20 peers (flooding peer + 19 normal peers) must be served in a single tick, got: {seen:?}"
    );
    assert_eq!(
        total_commands.load(Ordering::Relaxed),
        16 + 19,
        "flooding peer must be capped at 16 packets/tick while all 19 normal peers execute their 1 packet"
    );
}

#[test]
fn witness_window_128_survives_100_tick_jitter_burst_and_owner_ack_timeout_is_reported() {
    let master_key = [0x91u8; 32];
    let build_salt = [0x47u8; 16];
    let map_hash = [0x55u8; 32];
    let (sig_tx, mut sig_rx) = mpsc::channel::<GuardSignal>(32);

    let mut cfg = ServerGuardConfig::new(master_key, build_salt);
    cfg.decoy_count = 0;
    cfg.enforce_witness = true;
    cfg.signal_tx = Some(sig_tx);
    let cfg = Arc::new(cfg);

    let account_id = 7701u64;
    let hs_nonce = [0x33u8; 16];
    let owner_entity = EntityId {
        index: 5,
        generation: 1,
    };

    let mut server_guard =
        SessionGuardContext::from_edge_handshake(Some(&cfg), account_id, &hs_nonce).unwrap();
    assert!(
        server_guard.requires_owner_ack(),
        "enforce_witness session must require initial Owner IACK until first Owner state is acknowledged"
    );

    // Verify `emit_owner_ack_timeout` emits `WitnessMismatch` while `requires_owner_ack()` is still true.
    server_guard.emit_owner_ack_timeout(5_500);
    let sig = sig_rx
        .try_recv()
        .expect("un-ACKed session timeout must emit GuardSignal");
    assert_eq!(sig.kind, GuardSignalKind::WitnessMismatch);

    let sub_keys = cfg.derive_edge_connection_keys(account_id, &hs_nonce);
    let mut client_cipher = WireCipher::new_client(sub_keys);

    let raw_welcome = battle::welcome(&BattleWelcome {
        epoch: 1,
        actor: account_id,
        instance: 1,
        map: map_hash,
        stream: 100,
        owner: owner_entity,
        targets: Vec::new(),
    })
    .unwrap();
    let sealed_welcome = server_guard
        .prepare_welcome(
            1,
            map_hash,
            GridPosition { x: 512, y: 512 },
            raw_welcome,
            1_000,
        )
        .unwrap();
    let _ = client_cipher.open(&sealed_welcome).unwrap();

    // Mark Owner state acknowledged, then record 100 consecutive authoritative `Owner` witnesses
    // (exceeding the old 64-entry ring!) and capture tick #10's witness (~90 ticks old).
    server_guard.mark_owner_acknowledged();
    assert!(!server_guard.requires_owner_ack());

    let mut witness_at_10 = 0u32;
    let mut inner = vec![0u8; 72];
    inner[..5].copy_from_slice(b"NM04\x81");

    for tick in 1..=100u64 {
        let pos = GridPosition {
            x: 512 + (tick as i32) * 4,
            y: 512,
        };
        let raw_owner = battle::owner(
            BattleOwner {
                retired: 0,
                received: 0,
                intent: 0,
                target: None,
                phase: BattlePhase::Idle,
            },
            &inner,
        )
        .unwrap();
        let sealed = server_guard
            .prepare_owner(tick, pos, 0, tick as u32, raw_owner)
            .unwrap();
        let _opened = client_cipher.open(&sealed).unwrap();
        if tick == 10 {
            witness_at_10 = compute_authority_witness(&map_hash, 1, tick, pos, 0, tick as u32);
        }
    }
    assert_ne!(witness_at_10, 0);

    // Client recovers from a 90-tick downstream lag spike and sends an Application command with `witness_at_10`.
    let cmd_plain = application::command(AppCommand {
        epoch: 1,
        sequence: 1,
        kind: 2,
        argument: 42,
    })
    .unwrap();
    let cmd_sealed = client_cipher.seal(&cmd_plain, witness_at_10).unwrap();
    let outcome = server_guard.open_inbound(&cmd_sealed, 2_000).unwrap();
    match outcome {
        InboundFrameOutcome::Forward(unsealed) => assert_eq!(unsealed, cmd_plain),
        InboundFrameOutcome::DroppedDecoyTrap => panic!("unexpected decoy trap"),
    }

    // Zero WitnessMismatch signals emitted for the 90-tick-old witness!
    assert!(
        sig_rx.try_recv().is_err(),
        "90-tick lag spike within 128-capacity WitnessWindow must emit zero WitnessMismatch signals"
    );
}
