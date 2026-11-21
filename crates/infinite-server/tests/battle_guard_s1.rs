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
    ActorPhase, ActorState, CadenceTiming, CollisionMap, CombatFeedbackKind, EntityId, GridPosition,
};
use infinite_guard::{
    AccountGuardScorer, DecoyKind, GuardDisposition, GuardSignal, GuardSignalKind,
    SessionKeyMaterial, WireCipher,
};
use infinite_protocol::{
    application::{Command as AppCommand, Reply as AppReply},
    asset::MapAsset,
    battle,
};
use infinite_runtime::{BattleInput, BattleRuntime, ControlToken, TargetedAttack};
use infinite_server::{
    battle_application::{BattleApplication, OwnerProjection},
    battle_service::{run_secured_training_application, Target},
    guard_session::ServerGuardConfig,
    service::{Account, Options},
};
use tokio::{
    net::TcpStream,
    sync::mpsc,
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    client_async,
    tungstenite::{handshake::client::generate_key, http::Request, Message},
};

struct EchoApp {
    commands_handled: Arc<AtomicU64>,
}

impl BattleApplication for EchoApp {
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
        _: ControlToken,
        cmd: AppCommand,
    ) -> Result<AppReply, String> {
        self.commands_handled.fetch_add(1, Ordering::Relaxed);
        AppReply::new(cmd, 0, &[cmd.argument ^ 0xA5A5]).map_err(str::to_string)
    }
    fn observe(&mut self, _: &BattleRuntime) -> Result<(), String> {
        Ok(())
    }
    fn projections(&self) -> &[OwnerProjection] {
        &[]
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.local/g6-s1-test-tmp");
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
async fn secured_battle_gateway_enforces_envelope_scrambling_witness_and_honeypots() {
    let dir = temp_dir("battle-guard-s1");
    let ready_path = dir.join("ready.json");
    let stop_path = dir.join("stop.flag");
    let metrics_path = dir.join("metrics.json");

    let n = |v| NonZeroU32::new(v).unwrap();
    let make_map = || MapAsset {
        map: CollisionMap::new(GridPosition::default(), n(64), n(64), n(256)).unwrap(),
        hash: [0x42; 32],
    };

    let acc1 = Account {
        id: 1,
        secret: [0x11; 32],
        position: GridPosition { x: 1024, y: 1024 },
        speed: 3200,
    };
    let acc2 = Account {
        id: 2,
        secret: [0x22; 32],
        position: GridPosition { x: 1024, y: 1280 },
        speed: 3200,
    };

    let origin = "http://127.0.0.1:59991".to_string();
    let options = Options {
        map: make_map(),
        accounts: vec![acc1.clone(), acc2.clone()],
        origin: origin.clone(),
        port: 0,
        instance: 500,
        ready: ready_path.clone(),
        stop: stop_path.clone(),
        metrics: metrics_path.clone(),
    };

    let master_key = [0x9A; 32];
    let build_salt = [0xC3; 16];
    let (sig_tx, mut sig_rx) = mpsc::channel::<GuardSignal>(128);

    let mut guard_cfg = ServerGuardConfig::new(master_key, build_salt);
    guard_cfg.decoy_count = 2;
    guard_cfg.enforce_witness = true;
    guard_cfg.signal_tx = Some(sig_tx);

    let app_counter = Arc::new(AtomicU64::new(0));
    let app = Box::new(EchoApp {
        commands_handled: Arc::clone(&app_counter),
    });

    let targets = vec![Target {
        position: GridPosition { x: 1400, y: 1024 },
        health: n(500),
    }];
    let attack = TargetedAttack {
        skill: 0,
        timing_ms: CadenceTiming {
            cooldown: 200,
            recovery: None,
        },
        windup_ms: 50,
        range: 2048,
        damage: n(25),
        require_sight: false,
    };

    let server_task = tokio::spawn(async move {
        run_secured_training_application(options, targets, None, attack, guard_cfg, app).await
    });

    for _ in 0..40 {
        if ready_path.exists() {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    let ready_txt = fs::read_to_string(&ready_path).expect("server ready.json");
    let port: u16 = ready_txt
        .split("\"port\":")
        .nth(1)
        .unwrap()
        .split(',')
        .next()
        .unwrap()
        .parse()
        .unwrap();

    // 1. Plaintext NB01 hello MUST be rejected immediately.
    {
        let mut ws_plain = connect_ws(port, &origin).await;
        ws_plain
            .send(Message::Binary(battle::hello(acc1.secret).into()))
            .await
            .unwrap();
        let next = timeout(Duration::from_secs(1), ws_plain.next()).await.unwrap();
        assert!(
            !matches!(next, Some(Ok(Message::Binary(_)))),
            "plaintext hello must never receive Welcome"
        );
    }

    // 2. Wrong build_salt ISG1 hello MUST be rejected immediately.
    {
        let mut ws_wrong = connect_ws(port, &origin).await;
        let wrong_keys = SessionKeyMaterial::derive(
            &master_key,
            [0xFF; 16],
            acc1.id,
            1,
            &acc1.secret[0..16].try_into().unwrap(),
        );
        let mut wrong_cipher = WireCipher::new_client(wrong_keys);
        let bad_hello = wrong_cipher.seal(&battle::hello(acc1.secret), 0).unwrap();
        ws_wrong
            .send(Message::Binary(bad_hello.into()))
            .await
            .unwrap();
        let next = timeout(Duration::from_secs(1), ws_wrong.next()).await.unwrap();
        assert!(
            !matches!(next, Some(Ok(Message::Binary(_)))),
            "wrong build_salt must never receive Welcome"
        );
    }

    // Drain initial rejection signals before connecting valid clients.
    let mut initial_invalid = 0usize;
    while let Ok(sig) = sig_rx.try_recv() {
        if matches!(sig.kind, GuardSignalKind::InvalidEnvelope) {
            initial_invalid += 1;
        }
    }
    assert!(initial_invalid >= 2);

    // 3. Connect two valid secured clients (`acc1` and `acc2`) and verify:
    //    - ISG1 Welcome opens cleanly
    //    - Decoy EntityIds were appended to Welcome.targets
    //    - Dynamic `IP` `Actor` replaces `BattleClient::targets()` with only real selectable targets
    //    - `acc1` and `acc2` observe completely distinct scrambled `EntityId`s for owners AND the shared monster!
    let keys1 = SessionKeyMaterial::derive(
        &master_key,
        build_salt,
        acc1.id,
        1,
        &acc1.secret[0..16].try_into().unwrap(),
    );
    let keys2 = SessionKeyMaterial::derive(
        &master_key,
        build_salt,
        acc2.id,
        1,
        &acc2.secret[0..16].try_into().unwrap(),
    );
    let mut cipher1 = WireCipher::new_client(keys1);
    let mut cipher2 = WireCipher::new_client(keys2);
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

    async fn pump_until_ready(
        ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
        cipher: &mut WireCipher,
        client: &mut BattleClient,
    ) -> Vec<EntityId> {
        for step in 0..40u64 {
            let Some(Ok(Message::Binary(wire))) =
                timeout(Duration::from_secs(2), ws.next()).await.unwrap()
            else {
                break;
            };
            assert!(wire.starts_with(b"ISG1"), "every outbound frame must be ISG1");
            let opened = cipher.open(&wire).expect("valid server ISG1 frame");
            let now_us = step * 50_000;
            let update = client
                .receive(&opened.payload, now_us)
                .expect("BattleClient must losslessly decode unsealed scrambled frame");
            let witness = client.movement().simulation_witness();
            match update {
                Update::Movement(_) => {
                    if let Some(ack) = client.acknowledgement() {
                        let sealed = cipher.seal(ack, witness).unwrap();
                        ws.send(Message::Binary(sealed.into())).await.unwrap();
                    }
                    if let Some(vis_ack) = client.movement().visibility_ack() {
                        let sealed = cipher.seal(&vis_ack, witness).unwrap();
                        ws.send(Message::Binary(sealed.into())).await.unwrap();
                    }
                }
                Update::Combat(cu) => {
                    let sealed = cipher.seal(&cu.acknowledgement, witness).unwrap();
                    ws.send(Message::Binary(sealed.into())).await.unwrap();
                }
                Update::Components(comp) => {
                    let sealed = cipher.seal(&comp.acknowledgement(), witness).unwrap();
                    ws.send(Message::Binary(sealed.into())).await.unwrap();
                }
                _ => {}
            }
            if client.movement().can_send()
                && !client.targets().is_empty()
                && !client.vitals().is_empty()
            {
                break;
            }
        }
        client
            .actors()
            .iter()
            .filter_map(|&(id, state)| {
                matches!(
                    state,
                    ActorState::Summon {
                        phase: ActorPhase::Appearing,
                        ..
                    }
                )
                .then_some(id)
            })
            .collect()
    }

    let ip_decoys_1 = pump_until_ready(&mut ws1, &mut cipher1, &mut client1).await;
    let ip_decoys_2 = pump_until_ready(&mut ws2, &mut cipher2, &mut client2).await;

    assert_eq!(
        ip_decoys_1.len(),
        2,
        "IP reset frame injects 2 non-selectable phantom honeypot decoys"
    );
    assert_eq!(ip_decoys_2.len(), 2);
    assert_ne!(
        ip_decoys_1[0], ip_decoys_2[0],
        "decoy EntityIds are also scrambled independently per session"
    );

    let owner1 = client1.owner().unwrap();
    let owner2 = client2.owner().unwrap();
    assert_ne!(owner1, owner2);

    // Find the non-player selectable monster seen by each client (`Actor` with `selectable()` and not the other player).
    let monster1 = *client1
        .targets()
        .iter()
        .find(|&&id| {
            client1
                .actors()
                .iter()
                .any(|&(aid, a)| aid == id && matches!(a, ActorState::Npc { .. }))
        })
        .expect("client1 must see selectable Npc monster");
    let monster2 = *client2
        .targets()
        .iter()
        .find(|&&id| {
            client2
                .actors()
                .iter()
                .any(|&(aid, a)| aid == id && matches!(a, ActorState::Npc { .. }))
        })
        .expect("client2 must see selectable Npc monster");
    assert_ne!(
        monster1, monster2,
        "shared monster EntityId MUST be scrambled differently per session"
    );
    assert!(
        !client1.targets().contains(&ip_decoys_1[0]),
        "legitimate BattleClient::targets() NEVER exposes phantom IP decoys at any millisecond"
    );

    // 4. `acc1` executes a real Attack + NA01 Application command with valid witness -> hits monster & gets reply!
    let w1 = client1.movement().simulation_witness();
    assert_ne!(w1, 0, "simulation witness must be non-zero");
    let atk_plain = client1
        .command(1, BattleInput::Attack(monster1))
        .unwrap();
    client1.commit(&atk_plain, 500_000).unwrap();
    let atk_sealed = cipher1.seal(&atk_plain, w1).unwrap();
    ws1.send(Message::Binary(atk_sealed.into())).await.unwrap();

    let app_plain = client1.application_command(1, 7, 0x1234).unwrap();
    client1.commit_application(&app_plain).unwrap();
    let app_sealed = cipher1.seal(&app_plain, w1).unwrap();
    ws1.send(Message::Binary(app_sealed.into())).await.unwrap();

    let mut saw_hit = false;
    let mut saw_app_reply = false;
    let mut next_cmd_seq = 2u64;
    let mut extra_20hz_attacks_sent = 0u32;
    for step in 20..160u64 {
        let now_us = step * 50_000;
        let Some(Ok(Message::Binary(wire))) =
            timeout(Duration::from_secs(2), ws1.next()).await.unwrap()
        else {
            break;
        };
        let opened = cipher1.open(&wire).unwrap();
        let update = client1.receive(&opened.payload, now_us).unwrap();
        let w = client1.movement().simulation_witness();
        match update {
            Update::Movement(_) => {
                if let Some(ack) = client1.acknowledgement() {
                    ws1.send(Message::Binary(cipher1.seal(ack, w).unwrap().into()))
                        .await
                        .unwrap();
                    if saw_hit && extra_20hz_attacks_sent < 12 {
                        let atk = client1
                            .command(next_cmd_seq, BattleInput::Attack(monster1))
                            .unwrap();
                        next_cmd_seq += 1;
                        extra_20hz_attacks_sent += 1;
                        client1.commit(&atk, now_us).unwrap();
                        let w_after = client1.movement().simulation_witness();
                        ws1.send(Message::Binary(cipher1.seal(&atk, w_after).unwrap().into()))
                            .await
                            .unwrap();
                    }
                }
                if let Some(vack) = client1.movement().visibility_ack() {
                    ws1.send(Message::Binary(cipher1.seal(&vack, w).unwrap().into()))
                        .await
                        .unwrap();
                }
            }
            Update::Combat(cu) => {
                for ev in &cu.events {
                    if matches!(ev.kind, CombatFeedbackKind::Hit { .. }) && ev.attacker == owner1 {
                        assert_eq!(ev.target, monster1);
                        saw_hit = true;
                    }
                }
                ws1.send(Message::Binary(
                    cipher1.seal(&cu.acknowledgement, w).unwrap().into(),
                ))
                .await
                .unwrap();
                // Immediately click Attack again right after an `IC` combat packet (< 1ms wall-clock)
                // to regression-test P0-1: `IC` packets MUST NOT reset `last_stimulus_ms` or trigger
                // false-positive `CausalReactionMs` / `ShadowSandbox`!
                if saw_hit && extra_20hz_attacks_sent < 12 {
                    let atk = client1
                        .command(next_cmd_seq, BattleInput::Attack(monster1))
                        .unwrap();
                    next_cmd_seq += 1;
                    extra_20hz_attacks_sent += 1;
                    client1.commit(&atk, now_us).unwrap();
                    let w_after = client1.movement().simulation_witness();
                    ws1.send(Message::Binary(cipher1.seal(&atk, w_after).unwrap().into()))
                        .await
                        .unwrap();
                }
            }
            Update::Components(comp) => {
                ws1.send(Message::Binary(
                    cipher1.seal(&comp.acknowledgement(), w).unwrap().into(),
                ))
                .await
                .unwrap();
            }
            Update::Application { reply, .. } => {
                assert_eq!(reply.words, vec![0x1234 ^ 0xA5A5]);
                saw_app_reply = true;
            }
            _ => {}
        }
        if saw_hit && saw_app_reply && extra_20hz_attacks_sent >= 12 {
            break;
        }
    }
    // Give the server tick loop a brief moment to process the final extra 20Hz attacks.
    sleep(Duration::from_millis(80)).await;
    assert!(saw_hit, "scrambled Attack must hit authoritative monster and decode Hit back in client1 namespace");
    assert!(saw_app_reply, "ISG1 NA01 application command/reply roundtrip must succeed");
    assert!(
        extra_20hz_attacks_sent >= 12,
        "test must exercise >= 12 continuous 20Hz Attack clicks across IC/IP frames, sent {extra_20hz_attacks_sent}"
    );
    assert_eq!(app_counter.load(Ordering::Relaxed), 1);

    // Ensure legitimate `acc1` triggered zero anomaly signals AND never triggers ShadowSandbox
    // when all signals (including `CausalReactionMs`) are fed directly into `AccountGuardScorer`!
    let mut acc1_anomalies = Vec::new();
    let mut acc1_causal_samples = 0usize;
    let mut acc1_scorer = AccountGuardScorer::default();
    let mut acc1_disposition = GuardDisposition::Allow;
    while let Ok(sig) = sig_rx.try_recv() {
        if sig.account == acc1.id {
            acc1_disposition = acc1_scorer.ingest(sig.kind);
            match sig.kind {
                GuardSignalKind::CausalReactionMs(_) => {
                    acc1_causal_samples += 1;
                }
                other => acc1_anomalies.push(other),
            }
        }
    }
    assert!(
        acc1_anomalies.is_empty(),
        "legitimate client1 must emit zero guard violations, got: {acc1_anomalies:?}"
    );
    assert_eq!(
        acc1_causal_samples, 1,
        "CausalReactionMs must be sampled at most once per newly sighted target acquisition, got {acc1_causal_samples}"
    );
    assert_eq!(
        acc1_disposition,
        GuardDisposition::Allow,
        "20Hz legitimate target clicking across IC/IP updates must keep AccountGuardScorer at Allow"
    );

    // 5. `acc2` acts as a cheat client:
    //    (a) Attacks phantom decoy from `IP` (`Summon::Appearing`) AND forges witness `0xDEADBEEF` -> emits WitnessMismatch + HoneypotTriggered!
    //    (b) Replays the exact same `ISG1` wire bytes -> rejected by anti-replay!
    let decoy_target_2 = ip_decoys_2[0];
    let cheat_cmd_plain = client2
        .command(1, BattleInput::Attack(decoy_target_2))
        .unwrap();
    let cheat_sealed = cipher2.seal(&cheat_cmd_plain, 0xDEAD_BEEF).unwrap();
    ws2.send(Message::Binary(cheat_sealed.clone().into()))
        .await
        .unwrap();

    sleep(Duration::from_millis(120)).await;

    // Replay the exact same wire frame -> must trigger InvalidEnvelope and disconnect `ws2`!
    let _ = ws2.send(Message::Binary(cheat_sealed.into())).await;
    sleep(Duration::from_millis(120)).await;

    let mut saw_witness_mismatch = false;
    let mut saw_honeypot = false;
    let mut saw_replay_invalid = false;
    while let Ok(sig) = sig_rx.try_recv() {
        if sig.account == acc2.id {
            match sig.kind {
                GuardSignalKind::WitnessMismatch => saw_witness_mismatch = true,
                GuardSignalKind::HoneypotTriggered(DecoyKind::InvisibleMonster) => {
                    saw_honeypot = true
                }
                GuardSignalKind::InvalidEnvelope => saw_replay_invalid = true,
                _ => {}
            }
        }
    }
    assert!(saw_witness_mismatch, "forged witness 0xDEADBEEF must emit WitnessMismatch");
    assert!(saw_honeypot, "attacking phantom Welcome decoy must emit HoneypotTriggered");
    assert!(saw_replay_invalid, "replaying ISG1 packet must emit InvalidEnvelope");

    fs::write(&stop_path, b"stop").unwrap();
    timeout(Duration::from_secs(3), server_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let _ = fs::remove_dir_all(&dir);
}
