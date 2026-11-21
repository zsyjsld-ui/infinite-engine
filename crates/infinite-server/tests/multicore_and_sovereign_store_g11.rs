use std::{
    fs,
    num::{NonZeroU32, NonZeroUsize},
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use infinite_cluster::{
    FederationPeerRegistry, GameArchetype, HomeRewardPolicy, RealmTrustTier, SovereignRedeemError,
};
use infinite_core::{
    CadenceGrace, CadenceTiming, CollisionMap, GridPosition, NavigationConfig,
};
use infinite_protocol::federation::{
    CarriedCharacterSummary, CrossRealmMode, FederatedAttestationWire, FederatedPlayerId, RealmId,
};
use infinite_runtime::{
    BattleInput, BattleRuntime, ChasePolicy, Config as MovementConfig, ControlToken, Input,
    MovementRuntime, TargetedAttack,
};
use infinite_server::{
    battle_application::{BattleApplication, OwnerProjection},
    sovereign_store::{ConfirmedSovereignEvent, DurableSovereignLedger, StoreLedgerError},
    world_worker_pool::{BattleWorldShard, MultiWorldWorkerPool},
};
use tokio::sync::mpsc;

fn temp_dir(tag: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.local/g11-test-tmp");
    fs::create_dir_all(&base).unwrap();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = base.join(format!("{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct MinimalShardApp;
impl BattleApplication for MinimalShardApp {
    fn manages_population(&self) -> bool {
        true
    }
    fn can_spawn(&self, _: usize) -> bool {
        true
    }
    fn born(&mut self, _: &[infinite_core::EntityId]) -> Result<(), String> {
        Ok(())
    }
    fn joined(&mut self, _: u64, _: infinite_core::EntityId) -> Result<(), String> {
        Ok(())
    }
    fn initialize(&mut self, _: &mut BattleRuntime) -> Result<(), String> {
        Ok(())
    }
    fn admit_session(
        &mut self,
        _: &mut BattleRuntime,
        _: u64,
        _: ControlToken,
        _: infinite_core::EntityId,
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

#[test]
fn durable_sovereign_ledger_coalesces_group_commits_survives_checkpoint_restart_and_blocks_replays() {
    let dir = temp_dir("sovereign-ledger");
    let history_id = [0x51; 16];
    let home_realm = RealmId(101);
    let host_realm = RealmId(202);
    let bilateral_secret = [0xAB; 32];

    let mut home_reg = FederationPeerRegistry::new(home_realm, [0x11; 32]);
    home_reg.upsert_peer(
        host_realm,
        "星辰服",
        bilateral_secret,
        RealmTrustTier::NormalizedMegaEvent,
    );
    let mut host_reg = FederationPeerRegistry::new(host_realm, [0x22; 32]);
    host_reg.upsert_peer(
        home_realm,
        "剑阁服",
        bilateral_secret,
        RealmTrustTier::NormalizedMegaEvent,
    );

    let policy = HomeRewardPolicy {
        max_honor_per_attestation: 300,
        daily_honor_cap_per_player: 1_000,
        local_currency_per_honor: 10,
        local_xp_per_honor: 50,
    };

    let mut passports = Vec::with_capacity(16);
    {
        let mut ledger =
            DurableSovereignLedger::open_or_create(&dir, history_id, home_realm, policy).unwrap();

        // 1. Stage 16 outbound visas simultaneously -> MUST coalesce into 1 single Group Commit batch!
        for i in 0..16u64 {
            let (_tx, p) = ledger
                .stage_issue_passport(
                    &home_reg,
                    1_000 + i,
                    format!("[剑阁]侠客{i}"),
                    host_realm,
                    9_001,
                    GameArchetype::HeroDefense,
                    CrossRealmMode::FairTemplate,
                    0,
                    CarriedCharacterSummary::empty_template(),
                    10_000,
                    600_000,
                )
                .unwrap();
            passports.push(p);
        }
        let (batches, txs) = ledger.flush_batches().unwrap();
        assert_eq!((batches, txs), (1, 16), "16 disjoint visas must coalesce into 1 fsync batch");

        let mut committed = Vec::new();
        while committed.len() < 16 {
            committed.extend(ledger.poll_confirmed().unwrap());
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(ledger.confirmed_open_visa_count(), 16);

        // 2. Redeem first 12 attestations simultaneously -> MUST coalesce into 1 single Group Commit batch!
        for i in 0..12usize {
            let p = &passports[i];
            let mut att = FederatedAttestationWire {
                attestation_id: 50_000 + i as u64,
                outbound_grant_id: p.outbound_grant_id,
                host_realm,
                player: FederatedPlayerId {
                    home_realm,
                    local_account_id: p.player.local_account_id,
                },
                target_lease_id: p.target_lease_id,
                archetype_code: p.archetype_code,
                mode: p.mode,
                placement_rank: 1,
                waves_or_objectives_cleared: 30,
                raw_honor_points: 250,
                mmr_delta: 25,
                duration_ms: 900_000,
                completed_ms: 86_400_000 * 5 + 1_000,
                host_to_home_mac: [0u8; 32],
            };
            host_reg.sign_outbound_attestation(&mut att).unwrap();
            ledger.stage_redeem_attestation(&home_reg, &att).unwrap();
        }
        let (r_batches, r_txs) = ledger.flush_batches().unwrap();
        assert_eq!(
            (r_batches, r_txs),
            (1, 12),
            "12 distinct player redemptions must coalesce into 1 fsync batch"
        );
        let mut r_events = Vec::new();
        while r_events.len() < 12 {
            r_events.extend(ledger.poll_confirmed().unwrap());
            std::thread::sleep(Duration::from_millis(1));
        }

        // Trigger background checkpoint compaction, then redeem 2 more post-checkpoint!
        ledger.request_checkpoint().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        for i in 12..14usize {
            let p = &passports[i];
            let mut att = FederatedAttestationWire {
                attestation_id: 50_000 + i as u64,
                outbound_grant_id: p.outbound_grant_id,
                host_realm,
                player: p.player,
                target_lease_id: p.target_lease_id,
                archetype_code: p.archetype_code,
                mode: p.mode,
                placement_rank: 2,
                waves_or_objectives_cleared: 25,
                raw_honor_points: 180,
                mmr_delta: 10,
                duration_ms: 840_000,
                completed_ms: 86_400_000 * 5 + 2_000,
                host_to_home_mac: [0u8; 32],
            };
            host_reg.sign_outbound_attestation(&mut att).unwrap();
            ledger.stage_redeem_attestation(&home_reg, &att).unwrap();
        }
        let _ = ledger.shutdown().unwrap();
    }

    // 3. Cold-restart recovery from disk (`Checkpoint` + `.txn` tail)!
    {
        let mut recovered =
            DurableSovereignLedger::open_or_create(&dir, history_id, home_realm, policy).unwrap();
        assert_eq!(recovered.confirmed_redeemed_count(), 14);
        assert_eq!(
            recovered.confirmed_open_visa_count(),
            2,
            "the 2 unredeemed players still abroad must survive server restart"
        );
        let bal0 = recovered.confirmed_balance(1_000);
        assert_eq!(bal0.total_honor, 250);
        assert_eq!(bal0.total_currency, 2_500);
        assert_eq!(bal0.total_xp, 12_500);
        assert_eq!(bal0.mmr_rating, 1_225);

        // Replay attack on already-redeemed grant #1 MUST fail!
        let mut replay_att = FederatedAttestationWire {
            attestation_id: 50_000,
            outbound_grant_id: passports[0].outbound_grant_id,
            host_realm,
            player: passports[0].player,
            target_lease_id: passports[0].target_lease_id,
            archetype_code: passports[0].archetype_code,
            mode: passports[0].mode,
            placement_rank: 1,
            waves_or_objectives_cleared: 30,
            raw_honor_points: 250,
            mmr_delta: 25,
            duration_ms: 900_000,
            completed_ms: 86_400_000 * 5 + 1_000,
            host_to_home_mac: [0u8; 32],
        };
        host_reg.sign_outbound_attestation(&mut replay_att).unwrap();
        let err = recovered
            .stage_redeem_attestation(&home_reg, &replay_att)
            .unwrap_err();
        assert!(matches!(
            err,
            StoreLedgerError::Redeem(SovereignRedeemError::UnknownOrAlreadyRedeemedVisa)
        ));

        // Returning player #14 (who was abroad during restart) redeems cleanly!
        let p14 = &passports[14];
        let mut late_att = FederatedAttestationWire {
            attestation_id: 60_014,
            outbound_grant_id: p14.outbound_grant_id,
            host_realm,
            player: p14.player,
            target_lease_id: p14.target_lease_id,
            archetype_code: p14.archetype_code,
            mode: p14.mode,
            placement_rank: 1,
            waves_or_objectives_cleared: 30,
            raw_honor_points: 400, // clamped to max_honor_per_attestation = 300!
            mmr_delta: 30,
            duration_ms: 960_000,
            completed_ms: 86_400_000 * 5 + 9_000,
            host_to_home_mac: [0u8; 32],
        };
        host_reg.sign_outbound_attestation(&mut late_att).unwrap();
        recovered.stage_redeem_attestation(&home_reg, &late_att).unwrap();

        // Next newly issued passport continues monotonically at grant_id = 17!
        let (_, p17) = recovered
            .stage_issue_passport(
                &home_reg,
                2_000,
                "[剑阁]新秀".into(),
                host_realm,
                9_002,
                GameArchetype::MazeTowerDefense,
                CrossRealmMode::FairTemplate,
                0,
                CarriedCharacterSummary::empty_template(),
                20_000,
                600_000,
            )
            .unwrap();
        assert_eq!(p17.outbound_grant_id, 17);

        let evs = recovered.shutdown().unwrap();
        assert!(evs.iter().any(|e| matches!(
            e,
            ConfirmedSovereignEvent::SettlementCommitted { credit, .. } if credit.accepted_honor == 300
        )));
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn multi_world_worker_pool_steps_active_rpg_and_world_shards_in_parallel_while_skipping_dormant() {
    let n32 = |v| NonZeroU32::new(v).unwrap();
    let make_shard = |id: u64, label: &str, awake_when_empty: bool| -> Box<BattleWorldShard> {
        let mut map =
            CollisionMap::new(GridPosition::default(), n32(32), n32(32), n32(128)).unwrap();
        map.prepare_navigation();
        let mov = MovementRuntime::new_with_navigation_config(
            map,
            MovementConfig::default(),
            NavigationConfig::rpg_swarm(),
        )
        .unwrap();
        let rt = BattleRuntime::new(
            mov,
            64,
            CadenceGrace {
                maximum: 80,
                divisor: n32(10),
            },
            ChasePolicy::default(),
        )
        .unwrap();
        Box::new(
            BattleWorldShard::new(id, label, rt, Box::new(MinimalShardApp), 32, awake_when_empty)
                .unwrap(),
        )
    };

    let mut pool = MultiWorldWorkerPool::new(NonZeroUsize::new(2).unwrap());
    pool.insert_shard(make_shard(1, "gem_td_room_1", true), 65_536)
        .unwrap();
    pool.insert_shard(make_shard(2, "athena_room_2", true), 65_536)
        .unwrap();
    // Dormant empty open-world map (`keep_awake_when_empty = false` and `0` players):
    pool.insert_shard(make_shard(3, "empty_meadow", false), 65_536)
        .unwrap();

    // Attach a live player with Bandwidth 2.0 `IS\x03` channel onto Shard 1 and walk east!
    let (pkt_tx, mut pkt_rx) = mpsc::channel(32);
    pool.with_shard_mut(1, |s| {
        let bs = s.as_any_mut().downcast_mut::<BattleWorldShard>().unwrap();
        bs.runtime_mut()
            .register_shared_goal(GridPosition { x: 2048, y: 512 })
            .unwrap();
        let atk = TargetedAttack {
            skill: 0,
            timing_ms: CadenceTiming {
                cooldown: 900,
                recovery: None,
            },
            windup_ms: 0,
            range: 256,
            damage: n32(10),
            require_sight: false,
        };
        bs.attach_player(
            1,
            ControlToken { id: 1, epoch: 1 },
            GridPosition { x: 512, y: 512 },
            1600,
            n32(100),
            atk,
            pkt_tx,
        )
        .unwrap();
        bs.submit_battle_input(
            1,
            1,
            BattleInput::Move(Input::RouteGoal(GridPosition { x: 2048, y: 512 })),
        )
        .unwrap();
    })
    .unwrap();

    let mut saw_is_v3 = false;
    for step in 1..=10u64 {
        let rep = pool.step_all_once(step * 50).unwrap();
        assert_eq!(rep.active_shards_stepped, 2);
        assert_eq!(rep.dormant_shards_skipped, 1);
        while let Ok(pkt) = pkt_rx.try_recv() {
            if pkt.starts_with(b"IS\x03") {
                saw_is_v3 = true;
            }
        }
    }
    assert!(saw_is_v3, "BattleWorldShard must stream IS\\x03 compact motion frames");

    // Hot-insert Shard 4 and hot-remove Shard 2 mid-flight!
    pool.insert_shard(make_shard(4, "dota_5v5_room_4", true), 65_536)
        .unwrap();
    assert!(pool.remove_shard(2).is_some());
    let rep2 = pool.step_all_once(550).unwrap();
    assert_eq!(rep2.active_shards_stepped, 2);
    assert_eq!(rep2.dormant_shards_skipped, 1);

    // A new active room starts above the threshold that normally wakes the helpers.
    pool.insert_shard(make_shard(5, "new_room", true), 65_536).unwrap();
    pool.stop_workers();
    pool.stop_workers();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let coordinator = std::thread::spawn(move || {
        let report = pool.step_all_once(600).unwrap();
        done_tx.send((pool.worker_count(), report)).unwrap();
        pool.shutdown();
    });
    let (workers, report) = done_rx.recv_timeout(Duration::from_secs(2))
        .expect("coordinator waited for helpers that have stopped");
    coordinator.join().unwrap();
    assert_eq!(workers, 1);
    assert_eq!(report.tick, rep2.tick + 1);
    assert_eq!(report.active_shards_stepped, 3);
    assert_eq!(report.dormant_shards_skipped, 1);
}
