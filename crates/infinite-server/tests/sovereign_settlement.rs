//! Ledger-level reward checks with real journals and authenticated test receipts.
use infinite_cluster::{
    FederationAuthError, FederationPeerRegistry, GameArchetype, HomeRealmSovereignVault,
    RealmTrustTier, SovereignRedeemError,
};
use infinite_protocol::federation::{
    CarriedCharacterSummary, CrossRealmMode, FederatedAttestationWire, RealmId, RealmPassportWire,
};
use infinite_server::sovereign_store::{
    ConfirmedSovereignEvent, DurableSovereignLedger as Ledger, StoreLedgerError,
};
use infinite_store::{
    GroupCommitCoordinator, IoStage, Journal, JournalError, JournalService, SharedJournalHub,
};
use std::{path::PathBuf, sync::Arc, time::Duration};

const HOME: RealmId = RealmId(1);
const HOST: RealmId = RealmId(2);
const OTHER: RealmId = RealmId(3);
const FAIR: CrossRealmMode = CrossRealmMode::FairTemplate;
const BRACKET: CrossRealmMode = CrossRealmMode::NormalizedBracket;

fn peers(local: RealmId) -> FederationPeerRegistry {
    let mut registry = FederationPeerRegistry::new(local, [1; 32]);
    for peer in [HOME, HOST, OTHER] {
        if peer != local {
            registry.upsert_peer(peer, "peer", [2; 32], RealmTrustTier::NormalizedMegaEvent);
        }
    }
    registry
}

fn issue(ledger: &mut Ledger) -> Result<RealmPassportWire, StoreLedgerError> {
    ledger
        .stage_issue_passport(
            &peers(HOME),
            7,
            "p".into(),
            HOST,
            42,
            GameArchetype::HeroDefense,
            FAIR,
            0,
            CarriedCharacterSummary::empty_template(),
            1,
            1000,
        )
        .map(|(_, passport)| passport)
}

fn receipt(p: &RealmPassportWire, mode: CrossRealmMode) -> FederatedAttestationWire {
    let mut r = FederatedAttestationWire {
        attestation_id: p.outbound_grant_id,
        outbound_grant_id: p.outbound_grant_id,
        host_realm: HOST,
        player: p.player,
        target_lease_id: p.target_lease_id,
        archetype_code: p.archetype_code,
        mode,
        placement_rank: 1,
        waves_or_objectives_cleared: 1,
        raw_honor_points: 60,
        mmr_delta: 1,
        duration_ms: 100,
        completed_ms: 200,
        host_to_home_mac: [0; 32],
    };
    peers(HOST).sign_outbound_attestation(&mut r).unwrap();
    r
}

struct Temp(PathBuf);
impl Temp {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        Self(std::env::temp_dir().join(format!("ledger-{tag}-{}-{nanos}", std::process::id())))
    }

    fn open(&self) -> Ledger {
        Ledger::open_or_create(&self.0, [4; 16], HOME, Default::default()).unwrap()
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn in_memory_vault_checks_home_and_mode_before_consuming_the_grant() {
    let mut vault = HomeRealmSovereignVault::new(HOME, Default::default());
    let mut issue = |realm| {
        vault.issue_passport(
            &peers(realm),
            7,
            "p".into(),
            HOST,
            42,
            GameArchetype::HeroDefense,
            FAIR,
            0,
            1000,
            CarriedCharacterSummary::empty_template(),
            1,
            1000,
        )
    };
    assert!(matches!(
        issue(OTHER),
        Err(FederationAuthError::WrongHostRealm)
    ));
    let p = issue(HOME).unwrap();
    let mut foreign = p.clone();
    foreign.player.home_realm = OTHER;
    assert_eq!(
        vault.redeem_attestation(&peers(OTHER), &receipt(&foreign, FAIR)),
        Err(SovereignRedeemError::Auth(
            FederationAuthError::WrongHostRealm
        ))
    );
    assert_eq!(
        vault.redeem_attestation(&peers(HOME), &receipt(&p, BRACKET)),
        Err(SovereignRedeemError::VisaIdentityMismatch)
    );
    assert_eq!(
        vault
            .redeem_attestation(&peers(HOME), &receipt(&p, FAIR))
            .unwrap()
            .accepted_honor,
        60
    );
}

#[test]
fn wrong_mode_cannot_spend_a_grant_even_after_restart_or_lost_ack() {
    let temp = Temp::new("mode");
    let home = peers(HOME);
    let mut ledger = temp.open();
    let p = issue(&mut ledger).unwrap();
    let second = issue(&mut ledger).unwrap();
    ledger.shutdown().unwrap();

    let mut ledger = temp.open();
    let wrong = receipt(&p, BRACKET);
    let correct = receipt(&p, FAIR);
    home.verify_inbound_attestation(&wrong).unwrap();
    assert!(matches!(
        ledger.stage_redeem_attestation(&home, &wrong),
        Err(StoreLedgerError::Redeem(
            SovereignRedeemError::VisaIdentityMismatch
        ))
    ));
    ledger.stage_redeem_attestation(&home, &correct).unwrap();
    assert!(matches!(
        ledger.stage_redeem_attestation(&home, &correct),
        Err(StoreLedgerError::GrantAlreadyInFlight)
    ));
    assert!(matches!(
        ledger.stage_redeem_attestation(&home, &receipt(&second, FAIR)),
        Err(StoreLedgerError::AccountSettlementBusy)
    ));
    assert_eq!(ledger.confirmed_balance(7).total_honor, 0);
    assert!(!ledger.confirms_redemption(&home, &correct));
    assert_eq!(ledger.shutdown().unwrap().len(), 1);

    let mut ledger = temp.open();
    assert_eq!(ledger.confirmed_balance(7).total_honor, 60);
    assert!(ledger.confirms_redemption(&home, &correct));
    assert!(!ledger.confirms_redemption(&home, &wrong));
    assert!(matches!(
        ledger.stage_redeem_attestation(&home, &correct),
        Err(StoreLedgerError::Redeem(
            SovereignRedeemError::UnknownOrAlreadyRedeemedVisa
        ))
    ));
    ledger
        .stage_redeem_attestation(&home, &receipt(&second, FAIR))
        .unwrap();
    assert_eq!(ledger.shutdown().unwrap().len(), 1);
    let ledger = temp.open();
    assert_eq!(ledger.confirmed_balance(7).total_honor, 120);
    ledger.shutdown().unwrap();
}

#[test]
fn shared_shutdown_keeps_the_receipt_through_a_slow_sync() {
    let temp = Temp::new("slow-shutdown");
    let home = peers(HOME);
    let mut journal = Journal::create(&temp.0, [4; 16], Default::default()).unwrap();
    let records = journal.records().clone();
    journal.set_fault_hook(Some(Arc::new(|point| {
        if point.sequence == 2 && point.stage == IoStage::AfterWrite {
            // Outlast the former five-second shutdown deadline.
            std::thread::sleep(Duration::from_millis(5300));
        }
        Ok(())
    })));
    let service = JournalService::start(journal, Default::default()).unwrap();
    let hub = SharedJournalHub::from_service(service, GroupCommitCoordinator::default());
    let mut ledger = Ledger::attach_shared(&temp.0, HOME, Default::default(), &records, &hub).unwrap();
    let p = issue(&mut ledger).unwrap();
    ledger.flush_batches().unwrap();
    let start = std::time::Instant::now();
    while ledger.poll_confirmed().unwrap().is_empty() {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(1));
    }
    let r = receipt(&p, FAIR);
    ledger.stage_redeem_attestation(&home, &r).unwrap();
    assert_eq!(ledger.confirmed_balance(7).total_honor, 0);
    assert!(!ledger.confirms_redemption(&home, &r));
    let result = ledger.shutdown();
    hub.shutdown().unwrap();
    let mut recovered = temp.open();
    assert_eq!(recovered.confirmed_balance(7).total_honor, 60);
    assert!(recovered.confirms_redemption(&home, &r));
    assert!(recovered.stage_redeem_attestation(&home, &r).is_err());
    recovered.shutdown().unwrap();
    assert!(matches!(
        result.unwrap().as_slice(),
        [ConfirmedSovereignEvent::SettlementCommitted { grant_id, .. }] if *grant_id == r.outbound_grant_id
    ));
}

#[test]
fn failed_directory_sync_does_not_publish_spendable_rewards_or_passports() {
    let temp = Temp::new("sync");
    let home = peers(HOME);
    let mut journal = Journal::create(&temp.0, [4; 16], Default::default()).unwrap();
    let records = journal.records().clone();
    journal.set_fault_hook(Some(Arc::new(|point| {
        if point.sequence == 2 && point.stage == IoStage::BeforeDirectorySync {
            Err(std::io::Error::other("simulated directory sync failure"))
        } else {
            Ok(())
        }
    })));
    let service = JournalService::start(journal, Default::default()).unwrap();
    let hub = SharedJournalHub::from_service(service, GroupCommitCoordinator::default());
    let open = || Ledger::attach_shared(&temp.0, HOME, Default::default(), &records, &hub).unwrap();
    let mut ledger = open();
    let p = issue(&mut ledger).unwrap();
    ledger.flush_batches().unwrap();
    let poll = |ledger: &mut Ledger| {
        let start = std::time::Instant::now();
        loop {
            match ledger.poll_confirmed() {
                Ok(events) if events.is_empty() => {
                    assert!(start.elapsed() < Duration::from_secs(5));
                    std::thread::sleep(Duration::from_millis(1));
                }
                result => break result,
            }
        }
    };
    assert!(matches!(
        poll(&mut ledger).unwrap().as_slice(),
        [ConfirmedSovereignEvent::PassportCommitted { .. }]
    ));
    let r = receipt(&p, FAIR);
    ledger.stage_redeem_attestation(&home, &r).unwrap();
    issue(&mut ledger).unwrap();
    ledger.flush_batches().unwrap();
    let Err(StoreLedgerError::CommitFailures {
        committed,
        failures,
    }) = poll(&mut ledger)
    else {
        panic!("expected uncertain batch")
    };
    assert_eq!(failures.len(), 2);
    assert!(
        failures
            .iter()
            .all(|(_, e)| matches!(e, JournalError::Published { .. }))
    );
    assert!(committed.is_empty());
    assert_eq!(ledger.confirmed_mark().sequence, 1);
    assert_eq!(ledger.confirmed_balance(7).total_honor, 0);
    assert_eq!(ledger.confirmed_open_visa_count(), 1);
    assert_eq!(ledger.confirmed_redeemed_count(), 0);
    assert!(!ledger.confirms_redemption(&home, &r));
    assert!(issue(&mut ledger).is_err());
    assert!(ledger.stage_redeem_attestation(&home, &r).is_err());
    ledger.shutdown().unwrap();
    hub.shutdown().unwrap();
    drop(hub);

    // The rename survived this simulated failure. Only recovery can establish that.
    let ledger = temp.open();
    assert_eq!(ledger.confirmed_balance(7).total_honor, 60);
    assert_eq!(ledger.confirmed_open_visa_count(), 1);
    assert!(ledger.confirms_redemption(&home, &r));
    ledger.shutdown().unwrap();
}

fn legacy_balance(temp: &Temp) -> (Journal, infinite_store::Records) {
    use infinite_server::sovereign_store::TABLE_SOVEREIGN_ACCOUNT;
    use infinite_store::{RecordKey, Records};

    let mut balance = [0; 40];
    balance[..8].copy_from_slice(&75u64.to_le_bytes());
    let records = Records::from([(
        RecordKey {
            table: TABLE_SOVEREIGN_ACCOUNT,
            id: 7,
        },
        Arc::from(balance),
    )]);
    let journal = Journal::create_with_records(&temp.0, [4; 16], records.clone(), Default::default())
        .unwrap();
    (journal, records)
}

#[test]
fn slow_legacy_migration_waits_for_the_confirmed_balance() {
    let temp = Temp::new("slow-migration");
    let (mut journal, records) = legacy_balance(&temp);
    journal.set_fault_hook(Some(Arc::new(|point| {
        if point.stage == IoStage::BeforeDirectorySync {
            std::thread::sleep(Duration::from_millis(5300));
        }
        Ok(())
    })));
    let service = JournalService::start(journal, Default::default()).unwrap();
    let hub = SharedJournalHub::from_service(service, GroupCommitCoordinator::default());
    let result = Ledger::attach_shared(&temp.0, HOME, Default::default(), &records, &hub);
    hub.shutdown().unwrap();
    let ledger = result.unwrap();
    assert_eq!(ledger.confirmed_balance(7).total_currency, 75);
    assert_eq!(ledger.confirmed_mark().sequence, 1);
    ledger.shutdown().unwrap();
    drop(hub);
    let ledger = temp.open();
    assert_eq!(ledger.confirmed_balance(7).total_currency, 75);
    assert_eq!(ledger.confirmed_mark().sequence, 1);
    ledger.shutdown().unwrap();
}

#[test]
fn uncertain_legacy_migration_cannot_start_a_shared_ledger() {
    let temp = Temp::new("migration");
    let (mut journal, records) = legacy_balance(&temp);
    journal.set_fault_hook(Some(Arc::new(|point| {
        if point.stage == IoStage::BeforeDirectorySync {
            Err(std::io::Error::other("simulated migration sync failure"))
        } else {
            Ok(())
        }
    })));
    let service = JournalService::start(journal, Default::default()).unwrap();
    let hub = SharedJournalHub::from_service(service, GroupCommitCoordinator::default());
    assert!(matches!(
        Ledger::attach_shared(&temp.0, HOME, Default::default(), &records, &hub),
        Err(StoreLedgerError::Journal(JournalError::Published { .. }))
    ));
    assert_eq!(hub.confirmed_mark().sequence, 0);
    hub.shutdown().unwrap();
    drop(hub);
    let ledger = temp.open();
    assert_eq!(ledger.confirmed_balance(7).total_currency, 75);
    ledger.shutdown().unwrap();
}

fn shared(temp: &Temp) -> (Arc<SharedJournalHub>, infinite_store::Records) {
    SharedJournalHub::open_or_create(
        &temp.0,
        [4; 16],
        Default::default(),
        Default::default(),
        infinite_store::AutoCheckpointPolicy::disabled(),
    )
    .unwrap()
}

#[test]
fn duplicate_claim_from_same_shared_snapshot_is_fenced_until_reopen() {
    use infinite_server::sovereign_store::TABLE_OPEN_VISA;
    use infinite_store::{Change, RecordKey, StageError, SubmitError};
    let temp = Temp::new("duplicate");
    let mut ledger = temp.open();
    let r = receipt(&issue(&mut ledger).unwrap(), FAIR);
    ledger.shutdown().unwrap();

    let (hub, rows) = shared(&temp);
    let start = || Ledger::attach_shared(&temp.0, HOME, Default::default(), &rows, &hub);
    let client = hub.register_client();
    assert!(matches!(
        Ledger::attach_shared_client(&temp.0, HOME, Default::default(), &rows, client.clone()),
        Err(StoreLedgerError::Submit(SubmitError::Closed))
    ));
    let mut ledger = start().unwrap();
    assert!(matches!(
        start(),
        Err(StoreLedgerError::Submit(SubmitError::Closed))
    ));
    let home = peers(HOME);
    ledger.stage_redeem_attestation(&home, &r).unwrap();
    let change = |table| Change {
        key: RecordKey { table, id: 1 },
        value: Some(Arc::from([1])),
    };
    assert_eq!(
        client.stage(vec![change(1), change(TABLE_OPEN_VISA)]),
        Err(StageError::Closed)
    );
    let unrelated = client.stage(vec![change(2)]).unwrap();
    assert!(matches!(
        ledger.shutdown().unwrap().as_slice(),
        [ConfirmedSovereignEvent::SettlementCommitted { .. }]
    ));
    // Dropping the writer cannot make the original startup snapshot current again.
    assert!(matches!(
        start(),
        Err(StoreLedgerError::Submit(SubmitError::Closed))
    ));
    hub.shutdown().unwrap();
    assert!(
        client
            .poll_outcomes()
            .unwrap()
            .iter()
            .any(|o| o.tx_id == unrelated && o.result.is_ok())
    );
    drop(client);
    drop(hub);

    let (hub, rows) = shared(&temp);
    assert!(!rows.contains_key(&change(1).key));
    assert!(rows.contains_key(&change(2).key));
    let mut ledger = Ledger::attach_shared(&temp.0, HOME, Default::default(), &rows, &hub).unwrap();
    assert_eq!(ledger.confirmed_balance(7).total_honor, 60);
    assert!(ledger.confirms_redemption(&home, &r));
    assert!(matches!(
        ledger.stage_redeem_attestation(&home, &r),
        Err(StoreLedgerError::Redeem(
            SovereignRedeemError::UnknownOrAlreadyRedeemedVisa
        ))
    ));
    assert!(ledger.shutdown().unwrap().is_empty());
    hub.shutdown().unwrap();
}

#[test]
fn prior_staged_write_blocks_a_stale_projection_even_before_flush() {
    use infinite_server::sovereign_store::TABLE_OPEN_VISA;
    use infinite_store::{Change, RecordKey, SubmitError};
    let temp = Temp::new("stale");
    let (hub, rows) = shared(&temp);
    let writer = hub.register_client();
    writer
        .stage(vec![Change {
            key: RecordKey {
                table: TABLE_OPEN_VISA,
                id: 1,
            },
            value: None,
        }])
        .unwrap();
    assert!(matches!(
        Ledger::attach_shared(&temp.0, HOME, Default::default(), &rows, &hub),
        Err(StoreLedgerError::Submit(SubmitError::Closed))
    ));
    hub.shutdown().unwrap();
}

#[test]
fn shared_recovery_rejects_the_wrong_history_before_claiming_any_tables() {
    let temp = Temp::new("wrong-shared-history");
    temp.open().shutdown().unwrap();
    let wrong = SharedJournalHub::open_or_create(
        &temp.0,
        [5; 16],
        Default::default(),
        Default::default(),
        infinite_store::AutoCheckpointPolicy::disabled(),
    );
    assert!(matches!(
        wrong,
        Err(JournalError::Codec(infinite_store::StoreError::WrongHistory))
    ));
    let (hub, _) = shared(&temp);
    hub.shutdown().unwrap();
}

#[test]
fn shared_recovery_rejects_an_old_unspent_visa_after_a_confirmed_reward() {
    let temp = Temp::new("old-startup-rows");
    let mut ledger = temp.open();
    let r = receipt(&issue(&mut ledger).unwrap(), FAIR);
    ledger.shutdown().unwrap();
    let (hub, old) = shared(&temp);
    let mut ledger = Ledger::attach_shared(&temp.0, HOME, Default::default(), &old, &hub).unwrap();
    let home = peers(HOME);
    ledger.stage_redeem_attestation(&home, &r).unwrap();
    assert!(matches!(
        ledger.shutdown().unwrap().as_slice(),
        [ConfirmedSovereignEvent::SettlementCommitted { .. }]
    ));
    hub.shutdown().unwrap();
    drop(hub);

    // Restoring with a cached snapshot would make a committed visa spendable again.
    let (hub, current) = shared(&temp);
    assert!(Ledger::attach_shared(&temp.0, HOME, Default::default(), &old, &hub).is_err());
    let mut ledger = Ledger::attach_shared(&temp.0, HOME, Default::default(), &current, &hub).unwrap();
    assert!(ledger.confirms_redemption(&home, &r));
    assert_eq!(ledger.confirmed_balance(7).total_honor, 60);
    assert!(ledger.stage_redeem_attestation(&home, &r).is_err());
    assert!(ledger.shutdown().unwrap().is_empty());
    hub.shutdown().unwrap();
}

#[test]
fn automatic_receipt_pruning_preserves_exact_retries_and_out_of_order_visas() {
    use infinite_server::sovereign_store::TABLE_REDEEMED_GRANT;
    let temp = Temp::new("long-history");
    let home = peers(HOME);
    let mut ledger = temp.open();
    let drain = |ledger: &mut Ledger, expected| {
        let until = std::time::Instant::now() + Duration::from_secs(10);
        let mut n = 0;
        while n < expected {
            ledger.flush_batches().unwrap();
            n += ledger.poll_confirmed().unwrap().len();
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(n, expected);
    };
    let late = issue(&mut ledger).unwrap();
    let mut first = None;
    for round in 0..24 {
        let mut batch = Vec::new();
        for account in 1..=100 {
            let (_, passport) = ledger.stage_issue_passport(
                &home, account, "p".into(), HOST, 42, GameArchetype::HeroDefense,
                FAIR, 0, CarriedCharacterSummary::empty_template(), 1, 1000,
            ).unwrap();
            batch.push(receipt(&passport, FAIR));
        }
        drain(&mut ledger, if round == 0 { 101 } else { 100 });
        first.get_or_insert(batch[0]);
        for claim in batch {
            ledger.stage_redeem_attestation(&home, &claim).unwrap();
        }
        drain(&mut ledger, 100);
    }
    let first = first.unwrap();
    let before = ledger.confirmed_balance(1);
    assert_eq!(before.total_honor, 1200);
    assert!(ledger.shutdown().unwrap().is_empty());
    let (hub, rows) = shared(&temp);
    let count = rows.keys().filter(|k| k.table == TABLE_REDEEMED_GRANT).count();
    assert!(count < 2300, "old receipts still occupy {count} rows");
    let mut ledger = Ledger::attach_shared(&temp.0, HOME, Default::default(), &rows, &hub).unwrap();
    assert!(ledger.confirms_redemption(&home, &first));
    let mut changed = first;
    changed.attestation_id += 1;
    peers(HOST).sign_outbound_attestation(&mut changed).unwrap();
    assert!(!ledger.confirms_redemption(&home, &changed));
    assert!(ledger.stage_redeem_attestation(&home, &first).is_err());
    assert_eq!(ledger.confirmed_balance(1), before);
    ledger.stage_redeem_attestation(&home, &receipt(&late, FAIR)).unwrap();
    drain(&mut ledger, 1);
    assert!(ledger.shutdown().unwrap().is_empty());
    hub.shutdown().unwrap();
    drop(hub);
    let mut ledger = temp.open();
    assert_eq!(ledger.confirmed_redeemed_count(), 2401);
    assert_eq!(ledger.confirmed_open_visa_count(), 0);
    assert!(ledger.confirms_redemption(&home, &first));
    while let Some((_, _)) = ledger.stage_prune_redeemed_before(201, 64).unwrap() {
        drain(&mut ledger, 1);
    }
    ledger.shutdown().unwrap();
    let mut ledger = temp.open();
    assert_eq!(ledger.confirmed_redeemed_count(), 1);
    assert_eq!(ledger.confirmed_balance(1), before);
    assert!(!ledger.confirms_redemption(&home, &first));
    assert!(ledger.stage_redeem_attestation(&home, &first).is_err());
    assert_eq!(issue(&mut ledger).unwrap().outbound_grant_id, 2402);
    ledger.shutdown().unwrap();
}
