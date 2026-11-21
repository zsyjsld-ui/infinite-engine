use std::{
    fs,
    num::NonZeroU32,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use futures_util::{SinkExt, StreamExt};
use infinite_client::battle::{BattleClient, Update};
use infinite_core::{
    AiSenses, CadenceTiming, CollisionMap, ComponentFields, ComponentKind, ComponentScope,
    EntityId, GridPosition, SpawnBudget, SpawnTemplate,
};
use infinite_guard::{GuardSignal, SessionKeyMaterial, WireCipher};
use infinite_protocol::{
    application::{Command as AppCommand, Reply as AppReply},
    asset::MapAsset,
    battle,
};
use infinite_runtime::{
    AttackSkill, BattleInput, BattleRuntime, BattleSkill, ControlToken, NpcGroupProfile,
    TargetedAttack,
};
use infinite_server::{
    battle_application::{BattleApplication, OwnerProjection},
    guard_session::ServerGuardConfig,
    service::{Account, Options},
    world_host::{run_secured_world_host, WorldHostConfig},
};
use tokio::{
    net::TcpStream,
    sync::mpsc,
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    client_async,
    tungstenite::{
        handshake::client::{generate_key, Request},
        Message,
    },
};

struct CleanProductionApp {
    saved_spawn: GridPosition,
    npc_spawn: GridPosition,
    app_calls: Arc<AtomicU64>,
    projections: Vec<OwnerProjection>,
}

impl BattleApplication for CleanProductionApp {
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
            .map_err(|e| format!("resize_npc_population: {e:?}"))?;
        let npc_token = ControlToken { id: 90_001, epoch: 1 };
        let npc_attack = TargetedAttack {
            skill: 0,
            timing_ms: CadenceTiming {
                cooldown: 1500,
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
                        maximum_health: n(80),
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
            .map_err(|e| format!("spawn_npc_group: {e:?}"))?;
        runtime
            .enable_components(npc_token, ComponentScope::Nearby)
            .map_err(|e| format!("npc enable_components: {e:?}"))?;
        Ok(())
    }

    fn admit_session(
        &mut self,
        runtime: &mut BattleRuntime,
        _account: u64,
        token: ControlToken,
        entity: EntityId,
    ) -> Result<bool, String> {
        // Relocate player from static account.position to persistent saved coordinates,
        // and grant custom application skill ID 1 (without any legacy 1..=15 training clutter).
        runtime
            .relocate(token, self.saved_spawn)
            .map_err(|e| format!("relocate: {e:?}"))?;
        let custom_skill = AttackSkill {
            profile: TargetedAttack {
                skill: 1,
                timing_ms: CadenceTiming {
                    cooldown: 300,
                    recovery: None,
                },
                windup_ms: 50,
                range: 1024,
                damage: NonZeroU32::new(30).unwrap(),
                require_sight: false,
            },
            area: None,
            resource_cost: 5,
            physical: None,
        };
        runtime
            .grant_skill(token, BattleSkill::Attack(custom_skill))
            .map_err(|e| format!("grant_skill: {e:?}"))?;
        let fields = ComponentFields::from_words(&[777, 1]).map_err(|e| format!("{e:?}"))?;
        self.projections.clear();
        self.projections.push(OwnerProjection {
            entity,
            instance: 0,
            fields,
        });
        Ok(true)
    }

    fn command(
        &mut self,
        _runtime: &mut BattleRuntime,
        _token: ControlToken,
        command: AppCommand,
    ) -> Result<AppReply, String> {
        self.app_calls.fetch_add(1, Ordering::Relaxed);
        AppReply::new(command, 0, &[command.argument + 1000]).map_err(str::to_string)
    }

    fn observe(&mut self, _: &BattleRuntime) -> Result<(), String> {
        Ok(())
    }

    fn projections(&self) -> &[OwnerProjection] {
        &self.projections
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.local/g7-o3-test-tmp");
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
async fn secured_world_host_runs_clean_application_without_training_fixtures_and_anchors_relocated_witness() {
    let dir = temp_dir("world-host-o3");
    let ready_path = dir.join("ready.json");
    let stop_path = dir.join("stop.flag");
    let metrics_path = dir.join("metrics.json");

    let n = |v| NonZeroU32::new(v).unwrap();
    let make_map = || MapAsset {
        map: CollisionMap::new(GridPosition::default(), n(64), n(64), n(256)).unwrap(),
        hash: [0x77; 32],
    };

    let acc = Account {
        id: 1,
        secret: [0x33; 32],
        position: GridPosition { x: 512, y: 512 },
        speed: 3200,
    };
    let saved_spawn = GridPosition { x: 4096, y: 4096 };
    let npc_spawn = GridPosition { x: 4480, y: 4096 };

    let origin = "http://127.0.0.1:59992".to_string();
    let options = Options {
        map: make_map(),
        accounts: vec![acc.clone()],
        origin: origin.clone(),
        port: 0,
        instance: 800,
        ready: ready_path.clone(),
        stop: stop_path.clone(),
        metrics: metrics_path.clone(),
    };
    let config = WorldHostConfig::new(options);

    let master_key = [0x5A; 32];
    let build_salt = [0x9E; 16];
    let (sig_tx, mut sig_rx) = mpsc::channel::<GuardSignal>(64);
    let mut guard_cfg = ServerGuardConfig::new(master_key, build_salt);
    guard_cfg.signal_tx = Some(sig_tx);

    let app_calls = Arc::new(AtomicU64::new(0));
    let app = Box::new(CleanProductionApp {
        saved_spawn,
        npc_spawn,
        app_calls: Arc::clone(&app_calls),
        projections: Vec::new(),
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
    let ready_txt = fs::read_to_string(&ready_path).expect("world_host ready.json");
    assert!(ready_txt.contains("\"host\":\"world_host\""));
    let port: u16 = ready_txt
        .split("\"port\":")
        .nth(1)
        .unwrap()
        .split(',')
        .next()
        .unwrap()
        .parse()
        .unwrap();

    let keys = SessionKeyMaterial::derive(
        &master_key,
        build_salt,
        acc.id,
        1,
        &acc.secret[0..16].try_into().unwrap(),
    );
    let mut cipher = WireCipher::new_client(keys);
    let mut client = BattleClient::new(make_map());
    let mut ws = connect_ws(port, &origin).await;

    ws.send(Message::Binary(
        cipher.seal(&battle::hello(acc.secret), 0).unwrap().into(),
    ))
    .await
    .unwrap();

    // Pump initial frames until owner, dynamic NPC target, and IP components arrive.
    for step in 0..40u64 {
        let Some(Ok(Message::Binary(wire))) =
            timeout(Duration::from_secs(2), ws.next()).await.unwrap()
        else {
            break;
        };
        let opened = cipher.open(&wire).unwrap();
        let update = client.receive(&opened.payload, step * 50_000).unwrap();
        let witness = client.movement().simulation_witness();
        match update {
            Update::Movement(_) => {
                if let Some(ack) = client.acknowledgement() {
                    ws.send(Message::Binary(cipher.seal(ack, witness).unwrap().into()))
                        .await
                        .unwrap();
                }
                if let Some(vis_ack) = client.movement().visibility_ack() {
                    ws.send(Message::Binary(cipher.seal(&vis_ack, witness).unwrap().into()))
                        .await
                        .unwrap();
                }
            }
            Update::Combat(cu) => {
                ws.send(Message::Binary(
                    cipher.seal(&cu.acknowledgement, witness).unwrap().into(),
                ))
                .await
                .unwrap();
            }
            Update::Components(comp) => {
                ws.send(Message::Binary(
                    cipher.seal(&comp.acknowledgement(), witness).unwrap().into(),
                ))
                .await
                .unwrap();
            }
            _ => {}
        }
        if client.movement().can_send()
            && !client.targets().is_empty()
            && client
                .components()
                .iter()
                .any(|c| c.record.key.kind == ComponentKind::Skill)
        {
            break;
        }
    }

    // 1. Authoritative position MUST be the relocated persistent spawn (4096, 4096), NOT (512, 512).
    assert_eq!(
        client.movement().authority().unwrap().position,
        saved_spawn,
        "world_host must preserve post-admit persistent coordinates"
    );

    // 2. Zero synthetic training skills (2..=15) or synthetic arena recovery buffs (60000/60001).
    let skill_instances: Vec<u32> = client
        .components()
        .iter()
        .filter(|c| c.record.key.kind == ComponentKind::Skill)
        .map(|c| c.record.key.instance)
        .collect();
    assert_eq!(
        skill_instances,
        vec![1],
        "only the application's own skill ID 1 may exist; zero synthetic training skills"
    );
    let effect_count = client
        .components()
        .iter()
        .filter(|c| c.record.key.kind == ComponentKind::Effect)
        .count();
    assert_eq!(
        effect_count, 0,
        "zero synthetic arena recovery periodic effects may pollute production players"
    );

    // 3. Cast custom skill 1 against the application-spawned NPC AND send an NA01 command.
    assert_eq!(client.targets().len(), 1);
    let npc = client.targets()[0];
    let witness = client.movement().simulation_witness();

    // Select target via Attack, then cast Skill(1) + NA01 command.
    let atk_bytes = client.command(1, BattleInput::Attack(npc)).unwrap();
    client.commit(&atk_bytes, 2_000_000).unwrap();
    ws.send(Message::Binary(cipher.seal(&atk_bytes, witness).unwrap().into()))
        .await
        .unwrap();

    let app_bytes = client.application_command(1, 9, 234).unwrap();
    client.commit_application(&app_bytes).unwrap();
    ws.send(Message::Binary(cipher.seal(&app_bytes, witness).unwrap().into()))
        .await
        .unwrap();

    let mut got_app_reply = false;
    let mut npc_damaged = false;
    for step in 40..90u64 {
        let Ok(Some(Ok(Message::Binary(wire)))) =
            timeout(Duration::from_millis(150), ws.next()).await
        else {
            break;
        };
        let opened = cipher.open(&wire).unwrap();
        let update = client.receive(&opened.payload, step * 50_000).unwrap();
        let w = client.movement().simulation_witness();
        match update {
            Update::Application { reply, .. } => {
                assert_eq!(reply.words, vec![1234]);
                got_app_reply = true;
            }
            Update::Movement(_) => {
                if let Some(ack) = client.acknowledgement() {
                    ws.send(Message::Binary(cipher.seal(ack, w).unwrap().into()))
                        .await
                        .unwrap();
                }
                if let Some(vis_ack) = client.movement().visibility_ack() {
                    ws.send(Message::Binary(cipher.seal(&vis_ack, w).unwrap().into()))
                        .await
                        .unwrap();
                }
            }
            Update::Combat(cu) => {
                ws.send(Message::Binary(
                    cipher.seal(&cu.acknowledgement, w).unwrap().into(),
                ))
                .await
                .unwrap();
                if client
                    .vital(npc)
                    .and_then(|v| v.health)
                    .is_some_and(|h| h.current < 80)
                {
                    npc_damaged = true;
                }
            }
            Update::Components(comp) => {
                ws.send(Message::Binary(
                    cipher.seal(&comp.acknowledgement(), w).unwrap().into(),
                ))
                .await
                .unwrap();
            }
            _ => {}
        }
        if got_app_reply && npc_damaged {
            break;
        }
    }

    assert!(got_app_reply, "NA01 application command must roundtrip cleanly");
    assert!(npc_damaged, "player attack must deal authoritative damage to application NPC");
    assert_eq!(app_calls.load(Ordering::Relaxed), 1);

    // 4. Zero guard violation signals (no InvalidEnvelope, WitnessMismatch, or HoneypotTriggered;
    //    relocated persistent witness matched from t=0, only benign CausalReactionMs telemetry emitted).
    while let Ok(sig) = sig_rx.try_recv() {
        assert!(
            matches!(sig.kind, infinite_guard::GuardSignalKind::CausalReactionMs(_)),
            "legitimate relocated player must never trigger violation signals, got {:?}",
            sig.kind
        );
    }

    let _ = ws.close(None).await;
    fs::write(&stop_path, b"stop").unwrap();
    server_task.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(&dir);
}
