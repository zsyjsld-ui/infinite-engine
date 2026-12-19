use std::{
    num::NonZeroU32,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use infinite_cluster::{
    ChannelId, ClusterPlacementTicket, FederationPeerRegistry, GameArchetype, HomeRewardPolicy,
    MapId, NodeId, RealmTrustTier, WorkloadDemand,
};
use infinite_core::{
    ActorPhase, ActorState, AiSenses, CadenceTiming, CollisionMap, EntityId, GridPosition, MapWork,
    ResourceState, Tick,
};
use infinite_guard::{DecoyKind, GuardSignal, GuardSignalKind, WireCipher};
use infinite_protocol::{
    application::{PayloadRequest, Reply as AppReply},
    asset::MapAsset,
    bundle::{CombinedAck, PrivateDeltaFrame, visit_coalesced_subframes},
    federation::{CarriedCharacterSummary, CrossRealmMode, FederatedAttestationWire, RealmId},
    security::compute_authority_witness,
    wire,
};
use infinite_runtime::{BattleRuntime, ControlToken, TargetedAttack, TemporaryNpcProfile};
use infinite_server::{
    InboundRateLimitConfig, UnifiedEdgeConfig, UnifiedEdgeHost, WorldShardSpec,
    battle_application::{BattleApplication, OwnerProjection, PrivateDeltaEnvelope},
    cluster_edge::HostedWorldMapShard,
    guard_session::ServerGuardConfig,
    sovereign_store::DurableSovereignLedger,
    world_worker_pool::{BattleWorldShard, MultiWorldWorkerPool},
};
use infinite_store::{
    AutoCheckpointPolicy, Change, JournalOptions, RecordKey, ServiceOptions, SharedJournalHub,
    recover,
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

fn build_staggered_imap_asset() -> MapAsset {
    // IMAP v1.3 staggered isometric 64x64 map (`cell_size = 768`, `row_height = 192`).
    let mut b = vec![0u8; 544];
    b[..8].copy_from_slice(b"IMAP\x01\x00\x03\x00");
    for (off, val) in [(8, 64u32), (12, 64), (16, 768), (20, 192)] {
        b[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }
    MapAsset::decode(&b).expect("valid staggered isometric IMAP v1.3 asset")
}

async fn dial_ws_with_origin(
    ws_url: &str,
    origin: Option<&str>,
) -> Result<tokio_tungstenite::WebSocketStream<TcpStream>, tokio_tungstenite::tungstenite::Error> {
    let stripped = ws_url.strip_prefix("ws://").unwrap();
    let host_port = stripped.split('/').next().unwrap();
    let mut builder = Request::builder()
        .method("GET")
        .uri(ws_url)
        .header("Host", host_port)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", generate_key());
    if let Some(orig) = origin {
        builder = builder.header("Origin", orig);
    }
    let req = builder.body(()).unwrap();
    let tcp = TcpStream::connect(host_port).await.unwrap();
    tcp.set_nodelay(true).unwrap();
    let (ws, _) = client_async(req, tcp).await?;
    Ok(ws)
}

struct UnifiedMmoTestApp {
    npc_entity: Arc<Mutex<Option<EntityId>>>,
    targeted_requests: Arc<AtomicUsize>,
    last_payload: Arc<Mutex<Vec<u8>>>,
    staged_ib01: Vec<(u64, PrivateDeltaEnvelope)>,
}

impl BattleApplication for UnifiedMmoTestApp {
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
    fn initial_resource(&self, _account: u64) -> Option<ResourceState> {
        Some(ResourceState {
            current: 250,
            maximum: 250,
        })
    }
    fn initialize(&mut self, runtime: &mut BattleRuntime) -> Result<(), String> {
        // Spawn & activate an authoritative NPC on the staggered isometric map so clients can target it via NA01(kind=3)!
        let n = |v| NonZeroU32::new(v).unwrap();
        let npc_token = ControlToken { id: 700_001, epoch: 1 };
        let npc = runtime
            .spawn_npc_appearance(
                npc_token,
                GridPosition { x: 2400, y: 2000 },
                77,
                TemporaryNpcProfile {
                    maximum_health: n(500),
                    corpse_ticks: 10,
                    senses: AiSenses {
                        aggro_radius: 128,
                        leash_radius: 512,
                        bonus_radius: 64,
                        attack_range: 128,
                        attack_break_range: 256,
                    },
                    attack: TargetedAttack {
                        skill: 0,
                        timing_ms: CadenceTiming {
                            cooldown: 1000,
                            recovery: None,
                        },
                        windup_ms: 100,
                        range: 128,
                        damage: n(5),
                        require_sight: false,
                    },
                    speed: 0,
                },
            )
            .map_err(|e| format!("spawn npc: {e:?}"))?;
        runtime
            .activate_npc_appearance(npc_token)
            .map_err(|e| format!("activate npc: {e:?}"))?;
        *self.npc_entity.lock().unwrap() = Some(npc);
        Ok(())
    }
    fn account_payload_request(
        &mut self,
        _runtime: &mut BattleRuntime,
        account: u64,
        _token: ControlToken,
        request: PayloadRequest,
    ) -> Result<AppReply, String> {
        let expected_npc = self.npc_entity.lock().unwrap().unwrap();
        assert_eq!(
            request.target,
            Some(expected_npc),
            "NA01(kind=3) wire EntityId must arrive unscrambled in authoritative world namespace"
        );
        self.targeted_requests.fetch_add(1, Ordering::SeqCst);
        *self.last_payload.lock().unwrap() = request.payload.clone();
        self.staged_ib01.push((
            account,
            PrivateDeltaEnvelope {
                channel: 2,
                flags: 1,
                payload: vec![0x5A; 1024],
            },
        ));
        AppReply::for_sequence(request.epoch, request.sequence, 0, &[0xCAFE_BABE])
            .map_err(str::to_owned)
    }
    fn drain_private_deltas(&mut self, account: u64, out: &mut Vec<PrivateDeltaEnvelope>) {
        let mut i = 0;
        while i < self.staged_ib01.len() {
            if self.staged_ib01[i].0 == account {
                out.push(self.staged_ib01.remove(i).1);
            } else {
                i += 1;
            }
        }
    }
    fn observe(&mut self, _: &BattleRuntime) -> Result<(), String> {
        Ok(())
    }
    fn projections(&self) -> &[OwnerProjection] {
        &[]
    }
}

#[tokio::test]
async fn unified_edge_host_runs_staggered_map_origin_guard_microsecond_pong_na01_kind3_and_ib01_retransmit() {
    let cluster_secret = [0x31u8; 32];
    let master_key = [0x82u8; 32];
    let build_salt = [0x19u8; 16];
    let (sig_tx, mut sig_rx) = mpsc::channel::<GuardSignal>(32);

    let mut guard_cfg = ServerGuardConfig::new(master_key, build_salt);
    guard_cfg.decoy_count = 2;
    guard_cfg.enforce_witness = true;
    guard_cfg.signal_tx = Some(sig_tx);
    let guard = Arc::new(guard_cfg);

    let mut cfg = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), cluster_secret);
    cfg.tick_interval_ms = 40;
    cfg.allowed_origins = Some(vec!["http://127.0.0.1:8081".to_string()]);
    cfg.inbound_rate_limit = Some(InboundRateLimitConfig {
        burst_packets: 24,
        packets_per_sec: 50,
        burst_bytes: 16_384,
        bytes_per_sec: 16_384,
    });
    cfg.guard_config = Some(Arc::clone(&guard));
    let host = UnifiedEdgeHost::start(cfg).await.unwrap();

    // 1. Disallowed or missing WebSocket `Origin` is rejected with HTTP 403!
    assert!(
        dial_ws_with_origin(host.ws_endpoint(), Some("http://evil.example"))
            .await
            .is_err(),
        "unlisted Origin must be rejected during HTTP Upgrade"
    );
    assert!(
        dial_ws_with_origin(host.ws_endpoint(), None).await.is_err(),
        "missing Origin must be rejected when allowed_origins is configured"
    );

    // 2. Mount production staggered isometric `WorldShardSpec` + `UnifiedMmoTestApp`!
    let map_asset = build_staggered_imap_asset();
    let map_hash = map_asset.hash;
    let mut spec = WorldShardSpec::new(map_asset);
    spec.population_slots = 4;
    spec.default_spawn = GridPosition { x: 2000, y: 2000 };
    spec.default_player_max_health = NonZeroU32::new(320).unwrap();

    let npc_entity = Arc::new(Mutex::new(None));
    let targeted_requests = Arc::new(AtomicUsize::new(0));
    let last_payload = Arc::new(Mutex::new(Vec::new()));

    let shard_id = host
        .mount_application_world_shard(
            HostedWorldMapShard {
                map_id: MapId(1),
                channel_id: ChannelId::PRIMARY,
                map_epoch: 1,
                demand: WorkloadDemand {
                    archetype: GameArchetype::OpenWorldGatewayShard,
                    expected_players: 64,
                    cpu_millicores: 300,
                    egress_kbps: 1_500,
                    ingress_kbps: 200,
                    memory_mib: 64,
                    migratable: false,
                },
            },
            spec,
            Box::new(UnifiedMmoTestApp {
                npc_entity: Arc::clone(&npc_entity),
                targeted_requests: Arc::clone(&targeted_requests),
                last_payload: Arc::clone(&last_payload),
                staged_ib01: Vec::new(),
            }),
        )
        .unwrap();

    // Install staging gateway lease & cut over or issue map resume onto MapId(1):
    // Even simpler: issue a staging gateway lease `101` backed by a redirect, or use `install_application_gateway_lease`!
    // Let's connect via staging lease `101` -> cutover onto `MapId(1)` (`mount_application_world_shard`).
    host.install_gateway_lease(
        infinite_protocol::cluster::WorkloadLeaseWire {
            lease_id: 101,
            target_node_id: 1,
            archetype_code: GameArchetype::OpenWorldGatewayShard.to_code(),
            expected_players: 16,
            cpu_millicores: 50,
            egress_kbps: 200,
            memory_mib: 8,
            migratable: true,
            lease_epoch: 1,
        },
        None,
        0,
    )
    .unwrap();

    let acc_id = 9001u64;
    let base_keys = guard.derive_cluster_base_keys(acc_id);
    let tkt = ClusterPlacementTicket::issue(
        &cluster_secret,
        101,
        NodeId(1),
        acc_id,
        GameArchetype::OpenWorldGatewayShard,
        1,
        host.now_ms(),
        60_000,
    );
    let tw = tkt.to_wire();
    let mut cipher_stage =
        WireCipher::new_client(base_keys.derive_subsession(tw.signature[0..16].try_into().unwrap()));
    let mut ws_stage = dial_ws_with_origin(host.ws_endpoint(), Some("http://127.0.0.1:8081"))
        .await
        .unwrap();
    ws_stage
        .send(Message::Binary(tw.encode().to_vec().into()))
        .await
        .unwrap();
    sleep(Duration::from_millis(15)).await;

    let route = infinite_cluster::MapEntryRoute {
        map_id: MapId(1),
        channel_id: ChannelId::PRIMARY,
        map_epoch: 1,
        authority_node: NodeId(1),
        ingress_gateway_node: NodeId(1),
        ws_endpoint: host.ws_endpoint().to_owned(),
        via_vpc_overflow_relay: false,
    };
    host.push_map_cutover_redirect(acc_id, 101, &route, host.now_ms(), 15_000)
        .unwrap();
    let Message::Binary(enc_redir) = timeout(Duration::from_secs(2), ws_stage.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    else {
        panic!("expected redirect");
    };
    let opened_redir = cipher_stage.open(&enc_redir).unwrap();
    let mut bc = infinite_client::battle::BattleClient::new(build_staggered_imap_asset());
    let mut now_us = 20_000u64;
    let _ = bc.receive_coalesced(&opened_redir.payload, now_us).unwrap();
    let handover = bc.prepare_seamless_handover().unwrap().unwrap();
    let _ = ws_stage.close(None).await;

    let resume_wire = handover.build_resume_hello(acc_id, 101);
    let mut cipher = WireCipher::new_client(
        base_keys.derive_subsession(resume_wire.resume_ticket_mac[0..16].try_into().unwrap()),
    );
    let mut ws = dial_ws_with_origin(handover.ws_endpoint(), Some("http://127.0.0.1:8081"))
        .await
        .unwrap();
    ws.send(Message::Binary(resume_wire.encode().to_vec().into()))
        .await
        .unwrap();

    // Receive Welcome + initial Owner/IP state (discovering scrambled NPC + phantom decoys).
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
        now_us += 40_000;
        let (_, maybe_iack) = bc.receive_coalesced(&opened.payload, now_us).unwrap();
        if let Some(iack) = maybe_iack {
            let auth = bc.movement().authority().unwrap();
            let w = compute_authority_witness(
                &map_hash,
                auth.epoch,
                auth.tick,
                auth.position,
                auth.intent_seq,
                auth.motion_revision,
            );
            ws.send(Message::Binary(cipher.seal(&iack, w).unwrap().into()))
                .await
                .unwrap();
        }
        if bc.owner().is_some() && bc.movement().authority().is_some() && !bc.actors().is_empty() {
            break;
        }
    }

    let wire_npc = bc
        .actors()
        .iter()
        .find_map(|&(id, st)| {
            matches!(
                st,
                ActorState::Summon {
                    phase: ActorPhase::Active,
                    ..
                }
            )
            .then_some(id)
        })
        .expect("client must see scrambled staggered-map NPC");
    let wire_decoy = bc
        .actors()
        .iter()
        .find_map(|&(id, st)| {
            matches!(
                st,
                ActorState::Summon {
                    phase: ActorPhase::Appearing,
                    ..
                }
            )
            .then_some(id)
        })
        .expect("client IP must contain phantom decoy");

    let auth = bc.movement().authority().unwrap();
    let wit = compute_authority_witness(
        &map_hash,
        auth.epoch,
        auth.tick,
        auth.position,
        auth.intent_seq,
        auth.motion_revision,
    );

    // 3. Test I/O microsecond `NM04::Ping -> Pong` fastpath!
    let ping_t0 = std::time::Instant::now();
    let ping_plain = wire::ping(777_888);
    ws.send(Message::Binary(cipher.seal(&ping_plain, wit).unwrap().into()))
        .await
        .unwrap();
    let mut saw_pong = false;
    for _ in 0..6 {
        let Message::Binary(frame) = timeout(Duration::from_secs(1), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        else {
            continue;
        };
        let opened = cipher.open(&frame).unwrap();
        if opened.payload.starts_with(b"NM04") && opened.payload.get(4) == Some(&130) {
            assert!(
                ping_t0.elapsed() < Duration::from_millis(35),
                "I/O fastpath must return NM04::Pong immediately without waiting for 40ms tick"
            );
            saw_pong = true;
            break;
        }
    }
    assert!(saw_pong, "must receive ISG1-sealed NM04::Pong");

    // 4. Send variable `NA01 (kind = 3)` targeting `wire_npc`, receive `NA01 Reply` + `IB01` `PrivateDeltaFrame`
    //    coalesced in `ITB2`, verify >200ms retransmission, then retire with `ACK_MASK_PRIVATE_IB01`!
    let req_plain = PayloadRequest {
        epoch: auth.epoch,
        sequence: 1,
        kind: 501,
        flags: 0x07,
        target: Some(wire_npc),
        payload: b"inspect-stall-slot-3".to_vec(),
    }
    .encode()
    .unwrap();
    ws.send(Message::Binary(cipher.seal(&req_plain, wit).unwrap().into()))
        .await
        .unwrap();

    let mut decoded_ib01: Option<PrivateDeltaFrame> = None;
    let mut ib01_deliveries = 0usize;
    let wait_until = tokio::time::Instant::now() + Duration::from_millis(550);
    while tokio::time::Instant::now() < wait_until && ib01_deliveries < 2 {
        let Ok(Some(Ok(Message::Binary(frame)))) =
            timeout(Duration::from_millis(120), ws.next()).await
        else {
            continue;
        };
        let opened = cipher.open(&frame).unwrap();
        visit_coalesced_subframes::<infinite_protocol::bundle::BundleError, _>(
            &opened.payload,
            |sub| {
                if sub.starts_with(b"IB01") {
                    let ib = PrivateDeltaFrame::decode(sub).unwrap();
                    assert_eq!(ib.channel, 2);
                    assert_eq!(ib.flags, 1);
                    assert_eq!(ib.seq, 1);
                    assert_eq!(ib.payload.len(), 1024);
                    decoded_ib01 = Some(ib);
                    ib01_deliveries += 1;
                }
                Ok(())
            },
        )
        .unwrap();
    }
    let ib = decoded_ib01.expect("must receive IB01 PrivateDeltaFrame");
    assert!(
        ib01_deliveries >= 2,
        "unacknowledged IB01 frame must retransmit after 200ms timeout, got {ib01_deliveries}"
    );
    assert_eq!(targeted_requests.load(Ordering::SeqCst), 1);
    assert_eq!(*last_payload.lock().unwrap(), b"inspect-stall-slot-3");

    // Acknowledge `IB01` via `CombinedAck::private_ib01_seq` (`ACK_MASK_PRIVATE_IB01 = 0x10`)!
    let cack = CombinedAck {
        stream_id: ib.stream_id,
        private_ib01_seq: Some(ib.seq),
        ..CombinedAck::default()
    };
    ws.send(Message::Binary(
        cipher.seal(&cack.encode().unwrap(), wit).unwrap().into(),
    ))
    .await
    .unwrap();
    sleep(Duration::from_millis(90)).await;
    let _ = shard_id;

    // 5. Cheat client sends `NA01 (kind = 3)` targeting `wire_decoy` -> trapped at edge!
    let cheat_app = PayloadRequest {
        epoch: auth.epoch,
        sequence: 2,
        kind: 501,
        flags: 0,
        target: Some(wire_decoy),
        payload: b"scrape-all-stalls".to_vec(),
    }
    .encode()
    .unwrap();
    ws.send(Message::Binary(cipher.seal(&cheat_app, wit).unwrap().into()))
        .await
        .unwrap();
    sleep(Duration::from_millis(90)).await;
    assert_eq!(
        targeted_requests.load(Ordering::SeqCst),
        1,
        "decoy-targeted NA01(kind=3) must be dropped at edge before reaching BattleApplication"
    );
    let mut saw_decoy_trap = false;
    while let Ok(sig) = sig_rx.try_recv() {
        if sig.account == acc_id
            && matches!(
                sig.kind,
                GuardSignalKind::HoneypotTriggered(DecoyKind::InvisibleMonster)
            )
        {
            saw_decoy_trap = true;
        }
    }
    assert!(
        saw_decoy_trap,
        "NA01(kind=3) targeting phantom decoy must emit HoneypotTriggered"
    );

    host.shutdown().await;
}

struct ScheduledWakeApp {
    wake_at: Mutex<Option<Tick>>,
    woke_ticks: Arc<Mutex<Vec<u64>>>,
}

impl BattleApplication for ScheduledWakeApp {
    fn can_spawn(&self, _: usize) -> bool {
        true
    }
    fn born(&mut self, _: &[EntityId]) -> Result<(), String> {
        Ok(())
    }
    fn joined(&mut self, _: u64, _: EntityId) -> Result<(), String> {
        Ok(())
    }
    fn map_work(&self) -> MapWork {
        MapWork {
            pending: false,
            next_due: *self.wake_at.lock().unwrap(),
            spawn_not_before: None,
        }
    }
    fn observe(&mut self, runtime: &BattleRuntime) -> Result<(), String> {
        let cur = runtime.movement().tick();
        self.woke_ticks.lock().unwrap().push(cur.0);
        if self.wake_at.lock().unwrap().is_some_and(|due| cur >= due) {
            *self.wake_at.lock().unwrap() = None;
        }
        Ok(())
    }
    fn projections(&self) -> &[OwnerProjection] {
        &[]
    }
}

#[test]
fn next_wake_tick_sleeps_empty_shard_with_zero_wakeups_until_exact_deadline() {
    let n = |v| NonZeroU32::new(v).unwrap();
    let map = MapAsset {
        map: CollisionMap::new(GridPosition::default(), n(32), n(32), n(128)).unwrap(),
        hash: [0x11; 32],
    };
    let spec = WorldShardSpec::new(map);
    let woke_ticks = Arc::new(Mutex::new(Vec::new()));
    let app = Box::new(ScheduledWakeApp {
        wake_at: Mutex::new(Some(Tick(12))),
        woke_ticks: Arc::clone(&woke_ticks),
    });

    let shard = BattleWorldShard::from_spec(7, "scheduled-wake", spec, app).unwrap();
    let mut pool = MultiWorldWorkerPool::new(std::num::NonZeroUsize::new(2).unwrap());
    pool.insert_shard(Box::new(shard), 65_536).unwrap();

    // World starts at `Tick(0)`, `due = Tick(12)` (`wake_tick = Tick(11)`) -> `next_wake_tick == 1 + 11 = 12`.
    assert_eq!(pool.shard_next_wake_tick(7), Some(12));

    for t in 1..=11u64 {
        let rep = pool.step_all_once(t * 50).unwrap();
        assert_eq!(
            rep.active_shards_stepped, 0,
            "empty shard must stay 100% asleep before next_wake_tick at pool tick {t}"
        );
        assert_eq!(rep.dormant_shards_skipped, 1);
    }
    assert!(woke_ticks.lock().unwrap().is_empty());

    // At pool tick 12, shard wakes automatically, jumps idle world clock to `Tick(11)`, and steps `Tick(11) -> Tick(12)`!
    let rep_wake = pool.step_all_once(12 * 50).unwrap();
    assert_eq!(rep_wake.active_shards_stepped, 1);
    assert_eq!(*woke_ticks.lock().unwrap(), vec![12]);

    // With no further deadlines, `next_wake_tick` becomes `u64::MAX` (indefinite zero-CPU sleep)!
    assert_eq!(pool.shard_next_wake_tick(7), Some(u64::MAX));
    for t in 13..=18u64 {
        let rep = pool.step_all_once(t * 50).unwrap();
        assert_eq!(rep.active_shards_stepped, 0);
    }
    pool.shutdown();
}

#[test]
fn shared_journal_hub_coalesces_business_and_sovereign_tables_into_single_wal() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../.local/g15-test-tmp")
        .join(format!(
            "shared-hub-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

    let (hub, initial_records) = SharedJournalHub::open_or_create(
        &dir,
        [0x7E; 16],
        JournalOptions::default(),
        ServiceOptions::default(),
        AutoCheckpointPolicy::default_24x7(),
    )
    .unwrap();

    // Client #1: Business persistence (`RealmBusinessService` tables `< 200`).
    let biz_client = hub.register_client();

    // Client #2: `DurableSovereignLedger` (`NF01` cross-realm tables `201..=204`) sharing the SAME WAL & lock!
    let mut sov_ledger = DurableSovereignLedger::attach_shared(
        &dir,
        RealmId(1),
        HomeRewardPolicy::default(),
        &initial_records,
        &hub,
    )
    .unwrap();

    let mut peers = FederationPeerRegistry::new(RealmId(1), [0x11; 32]);
    peers.upsert_peer(
        RealmId(2),
        "partner-realm",
        [0x55; 32],
        RealmTrustTier::NormalizedMegaEvent,
    );
    let mut host_peers = FederationPeerRegistry::new(RealmId(2), [0x22; 32]);
    host_peers.upsert_peer(
        RealmId(1),
        "home-realm",
        [0x55; 32],
        RealmTrustTier::NormalizedMegaEvent,
    );

    // Stage a business character asset save (`table = 1`) AND a sovereign `NF01` passport visa (`table = 201`)
    // BEFORE flushing -> both coalesce into ONE single `.txn` `fsync`!
    let biz_tx = biz_client
        .stage(vec![Change {
            key: RecordKey { table: 1, id: 1001 },
            value: Some(b"BP02-character-snapshot".as_slice().into()),
        }])
        .unwrap();
    let (_visa_tx, passport) = sov_ledger
        .stage_issue_passport(
            &peers,
            1001,
            "Hero1001".into(),
            RealmId(2),
            8800,
            GameArchetype::OpenWorldGatewayShard,
            CrossRealmMode::NormalizedBracket,
            0,
            CarriedCharacterSummary::empty_template(),
            10_000,
            60_000,
        )
        .unwrap();

    let (batches, logical_txs) = sov_ledger.flush_batches().unwrap();
    assert_eq!(batches, 1, "business + sovereign commits must coalesce into 1 .txn fsync");
    assert_eq!(logical_txs, 2);

    // Poll both clients in arbitrary order: neither steals the other's completion receipt!
    let mut biz_done = false;
    let mut sov_done = false;
    // Bound a lost receipt without assuming a 200 ms fsync on shared storage.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        for out in biz_client.poll_outcomes().unwrap() {
            assert_eq!(out.tx_id, biz_tx);
            out.result.unwrap();
            assert!(!biz_done, "duplicate business receipt");
            biz_done = true;
        }
        for ev in sov_ledger.poll_confirmed().unwrap() {
            assert!(matches!(
                ev,
                infinite_server::sovereign_store::ConfirmedSovereignEvent::PassportCommitted { .. }
            ));
            assert!(!sov_done, "duplicate passport receipt");
            sov_done = true;
        }
        if biz_done && sov_done {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "business={biz_done}, passport={sov_done}");
        std::thread::sleep(Duration::from_millis(2));
    }

    // Redeem attestation too while sharing the hub.
    let mut att = FederatedAttestationWire {
        attestation_id: 1,
        outbound_grant_id: passport.outbound_grant_id,
        host_realm: RealmId(2),
        player: passport.player,
        target_lease_id: 8800,
        archetype_code: GameArchetype::OpenWorldGatewayShard.to_code(),
        mode: CrossRealmMode::NormalizedBracket,
        placement_rank: 1,
        waves_or_objectives_cleared: 12,
        raw_honor_points: 80,
        mmr_delta: 25,
        duration_ms: 10_000,
        completed_ms: 20_000,
        host_to_home_mac: [0u8; 32],
    };
    host_peers.sign_outbound_attestation(&mut att).unwrap();
    sov_ledger.stage_redeem_attestation(&peers, &att).unwrap();

    // Shutting down `sov_ledger` drains its pending ops WITHOUT killing the shared `JournalService`!
    let events = sov_ledger.shutdown().unwrap();
    assert_eq!(events.len(), 1);

    // `biz_client` can STILL commit after `sov_ledger.shutdown()`!
    let biz_tx2 = biz_client
        .stage(vec![Change {
            key: RecordKey { table: 6, id: 900 },
            value: Some(b"ground-loot".as_slice().into()),
        }])
        .unwrap();
    biz_client.flush_batches().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let receipts = biz_client.poll_outcomes().unwrap();
        if !receipts.is_empty() {
            assert_eq!(receipts.len(), 1);
            let receipt = receipts.into_iter().next().unwrap();
            assert_eq!(receipt.tx_id, biz_tx2);
            receipt.result.unwrap();
            break;
        }
        assert!(std::time::Instant::now() < deadline, "second business receipt missing");
        std::thread::sleep(Duration::from_millis(2));
    }

    hub.shutdown().unwrap();

    // Cold recovery verifies BOTH business tables (`1`, `6`) AND sovereign tables (`202`, `203`, `204`)!
    let rec = recover(&dir, JournalOptions::default()).unwrap();
    assert_eq!(
        rec.records[&RecordKey { table: 1, id: 1001 }].as_ref(),
        b"BP02-character-snapshot"
    );
    assert_eq!(
        rec.records[&RecordKey { table: 6, id: 900 }].as_ref(),
        b"ground-loot"
    );
    let (hub2, records2) = SharedJournalHub::open_or_create(
        &dir,
        [0x7E; 16],
        JournalOptions::default(),
        ServiceOptions::default(),
        AutoCheckpointPolicy::default_24x7(),
    )
    .unwrap();
    let sov2 = DurableSovereignLedger::attach_shared(
        &dir,
        RealmId(1),
        HomeRewardPolicy::default(),
        &records2,
        &hub2,
    )
    .unwrap();
    assert_eq!(sov2.confirmed_balance(1001).total_honor, 80);
    assert_eq!(sov2.confirmed_redeemed_count(), 1);
    sov2.shutdown().unwrap();
    hub2.shutdown().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

struct BurstIb01App {
    burst: Vec<PrivateDeltaEnvelope>,
}

impl BattleApplication for BurstIb01App {
    fn can_spawn(&self, _: usize) -> bool {
        true
    }
    fn born(&mut self, _: &[EntityId]) -> Result<(), String> {
        Ok(())
    }
    fn joined(&mut self, _: u64, _: EntityId) -> Result<(), String> {
        Ok(())
    }
    fn drain_private_deltas(&mut self, _account: u64, out: &mut Vec<PrivateDeltaEnvelope>) {
        out.append(&mut self.burst);
    }
    fn observe(&mut self, _: &BattleRuntime) -> Result<(), String> {
        Ok(())
    }
    fn projections(&self) -> &[OwnerProjection] {
        &[]
    }
}

#[test]
fn ib01_burst_over_64_slides_window_with_zero_drops_and_immediate_backpressure_retry() {
    use infinite_server::world_worker_pool::ManagedWorldShard;

    let n = |v| NonZeroU32::new(v).unwrap();
    let map = MapAsset {
        map: CollisionMap::new(GridPosition::default(), n(32), n(32), n(128)).unwrap(),
        hash: [0x33; 32],
    };
    let spec = WorldShardSpec::new(map);
    let burst: Vec<PrivateDeltaEnvelope> = (1u32..=100)
        .map(|seq_marker| PrivateDeltaEnvelope {
            channel: 4,
            flags: 0,
            payload: seq_marker.to_le_bytes().to_vec(),
        })
        .collect();
    let mut shard =
        BattleWorldShard::from_spec(9, "ib01-burst", spec, Box::new(BurstIb01App { burst }))
            .unwrap();
    // Disable worker coalescing and use a tiny 2-packet outbound channel to force immediate backpressure!
    shard.set_worker_coalesce(false);
    let (pkt_tx, mut pkt_rx) = mpsc::channel(2);
    let (_ent, _conn, stream_id) = shard
        .attach_default_player(501, ControlToken { id: 501, epoch: 1 }, None, pkt_tx)
        .unwrap();

    let collect_ib01 = |rx: &mut mpsc::Receiver<Vec<u8>>, seen: &mut std::collections::BTreeMap<u64, u32>| {
        while let Ok(pkt) = rx.try_recv() {
            visit_coalesced_subframes::<infinite_protocol::bundle::BundleError, _>(&pkt, |sub| {
                if sub.starts_with(b"IB01") {
                    let f = PrivateDeltaFrame::decode(sub).unwrap();
                    let marker = u32::from_le_bytes(f.payload.as_slice().try_into().unwrap());
                    seen.insert(f.seq, marker);
                }
                Ok(())
            })
            .unwrap();
        }
    };

    let mut seen = std::collections::BTreeMap::new();

    // Tick 1 (`now_ms = 50`): all 100 committed deltas are drained from app; tiny channel backpressures,
    // ZERO deltas are dropped (`unacked + pending == 100`)!
    shard.step_tick(1, 50, 65_536).unwrap();
    assert_eq!(
        shard.unacked_private_delta_count(501) + shard.pending_private_delta_count(501),
        100,
        "burst > 64 under backpressure must retain all 100 private deltas without silent drop"
    );
    collect_ib01(&mut pkt_rx, &mut seen);
    let after_tick1 = seen.len();
    assert!(after_tick1 <= 2);

    // Tick 2 (`now_ms = 100`, only 50ms later < 200ms!): backpressured unsent frame retries IMMEDIATELY
    // on the very next tick instead of waiting 200ms!
    shard.step_tick(2, 100, 65_536).unwrap();
    collect_ib01(&mut pkt_rx, &mut seen);
    assert!(
        seen.len() > after_tick1,
        "unsent backpressured IB01 frames must flush on the very next tick (50ms < 200ms)"
    );

    // Pump ticks (all within `< 200ms` of initial 50ms!) while sliding `CombinedAck` as frames arrive:
    for step in 3..=120u64 {
        let now_ms = 100 + step; // stays well below 250ms (`< 200ms` retransmit window!)
        if let Some(highest_contig) = (1u64..=100)
            .take_while(|s| seen.contains_key(s))
            .last()
        {
            let cack = CombinedAck {
                stream_id,
                private_ib01_seq: Some(highest_contig),
                ..CombinedAck::default()
            };
            shard
                .process_client_packet(501, &cack.encode().unwrap(), now_ms)
                .unwrap();
        }
        shard.step_tick(step, now_ms, 65_536).unwrap();
        collect_ib01(&mut pkt_rx, &mut seen);
        if seen.len() == 100
            && shard.unacked_private_delta_count(501) == 0
            && shard.pending_private_delta_count(501) == 0
        {
            break;
        }
    }

    assert_eq!(seen.len(), 100, "all 100 burst IB01 frames must arrive with zero loss");
    for seq in 1u64..=100 {
        assert_eq!(seen.get(&seq).copied(), Some(seq as u32));
    }
    assert_eq!(shard.unacked_private_delta_count(501), 0);
    assert_eq!(shard.pending_private_delta_count(501), 0);
}

#[tokio::test]
async fn install_application_gateway_lease_enforces_replay_epoch_target_and_draining_guards() {
    use infinite_protocol::cluster::{DrainDirectiveWire, WorkloadLeaseWire};

    let secret = [0x4Au8; 32];
    let host = UnifiedEdgeHost::start(UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), secret))
        .await
        .unwrap();

    let make_spec = || {
        let n = |v| NonZeroU32::new(v).unwrap();
        WorldShardSpec::new(MapAsset {
            map: CollisionMap::new(GridPosition::default(), n(16), n(16), n(128)).unwrap(),
            hash: [0x22; 32],
        })
    };
    let make_app = || -> Box<dyn BattleApplication> {
        Box::new(BurstIb01App { burst: Vec::new() })
    };

    let valid_lease = WorkloadLeaseWire {
        lease_id: 505,
        target_node_id: 1,
        archetype_code: GameArchetype::OpenWorldGatewayShard.to_code(),
        expected_players: 16,
        cpu_millicores: 100,
        egress_kbps: 256,
        memory_mib: 16,
        migratable: true,
        lease_epoch: 2,
    };

    // 1. Wrong `target_node_id` must be rejected!
    assert!(
        host.install_application_gateway_lease(
            WorkloadLeaseWire {
                target_node_id: 99,
                ..valid_lease
            },
            make_spec(),
            make_app(),
            0,
        )
        .is_err()
    );

    // 2. Install valid lease `(505, epoch = 2)` and connect a live player!
    let shard1 = host
        .install_application_gateway_lease(valid_lease, make_spec(), make_app(), 0)
        .unwrap();
    let tkt = ClusterPlacementTicket::issue(
        &secret,
        505,
        NodeId(1),
        7701,
        GameArchetype::OpenWorldGatewayShard,
        2,
        host.now_ms(),
        60_000,
    );
    let mut ws = dial_ws_with_origin(host.ws_endpoint(), None).await.unwrap();
    ws.send(Message::Binary(tkt.to_wire().encode().to_vec().into()))
        .await
        .unwrap();
    let _welcome = timeout(Duration::from_secs(2), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(host.sample_heartbeat(host.now_ms()).active_gateway_conns, 1);

    // 3. Idempotent replay of exact `(505, epoch = 2)` returns same `shard_id` WITHOUT kicking live player!
    let shard_replay = host
        .install_application_gateway_lease(valid_lease, make_spec(), make_app(), 10)
        .unwrap();
    assert_eq!(shard_replay, shard1);
    assert_eq!(host.sample_heartbeat(host.now_ms()).active_gateway_conns, 1);

    // 4. Stale `lease_epoch = 1` or conflicting `install_gateway_lease(..., None)` at `epoch = 2` is rejected!
    assert!(
        host.install_application_gateway_lease(
            WorkloadLeaseWire {
                lease_epoch: 1,
                ..valid_lease
            },
            make_spec(),
            make_app(),
            20,
        )
        .is_err()
    );
    assert!(host.install_gateway_lease(valid_lease, None, 20).is_err());

    // 5. Draining node rejects new application gateway leases!
    assert!(host.apply_drain_directive(DrainDirectiveWire {
        target_node_id: 1,
        drain_epoch: 1,
        hard_deadline_ms: 30_000,
    }));
    assert!(
        host.install_application_gateway_lease(
            WorkloadLeaseWire {
                lease_id: 506,
                ..valid_lease
            },
            make_spec(),
            make_app(),
            30,
        )
        .is_err()
    );

    let _ = ws.close(None).await;
    host.shutdown().await;
}

#[test]
fn dormant_shard_mid_sleep_player_join_catches_up_idle_clock_for_exact_respawn_deadline() {
    let n = |v| NonZeroU32::new(v).unwrap();
    let map = MapAsset {
        map: CollisionMap::new(GridPosition::default(), n(32), n(32), n(128)).unwrap(),
        hash: [0x66; 32],
    };
    let spec = WorldShardSpec::new(map);
    let woke_ticks = Arc::new(Mutex::new(Vec::new()));
    let due_fired_at_pool_tick = Arc::new(AtomicUsize::new(0));
    let app = Box::new(ScheduledWakeApp {
        wake_at: Mutex::new(Some(Tick(20))),
        woke_ticks: Arc::clone(&woke_ticks),
    });

    let shard = BattleWorldShard::from_spec(11, "mid-sleep-join", spec, app).unwrap();
    let mut pool = MultiWorldWorkerPool::new(std::num::NonZeroUsize::new(2).unwrap());
    pool.insert_shard(Box::new(shard), 65_536).unwrap();

    // Empty shard scheduled to sleep until pool tick 20 (`wake_tick = Tick(19)` -> `1 + 19 = 20`).
    assert_eq!(pool.shard_next_wake_tick(11), Some(20));

    // Sleep for 10 pool ticks (`1..=10`) with zero wakeups!
    for t in 1..=10u64 {
        let rep = pool.step_all_once(t * 50).unwrap();
        assert_eq!(rep.active_shards_stepped, 0);
    }
    assert!(woke_ticks.lock().unwrap().is_empty());

    // At pool tick 10 (mid-sleep!), a player joins via `with_shard_mut`:
    // `sync_to_pool_tick(10)` MUST jump `World::tick` from `0` to `10` BEFORE attaching the player!
    let (pkt_tx, _pkt_rx) = mpsc::channel(64);
    let joined_world_tick = pool
        .with_shard_mut(11, |s| {
            let bs = s.as_any_mut().downcast_mut::<BattleWorldShard>().unwrap();
            let tick_before_attach = bs.runtime().movement().tick();
            bs.attach_default_player(801, ControlToken { id: 801, epoch: 1 }, None, pkt_tx)
                .unwrap();
            tick_before_attach
        })
        .unwrap();
    assert_eq!(
        joined_world_tick,
        Tick(10),
        "with_shard_mut must catch up dormant world clock to Tick(10) before attaching mid-sleep player"
    );

    // Step pool ticks `11..=20`: `Tick(20)` deadline must resolve on EXACT pool tick `20` (not delayed to 30)!
    for t in 11..=20u64 {
        let rep = pool.step_all_once(t * 50).unwrap();
        assert_eq!(rep.active_shards_stepped, 1);
        if woke_ticks.lock().unwrap().last().copied() == Some(20)
            && due_fired_at_pool_tick.load(Ordering::Relaxed) == 0
        {
            due_fired_at_pool_tick.store(t as usize, Ordering::Relaxed);
        }
    }
    assert_eq!(
        due_fired_at_pool_tick.load(Ordering::Relaxed),
        20,
        "scheduled respawn/drop deadline at Tick(20) must fire on exact pool tick 20 without 10-tick freeze"
    );
    pool.shutdown();
}
