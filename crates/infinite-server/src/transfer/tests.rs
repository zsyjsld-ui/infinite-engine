mod items;

use super::*;
use std::{fs, path::PathBuf, time::Instant};
use tokio::{net::TcpListener, time::{sleep,timeout}};

const A: History = [1;16];
const B: History = [2;16];
const C: History = [3;16];
const WAIT: Duration = Duration::from_secs(10);

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("transfer-{:016x}",getrandom::u64().unwrap()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn dir(&self, id: History) -> PathBuf { self.0.join(id[0].to_string()) }
}
impl Drop for Temp {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

fn op(stream: u64, sequence: u64) -> Operation { Operation { stream,sequence } }
fn key(id:u64) -> RecordKey { RecordKey { table:1,id } }
fn set(id:u64, expected_revision:u64, n:u8) -> Update {
    Update { key:key(id),expected_revision,value:Some(Arc::from([n])) }
}
fn link(id:u64,remote:History,address:SocketAddr) -> Link { Link { id,remote,address,key:[id as u8;32] } }
async fn listen() -> TcpListener { TcpListener::bind("127.0.0.1:0").await.unwrap() }
async fn value(c:&TransferClient, id:u64) -> (u64,u8) {
    let v = c.reader().read(key(id)).await.unwrap();
    (v.revision,v.value.map_or(0, |x| x[0]))
}

async fn credit(reader:Reader, delivery:Delivery) -> Result<Vec<Update>,Error> {
    let id = delivery.operation.stream;
    let current = reader.read(key(id)).await?;
    let n = current.value.map_or(0, |x| x[0]);
    let [amount] = &*delivery.body else { return Err(Error::Rejected) };
    Ok(vec![set(id,current.revision,n.checked_add(*amount).ok_or(Error::Rejected)?)])
}
async fn reject(_:Reader, _:Delivery) -> Result<Vec<Update>,Error> { Err(Error::Rejected) }

async fn delivered(c:&TransferClient,id:u64,expected:u64) -> u64 {
    timeout(WAIT,async {
        loop {
            if let Status::Delivered { sequence,remote_revision,.. } = c.status(id).await.unwrap() {
                if sequence == expected { return remote_revision; }
            }
            sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap()
}

#[tokio::test]
async fn tcp_partition_preserves_pending_debit_and_healthy_peer_progress() {
    let tmp = Temp::new();
    let (a,b,c) = (listen().await,listen().await,listen().await);
    let address = a.local_addr().unwrap();
    let mut source = TransferStore::create(tmp.dir(A), A, vec![
        link(7,B,b.local_addr().unwrap()),link(8,C,c.local_addr().unwrap())]).unwrap();
    let mut slow = TransferStore::create(tmp.dir(B), B, vec![link(7,A,address)]).unwrap();
    let mut healthy = TransferStore::create(tmp.dir(C), C, vec![link(8,A,address)]).unwrap();
    source.serve(a,reject).unwrap();
    healthy.serve(c,credit).unwrap();
    let db = source.client();
    db.commit_local(op(7,1),vec![set(7,0,100),set(8,0,80)],Arc::from([])).await.unwrap();
    let first = db.stage(op(7,1),vec![set(7,1,65)],Arc::from([35])).await.unwrap();
    drop(timeout(WAIT,b.accept()).await.unwrap().unwrap());
    assert!(!first.replayed);
    assert_eq!(value(&db,7).await,(2,65));
    assert!(db.stage(op(7,1),vec![set(7,1,65)],Arc::from([35])).await.unwrap().replayed);
    assert!(db.stage(op(7,1),vec![set(7,1,65)],Arc::from([36])).await.is_err());
    assert!(matches!(db.stage(op(7,2),vec![set(7,2,60)],Arc::from([5])).await, Err(Error::Pending)));
    db.stage(op(8,1),vec![set(8,1,60)],Arc::from([20])).await.unwrap();
    assert_eq!(delivered(&db,8,1).await,1);
    assert_eq!(value(&healthy.client(),8).await,(1,20));
    assert!(matches!(db.status(7).await.unwrap(),Status::Pending { sequence:1,.. }));
    assert!(db.failures(7).unwrap() > 0);
    slow.serve(b,credit).unwrap();
    assert_eq!(delivered(&db,7,1).await,1);
    assert_eq!(value(&slow.client(),7).await,(1,35));
    db.stage(op(7,2),vec![set(7,2,60)],Arc::from([5])).await.unwrap();
    assert_eq!(delivered(&db,7,2).await,2);
    assert_eq!(value(&slow.client(),7).await,(2,40));
    assert_eq!(value(&db,7).await.1,60);
    source.shutdown().await.unwrap();
    healthy.shutdown().await.unwrap();
    slow.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_checks_peer_binding_domain_and_private_namespaces() {
    let tmp = Temp::new();
    let addr = listen().await.local_addr().unwrap();
    let mut source = TransferStore::create(tmp.dir(A), A, vec![link(7,B,addr)]).unwrap();
    let db = source.client();
    assert!(db.commit_local(op(OUT|7,1),vec![set(7,0,6)],Arc::from([])).await.is_err());
    let mut private = set(7,0,60);
    private.key.table = PRIVATE;
    assert!(db.stage(op(7,1),vec![private],Arc::from([40])).await.is_err());
    assert!(db.stage(op(7,1),vec![set(7,0,60)],vec![0;MAX_BODY+1].into()).await.is_err());
    assert!(db.stage(op(7,1),vec![set(7,1,60)],Arc::from([40])).await.is_err());
    assert_eq!(db.status(7).await.unwrap(), Status::Idle);
    assert_eq!(value(&db,7).await,(0,0));
    db.stage(op(7,1),vec![set(7,0,60)],Arc::from([40])).await.unwrap();
    source.shutdown().await.unwrap();
    assert!(CriticalStore::open(tmp.dir(A),A).is_err());
    for (id,peer) in [(7,C),(8,B)] {
        let bad = TransferStore::open_after_restart(tmp.dir(A),A,vec![link(id,peer,addr)],WAIT).await;
        assert!(matches!(bad,Err(Error::InvalidLink)));
    }
    let mut source = TransferStore::open_after_restart(tmp.dir(A),A,vec![link(7,B,addr)],WAIT).await.unwrap();
    assert_eq!(source.client().status(7).await.unwrap(),Status::Pending { sequence:1,local_revision:1 });
    source.shutdown().await.unwrap();
}

async fn frame(bytes: &[u8]) -> wire::Frame { wire::Frame::read(&mut &*bytes).await.unwrap() }

#[tokio::test]
async fn inbound_commit_requires_valid_delivery_and_exact_durable_reply() {
    let tmp = Temp::new();
    let addr = listen().await.local_addr().unwrap();
    let outbound = link(7,B,addr);
    let mut target = TransferStore::create(tmp.dir(B),B,vec![link(7,A,addr)]).unwrap();
    let db = target.client();
    let message = |sequence,body| wire::Message::new(A,&outbound,&Receipt {
        operation:op(OUT|7,sequence),revision:sequence,fingerprint:[3;32],
        result:[B.as_slice(),&[body]].concat().into(),
    }).unwrap();
    let first = message(1,35);
    let bytes = first.encode(&outbound).unwrap();
    assert_ne!(bytes,first.encode(&outbound).unwrap());
    let handler: Arc<network::Planner> = Arc::new(|view,d| Box::pin(credit(view,d)));
    let denied: Arc<network::Planner> = Arc::new(|view,d| Box::pin(reject(view,d)));
    let mut forged = bytes.clone();
    *forged.last_mut().unwrap() ^= 1;
    assert!(db.receive(frame(&forged).await,&*handler).await.is_err());
    assert!(db.receive(frame(&message(2,8).encode(&outbound).unwrap()).await,&*handler).await.is_err());
    let refusal = db.receive(frame(&bytes).await,&*denied).await.unwrap();
    assert!(matches!(first.verify(&outbound,frame(&refusal).await),Err(Error::Rejected)));
    let conflict: Arc<network::Planner> = Arc::new(|_,_| Box::pin(async { Ok(vec![set(7,123,88)]) }));
    assert!(db.receive(frame(&bytes).await,&*conflict).await.is_err());
    assert_eq!(value(&db,7).await,(0,0));
    let mut ack = db.receive(frame(&bytes).await,&*handler).await.unwrap();
    assert_eq!(first.verify(&outbound,frame(&ack).await).unwrap(),1);
    assert!(message(2,35).verify(&outbound,frame(&ack).await).is_err());
    assert!(message(1,36).verify(&outbound,frame(&ack).await).is_err());
    *ack.last_mut().unwrap() ^= 1;
    assert!(first.verify(&outbound,frame(&ack).await).is_err());
    let altered = message(1,25).encode(&outbound).unwrap();
    assert!(db.receive(frame(&altered).await,&*handler).await.is_err());
    // A duplicate must bypass the planner, even if it would now reject.
    let ack = db.receive(frame(&bytes).await,&*denied).await.unwrap();
    assert_eq!(first.verify(&outbound,frame(&ack).await).unwrap(),1);
    assert_eq!(value(&db,7).await,(1,35));
    let second = message(2,5).encode(&outbound).unwrap();
    db.receive(frame(&second).await,&*handler).await.unwrap();
    assert!(db.receive(frame(&bytes).await,&*handler).await.is_err());
    assert_eq!(value(&db,7).await,(2,40));
    target.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancelled_delivery_and_lost_reply_do_not_repeat_a_credit() {
    let tmp = Temp::new();
    let addr = listen().await.local_addr().unwrap();
    let outbound = link(7, B, addr);
    let mut target = TransferStore::create(tmp.dir(B), B, vec![link(7, A, addr)]).unwrap();
    let db = target.client();
    let message = wire::Message::new(A, &outbound, &Receipt {
        operation: op(OUT | 7, 1), revision: 1, fingerprint: [3; 32],
        result: [B.as_slice(), &[35]].concat().into(),
    }).unwrap();
    let bytes = message.encode(&outbound).unwrap();
    let handler: Arc<network::Planner> = Arc::new(|view, d| Box::pin(credit(view, d)));
    let started = Arc::new(tokio::sync::Notify::new());
    let stalled: Arc<network::Planner> = {
        let started = started.clone();
        Arc::new(move |_, _| {
            started.notify_one();
            Box::pin(std::future::pending())
        })
    };

    // A duplicate is already queued when the original planner is cancelled.
    let mut first = Box::pin(db.receive(frame(&bytes).await, &*stalled));
    tokio::select! {
        _ = started.notified() => {}
        result = &mut first => panic!("stalled request returned: {result:?}"),
        _ = sleep(WAIT) => panic!("planner not reached"),
    }
    let mut retry = Box::pin(db.receive(frame(&bytes).await, &*handler));
    assert!(futures_util::poll!(&mut retry).is_pending());
    drop(first);
    drop(timeout(WAIT, retry).await.unwrap().unwrap()); // lost reply after commit
    assert_eq!(value(&db, 7).await, (1, 35));

    // The player spends some of the credit before two concurrent retries.
    // Neither retry may recompute the credit or acknowledge the newer revision.
    db.commit_local(op(1, 1), vec![set(7, 1, 20)], Arc::from([])).await.unwrap();
    let (a, b) = (frame(&bytes).await, frame(&message.encode(&outbound).unwrap()).await);
    let (a, b) = tokio::join!(db.receive(a, &*handler), db.receive(b, &*handler));
    for reply in [a, b] {
        assert_eq!(message.verify(&outbound, frame(&reply.unwrap()).await).unwrap(), 1);
    }
    assert_eq!(value(&db, 7).await, (2, 20));
    target.shutdown().await.unwrap();
}

#[tokio::test]
#[ignore = "two child processes exit without shutdown, then wait for production writer leases"]
async fn transfer_recovers_after_both_processes_exit() {
    const ROOT: &str = "INFINITE_TRANSFER_TEST_NEW_DIR";
    const ROLE: &str = "INFINITE_TRANSFER_TEST_ROLE";
    if let Some(root) = std::env::var_os(ROOT) {
        let root = PathBuf::from(root);
        if std::env::var(ROLE).unwrap() == "receiver" {
            let b = listen().await;
            let addr = b.local_addr().unwrap();
            let store = TransferStore::create(root.join("2"),B,vec![link(7,A,addr)]).unwrap();
            let db = store.client();
            fs::write(root.join("address"),addr.to_string()).unwrap();
            let (mut socket,_) = timeout(WAIT,b.accept()).await.unwrap().unwrap();
            let frame = timeout(WAIT,wire::Frame::read(&mut socket)).await.unwrap().unwrap();
            let _unsent = db.receive(frame,&|view,d| Box::pin(credit(view,d))).await.unwrap();
            assert_eq!(value(&db,7).await,(1,35));
            fs::write(root.join("persisted"),b"ok").unwrap();
            eprintln!("receiver committed 35, exiting before TCP reply");
            std::process::exit(84);
        }
        let addr = fs::read_to_string(root.join("address")).unwrap().parse().unwrap();
        let mut store = TransferStore::create(root.join("1"),A,vec![link(7,B,addr)]).unwrap();
        store.serve(listen().await,reject).unwrap();
        let db = store.client();
        db.commit_local(op(1,1),vec![set(7,0,100)],Arc::from([])).await.unwrap();
        db.stage(op(7,1),vec![set(7,1,65)],Arc::from([35])).await.unwrap();
        timeout(WAIT,async {
            while !root.join("persisted").exists() { sleep(Duration::from_millis(10)).await; }
        }).await.unwrap();
        assert_eq!(db.status(7).await.unwrap(),Status::Pending { sequence:1,local_revision:2 });
        eprintln!("sender committed 65, still pending, exiting without shutdown");
        std::process::exit(85);
    }

    let tmp = Temp::new();
    let child = |role| std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored","--nocapture","transfer_recovers_after_both_processes_exit"])
        .env(ROOT,&tmp.0).env(ROLE,role).spawn().unwrap();
    let mut receiver = child("receiver");
    timeout(WAIT,async {
        while fs::read_to_string(tmp.0.join("address")).ok()
            .and_then(|s| s.parse::<SocketAddr>().ok()).is_none() {
            sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    let mut sender = child("sender");
    assert_eq!(receiver.wait().unwrap().code(),Some(84));
    assert_eq!(sender.wait().unwrap().code(),Some(85));
    for id in [A,B] { assert!(tmp.dir(id).join("writer.lock").exists()); }

    let start = Instant::now();
    let (a,b) = (listen().await,listen().await);
    let (addr_a,addr_b) = (a.local_addr().unwrap(),b.local_addr().unwrap());
    let limit = Duration::from_secs(45);
    let (mut source,mut target) = tokio::try_join!(
        TransferStore::open_after_restart(tmp.dir(A),A,vec![link(7,B,addr_b)],limit),
        TransferStore::open_after_restart(tmp.dir(B),B,vec![link(7,A,addr_a)],limit),
    ).unwrap();
    // Both planners refuse all new work. Only a matching persisted receipt
    // can finish reconciliation after restart, even on new TCP endpoints.
    target.serve(b,reject).unwrap();
    source.serve(a,reject).unwrap();
    let db = source.client();
    assert_eq!(delivered(&db,7,1).await,1);
    assert!(db.stage(op(7,1),vec![set(7,1,65)],Arc::from([35])).await.unwrap().replayed);
    assert_eq!(value(&db,7).await,(2,65));
    assert_eq!(value(&target.client(),7).await,(1,35));
    eprintln!("recovered both in {:?}, 65 + 35, receiver revision still 1",start.elapsed());
    source.shutdown().await.unwrap();
    target.shutdown().await.unwrap();
    let mut source = TransferStore::open_after_restart(tmp.dir(A),A,vec![link(7,B,addr_b)],WAIT).await.unwrap();
    assert_eq!(source.client().status(7).await.unwrap(), Status::Delivered {
        sequence:1,local_revision:2,remote_revision:1,
    });
    source.shutdown().await.unwrap();
}

#[tokio::test]
#[ignore = "opens 1280 loopback TCP connections across 32 independent bidirectional links"]
async fn transfer_bidirectional_load() {
    let tmp = Temp::new();
    let (a,b) = (listen().await,listen().await);
    let (aa,bb) = (a.local_addr().unwrap(),b.local_addr().unwrap());
    let links = |peer,address| (1..=32).map(|id| link(id,peer,address)).collect();
    let mut left = TransferStore::create(tmp.dir(A),A,links(B,bb)).unwrap();
    let mut right = TransferStore::create(tmp.dir(B),B,links(A,aa)).unwrap();
    left.serve(a,credit).unwrap();
    right.serve(b,credit).unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    let start = Instant::now();
    for id in 1..=32 {
        for db in [left.client(),right.client()] {
            tasks.spawn(async move {
                let mut revision = 0;
                for i in 1..=20 {
                    let send = || db.stage(op(id,i),vec![set(id+1000,revision,100-i as u8)],Arc::from([1]));
                    let staged = send().await.unwrap();
                    assert!(!staged.replayed);
                    assert!(send().await.unwrap().replayed);
                    delivered(&db,id,i).await;
                    revision = staged.local_revision;
                }
            });
        }
    }
    while let Some(outcome) = tasks.join_next().await { outcome.unwrap(); }
    left.shutdown().await.unwrap();
    right.shutdown().await.unwrap();
    for (local,peer,addr) in [(A,B,bb),(B,A,aa)] {
        let mut store = TransferStore::open_after_restart(tmp.dir(local),local,links(peer,addr),WAIT).await.unwrap();
        let db = store.client();
        for id in 1..=32 {
            assert_eq!(value(&db,id).await.1,20);
            assert_eq!(value(&db,id+1000).await.1,80);
            assert!(matches!(db.status(id).await.unwrap(),Status::Delivered{sequence:20,..}));
        }
        store.shutdown().await.unwrap();
    }
    eprintln!("32 bidirectional links, 1280 transfers, 1280 caller retries, both journals verified after restart in {:?}",start.elapsed());
}

#[tokio::test]
async fn pending_at_startup_survives_refusal_then_completes_without_caller() {
    let tmp = Temp::new();
    let (a,b) = (listen().await,listen().await);
    let (aa,bb) = (a.local_addr().unwrap(),b.local_addr().unwrap());
    let mut source = TransferStore::create(tmp.dir(A),A,vec![link(7,B,bb)]).unwrap();
    let mut target = TransferStore::create(tmp.dir(B),B,vec![link(7,A,aa)]).unwrap();
    // No transport task had a chance to observe the first admission.
    source.client().stage(op(7,1),vec![set(7,0,70)],Arc::from([30])).await.unwrap();
    source.shutdown().await.unwrap();
    let mut source = TransferStore::open_after_restart(tmp.dir(A),A,vec![link(7,B,bb)],WAIT).await.unwrap();
    let allowed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = allowed.clone();
    target.serve(b,move |view,request| {
        let ready = flag.load(Ordering::Acquire);
        async move {
            if !ready { return Err(Error::Rejected); }
            credit(view,request).await
        }
    }).unwrap();
    source.serve(a,reject).unwrap();
    let client = source.client();
    timeout(WAIT,async {
        while client.failures(7).unwrap() == 0 { sleep(Duration::from_millis(5)).await; }
    }).await.unwrap();
    assert!(matches!(client.status(7).await.unwrap(),Status::Pending { sequence:1,.. }));
    assert_eq!(value(&target.client(),7).await,(0,0));
    allowed.store(true,Ordering::Release);
    assert_eq!(delivered(&client,7,1).await,1);
    assert_eq!(value(&target.client(),7).await,(1,30));
    assert_eq!(value(&client,7).await,(1,70));
    source.shutdown().await.unwrap();
    target.shutdown().await.unwrap();
}
