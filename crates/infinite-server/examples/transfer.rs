//! Run with cargo run -p infinite-server --example transfer.
//! Two temporary journals and loopback TCP endpoints only.
use infinite_server::transfer::*;
use std::{sync::Arc,time::Duration};
use tokio::{net::TcpListener,time::{sleep,timeout}};

const ROW: RecordKey = RecordKey { table:1,id:10 };

fn update(expected_revision:u64,value:u8) -> Update {
    Update { key:ROW,expected_revision,value:Some(Arc::from([value])) }
}

// Trusted local policy selects the row. No external side effects in this callback.
async fn propose(reader:Reader, delivery:Delivery) -> Result<Vec<Update>,Error> {
    let [amount] = &*delivery.body else { return Err(Error::Rejected) };
    let row = reader.read(ROW).await?;
    let old = match row.value.as_deref() {
        Some([v]) => *v,
        None => 0,
        _ => return Err(Error::Rejected),
    };
    Ok(vec![update(row.revision,old.checked_add(*amount).ok_or(Error::Rejected)?)])
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(),Error> {
    let tmp = std::env::temp_dir().join(format!("transfer-example-{:016x}",getrandom::u64().unwrap()));
    std::fs::create_dir(&tmp).unwrap();
    let left = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let right = TcpListener::bind("127.0.0.1:0").await.unwrap();
    // Production peers retain their own unique history ID and provision the
    // same secret out of band. Neither IP addresses nor secrets are journaled.
    let mut secret = [0u8;32];
    getrandom::fill(&mut secret).unwrap();
    let mut a = TransferStore::create(tmp.join("a"),[1;16],vec![Link {
        id:7,remote:[2;16],address:right.local_addr().unwrap(),key:secret,
    }])?;
    let mut b = TransferStore::create(tmp.join("b"),[2;16],vec![Link {
        id:7,remote:[1;16],address:left.local_addr().unwrap(),key:secret,
    }])?;
    a.serve(left,|_,_| async { Err(Error::Rejected) })?;
    b.serve(right,propose)?;
    let sender = a.client();
    let local = sender.commit_local(Operation { stream:1,sequence:1 },vec![update(0,100)],Arc::from([])).await?;
    let Confirmation::Committed { receipt, .. } = local else { unreachable!() };
    let op = Operation { stream:7,sequence:1 };
    let staged = sender.stage(op,vec![update(receipt.revision,65)],Arc::from([35])).await?;
    println!("local revision {}, waiting for peer",staged.local_revision);
    timeout(Duration::from_secs(10),async {
        loop {
            if let Status::Delivered { sequence:1, .. } = sender.status(7).await? {
                return Ok::<(),Error>(());
            }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.map_err(|_|Error::Timeout)??;
    assert!(sender.stage(op,vec![update(receipt.revision,65)],Arc::from([35])).await?.replayed);
    assert_eq!(sender.reader().read(ROW).await?.value.as_deref(),Some([65].as_slice()));
    assert_eq!(b.client().reader().read(ROW).await?.value.as_deref(),Some([35].as_slice()));
    println!("confirmed 65 + 35, replay did not transfer again");
    a.shutdown().await?;
    b.shutdown().await?;
    std::fs::remove_dir_all(tmp).expect("remove temporary example journals");
    Ok(())
}
