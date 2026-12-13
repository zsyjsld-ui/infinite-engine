use super::*;
use std::{fs, path::PathBuf};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("critical-{:016x}", getrandom::u64().unwrap())))
    }
}
impl Drop for Temp {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

const HISTORY: [u8;16] = [21;16];
fn key(id: u64) -> RecordKey { RecordKey { table: 10, id } }
fn transaction(stream: u64, sequence: u64, revision: u64, first: u8) -> Transaction {
    let update = |id, byte| Update {
        key: key(id), expected_revision: revision, value: Some(Arc::from([byte])),
    };
    Transaction::new(Operation { stream, sequence },
        vec![update(1, first), update(2, 100-first)], Arc::from([sequence as u8, first])).unwrap()
}

#[tokio::test]
async fn simultaneous_retries_have_one_commit_and_competing_writes_have_one_winner() {
    let tmp = Temp::new();
    let mut owner = CriticalStore::create(&tmp.0,HISTORY).unwrap();
    let client = owner.client();
    let mut retries = Vec::new();
    for _ in 0..64 {
        let client = client.clone();
        retries.push(tokio::spawn(async move { client.commit(transaction(11,1,0,70)).await }));
    }
    let mut fresh = 0;
    for job in retries {
        let receipt = match job.await.unwrap().unwrap() {
            Confirmation::Committed { receipt, .. } => { fresh += 1; receipt }
            Confirmation::Replayed(receipt) => receipt,
        };
        assert_eq!(receipt.revision, 1);
    }
    assert_eq!(fresh, 1);
    let mut competing = Vec::new();
    for stream in 12..=75 {
        competing.push(client.try_commit(transaction(stream,1,1,stream as u8)).unwrap());
    }
    let mut winner = None;
    for ticket in competing {
        match ticket.wait().await {
            Ok(Confirmation::Committed { receipt, .. }) => {
                assert!(winner.replace(receipt.operation.stream as u8).is_none());
            }
            Err(Error::Transaction(TransactionError::VersionConflict { actual:2, .. })) => {}
            other => panic!("unexpected competing write: {other:?}"),
        }
    }
    let first = winner.unwrap();
    assert_eq!(client.read(key(1)).await.unwrap().value.as_deref(), Some([first].as_slice()));
    assert_eq!(client.read(key(2)).await.unwrap().value.as_deref(), Some([100-first].as_slice()));
    owner.shutdown().await.unwrap();
}

#[tokio::test]
async fn missing_ack_does_not_cancel_and_shutdown_drains_every_client() {
    let tmp = Temp::new();
    let mut owner = CriticalStore::create(&tmp.0,HISTORY).unwrap();
    let client = owner.client();
    let other = client.clone();
    drop(client.try_commit(transaction(17,1,0,60)).unwrap());
    let probe = other.try_read(key(1)).unwrap();
    let pending = client.try_commit(transaction(17,2,1,50)).unwrap();
    owner.shutdown().await.unwrap();
    assert_eq!(probe.wait().await.unwrap().revision, 1);
    assert!(matches!(pending.wait().await, Ok(Confirmation::Committed{ .. })));
    assert!(matches!(other.try_commit(transaction(17,3,2,40)), Err(Error::Closed)));
    assert!(matches!(owner.shutdown().await, Err(Error::Closed)));
    let mut reopened = CriticalStore::open_after_restart(&tmp.0,HISTORY,Duration::from_secs(5)).await.unwrap();
    let client = reopened.client();
    let ack = client.last_receipt(17).await.unwrap().unwrap();
    assert_eq!(ack.revision, 2);
    assert_eq!(client.commit(transaction(17,2,1,50)).await.unwrap(), Confirmation::Replayed(ack));
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn bounded_queue_never_claims_an_unpublished_write_and_stop_can_resume() {
    let tmp = Temp::new();
    let log = CriticalJournal::create(&tmp.0,HISTORY).unwrap();
    // Gate the real worker before it sees its queue.
    let (tx, rx) = mpsc::sync_channel(1);
    let (done, finished) = oneshot::channel();
    let client = CriticalClient(Arc::new(Mutex::new(Some(tx))));
    let mut owner = CriticalStore { client: client.clone(), finished:Some(finished) };
    let mut ticket = client.try_commit(transaction(5,1,0,90)).unwrap();
    assert!(ticket.try_result().is_none());
    assert!(matches!(client.try_commit(transaction(6,1,0,80)), Err(Error::Full)));
    assert!(tokio::time::timeout(Duration::from_millis(20), owner.shutdown()).await.is_err());
    assert!(matches!(client.try_read(key(1)), Err(Error::Closed)));
    assert!(ticket.try_result().is_none());
    assert!(log.last_receipt(5).unwrap().is_none());
    assert_eq!(log.read(key(1)).unwrap().revision, 0);
    done.send(run(log,rx)).unwrap();
    owner.shutdown().await.unwrap();
    assert!(matches!(ticket.try_result(), Some(Ok(Confirmation::Committed { .. }))));
    let log = CriticalJournal::open(&tmp.0,HISTORY).unwrap();
    assert!(log.last_receipt(6).unwrap().is_none());
}

#[tokio::test]
async fn refuses_live_writer_wrong_history_or_missing_directory() {
    let tmp = Temp::new();
    let open = |history, ms| CriticalStore::open_after_restart(&tmp.0,history,Duration::from_millis(ms));
    assert!(open(HISTORY,5000).await.is_err());
    assert!(!tmp.0.exists());
    let mut owner = CriticalStore::create(&tmp.0,HISTORY).unwrap();
    assert!(matches!(open(HISTORY,150).await, Err(Error::Timeout)));
    owner.shutdown().await.unwrap();
    assert!(matches!(open([22;16],5000).await, Err(Error::Transaction(TransactionError::WrongHistory))));
}

#[tokio::test]
#[ignore = "uses the production 30-second stale writer interval after a process exit"]
async fn critical_recovers_after_exit_before_ack() {
    const CHILD: &str = "INFINITE_CRITICAL_TEST_NEW_DIR";
    if let Some(dir) = std::env::var_os(CHILD) {
        let owner = CriticalStore::create(dir,HISTORY).unwrap();
        let client = owner.client();
        let seed = client.commit(transaction(5,1,0,80)).await.unwrap();
        assert!(matches!(seed, Confirmation::Committed { .. }));
        let change = client.commit(transaction(5,2,1,65)).await.unwrap();
        let Confirmation::Committed { receipt, durability } = change else { panic!() };
        eprintln!("durability {durability:?}, revision {}. Exiting before application acknowledgement.",receipt.revision);
        // No network reply, shutdown or Rust destructor runs.
        std::process::exit(81);
    }
    let tmp = Temp::new();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--nocapture", "critical_recovers_after_exit_before_ack"])
        .env(CHILD, &tmp.0).status().unwrap();
    assert_eq!(status.code(), Some(81));
    assert!(tmp.0.join("writer.lock").exists());
    let t = std::time::Instant::now();
    let mut owner = CriticalStore::open_after_restart(&tmp.0,HISTORY,Duration::from_secs(45)).await.unwrap();
    let client = owner.client();
    let ack = client.last_receipt(5).await.unwrap().unwrap();
    assert_eq!(ack.revision, 2);
    assert_eq!(&*ack.result, &[2,65]);
    assert_eq!(client.commit(transaction(5,2,1,65)).await.unwrap(), Confirmation::Replayed(ack));
    assert!(matches!(client.commit(transaction(5,2,1,50)).await, Err(Error::Transaction(TransactionError::ReusedOperation))));
    for (id, value) in [(1,65), (2,35)] {
        let row = client.read(key(id)).await.unwrap();
        assert_eq!(row.revision, 2);
        assert_eq!(row.value.as_deref(), Some([value].as_slice()));
    }
    eprintln!("reopened in {:?}, restored 65 + 35, retry replayed revision 2, mismatched request rejected", t.elapsed());
    owner.shutdown().await.unwrap();
}
