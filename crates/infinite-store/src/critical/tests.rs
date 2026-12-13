use super::*;
use std::{fs, path::PathBuf, sync::atomic::{AtomicU64, Ordering}};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        Self(std::env::temp_dir().join(format!("ict-{}-{stamp}-{}", std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed))))
    }
    fn create(&self) -> CriticalJournal { CriticalJournal::create(&self.0, [1;16]).unwrap() }
    fn open(&self) -> CriticalJournal { CriticalJournal::open(&self.0, [1;16]).unwrap() }
}
impl Drop for Temp {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

fn key(id: u64) -> RecordKey { RecordKey { table: 1, id } }
fn put(id: u64, expected_revision: u64, value: u8) -> Update {
    Update { key: key(id), expected_revision, value: Some(Arc::from([value])) }
}
fn tx(stream: u64, sequence: u64, updates: Vec<Update>) -> Transaction {
    Transaction::new(Operation { stream, sequence }, updates, Arc::from(b"ok".as_slice())).unwrap()
}
fn written(outcome: Result<Confirmation, Error>) -> Receipt {
    let Confirmation::Committed { receipt, .. } = outcome.unwrap() else { panic!("expected fresh commit") };
    receipt
}

#[test]
fn lost_ack_is_replayable_across_recovery_and_stale_requests_cannot_advance() {
    let tmp = Temp::new();
    let mut log = tmp.create();
    let original = tx(4, 1, vec![put(2,0,20),put(1,0,10)]);
    let ack = written(log.commit(&original));
    assert_eq!(ack.revision, 1);
    log.0.checkpoint().unwrap();
    log.close().unwrap();
    assert!(matches!(CriticalJournal::open(&tmp.0, [2;16]), Err(Error::WrongHistory)));
    let mut log = tmp.open();
    assert_eq!(log.last_receipt(4).unwrap(), Some(ack.clone()));
    assert_eq!(log.commit(&tx(4,1,vec![put(1,0,10),put(2,0,20)])).unwrap(),
        Confirmation::Replayed(ack));
    let mut changed_result = original.clone();
    changed_result.result = Arc::from([1]);
    assert!(matches!(log.commit(&changed_result), Err(Error::ReusedOperation)));
    assert!(matches!(log.commit(&tx(4,1,vec![put(1,0,12)])), Err(Error::ReusedOperation)));
    assert!(matches!(log.commit(&tx(4,3,vec![put(1,1,12)])), Err(Error::SequenceGap)));
    let stale = tx(4,2,vec![put(1,1,11),put(2,0,19)]);
    assert!(matches!(log.commit(&stale), Err(Error::VersionConflict { actual: 1, .. })));
    assert_eq!(log.read(key(1)).unwrap().value.as_deref(), Some([10].as_slice()));
    let next = tx(4,2,vec![put(1,1,11),put(2,1,19)]);
    assert_eq!(written(log.commit(&next)).revision, 2);
    assert!(matches!(log.commit(&original), Err(Error::Superseded)));
    log.close().unwrap();
    let log = tmp.open();
    assert_eq!(log.read(key(1)).unwrap().value.as_deref(), Some([11].as_slice()));
    assert_eq!(log.read(key(2)).unwrap().value.as_deref(), Some([19].as_slice()));
    assert_eq!(log.0.mark().sequence, 2);
}

#[test]
fn coalesces_disjoint_writes_and_rechecks_overlaps_in_order() {
    let tmp = Temp::new();
    let mut log = tmp.create();
    let mut group: Vec<_> = (1..=32).map(|i| tx(i,1,vec![put(i,0,7)])).collect();
    group.push(group[0].clone());
    group.push(tx(33,1,vec![put(1,0,9),put(44,0,1)]));
    group.push(tx(1,2,vec![put(2,1,9)]));
    let out = log.commit_batch(&group);
    assert_eq!(out.len(), 35);
    for r in &out[..32] { assert_eq!(written(r.clone()).revision, 1); }
    assert!(matches!(out[32], Ok(Confirmation::Replayed(_))));
    assert!(matches!(out[33], Err(Error::VersionConflict { actual:1, .. })));
    assert_eq!(written(out[34].clone()).revision, 2);
    assert_eq!(log.read(key(44)).unwrap(), VersionedValue::default());
    assert_eq!(log.last_receipt(33).unwrap(), None);
    assert_eq!(log.0.retained_log_files(), 2);
}

#[test]
fn tombstone_survives_restart_and_empty_is_distinct_from_deleted() {
    let tmp = Temp::new();
    let mut log = tmp.create();
    written(log.commit(&tx(1,1,vec![put(1,0,5)])));
    let empty = Update { key: key(1), expected_revision: 1, value: Some(Arc::from([])) };
    written(log.commit(&tx(1,2,vec![empty])));
    assert_eq!(log.read(key(1)).unwrap().value.as_deref(), Some([].as_slice()));
    written(log.commit(&tx(1,3,vec![Update { key:key(1), expected_revision:2, value:None }])));
    log.close().unwrap();
    let mut log = tmp.open();
    assert_eq!(log.read(key(1)).unwrap(), VersionedValue { revision:3, value:None });
    assert!(matches!(log.commit(&tx(2,1,vec![put(1,0,7)])), Err(Error::VersionConflict{ actual:3, .. })));
    assert_eq!(written(log.commit(&tx(2,1,vec![put(1,3,7)]))).revision, 4);
}

#[test]
fn rejects_malformed_history_and_invalid_or_unbounded_requests() {
    let tmp = Temp::new();
    let op = Operation { stream:1, sequence:1 };
    let make = |v| Transaction::new(op,v,Arc::from([]));
    let mut bad = put(1,0,9);
    bad.key = HEADER;
    assert!(matches!(make(vec![bad]), Err(Error::InvalidRequest)));
    assert!(matches!(make(vec![put(1,0,1),put(1,0,2)]), Err(Error::InvalidRequest)));
    assert!(matches!(make(vec![]), Err(Error::InvalidRequest)));
    assert!(matches!(make(vec![put(1,0,1);65]), Err(Error::Oversize)));
    let big = Update { key:key(3), expected_revision:0, value:Some(vec![0;MAX_BYTES].into()) };
    assert!(matches!(make(vec![big]), Err(Error::Oversize)));
    assert!(CriticalJournal::open(&tmp.0,[1;16]).is_err());
    assert!(!tmp.0.exists());
    let mut log = tmp.create();
    let change = Change { key:stream_key(1), value:Some(Arc::from([1;8])) };
    log.0.commit(log.0.mark(), &[change]).unwrap();
    log.close().unwrap();
    assert!(matches!(CriticalJournal::open(&tmp.0,[1;16]), Err(Error::InvalidRecords)));
}

#[cfg(feature="fault-injection")]
#[test]
fn publication_failure_never_returns_success_and_reopen_decides_both_sides() {
    use crate::IoStage;
    for stage in [IoStage::BeforePublish, IoStage::AfterPublish, IoStage::BeforeDirectorySync] {
        let tmp = Temp::new();
        let mut log = tmp.create();
        let original = tx(1,1,vec![put(1,0,5),put(2,0,10)]);
        written(log.commit(&original));
        let next = tx(1,2,vec![put(1,1,6),put(2,1,9)]);
        log.0.set_fault_hook(Some(Arc::new(move |point| {
            if point.stage == stage { return Err(std::io::Error::other("injected fault")); }
            Ok(())
        })));
        let published = stage != IoStage::BeforePublish;
        let result = log.commit(&next);
        if published { assert!(matches!(result, Err(Error::Uncertain(_)))); }
        else { assert!(matches!(result, Err(Error::Storage(_)))); }
        assert!(matches!(log.read(key(1)), Err(Error::Stopped)));
        assert!(matches!(log.last_receipt(1), Err(Error::Stopped)));
        assert!(matches!(log.commit(&next), Err(Error::Stopped)));
        drop(log);
        let mut log = tmp.open();
        let expected = if published { 2 } else { 1 };
        assert_eq!(log.read(key(1)).unwrap().revision, expected);
        assert_eq!(log.read(key(2)).unwrap().revision, expected);
        assert_eq!(log.last_receipt(1).unwrap().unwrap().operation.sequence, expected);
        assert_eq!(matches!(log.commit(&next).unwrap(), Confirmation::Replayed(_)), published);
        assert_eq!(log.0.mark().sequence, 2);
    }
}

#[test]
fn a_full_journal_does_not_block_an_independent_update_or_consume_the_rejected_id() {
    let tmp = Temp::new();
    let seed = Records::from([(HEADER, Arc::from(FORMAT))]);
    let options = JournalOptions { max_live_bytes: 100, ..JournalOptions::default() };
    let mut log = CriticalJournal(Journal::create_with_records(&tmp.0, [1;16], seed, options).unwrap());
    written(log.commit(&tx(1,1,vec![put(1,0,5)])));
    let group = [tx(2,1,vec![put(2,0,9)]),tx(1,2,vec![put(1,1,4)])];
    let out = log.commit_batch(&group);
    assert!(matches!(&out[0], Err(Error::Storage(e)) if matches!(&**e,JournalError::LiveLimit)));
    assert_eq!(written(out[1].clone()).revision, 2);
    assert_eq!(log.last_receipt(2).unwrap(), None);
    assert_eq!(log.read(key(2)).unwrap(), VersionedValue::default());
    log.close().unwrap();
    let mut reopened = tmp.open();
    assert_eq!(written(reopened.commit(&group[0])).revision, 3);
}

#[cfg(feature="fault-injection")]
#[test]
fn critical_child_exits_on_each_side_of_publication() {
    use crate::IoStage;
    const DIR: &str = "INFINITE_CRITICAL_FAULT_TEST_DIR";
    const AFTER: &str = "INFINITE_CRITICAL_FAULT_AFTER";
    if let Some(dir) = std::env::var_os(DIR) {
        let mut log = CriticalJournal::create(dir,[1;16]).unwrap();
        written(log.commit(&tx(1,1,vec![put(1,0,80),put(2,0,20)])));
        let stage = if std::env::var(AFTER).unwrap() == "1" {
            IoStage::AfterPublish
        } else { IoStage::AfterFileSync };
        log.0.set_fault_hook(Some(Arc::new(move |point| {
            if point.stage == stage { std::process::exit(82); }
            Ok(())
        })));
        let _ = log.commit(&tx(1,2,vec![put(1,1,65),put(2,1,35)]));
        panic!("expected injected process exit");
    }
    for (after, revision, first) in [("0",1,80),("1",2,65)] {
        let tmp = Temp::new();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("critical_child_exits_on_each_side_of_publication")
            .env(DIR, &tmp.0).env(AFTER, after).status().unwrap();
        assert_eq!(status.code(), Some(82));
        // Read-only recovery needs no write lease. The server test separately
        // exercises restart through the production lease and a lost reply.
        let recovered = crate::recover(&tmp.0,JournalOptions::default()).unwrap();
        assert_eq!(recovered.mark.sequence, revision);
        validate(&recovered.records,revision,&[]).unwrap();
        let receipt = Receipt::decode(1,&recovered.records[&stream_key(1)]).unwrap();
        assert_eq!(receipt.operation.sequence, revision);
        for (id,value) in [(1,first),(2,100-first)] {
            let row = &recovered.records[&key(id)];
            assert_eq!(number(row).unwrap(),revision);
            assert_eq!(&row[9..],&[value]);
        }
    }
}

#[test]
#[ignore = "exercises 640 real WAL publications and automatic checkpoint compaction"]
fn critical_checkpoint_load_and_recovery() {
    let tmp = Temp::new();
    let mut log = tmp.create();
    let start = std::time::Instant::now();
    for round in 1..=20 {
        for batch in 0..32 {
            let revision = (round-1)*32 + batch+1;
            let previous = if round == 1 { 0 } else { revision-32 };
            let requests: Vec<_> = (1..=32).map(|index| {
                let id = batch*32 + index;
                tx(id,round,vec![put(id,previous,round as u8),put(id+1024,previous,100-round as u8)])
            }).collect();
            for result in log.commit_batch(&requests) {
                assert_eq!(written(result).revision,revision);
            }
            for result in log.commit_batch(&requests) {
                assert!(matches!(result,Ok(Confirmation::Replayed(_))));
            }
        }
    }
    assert_eq!(log.0.mark().sequence,640);
    log.close().unwrap();
    let log = tmp.open();
    assert!(log.0.retained_log_files() <= 128);
    for id in 1..=1024 {
        let ack = log.last_receipt(id).unwrap().unwrap();
        assert_eq!(ack.operation.sequence,20);
        for (key_id,value) in [(id,20),(id+1024,80)] {
            let row = log.read(key(key_id)).unwrap();
            assert_eq!(row.revision,ack.revision);
            assert_eq!(row.value.as_deref(),Some([value].as_slice()));
        }
    }
    eprintln!("1024 streams, 20480 commits, 20480 replays, 640 frames, {} frames after compaction, 2048 values verified in {:?}",
        log.0.retained_log_files(),start.elapsed());
}
