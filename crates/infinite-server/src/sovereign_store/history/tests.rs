use super::*;
use infinite_cluster::RealmTrustTier;
use infinite_store::{IoStage, JournalOptions};
use std::time::{Duration, Instant};

fn sample() -> Records {
    let mut records = Records::new();
    let day = DailyHonor { row_id: 1, account: 7, day: 0, used: 0, currency: 0, xp: 0 }.change();
    records.insert(day.key, day.value.unwrap());
    records.insert(RecordKey { table: TABLE_SOVEREIGN_ACCOUNT, id: 7 },
        SovereignPlayerBalance::fresh(7).encode(OpeningBalance::default()));
    for grant_id in 1..=(HOT as u64 + SPAN) {
        let r = DurableRedeemedRecord {
            grant_id, attestation_id: grant_id, local_account_id: 7, accepted_honor: 0, completed_ms: 42,
        };
        records.insert(key(grant_id), r.signed_record([grant_id as u8; 32]));
    }
    records
}

#[test]
fn packed_proofs_reject_truncation_overlap_and_uncovered_credits() {
    let mut records = sample();
    let mut h = Projection::read(&records).unwrap().confirmed_redeemed;
    let edit = h.compact().unwrap();
    for change in h.changes(&edit) {
        if let Some(value) = change.value {
            records.insert(change.key, value);
        } else {
            records.remove(&change.key);
        }
    }
    assert_eq!(Projection::read(&records).unwrap().confirmed_redeemed.len(), HOT + SPAN as usize);
    let valid = records[&key(1)].to_vec();
    let bad = |data: &Records| assert!(matches!(Projection::read(data), Err(Bad)));
    for len in [4, 5, valid.len() - 1] {
        records.insert(key(1), Arc::from(&valid[..len]));
        bad(&records);
    }
    for (pos, byte) in [(0, 0), (4, 3), (4 + WIDTH, 1), (4 + WIDTH, 255), (4 + 17, 1)] {
        let mut changed = valid.clone();
        changed[pos] = byte;
        records.insert(key(1), changed.into());
        bad(&records);
    }
    records.insert(key(1), valid.into());
    records.insert(key(7), sample()[&key(7)].clone());
    bad(&records);
}

#[test]
fn uncertain_pack_does_not_publish_or_forget_old_proofs() {
    let path = std::env::temp_dir().join(format!("history-{:016x}", getrandom::u64().unwrap()));
    let records = sample();
    let mut journal = Journal::create_with_records(&path, [7;16], records.clone(), JournalOptions::default()).unwrap();
    journal.set_fault_hook(Some(Arc::new(|point| {
        if point.stage == IoStage::BeforeDirectorySync {
            Err(std::io::Error::other("lost directory sync"))
        } else { Ok(()) }
    })));
    let service = JournalService::start(journal, Default::default()).unwrap();
    let hub = SharedJournalHub::from_service(service, GroupCommitCoordinator::default());
    let mut ledger = DurableSovereignLedger::attach_shared(
        &path, RealmId(1), Default::default(), &records, &hub,
    ).unwrap();
    let mut home = FederationPeerRegistry::new(RealmId(1), [1;32]);
    home.upsert_peer(RealmId(2), "host", [2;32], RealmTrustTier::NormalizedMegaEvent);
    ledger.stage_issue_passport(&home, 7, "player".into(), RealmId(2), 1,
        GameArchetype::HeroDefense, CrossRealmMode::FairTemplate, 0,
        CarriedCharacterSummary::empty_template(), 1, 1000).unwrap();
    ledger.flush_batches().unwrap();
    assert_eq!(ledger.confirmed_redeemed.packed, 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match ledger.poll_confirmed() {
            Ok(events) if events.is_empty() => {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(StoreLedgerError::CommitFailures { committed, failures }) => {
                assert!(committed.is_empty());
                assert_eq!(failures.len(), 2);
                assert!(failures.iter().all(|(_, e)| matches!(e, JournalError::Published { .. })));
                break;
            }
            _ => panic!("expected uncertain publication"),
        }
    }
    assert_eq!(ledger.confirmed_open_visa_count(), 0);
    assert_eq!(ledger.confirmed_redeemed.packed, 0);
    assert_eq!(ledger.confirmed_redeemed_count(), HOT + SPAN as usize);
    ledger.shutdown().unwrap();
    hub.shutdown().unwrap();
    drop(hub);
    let ledger = DurableSovereignLedger::open_or_create(&path, [7;16], RealmId(1), Default::default()).unwrap();
    assert_eq!(ledger.confirmed_open_visa_count(), 1);
    assert!(ledger.confirmed_redeemed.packed > 0);
    assert_eq!(ledger.confirmed_redeemed_count(), HOT + SPAN as usize);
    ledger.shutdown().unwrap();
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn sparse_manual_pruning_bounds_rewrites_and_moves_each_page_key() {
    let mut records = Records::new();
    let mut history = History::default();
    for block in 0..20 {
        let mut page = HEADER.to_vec();
        for slot in 1..SPAN {
            let mut row = [0; WIDTH];
            row[0] = slot as u8;
            row[1..9].copy_from_slice(&7_u64.to_le_bytes());
            row[9..17].copy_from_slice(&slot.to_le_bytes());
            page.extend_from_slice(&row);
        }
        let id = block * SPAN + 1;
        let page = Arc::from(page);
        history.restore(id, &page, |_, _, _| Ok(())).unwrap();
        records.insert(key(id), page);
    }
    let mut commits = 0;
    while let Some(edit) = history.prune(2, 1024) {
        let changes = history.changes(&edit);
        let bytes = changes.iter().filter_map(|c| c.value.as_ref()).map(|v| v.len()).sum::<usize>();
        assert!(bytes <= 128 * 1024);
        for change in changes {
            if let Some(value) = change.value {
                assert!(records.insert(change.key, value).is_none());
            } else {
                assert!(records.remove(&change.key).is_some());
            }
        }
        history.apply(edit);
        commits += 1;
        assert!(commits <= 20);
    }
    assert!(commits > 1);
    let mut recovered = History::default();
    for (k, page) in &records {
        recovered.restore(k.id, page, |_, _, _| Ok(())).unwrap();
    }
    assert_eq!(recovered.len(), 20 * 126);
    for block in 0..20 {
        assert!(!recovered.contains(block * SPAN + 1));
        assert!(recovered.contains(block * SPAN + 2));
        assert!(recovered.contains(block * SPAN + 127));
    }
}

#[test]
fn a_late_grant_can_move_a_packed_key_past_unsigned_legacy_rows() {
    let mut records = sample();
    let legacy = DurableRedeemedRecord {
        grant_id: 1, attestation_id: u32::from_le_bytes(*HEADER) as u64,
        local_account_id: 7, accepted_honor: 0, completed_ms: 42,
    };
    records.insert(key(1), legacy.encode());
    let late = records.remove(&key(2)).unwrap();
    let signed = DurableRedeemedRecord { grant_id: 3, ..legacy }.signed_record([3; 32]);
    records.insert(key(3), signed);
    for id in 2177..=2304 {
        records.insert(key(id), DurableRedeemedRecord { grant_id: id, ..legacy }.signed_record([7; 32]));
    }
    for start in [3, 2] {
        if start == 2 { records.insert(key(2), late.clone()); }
        let mut h = Projection::read(&records).unwrap().confirmed_redeemed;
        let edit = h.compact().unwrap();
        for change in h.changes(&edit) {
            if let Some(value) = change.value {
                records.insert(change.key, value);
            } else {
                records.remove(&change.key);
            }
        }
        h.apply(edit);
        assert_eq!(records[&key(1)], legacy.encode());
        assert_eq!(first(0, &records[&key(start)]), start);
        let recovered = Projection::read(&records).unwrap().confirmed_redeemed;
        assert_eq!(recovered.len(), h.len());
        assert_eq!(recovered.packed, h.packed);
        for id in 1..=2304 {
            assert_eq!(recovered.contains(id), start == 2 || id != 2);
        }
    }
}
