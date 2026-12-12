use std::{
    fs,
    path::PathBuf,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use infinite_cluster::{
    FederationPeerRegistry, GameArchetype, HomeRewardPolicy, RealmTrustTier, SovereignRedeemError,
};
use infinite_protocol::federation::{
    CarriedCharacterSummary, CrossRealmMode, FederatedAttestationWire, RealmId,
};
use infinite_server::sovereign_store::{DurableSovereignLedger, StoreLedgerError};
use infinite_store::{AutoCheckpointPolicy, JournalOptions};

fn temp_dir(tag: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.local/g15-test-tmp");
    fs::create_dir_all(&base).unwrap();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = base.join(format!("{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn unattended_sovereign_ledger_auto_checkpoints_beyond_max_logs_and_prunes_history_safely() {
    let dir = temp_dir("auto-cp-ledger");
    let home = RealmId(1);
    let host = RealmId(2);
    let secret = [0xAB; 32];

    let mut home_reg = FederationPeerRegistry::new(home, [0x01; 32]);
    home_reg.upsert_peer(host, "Host2", secret, RealmTrustTier::NormalizedMegaEvent);
    let mut host_reg = FederationPeerRegistry::new(host, [0x02; 32]);
    host_reg.upsert_peer(home, "Home1", secret, RealmTrustTier::NormalizedMegaEvent);

    // Tight `max_log_files = 24` with `trigger_log_files = 6`:
    // Without auto-checkpoint, wave #13 (`26` `.txn` files) would crash with `JournalError::HighWater`!
    let j_opts = JournalOptions {
        max_log_files: 24,
        ..JournalOptions::default()
    };
    let auto_cp = AutoCheckpointPolicy {
        trigger_log_files: 6,
        trigger_log_bytes: 0,
    };

    let mut first_att_for_replay: Option<FederatedAttestationWire> = None;

    {
        let mut ledger = DurableSovereignLedger::open_with_options(
            &dir,
            [0x77; 16],
            home,
            HomeRewardPolicy::default(),
            j_opts,
            auto_cp,
        )
        .unwrap();

        // Run 40 consecutive issue + redeem cycles (`80` `.txn` batches > 3.3x `max_log_files`!) with ZERO manual `request_checkpoint()`!
        for cycle in 1..=40u64 {
            let acc_id = 10_000 + (cycle % 8);
            let (_, passport) = ledger
                .stage_issue_passport(
                    &home_reg,
                    acc_id,
                    format!("[一服]侠客{acc_id}"),
                    host,
                    7000 + cycle,
                    GameArchetype::HeroDefense,
                    CrossRealmMode::FairTemplate,
                    0,
                    CarriedCharacterSummary::empty_template(),
                    cycle * 1_000,
                    60_000,
                )
                .unwrap();
            ledger.flush_batches().unwrap();
            while ledger.poll_confirmed().unwrap().is_empty() {
                thread::sleep(Duration::from_millis(1));
            }

            let mut att = FederatedAttestationWire {
                attestation_id: 90_000 + cycle,
                outbound_grant_id: passport.outbound_grant_id,
                host_realm: host,
                player: passport.player,
                target_lease_id: passport.target_lease_id,
                archetype_code: passport.archetype_code,
                mode: passport.mode,
                placement_rank: 1,
                waves_or_objectives_cleared: 10,
                raw_honor_points: 50,
                mmr_delta: 10,
                duration_ms: 300_000,
                completed_ms: cycle * 10_000,
                host_to_home_mac: [0u8; 32],
            };
            host_reg.sign_outbound_attestation(&mut att).unwrap();
            if cycle == 1 {
                first_att_for_replay = Some(att);
            }
            ledger.stage_redeem_attestation(&home_reg, &att).unwrap();
            ledger.flush_batches().unwrap();
            while ledger.poll_confirmed().unwrap().is_empty() {
                thread::sleep(Duration::from_millis(1));
            }
        }

        let tel = ledger.telemetry();
        assert!(
            tel.auto_checkpoints_completed >= 5,
            "expected multiple unattended background checkpoints, got {tel:?}"
        );
        assert!(tel.retained_log_files < 24);
        assert_eq!(ledger.confirmed_redeemed_count(), 40);

        // Now prune all historical redeemed records completed before `400_000` (`grant_id = 1..=39`),
        // retaining only the single watermark tomb (`grant_id = 40`)!
        let (_, pruned) = ledger
            .stage_prune_redeemed_before(400_000, 512)
            .unwrap()
            .unwrap();
        assert_eq!(pruned, 39);
        ledger.flush_batches().unwrap();
        while ledger.poll_confirmed().unwrap().is_empty() {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(ledger.confirmed_redeemed_count(), 1);
        ledger.request_checkpoint().unwrap();
        let _ = ledger.shutdown().unwrap();
    }

    // Cold-restart recovery: verify balances, `1` watermark tomb, replay immunity on pruned `grant_id=1`,
    // and strictly monotonic `next_grant_id = 41`!
    {
        let mut reopened = DurableSovereignLedger::open_with_options(
            &dir,
            [0x77; 16],
            home,
            HomeRewardPolicy::default(),
            j_opts,
            auto_cp,
        )
        .unwrap();
        assert_eq!(reopened.confirmed_redeemed_count(), 1);

        let replay = first_att_for_replay.unwrap();
        let err = reopened
            .stage_redeem_attestation(&home_reg, &replay)
            .unwrap_err();
        assert!(
            matches!(
                err,
                StoreLedgerError::Redeem(SovereignRedeemError::UnknownOrAlreadyRedeemedVisa)
            ),
            "even pruned historical grants MUST remain 100% replay-proof via positive OPEN_VISA allowlist"
        );

        let (_, next_passport) = reopened
            .stage_issue_passport(
                &home_reg,
                20_001,
                "[一服]新客".into(),
                host,
                8888,
                GameArchetype::HeroDefense,
                CrossRealmMode::FairTemplate,
                0,
                CarriedCharacterSummary::empty_template(),
                500_000,
                60_000,
            )
            .unwrap();
        assert_eq!(
            next_passport.outbound_grant_id, 41,
            "watermark tomb must preserve monotonic grant_id=41 across cold restart"
        );
        let _ = reopened.shutdown().unwrap();
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn shutdown_retries_a_staged_visa_after_the_service_queue_fills() {
    let dir = temp_dir("full-close");
    let mut registry = FederationPeerRegistry::new(RealmId(1), [1;32]);
    registry.upsert_peer(RealmId(2), "peer", [2;32], RealmTrustTier::NormalizedMegaEvent);
    let open = || DurableSovereignLedger::open_or_create(&dir, [3;16], RealmId(1), HomeRewardPolicy::default()).unwrap();
    let mut ledger = open();
    for _ in 0..infinite_store::ServiceOptions::default().outstanding { ledger.request_checkpoint().unwrap(); }
    ledger.stage_issue_passport(&registry, 7, "p".into(), RealmId(2), 1, GameArchetype::HeroDefense,
        CrossRealmMode::FairTemplate, 0, CarriedCharacterSummary::empty_template(), 1, 1000).unwrap();
    assert!(matches!(ledger.flush_batches(), Err(StoreLedgerError::Submit(infinite_store::SubmitError::Full))));
    assert_eq!(ledger.shutdown().unwrap().len(), 1);
    let reopened = open();
    assert_eq!(reopened.confirmed_open_visa_count(), 1);
    reopened.shutdown().unwrap();
}

#[test]
fn late_daily_honor_matches_ordered_settlement_after_pruning_and_restart() {
    use infinite_server::sovereign_store::ConfirmedSovereignEvent;
    let dir = temp_dir("late-honor");
    let home = RealmId(1);
    let host = RealmId(2);
    let mut home_reg = FederationPeerRegistry::new(home, [1; 32]);
    let mut host_reg = FederationPeerRegistry::new(host, [2; 32]);
    home_reg.upsert_peer(host, "host", [3; 32], RealmTrustTier::NormalizedMegaEvent);
    host_reg.upsert_peer(home, "home", [3; 32], RealmTrustTier::NormalizedMegaEvent);
    let open = || DurableSovereignLedger::open_or_create(&dir, [4; 16], home,
        HomeRewardPolicy { daily_honor_cap_per_player: 100, ..Default::default() }).unwrap();
    let mut ledger = open();
    let mut batches = Vec::new();
    for (account, days) in [(7, [1, 1, 2, 2]), (8, [1, 2, 1, 2])] {
        let mut batch = Vec::new();
        for day in days {
            let (_, p) = ledger.stage_issue_passport(&home_reg, account, "p".into(), host, 1,
                GameArchetype::HeroDefense, CrossRealmMode::FairTemplate, 0,
                CarriedCharacterSummary::empty_template(), 1, 1000).unwrap();
            let mut att = FederatedAttestationWire { attestation_id: p.outbound_grant_id,
                outbound_grant_id: p.outbound_grant_id, host_realm: host, player: p.player,
                target_lease_id: p.target_lease_id, archetype_code: p.archetype_code, mode: p.mode,
                placement_rank: 1, waves_or_objectives_cleared: 1, raw_honor_points: 60,
                mmr_delta: 0, duration_ms: 100, completed_ms: day * 86_400_000, host_to_home_mac: [0; 32] };
            host_reg.sign_outbound_attestation(&mut att).unwrap();
            batch.push(att);
        }
        batches.push(batch);
    }
    ledger.shutdown().unwrap();
    for i in 0..4 {
        let mut ledger = open();
        for batch in &batches { ledger.stage_redeem_attestation(&home_reg, &batch[i]).unwrap(); }
        let events = ledger.shutdown().unwrap();
        for event in events {
            let ConfirmedSovereignEvent::SettlementCommitted { credit, balance, .. } = event else {panic!()};
            let expected = if balance.local_account_id == 7 { [60,40,60,40] } else { [60,60,40,40] };
            assert_eq!(credit.accepted_honor, expected[i]);
        }
        let mut ledger = open();
        ledger.stage_prune_redeemed_before(u64::MAX, 32).unwrap();
        ledger.shutdown().unwrap();
    }
    let ledger = open();
    let a = ledger.confirmed_balance(7);
    let b = ledger.confirmed_balance(8);
    assert_eq!((a.total_honor, a.active_day_bucket, a.day_honor_used), (200, 2, 100));
    assert_eq!((a.total_honor, a.total_xp, a.total_currency, a.day_honor_used),
               (b.total_honor, b.total_xp, b.total_currency, b.day_honor_used));
    assert_eq!(b.active_day_bucket, 2);
    ledger.shutdown().unwrap();
}

#[test]
fn overflow_keeps_the_same_visa_redeemable_after_a_rate_change() {
    let dir = temp_dir("overflow");
    let home = RealmId(1);
    let host = RealmId(2);
    let mut home_reg = FederationPeerRegistry::new(home, [1; 32]);
    let mut host_reg = FederationPeerRegistry::new(host, [2; 32]);
    home_reg.upsert_peer(host, "host", [3; 32], RealmTrustTier::NormalizedMegaEvent);
    host_reg.upsert_peer(home, "home", [3; 32], RealmTrustTier::NormalizedMegaEvent);
    let open = |currency, xp| {
        DurableSovereignLedger::open_or_create(
            &dir,
            [9; 16],
            home,
            HomeRewardPolicy {
                local_currency_per_honor: currency,
                local_xp_per_honor: xp,
                ..Default::default()
            },
        )
        .unwrap()
    };
    let mut ledger = open(1, 1);
    let mut batch = Vec::new();
    for day in 1..=2 {
        let (_, p) = ledger
            .stage_issue_passport(
                &home_reg,
                7,
                "p".into(),
                host,
                1,
                GameArchetype::HeroDefense,
                CrossRealmMode::FairTemplate,
                0,
                CarriedCharacterSummary::empty_template(),
                1,
                1000,
            )
            .unwrap();
        let mut att = FederatedAttestationWire {
            attestation_id: p.outbound_grant_id,
            outbound_grant_id: p.outbound_grant_id,
            host_realm: host,
            player: p.player,
            target_lease_id: p.target_lease_id,
            archetype_code: p.archetype_code,
            mode: p.mode,
            placement_rank: 1,
            waves_or_objectives_cleared: 1,
            raw_honor_points: 60,
            mmr_delta: 0,
            duration_ms: 100,
            completed_ms: day * 86_400_000,
            host_to_home_mac: [0; 32],
        };
        host_reg.sign_outbound_attestation(&mut att).unwrap();
        batch.push(att);
    }
    ledger.shutdown().unwrap();
    assert!(matches!(
        DurableSovereignLedger::open_or_create(&dir, [8; 16], home, Default::default()),
        Err(StoreLedgerError::WrongHistory)
    ));
    let mut ledger = open(2, 3);
    ledger
        .stage_redeem_attestation(&home_reg, &batch[0])
        .unwrap();
    ledger.shutdown().unwrap();
    // Test both multiplication overflow and a valid product that cannot fit
    // alongside yesterday's credits. No failed attempt may reserve the visa.
    for rate in [u64::MAX, u64::MAX / 60] {
        for (currency, xp) in [(1, rate), (rate, 1)] {
            let mut ledger = open(currency, xp);
            let mark = ledger.confirmed_mark();
            for _ in 0..2 {
                assert!(matches!(
                    ledger.stage_redeem_attestation(&home_reg, &batch[1]),
                    Err(StoreLedgerError::BalanceOverflow)
                ));
            }
            assert_eq!(ledger.confirmed_open_visa_count(), 1);
            assert_eq!(ledger.confirmed_balance(7).total_currency, 120);
            assert_eq!(ledger.confirmed_mark(), mark);
            assert!(ledger.shutdown().unwrap().is_empty());
        }
    }
    let mut ledger = open(5, 7);
    ledger
        .stage_redeem_attestation(&home_reg, &batch[1])
        .unwrap();
    ledger.shutdown().unwrap();
    let mut ledger = open(9, 11);
    assert!(
        ledger
            .stage_prune_redeemed_before(u64::MAX, 32)
            .unwrap()
            .is_some()
    );
    ledger.shutdown().unwrap();
    let mut ledger = open(0, 0);
    let balance = ledger.confirmed_balance(7);
    assert_eq!(
        (
            balance.total_honor,
            balance.total_currency,
            balance.total_xp
        ),
        (120, 420, 600)
    );
    assert_eq!(ledger.confirmed_open_visa_count(), 0);
    for att in &batch {
        assert!(matches!(
            ledger.stage_redeem_attestation(&home_reg, att),
            Err(StoreLedgerError::Redeem(
                SovereignRedeemError::UnknownOrAlreadyRedeemedVisa
            ))
        ));
    }
    ledger.shutdown().unwrap();
    fs::remove_dir_all(dir).unwrap();
}
