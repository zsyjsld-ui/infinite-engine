use super::*;
use infinite_client::battle::BattleClient;
use std::sync::atomic::AtomicU64;

const USERS:u64=64;
const SLOTS:u16=4;
fn slot(id:u64)->u16 { 1+((id-1)%u64::from(SLOTS)) as u16 }
fn map(slot:u16)->MapId { MapId(20+u32::from(slot)) }

fn service(group:&Group,root:PathBuf,node:u32,hp:Arc<Mutex<Vec<u32>>>)->Failover<World> {
    let mut c=config(node,root);
    c.edge.max_connections=96;
    c.maps=(1..=SLOTS).map(|slot| Map {
        archive:ArchiveSpec {slot,map:map(slot),channel:CHANNEL,hash:[7;32]},
        demand:WorkloadDemand::dedicated_open_world_map(16,0,16),initial:Arc::from([1]),
    }).collect();
    c.checkpoint_interval=Duration::from_secs(10);
    group.worlds(c,move |image| {
        assert!(image.verify());
        if node==2 { assert_eq!(image.bytes,vec![42;160_000]); }
        Ok((spec(),Box::new(App {first:node==1,health:hp.clone()})))
    },|req|{
        let id=req.bearer_token()?.strip_prefix("test-")?.parse::<u64>().ok()?;
        (1..=USERS).contains(&id).then(||Admission {account:id,slot:slot(id)})
    }).unwrap()
}

async fn join(world:&World,id:u64)->(tokio_tungstenite::WebSocketStream<TcpStream>,BattleClient,u64) {
    let host=world.host.upgrade().unwrap();
    let mut deferred=0;
    loop {
        let response=request(&host.http_endpoint(),&format!("test-{id}")).await.unwrap();
        if response.starts_with("HTTP/1.1 429") {
            let delay=response.lines().find_map(|line|{
                let (key,value)=line.split_once(':')?;
                key.eq_ignore_ascii_case("X-Reconnect-Ms").then(||value.trim().parse::<u64>().unwrap())
            }).unwrap();
            assert!((1000..=8000).contains(&delay));
            deferred+=1;
            let retry=response.lines().find_map(|line|{
                let (key,value)=line.split_once(':')?;
                key.eq_ignore_ascii_case("Retry-After").then(||value.trim().parse::<u64>().unwrap())
            }).unwrap();
            assert_eq!(retry,delay.div_ceil(1000));
            let base=(retry*1000).max((500u64<<(deferred-1).min(4)).min(8000));
            sleep(Duration::from_millis(base+(id*797+deferred*37)%(base/2))).await;
            continue;
        }
        assert!(response.starts_with("HTTP/1.1 200"),"expected grant or busy response");
        let token=response.split("\"token\":\"").nth(1).unwrap().split('"').next().unwrap();
        let bytes=Base64::decode_vec(token).unwrap();
        let ticket=infinite_protocol::cluster::ClientRedirectResumeWire::decode(&bytes).unwrap();
        assert_eq!((ticket.account_id,ticket.aux_u32,ticket.epoch),(id,map(slot(id)).0,world.epoch()));
        let tcp=TcpStream::connect(host.local_addr()).await.unwrap();
        let (mut ws,_)=client_async(world.ws_endpoint(),tcp).await.unwrap();
        ws.send(Message::Binary(bytes.into())).await.unwrap();
        let mut client=BattleClient::new(spec().map);
        match ws.next().await {
            Some(Ok(Message::Binary(bytes)))=>{
                client.receive(&bytes,0).unwrap();
                return (ws,client,deferred);
            }
            Some(Ok(Message::Close(Some(reason)))) if u16::from(reason.code)==1013=>{
                deferred+=1;
                sleep(Duration::from_millis(1100+id*5)).await;
            }
            _=>panic!("no welcome for account {id}"),
        }
    }
}

#[tokio::test]
#[ignore="64 simultaneous HTTP reconnects with real WS initial state, ACKs and cold role reads"]
async fn crowded_world_recovery_preserves_existing_connections() {
    let mut lab=Lab::new(Layout::World).await;
    let hp=Arc::new(Mutex::new(Vec::new()));
    let mut first=service(&lab.group,lab.dir.clone(),1,hp.clone());
    let old=first.wait_active(LIMIT).await.unwrap().client;
    let host=old.host.upgrade().unwrap();
    // Seed through the public entry path. Never hold a simulation lock
    // over a synchronous quorum read, even in a test fixture.
    let mut original=JoinSet::new();
    timeout(Duration::from_secs(60),async {
        for id in 1..=USERS {
            let (mut ws,mut client,_)=join(&old,id).await;
            original.spawn(async move {
                let start=Instant::now();
                while let Some(Ok(Message::Binary(packet)))=ws.next().await {
                    let (_,ack)=client.receive_coalesced(&packet,start.elapsed().as_micros() as u64).unwrap();
                    if let Some(ack)=ack { ws.send(Message::Binary(ack.into())).await.unwrap(); }
                }
            });
        }
        loop {
            let written=(1..=SLOTS).all(|channel|host.with_world_map_shard_mut(map(channel),CHANNEL,
                |shard|shard.offline_archive_stats().unwrap().checkpoints_written>=USERS/u64::from(SLOTS)).unwrap());
            if written { break; }
            sleep(Duration::from_millis(100)).await;
        }
    }).await.unwrap();
    eprintln!("crowd primary role checkpoints confirmed");
    assert!(original.try_join_next().is_none());
    drop(host);
    old.checkpoint().await.unwrap();
    assert_eq!(*hp.lock().unwrap(),vec![93;USERS as usize]);
    hp.lock().unwrap().clear();
    first.shutdown().await;
    original.shutdown().await;
    lab.down(0).await;
    let takeover=Instant::now();
    let mut second=service(&lab.group,lab.dir.clone(),2,hp.clone());
    let world=second.wait_active(LIMIT).await.unwrap().client;
    assert!(world.epoch()>old.epoch());
    let started=Instant::now();
    let restore=world.archive_recovery();
    assert_eq!((restore.shared_roles,restore.disk_roles,restore.pinned_roles),(USERS,0,USERS));
    eprintln!("world ready after {:?}, archive {restore:?}",takeover.elapsed());
    let (done,shutdown)=tokio::sync::watch::channel(false);
    let (ready,mut online)=mpsc::channel(USERS as usize);
    let pongs=Arc::new(AtomicU64::new(0));
    let mut clients=JoinSet::new();
    for id in 1..=USERS {
        let (world,ready,mut shutdown,pongs)=(world.clone(),ready.clone(),shutdown.clone(),pongs.clone());
        clients.spawn(async move {
            let (mut ws,mut client,deferred)=join(&world,id).await;
            let mut sent=false;
            let mut ping=tokio::time::interval(Duration::from_millis(250));
            loop {
                tokio::select! {
                    _=shutdown.changed()=>return,
                    _=ping.tick()=>ws.send(Message::Ping(vec![7].into())).await.unwrap(),
                    event=ws.next()=>match event {
                        Some(Ok(Message::Binary(packet)))=>{
                            let (_,ack)=client.receive_coalesced(&packet,started.elapsed().as_micros() as u64).unwrap();
                            if let Some(ack)=ack { ws.send(Message::Binary(ack.into())).await.unwrap(); }
                            if !sent && client.movement().authority().is_some() {
                                sent=true;
                                ready.send((id,deferred)).await.unwrap();
                            }
                        }
                        Some(Ok(Message::Pong(_)))=>{ pongs.fetch_add(1,Ordering::Relaxed); }
                        _=>panic!("connection lost for {id}"),
                    }
                }
            }
        });
    }
    drop(ready);
    let mut retries=0;
    let mut first_pongs=0;
    timeout(Duration::from_secs(80),async {
        for i in 0..USERS {
            tokio::select! {
                item=online.recv()=>{
                    let (_,n)=item.unwrap();
                    if i==0 || i+1==(USERS*95).div_ceil(100) || i+1==USERS {
                        eprintln!("owner state {} after {:?} from takeover",i+1,takeover.elapsed());
                    }
                    retries+=n;
                    if i==0 { first_pongs=pongs.load(Ordering::Relaxed); }
                }
                result=clients.join_next()=>panic!("client quit before recovery: {result:?}"),
            }
        }
    }).await.unwrap();
    let final_stats=world.archive_recovery();
    assert_eq!((final_stats.pinned_roles,final_stats.charged_bytes),(0,0));
    assert!(final_stats.avoided_read_bytes>=2*restore.shared_bytes);
    let s=world.reconnect_stats();
    let received=pongs.load(Ordering::Relaxed);
    assert!(received>first_pongs+USERS);
    assert!(retries>0 && s.deferred>0 && s.peak_waiting<=s.queue_limit);
    assert_eq!((s.open_maps,s.signing,s.waiting),(4,0,0));
    assert_eq!(*hp.lock().unwrap(),vec![93;USERS as usize]);
    assert_eq!(world.host.upgrade().unwrap().admission_stats().accepted,USERS);
    eprintln!("crowd {USERS} cold roles, {SLOTS} maps, all owner states in {:?}, {retries} retries, {received} pongs, {s:?}",started.elapsed());
    done.send_replace(true);
    while let Some(client)=clients.join_next().await { client.unwrap(); }
    second.drain_world(LIMIT).await.unwrap();
    lab.stop().await;
}
