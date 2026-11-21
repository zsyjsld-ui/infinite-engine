use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use infinite_client::{
    battle::{BattleClient, Update},
    replica::Receipt,
};
use infinite_cluster::{
    ClusterPlacementTicket, GameArchetype, GamePackManifest, NodeId,
};
use infinite_protocol::cluster::WorkloadLeaseWire;
use infinite_runtime::{BattleInput, Input};
use infinite_server::multi_room_daemon::{MultiRoomEdgeConfig, MultiRoomEdgeServer};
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

const SYNC_TD_TOML: &str = r#"
[pack]
id = "sync_td_g16"
title = "动态迷宫同步验证包"
version = "1.0.0"
archetype = "maze_td"
cross_realm_mode = "fair_template"
min_players = 1
max_players = 8

[map]
width = 24
height = 20
cell_size = 128
rpg_swarm_nav = true
player_spawns = [[3, 8], [4, 8], [3, 9], [4, 9]]
shared_goals = [[20, 8]]

[rules]
vip_core_hp = 2000
vip_core_cell = [20, 8]
starting_gold = 600
allow_dynamic_maze_towers = true
tower_footprint = 2

[[lanes]]
name = "main"
spawn_cell = [1, 8]
waypoints = [[20, 8]]

[[waves]]
wave = 1
count = 4
spawn_interval_ticks = 10
prep_ticks = 100
hp = 500
speed = 1600
attack = 10
bounty_gold = 20

[[towers]]
id = 1
name = "阻挡紫晶塔"
cost_gold = 100
range_units = 1024
cooldown_ms = 500
damage = 30
priority = "closest"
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

async fn connect_player(
    ws_url: &str,
    secret: &[u8; 32],
    lease_id: u64,
    account_id: u64,
    manifest: &GamePackManifest,
) -> (tokio_tungstenite::WebSocketStream<TcpStream>, BattleClient, u64) {
    let tkt = ClusterPlacementTicket::issue(
        secret,
        lease_id,
        NodeId(1),
        account_id,
        GameArchetype::MazeTowerDefense,
        1,
        0,
        60_000,
    );
    let mut ws = dial_ws(ws_url).await;
    ws.send(Message::Binary(tkt.to_wire().encode().to_vec().into()))
        .await
        .unwrap();
    let mut bc = BattleClient::new(manifest.build_map_asset().unwrap());
    let mut now_us = 10_000u64;
    let Message::Binary(w) = timeout(Duration::from_secs(2), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    else {
        panic!("expected Welcome");
    };
    assert!(matches!(
        bc.receive(&w, now_us).unwrap(),
        Update::Movement(Receipt::Welcome)
    ));
    while bc.movement().authority().is_none() {
        let Message::Binary(pkt) = timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        else {
            continue;
        };
        now_us += 20_000;
        let (_ups, maybe_iack) = bc.receive_coalesced(&pkt, now_us).unwrap();
        if let Some(iack) = maybe_iack {
            ws.send(Message::Binary(iack.into())).await.unwrap();
        }
    }
    (ws, bc, now_us)
}

#[tokio::test]
async fn dynamic_2x2_tower_syncs_im_v1_to_live_and_late_clients_with_zero_prediction_clipping() {
    let secret = [0x61; 32];
    let mut cfg = MultiRoomEdgeConfig::loopback_2c_5m(NodeId(1), secret);
    cfg.tick_interval_ms = 20;
    let server = MultiRoomEdgeServer::start(cfg).await.unwrap();
    server.register_pack_toml("sync_td.toml", SYNC_TD_TOML).unwrap();

    let manifest = GamePackManifest::parse_toml(SYNC_TD_TOML).unwrap();
    let demand = manifest.derive_workload_demand(true);

    // Room 1 (`lease_id = 3001`) and pristine Room 2 (`lease_id = 3002`) on the same `.toml` pack:
    for lid in [3001u64, 3002u64] {
        server
            .install_pack_room_lease(
                WorkloadLeaseWire {
                    lease_id: lid,
                    target_node_id: 1,
                    archetype_code: demand.archetype.to_code(),
                    expected_players: 8,
                    cpu_millicores: demand.cpu_millicores,
                    egress_kbps: demand.egress_kbps,
                    memory_mib: demand.memory_mib,
                    migratable: false,
                    lease_epoch: 1,
                },
                "sync_td_g16",
                0,
            )
            .unwrap();
    }

    let (mut ws1, mut bc1, mut now1) =
        connect_player(server.ws_endpoint(), &secret, 3001, 101, &manifest).await;
    let (mut ws2, mut bc2, mut now2) =
        connect_player(server.ws_endpoint(), &secret, 3001, 102, &manifest).await;

    assert_eq!(bc2.movement().is_map_cell_blocked(10, 8), Some(false));

    // Player 2 starts walking east from `(4, 8)` -> `(18, 8)` (straight through `(10, 8)`)!
    let goal_pos = manifest.cell_center(18, 8);
    let move_cmd = bc2
        .command(1, BattleInput::Move(Input::RouteGoal(goal_pos)))
        .unwrap();
    ws2.send(Message::Binary(move_cmd.clone().into()))
        .await
        .unwrap();
    bc2.commit(&move_cmd, now2).unwrap();

    // Player 1 builds TWO 2x2 towers at `(10, 8)` and `(14, 10)`!
    let pack_tower_arg = |tid: u16, cx: u8, cy: u8| -> u32 {
        (u32::from(tid) << 16) | (u32::from(cx) << 8) | u32::from(cy)
    };
    for (seq, cx, cy) in [(1u64, 10u8, 8u8), (2u64, 14u8, 10u8)] {
        let app_cmd = bc1
            .application_command(seq, 100, pack_tower_arg(1, cx, cy))
            .unwrap();
        ws1.send(Message::Binary(app_cmd.clone().into()))
            .await
            .unwrap();
        bc1.commit_application(&app_cmd).unwrap();
        loop {
            let Message::Binary(pkt) = timeout(Duration::from_secs(2), ws1.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
            else {
                continue;
            };
            now1 += 20_000;
            let (ups, maybe_iack) = bc1.receive_coalesced(&pkt, now1).unwrap();
            if let Some(iack) = maybe_iack {
                let _ = ws1.send(Message::Binary(iack.into())).await;
            }
            if ups
                .iter()
                .any(|u| matches!(u, Update::Application { duplicate: false, .. }))
            {
                break;
            }
        }
    }

    // Pump Player 2's client & sample local prediction every 20ms: verify `Update::MapDelta` arrives
    // AND predicted presentation position NEVER enters the blocked `2x2` tower `[1280..1536, 1024..1280]`!
    let mut p2_saw_map_delta = false;
    for _ in 0..20 {
        sleep(Duration::from_millis(20)).await;
        while let Ok(Some(Ok(Message::Binary(pkt)))) =
            timeout(Duration::from_millis(2), ws2.next()).await
        {
            now2 += 20_000;
            let (ups, maybe_iack) = bc2.receive_coalesced(&pkt, now2).unwrap();
            if let Some(iack) = maybe_iack {
                let _ = ws2.send(Message::Binary(iack.into())).await;
            }
            for u in ups {
                if matches!(u, Update::MapDelta(_)) {
                    p2_saw_map_delta = true;
                }
            }
        }
        now2 += 5_000;
        let sample = bc2.movement_mut().sample(now2).unwrap();
        if p2_saw_map_delta {
            let inside_tower_10_8 = sample.logical.x > 10 * 128 + 8
                && sample.logical.x < 12 * 128 - 8
                && sample.logical.y > 8 * 128 + 8
                && sample.logical.y < 10 * 128 - 8;
            assert!(
                !inside_tower_10_8,
                "predicted logical position {:?} must detour around synced 2x2 tower without clipping!",
                sample.logical
            );
        }
    }
    assert!(p2_saw_map_delta, "Player 2 must receive live IM\\x01 MapDelta");
    assert_eq!(bc2.movement().is_map_cell_blocked(10, 8), Some(true));
    assert_eq!(bc2.movement().is_map_cell_blocked(11, 9), Some(true));
    assert_eq!(bc2.movement().is_map_cell_blocked(14, 10), Some(true));

    // Scenario 2: Late-joining Player 3 connects AFTER the 2 towers (`8` cells) were already built!
    let (mut ws3, mut bc3, mut now3) =
        connect_player(server.ws_endpoint(), &secret, 3001, 103, &manifest).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while bc3.movement().is_map_cell_blocked(10, 8) != Some(true)
        && tokio::time::Instant::now() < deadline
    {
        if let Ok(Some(Ok(Message::Binary(pkt)))) =
            timeout(Duration::from_millis(30), ws3.next()).await
        {
            now3 += 20_000;
            let (_ups, maybe_iack) = bc3.receive_coalesced(&pkt, now3).unwrap();
            if let Some(iack) = maybe_iack {
                let _ = ws3.send(Message::Binary(iack.into())).await;
            }
        }
    }
    assert_eq!(
        bc3.movement().is_map_cell_blocked(10, 8),
        Some(true),
        "late-joining Player 3 must automatically receive coalesced catch-up IM\\x01 delta!"
    );
    assert_eq!(bc3.movement().is_map_cell_blocked(15, 11), Some(true));

    // Sell tower `(10, 8)` via `NA01` (`kind = 101`, `arg = (10 << 16) | 8`) -> verify Player 3 unblocks `(10, 8)`!
    let sell_cmd = bc1.application_command(3, 101, (10u32 << 16) | 8).unwrap();
    ws1.send(Message::Binary(sell_cmd.clone().into()))
        .await
        .unwrap();
    bc1.commit_application(&sell_cmd).unwrap();

    let sell_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while bc3.movement().is_map_cell_blocked(10, 8) != Some(false)
        && tokio::time::Instant::now() < sell_deadline
    {
        if let Ok(Some(Ok(Message::Binary(pkt)))) =
            timeout(Duration::from_millis(30), ws3.next()).await
        {
            now3 += 20_000;
            let (_ups, maybe_iack) = bc3.receive_coalesced(&pkt, now3).unwrap();
            if let Some(iack) = maybe_iack {
                let _ = ws3.send(Message::Binary(iack.into())).await;
            }
        }
    }
    assert_eq!(
        bc3.movement().is_map_cell_blocked(10, 8),
        Some(false),
        "selling tower must broadcast unblock IM\\x01 delta to all room peers"
    );

    // Scenario 3: Reuse `bc3` to switch into pristine Room 2 (`3002`, where `(14, 10)` was NEVER built) ->
    // `Welcome` must automatically restore pristine baseline (`is_map_cell_blocked(14, 10) == Some(false)`)!
    assert_eq!(bc3.movement().is_map_cell_blocked(14, 10), Some(true));
    let _ = ws3.close(None).await;
    bc3.disconnect().unwrap();

    let tkt_room2 = ClusterPlacementTicket::issue(
        &secret,
        3002,
        NodeId(1),
        103,
        GameArchetype::MazeTowerDefense,
        1,
        0,
        60_000,
    );
    let mut ws3_r2 = dial_ws(server.ws_endpoint()).await;
    ws3_r2
        .send(Message::Binary(tkt_room2.to_wire().encode().to_vec().into()))
        .await
        .unwrap();
    let Message::Binary(w_r2) = timeout(Duration::from_secs(2), ws3_r2.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    else {
        panic!("expected Room 2 Welcome");
    };
    now3 += 20_000;
    assert!(matches!(
        bc3.receive(&w_r2, now3).unwrap(),
        Update::Movement(Receipt::Welcome)
    ));
    assert_eq!(
        bc3.movement().is_map_cell_blocked(14, 10),
        Some(false),
        "entering a fresh room on the same BattleClient must reset dynamic obstacles to static baseline"
    );

    let _ = ws1.close(None).await;
    let _ = ws2.close(None).await;
    let _ = ws3_r2.close(None).await;
    server.shutdown().await;
}
