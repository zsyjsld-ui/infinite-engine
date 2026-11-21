use std::{
    fs,
    num::NonZeroU32,
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use futures_util::{SinkExt, StreamExt};
use infinite_client::battle::{BattleClient, Update};
use infinite_core::{
    AiSenses, CadenceTiming, CollisionMap, ComponentScope, EntityId, GridPosition,
    MotionLodPolicy, SpawnBudget, SpawnTemplate,
};
use infinite_guard::{GuardSignal, SessionKeyMaterial, WireCipher};
use infinite_protocol::{asset::MapAsset, battle};
use infinite_runtime::{
    BattleInput, BattleRuntime, ControlToken, Input, NpcGroupProfile, TargetedAttack,
};
use infinite_server::{
    battle_application::{BattleApplication, OwnerProjection},
    guard_session::ServerGuardConfig,
    service::{Account, Options},
    world_host::{WorldHostConfig, run_secured_world_host},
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

struct BandwidthV2App {
    npc_spawn: GridPosition,
}

impl BattleApplication for BandwidthV2App {
    fn manages_population(&self) -> bool {
        true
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

    fn initialize(&mut self, runtime: &mut BattleRuntime) -> Result<(), String> {
        let n = |v| NonZeroU32::new(v).unwrap();
        runtime
            .resize_npc_population(1)
            .map_err(|e| format!("{e:?}"))?;
        let npc_token = ControlToken { id: 90_001, epoch: 1 };
        let npc_attack = TargetedAttack {
            skill: 0,
            timing_ms: CadenceTiming {
                cooldown: 1200,
                recovery: None,
            },
            windup_ms: 0,
            range: 384,
            damage: n(5),
            require_sight: false,
        };
        let mut spawned = Vec::new();
        runtime
            .spawn_npc_group_with_targets(
                101,
                None,
                NpcGroupProfile {
                    life: SpawnTemplate {
                        maximum_health: n(120),
                        corpse_ticks: 40,
                        respawn_ticks: 80,
                        ai: None,
                    },
                    senses: AiSenses {
                        aggro_radius: 1024,
                        leash_radius: 4096,
                        bonus_radius: 2048,
                        attack_range: 384,
                        attack_break_range: 512,
                    },
                    attack: npc_attack,
                    speed: 0,
                },
                &[npc_token],
                &[self.npc_spawn],
                &mut SpawnBudget::new(8, 1).unwrap(),
                &mut spawned,
                0,
                0,
            )
            .map_err(|e| format!("{e:?}"))?;
        runtime
            .enable_components(npc_token, ComponentScope::Nearby)
            .map_err(|e| format!("{e:?}"))?;
        Ok(())
    }

    fn admit_session(
        &mut self,
        _runtime: &mut BattleRuntime,
        _account: u64,
        _token: ControlToken,
        _entity: EntityId,
    ) -> Result<bool, String> {
        Ok(true)
    }

    fn observe(&mut self, _: &BattleRuntime) -> Result<(), String> {
        Ok(())
    }

    fn projections(&self) -> &[OwnerProjection] {
        &[]
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.local/g9-bw2-test-tmp");
    fs::create_dir_all(&base).unwrap();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = base.join(format!("{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

async fn connect_ws(
    port: u16,
    origin: &str,
) -> tokio_tungstenite::WebSocketStream<TcpStream> {
    let req = Request::builder()
        .method("GET")
        .uri(format!("ws://127.0.0.1:{port}/ws"))
        .header("Host", format!("127.0.0.1:{port}"))
        .header("Origin", origin)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", generate_key())
        .body(())
        .unwrap();
    let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let (ws, _) = client_async(req, tcp).await.unwrap();
    ws
}

#[tokio::test]
async fn bandwidth_v2_secured_world_host_coalesces_itb1_is_v3_and_iack_over_live_ws() {
    let dir = temp_dir("bw2-live-ws");
    let ready_path = dir.join("ready.json");
    let stop_path = dir.join("stop.flag");
    let metrics_path = dir.join("metrics.json");

    let n = |v| NonZeroU32::new(v).unwrap();
    let make_map = || MapAsset {
        map: CollisionMap::new(GridPosition::default(), n(64), n(64), n(256)).unwrap(),
        hash: [0x99; 32],
    };

    let acc1 = Account {
        id: 1,
        secret: [0x11; 32],
        position: GridPosition { x: 4096, y: 4096 },
        speed: 3200,
    };
    let acc2 = Account {
        id: 2,
        secret: [0x22; 32],
        position: GridPosition { x: 4352, y: 4096 },
        speed: 3200,
    };
    let origin = "http://127.0.0.1:59999".to_string();
    let options = Options {
        map: make_map(),
        accounts: vec![acc1.clone(), acc2.clone()],
        origin: origin.clone(),
        port: 0,
        instance: 900,
        ready: ready_path.clone(),
        stop: stop_path.clone(),
        metrics: metrics_path.clone(),
    };
    let mut config = WorldHostConfig::new(options);
    config.enable_bandwidth_v2(Some(MotionLodPolicy::default()));

    let master_key = [0x6B; 32];
    let build_salt = [0xA7; 16];
    let (sig_tx, mut sig_rx) = mpsc::channel::<GuardSignal>(64);
    let mut guard_cfg = ServerGuardConfig::new(master_key, build_salt);
    guard_cfg.signal_tx = Some(sig_tx);

    let app = Box::new(BandwidthV2App {
        npc_spawn: GridPosition { x: 4608, y: 4096 },
    });
    let server_task = tokio::spawn(async move {
        run_secured_world_host(config, guard_cfg, app).await
    });

    for _ in 0..40 {
        if ready_path.exists() {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    let ready_txt = fs::read_to_string(&ready_path).expect("ready.json");
    let port: u16 = ready_txt
        .split("\"port\":")
        .nth(1)
        .unwrap()
        .split(',')
        .next()
        .unwrap()
        .parse()
        .unwrap();

    // Connect BOTH Player 1 and Player 2 with ISG1 + OrderPreservingScrambler + receive_coalesced + IACK!
    let mut cipher1 = WireCipher::new_client(SessionKeyMaterial::derive(
        &master_key,
        build_salt,
        acc1.id,
        1,
        &acc1.secret[0..16].try_into().unwrap(),
    ));
    let mut cipher2 = WireCipher::new_client(SessionKeyMaterial::derive(
        &master_key,
        build_salt,
        acc2.id,
        1,
        &acc2.secret[0..16].try_into().unwrap(),
    ));
    let mut client1 = BattleClient::new(make_map());
    let mut client2 = BattleClient::new(make_map());
    let mut ws1 = connect_ws(port, &origin).await;
    let mut ws2 = connect_ws(port, &origin).await;

    ws1.send(Message::Binary(
        cipher1.seal(&battle::hello(acc1.secret), 0).unwrap().into(),
    ))
    .await
    .unwrap();
    ws2.send(Message::Binary(
        cipher2.seal(&battle::hello(acc2.secret), 0).unwrap().into(),
    ))
    .await
    .unwrap();

    let mut observed_itb_bundle = false;
    let mut observed_is_v3_frame = false;
    let mut observed_compact_owner = false;
    let mut sent_iack_frames = 0usize;

    // Pump initial handshake & movement/combat across both clients!
    for step in 1..60u64 {
        let now_us = step * 50_000;
        for (ws, cipher, client) in [
            (&mut ws1, &mut cipher1, &mut client1),
            (&mut ws2, &mut cipher2, &mut client2),
        ] {
            while let Ok(Some(Ok(Message::Binary(wire)))) =
                timeout(Duration::from_millis(15), ws.next()).await
            {
                let opened = cipher.open(&wire).unwrap();
                if infinite_protocol::bundle::is_coalesced_bundle(&opened.payload) {
                    observed_itb_bundle = true;
                }
                infinite_protocol::bundle::visit_coalesced_subframes::<
                    infinite_protocol::bundle::BundleError,
                    _,
                >(&opened.payload, |sub| {
                    if sub.starts_with(b"IS\x03") {
                        observed_is_v3_frame = true;
                    }
                    if sub.starts_with(b"NB01\x83") {
                        observed_compact_owner = true;
                    }
                    Ok(())
                })
                .unwrap();

                let (_updates, maybe_iack) = client.receive_coalesced(&opened.payload, now_us).unwrap();
                if let Some(iack) = maybe_iack {
                    assert!(iack.starts_with(b"IACK"));
                    let w = client.movement().simulation_witness();
                    ws.send(Message::Binary(cipher.seal(&iack, w).unwrap().into()))
                        .await
                        .unwrap();
                    sent_iack_frames += 1;
                }
            }
        }

        // At step 10, Player 2 walks east and Player 1 attacks the NPC!
        if step == 10 && client2.movement().can_send() {
            let mv = client2
                .command(
                    1,
                    BattleInput::Move(Input::Goal(GridPosition { x: 5120, y: 4352 })),
                )
                .unwrap();
            client2.commit(&mv, now_us).unwrap();
            let w2 = client2.movement().simulation_witness();
            ws2.send(Message::Binary(cipher2.seal(&mv, w2).unwrap().into()))
                .await
                .unwrap();
        }
        if step == 12 && client1.movement().can_send() && !client1.targets().is_empty() {
            let npc = client1.targets()[0];
            let atk = client1.command(1, BattleInput::Attack(npc)).unwrap();
            client1.commit(&atk, now_us).unwrap();
            let w1 = client1.movement().simulation_witness();
            ws1.send(Message::Binary(cipher1.seal(&atk, w1).unwrap().into()))
                .await
                .unwrap();
        }
        sleep(Duration::from_millis(20)).await;
        if observed_itb_bundle
            && observed_is_v3_frame
            && observed_compact_owner
            && sent_iack_frames >= 4
            && client1.vitals().iter().any(|v| v.health.is_some_and(|h| h.current < 120))
        {
            break;
        }
    }

    assert!(observed_is_v3_frame, "server must emit IS\\x03 compact motion frames");
    assert!(observed_compact_owner, "server must emit NB01\\x83 + NM04\\x85 compact owner frames");
    assert!(observed_itb_bundle, "server must coalesce/compress stream frames into ITB2 bundles");
    assert!(sent_iack_frames >= 4, "clients must acknowledge via consolidated IACK frames");
    assert!(
        client1
            .vitals()
            .iter()
            .any(|v| v.health.is_some_and(|h| h.current < 120)),
        "combat damage must replicate cleanly under Bandwidth 2.0"
    );

    // Verify zero anti-cheat violation signals!
    while let Ok(sig) = sig_rx.try_recv() {
        assert!(
            matches!(sig.kind, infinite_guard::GuardSignalKind::CausalReactionMs(_)),
            "unexpected guard signal: {:?}",
            sig.kind
        );
    }

    let _ = ws1.close(None).await;
    let _ = ws2.close(None).await;
    fs::write(&stop_path, b"stop").unwrap();
    server_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(&dir);
    let _ = Update::Rejected {
        sequence: 0,
        reason: 0,
    };
}
