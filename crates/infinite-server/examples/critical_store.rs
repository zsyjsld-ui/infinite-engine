//! Run with cargo run -p infinite-server --example critical_store.
//! Uses a fresh temporary journal and two synthetic, opaque records.
use infinite_server::critical_store::{
    Confirmation, CriticalStore, Error, Operation, RecordKey, Transaction, Update,
};
use std::{sync::Arc, time::Duration};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    let dir = std::env::temp_dir().join(format!("critical-example-{:016x}", getrandom::u64().unwrap()));
    let mut history = [0u8; 16];
    getrandom::fill(&mut history).unwrap();
    // Create only at first initialization. Keep this history ID across restarts.
    let mut store = CriticalStore::create(&dir, history)?;
    let client = store.client();
    let left = RecordKey { table: 1, id: 41 };
    let right = RecordKey { table: 1, id: 42 };
    // The trusted caller supplies a stable operation ID, the exact expected
    // versions, new values and response. Both records are new in this example.
    let request = Transaction::new(
        Operation { stream: 7, sequence: 1 },
        vec![
            Update { key: left, expected_revision: 0, value: Some(Arc::from([65])) },
            Update { key: right, expected_revision: 0, value: Some(Arc::from([35])) },
        ],
        Arc::from(b"accepted".as_slice()),
    )?;
    let pending = client.try_commit(request.clone())?;
    // Model a lost reply. Dropping the caller does not revoke the queued work.
    drop(pending);
    store.shutdown().await?;

    let mut store = CriticalStore::open_after_restart(&dir, history, Duration::from_secs(45)).await?;
    let client = store.client();
    // Retry the original request, without recomputing it from today's values.
    let receipt = match client.commit(request).await? {
        Confirmation::Committed { receipt, durability } => {
            println!("committed with {durability:?}");
            receipt
        }
        Confirmation::Replayed(receipt) => {
            println!("recovered previous result without applying again");
            receipt
        }
    };
    assert_eq!(receipt.revision, 1);
    assert_eq!(&*receipt.result, b"accepted");
    for (key, expected) in [(left, 65), (right, 35)] {
        let row = client.read(key).await?;
        assert_eq!(row.revision, receipt.revision);
        assert_eq!(row.value.as_deref(), Some([expected].as_slice()));
    }
    println!("revision {}, both records verified", receipt.revision);
    store.shutdown().await?;
    std::fs::remove_dir_all(dir).expect("remove temporary example journal");
    Ok(())
}
