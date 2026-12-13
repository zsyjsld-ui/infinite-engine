//! Local drill with disposable files and keys. In production start *one*
//! voter per independent host and persist the same group configuration.
use infinite_server::{
    critical_store::{Confirmation,Operation,RecordKey,Transaction,Update},
    quorum::{Group,Layout,Member},
};
use std::{fs,sync::Arc,time::{Duration,Instant}};
use tokio::net::TcpListener;

fn random<const N:usize>() -> [u8;N] {
    let mut bytes=[0;N];
    getrandom::fill(&mut bytes).unwrap();
    bytes
}

#[tokio::main(flavor="current_thread")]
async fn main() {
    let dir=std::env::temp_dir().join(format!("quorum-demo-{:016x}",getrandom::u64().unwrap()));
    fs::create_dir(&dir).unwrap();
    let mut sockets=Vec::new();
    for _ in 0..3 { sockets.push(TcpListener::bind("127.0.0.1:0").await.unwrap()); }
    let members=std::array::from_fn(|i|Member {
        address:sockets[i].local_addr().unwrap(),key:random(),
    });
    let group=Group::new(random(),Layout::Critical,members).unwrap();
    let mut voters=Vec::new();
    for (i,socket) in sockets.into_iter().enumerate() {
        voters.push(group.create_replica(i,dir.join(i.to_string()),socket).unwrap());
    }
    let limit=Duration::from_secs(20);
    let mut primary=group.critical().unwrap();
    let first=primary.wait_active(limit).await.unwrap();
    let mut standby=group.critical().unwrap();
    let key=RecordKey { table:1,id:42 };
    let change=|n:u64|Transaction::new(
        Operation { stream:1,sequence:n },
        vec![Update { key,expected_revision:n-1,value:Some(Arc::from(n.to_le_bytes())) }],
        Arc::from([]),
    ).unwrap();
    first.client.commit(change(1)).await.unwrap();

    let start=Instant::now();
    primary.shutdown().await;
    voters.remove(0).shutdown().await;
    let next=standby.wait_active(limit).await.unwrap();
    assert!(next.term>first.term);
    assert_eq!(next.client.read(key).await.unwrap().revision,1);
    assert!(matches!(next.client.commit(change(1)).await,Ok(Confirmation::Replayed(_))));
    next.client.commit(change(2)).await.unwrap();
    assert_eq!(next.client.read(key).await.unwrap().revision,2);
    println!("automatic takeover in {:?}, replayed 1 and committed 2",start.elapsed());
    standby.shutdown().await;
    for replica in voters { replica.shutdown().await; }
    fs::remove_dir_all(dir).unwrap();
}
