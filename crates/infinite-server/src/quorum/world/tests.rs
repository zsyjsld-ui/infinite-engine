use super::*;
use crate::quorum::tests::Lab;
use crate::battle_application::{OwnerProjection,NoApplication};
use infinite_cluster::{MapId,ChannelId};
use infinite_core::{EntityId,CollisionMap,GridPosition};
use infinite_runtime::{BattleRuntime,ControlToken};
use infinite_protocol::asset::MapAsset;
use futures_util::{SinkExt,StreamExt};
use std::{fs,num::NonZeroU32,time::Instant};
use tokio::net::TcpStream;
use tokio_tungstenite::{client_async,tungstenite::Message};

const LIMIT:Duration=Duration::from_secs(25);
const MAP:MapId=MapId(18);
const CHANNEL:ChannelId=ChannelId::PRIMARY;
const PLAYER:Admission=Admission {account:78,slot:2};

fn config(node:u32,root:PathBuf)->Config {
    let edge=UnifiedEdgeConfig::loopback_2c_5m(NodeId(node),[95;32]);
    let archive=ArchiveSpec {slot:2,map:MAP,channel:CHANNEL,hash:[7;32]};
    let mut c=Config::new(edge,root,vec![Map {
        archive,demand:WorkloadDemand::dedicated_open_world_map(16,0,16),initial:Arc::from([1])
    }]);
    c.checkpoint_interval=Duration::from_millis(500);
    c
}

fn spec()->WorldShardSpec {
    let n=|v|NonZeroU32::new(v).unwrap();
    WorldShardSpec::new(MapAsset {
        map:CollisionMap::new(GridPosition::default(),n(16),n(16),n(256)).unwrap(),hash:[7;32],
    })
}

fn authorize(request:&EdgeHttpRequest)->Option<Admission> {
    (request.bearer_token()==Some("local-drill")).then_some(PLAYER)
}

struct App { first:bool, health:Arc<Mutex<Vec<u32>>> }
impl BattleApplication for App {
    fn can_spawn(&self,_:usize)->bool {true}
    fn born(&mut self,_:&[EntityId])->Result<(),String>{Ok(())}
    fn joined(&mut self,_:u64,_:EntityId)->Result<(),String>{Ok(())}
    fn observe(&mut self,_:&BattleRuntime)->Result<(),String>{Ok(())}
    fn projections(&self)->&[OwnerProjection]{&[]}
    fn admit_session(&mut self,runtime:&mut BattleRuntime,_:u64,token:ControlToken,_:EntityId)->Result<bool,String>{
        if self.first { runtime.apply_trusted_damage(token,7).unwrap(); }
        self.health.lock().unwrap().push(runtime.snapshot_player(token).unwrap().health.current);
        Ok(true)
    }
    fn world_checkpoint(&mut self,_:&BattleRuntime)->Result<Option<Vec<u8>>,String> {
        Ok(Some(vec![42;160_000]))
    }
}

fn candidate(group:&Group,c:Config,health:Arc<Mutex<Vec<u32>>>)->Failover<World> {
    let first=c.edge.node_id==NodeId(1);
    group.worlds(c,move |image| {
        if !image.verify() || image.stamp.authority.key.map!=MAP { return Err("bad stamp".into()); }
        if first { assert_eq!(image.bytes,[1]); } else {
            assert_eq!(image.stamp.revision,2);
            assert_eq!(image.bytes,vec![42;160_000]);
        }
        Ok((spec(),Box::new(App {first,health:health.clone()})))
    },authorize).unwrap()
}

async fn socket(world:&World,token:Vec<u8>,allowed:bool)->tokio_tungstenite::WebSocketStream<TcpStream> {
    let addr=world.host.upgrade().unwrap().local_addr();
    let tcp=TcpStream::connect(addr).await.unwrap();
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request=world.ws_endpoint().into_client_request().unwrap();
    request.headers_mut().insert("Origin","https://client.test".parse().unwrap());
    let (mut ws,_)=client_async(request,tcp).await.unwrap();
    ws.send(Message::Binary(token.into())).await.unwrap();
    let reply=timeout(LIMIT,ws.next()).await.unwrap();
    assert_eq!(matches!(reply,Some(Ok(Message::Binary(_)))),allowed);
    ws
}

#[tokio::test]
async fn drain_restores_map_and_player_but_never_reuses_the_previous_ticket() {
    let mut lab=Lab::new(Layout::World).await;
    let health=Arc::new(Mutex::new(Vec::new()));
    let mut first=candidate(&lab.group,config(1,lab.dir.clone()),health.clone());
    let monitor=first.observe_host();
    let old=first.wait_active(LIMIT).await.unwrap().client;
    assert_eq!(monitor().unwrap().unwrap().1,old.epoch());
    let ticket=old.grant(PLAYER).await.unwrap();
    let _live=socket(&old,ticket.token_bytes.clone(),true).await;
    assert_eq!(*health.lock().unwrap(),[93]);
    first.drain_world(LIMIT).await.unwrap();
    assert!(monitor().is_err());
    assert!(old.grant(PLAYER).await.is_err());
    lab.down(0).await;
    let mut second=candidate(&lab.group,config(2,lab.dir.clone()),health.clone());
    let new=second.wait_active(LIMIT).await.unwrap().client;
    assert!(new.epoch()>old.epoch());
    let recovered=new.archive_recovery();
    assert_eq!((recovered.shared_roles,recovered.disk_roles,recovered.pinned_roles),(1,0,1));
    let _rejected=socket(&new,ticket.token_bytes,false).await;
    assert_eq!(new.archive_recovery(),recovered);
    let _restored=socket(&new,new.grant(PLAYER).await.unwrap().token_bytes,true).await;
    assert_eq!(*health.lock().unwrap(),[93,93]);
    let used=new.archive_recovery();
    assert_eq!(used.charged_bytes,0);
    assert!(used.avoided_read_bytes>=2*used.shared_bytes && used.shared_bytes>0);
    second.shutdown().await;
    lab.stop().await;
}

#[tokio::test]
async fn minority_revokes_live_socket_and_stops_granting_sessions() {
    let mut lab=Lab::new(Layout::World).await;
    let mut first=candidate(&lab.group,config(1,lab.dir.clone()),Default::default());
    let old=first.wait_active(LIMIT).await.unwrap().client;
    let mut ws=socket(&old,old.grant(PLAYER).await.unwrap().token_bytes,true).await;
    lab.down(1).await;
    lab.down(2).await;
    assert!(old.grant(PLAYER).await.is_err());
    timeout(Duration::from_secs(5),async {
        while matches!(ws.next().await,Some(Ok(Message::Binary(_)))) {}
    }).await.unwrap();
    assert!(first.active().is_none());
    first.shutdown().await;
    lab.stop().await;
}

#[test]
fn shared_budget_respects_all_maps_and_existing_online_reservations() {
    let mut c=config(1,PathBuf::new());
    let capacity=c.edge.capacity.safe_memory_ceiling_mib()-c.edge.base_memory_mib;
    assert!(c.shared_budget()>0);
    c.maps[0].demand.memory_mib=capacity/2;
    c.maps.push(c.maps[0].clone());
    assert_eq!(c.shared_budget(),0);
    c.maps.clear();
    c.edge.capacity.total_memory_mib=u32::MAX;
    assert_eq!(c.shared_budget(),32 << 20);
}

#[tokio::test]
async fn reject_capacity_shortfall_and_missing_application_state() {
    let mut lab=Lab::new(Layout::World).await;
    let mut c=config(1,lab.dir.clone());
    c.edge.capacity.total_egress_kbps=100;
    assert!(lab.group.worlds(c,|_|Ok((spec(),Box::new(NoApplication))),authorize).is_err());
    let mut bad=lab.group.worlds(config(1,lab.dir.clone()),|_|Err("refused image".into()),authorize).unwrap();
    assert!(bad.wait_active(Duration::from_secs(1)).await.is_err());
    bad.shutdown().await;
    lab.stop().await;
}

#[tokio::test]
#[ignore="launches an edge/voter child and a WebSocket client"]
async fn world_process_exit_switches_session_origin_and_restores_role() {
    const ROOT:&str="INFINITE_WORLD_DRILL_TEMP";
    if let Some(dir)=std::env::var_os(ROOT) {
        let root=PathBuf::from(dir);
        let members=std::array::from_fn(|i|Member {
            address:std::env::var(format!("INFINITE_WORLD_REPLICA_{i}")).unwrap().parse().unwrap(),
            key:[1+i as u8;32],
        });
        let group=Group::new([5;16],Layout::World,members).unwrap();
        let listener=TcpListener::bind(group.members[0].address).await.unwrap();
        let _replica=group.create_replica(0,root.join("primary-disk"),listener).unwrap();
        let mut service=candidate(&group,config(1,root.clone()),Default::default());
        let world=service.wait_active(LIMIT).await.unwrap().client;
        let host=world.host.upgrade().unwrap();
        world.checkpoint().await.unwrap();
        let path=root.join("address");
        fs::write(&path,format!("http://{}/session",host.local_addr())).unwrap();
        fs::write(root.join("ready"),[]).unwrap();
        timeout(LIMIT,async {
            loop {
                let stats=host.with_world_map_shard_mut(MAP,CHANNEL,|s|s.offline_archive_stats().unwrap()).unwrap();
                if stats.checkpoints_written>0 { break; }
                sleep(Duration::from_millis(50)).await;
            }
        }).await.unwrap();
        eprintln!("exiting original host with live WebSocket after confirmed role checkpoint");
        std::process::exit(83);
    }

    let mut lab=Lab::new(Layout::World).await;
    lab.down(0).await;
    let mut command=std::process::Command::new(std::env::current_exe().unwrap());
    command.args(["--ignored","--nocapture","world_process_exit_switches_session_origin"]).env(ROOT,&lab.dir);
    for (i,m) in lab.group.members.iter().enumerate() {
        command.env(format!("INFINITE_WORLD_REPLICA_{i}"),m.address.to_string());
    }
    let mut child=command.spawn().unwrap();
    timeout(LIMIT,async {
        while !lab.dir.join("ready").exists() {
            assert!(child.try_wait().unwrap().is_none());
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    let health=Arc::new(Mutex::new(Vec::new()));
    let mut c=config(2,lab.dir.clone());
    c.edge.bind_addr=TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
    let backup=format!("http://{}/session",c.edge.bind_addr);
    let mut standby=candidate(&lab.group,c,health.clone());
    let primary=fs::read_to_string(lab.dir.join("address")).unwrap();
    let client=match std::process::Command::new("node")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"),"/../infinite-client/web/tests/world_probe.mjs"))
        .args([&primary,&backup]).spawn() {
        Ok(mut process)=>tokio::task::spawn_blocking(move ||assert!(process.wait().unwrap().success())),
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>tokio::spawn(native_probe(primary,backup)),
        Err(e)=>panic!("could not start client: {e}"),
    };
    let status=tokio::task::spawn_blocking(move ||child.wait().unwrap()).await.unwrap();
    assert_eq!(status.code(),Some(83));
    assert!(lab.dir.join("primary-disk/writer.lock").exists());
    let start=Instant::now();
    let world=standby.wait_active(LIMIT).await.unwrap().client;
    assert_eq!(world.node(),NodeId(2));
    timeout(LIMIT,client).await.unwrap().unwrap();
    assert_eq!(*health.lock().unwrap(),[93]);
    eprintln!("world restored, new HTTP session, WS welcome, HP 93 in {:?}",start.elapsed());
    standby.drain_world(LIMIT).await.unwrap();
    lab.stop().await;
}

async fn proxy(target:SocketAddr)->(SocketAddr,JoinHandle<()>) {
    let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr=listener.local_addr().unwrap();
    let task=tokio::spawn(async move {
        let mut connections=JoinSet::new();
        loop {
            tokio::select! {
                _=connections.join_next(), if !connections.is_empty()=>{}
                incoming=listener.accept()=>{
                    let (mut peer,_)=incoming.unwrap();
                    connections.spawn(async move {
                        let mut upstream=TcpStream::connect(target).await.unwrap();
                        let _=tokio::io::copy_bidirectional(&mut peer,&mut upstream).await;
                    });
                }
            }
        }
    });
    (addr,task)
}

#[tokio::test]
async fn isolated_host_loses_its_public_route_while_majority_recovers() {
    let mut lab=Lab::new(Layout::World).await;
    let mut members=lab.group.members.clone();
    let (one,a)=proxy(members[1].address).await;
    let (two,b)=proxy(members[2].address).await;
    members[1].address=one;
    members[2].address=two;
    let left=Group::new(lab.group.history,Layout::World,members).unwrap();
    let mut first=candidate(&left,config(1,lab.dir.clone()),Default::default());
    let old=first.wait_active(LIMIT).await.unwrap().client;
    old.checkpoint().await.unwrap();
    let addr=old.host.upgrade().unwrap().local_addr();
    let token=old.grant(PLAYER).await.unwrap().token_bytes;
    let mut ws=socket(&old,token.clone(),true).await;
    // Keep an unused ticket alive beyond the election so expiry or single-use
    // tracking cannot accidentally hide acceptance from the old generation.
    let delayed = old.host().unwrap()
        .issue_direct_map_entry_session(PLAYER.account, 110, MAP, CHANNEL, 60_000).unwrap();
    // Split the network in both directions. No replica or world process
    // exits, and clients could still reach the old address.
    a.abort();
    b.abort();
    let _=tokio::join!(a,b);
    let mut right=lab.group.clone();
    right.members[0].address=one;
    let mut standby=candidate(&right,config(2,lab.dir.clone()),Default::default());
    let new=standby.wait_active(LIMIT).await.unwrap().client;
    assert!(new.epoch()>old.epoch());
    assert!(!old.fence.ready());
    assert!(old.grant(PLAYER).await.is_err());
    assert!(TcpStream::connect(addr).await.is_err());
    timeout(LIMIT,async { while matches!(ws.next().await,Some(Ok(Message::Binary(_)))) {} }).await.unwrap();
    let _good=socket(&new,new.grant(PLAYER).await.unwrap().token_bytes,true).await;
    let _bad=socket(&new,token,false).await;
    let _late=socket(&new,delayed.token_bytes,false).await;
    assert_eq!(new.host().unwrap().online_sessions(),1);
    first.shutdown().await;
    standby.shutdown().await;
    lab.stop().await;
}

#[tokio::test]
async fn stale_host_reference_does_not_pin_the_next_generations_ports() {
    let mut lab = Lab::new(Layout::World).await;
    let mut c = config(1, lab.dir.clone());
    c.edge.bind_addr = "127.0.0.1:0".parse().unwrap();
    #[cfg(feature = "webtransport")]
    { c.edge.webtransport_bind_addr = Some(c.edge.bind_addr); }
    let mut owner = candidate(&lab.group, c, Default::default());
    let world = owner.wait_active(LIMIT).await.unwrap().client;
    let host = world.host().unwrap();
    let _live = socket(&world, world.grant(PLAYER).await.unwrap().token_bytes, true).await;
    let addr = host.local_addr();
    #[cfg(feature = "webtransport")]
    let udp = host.webtransport_addr().unwrap();
    assert!(TcpListener::bind(addr).await.is_err());
    owner.shutdown().await;
    // A slow management task retains the old host. The next generation must
    // still be able to bind the same public ports without waiting for it.
    let released = timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(_tcp) = TcpListener::bind(addr).await {
                #[cfg(feature = "webtransport")]
                if tokio::net::UdpSocket::bind(udp).await.is_err() {
                    sleep(Duration::from_millis(20)).await;
                    continue;
                }
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.is_ok();
    let stopped = host.world_stopping();
    drop(host);
    lab.stop().await;
    assert!(released && stopped, "released={released} stopped={stopped}");
}

#[tokio::test]
async fn revoked_world_cannot_report_inventory_or_execute_a_retained_callback() {
    let mut lab = Lab::new(Layout::World).await;
    let mut owner = candidate(&lab.group, config(1, lab.dir.clone()), Default::default());
    let world = owner.wait_active(LIMIT).await.unwrap().client;
    let host = world.host().unwrap();
    assert!(host.control_inventory().unwrap().maps.values().any(|&e| e == world.epoch()));
    let admission = host.with_world_map_shard_mut(MAP, CHANNEL, |s| s.player_count());
    assert_eq!(admission, Some(0));
    world.fence.revoke();
    // A manager can keep its Arc across generation changes.
    let reported = host.control_inventory().is_some();
    let ran = host.with_world_map_shard_mut(MAP, CHANNEL, |_| ()).is_some();
    drop(host);
    owner.shutdown().await;
    lab.stop().await;
    assert_eq!((reported, ran), (false, false));
}

#[tokio::test]
async fn revoked_archive_cannot_ack_an_empty_flush_or_a_drain() {
    let mut lab = Lab::new(Layout::World).await;
    let mut owner = candidate(&lab.group, config(1, lab.dir.clone()), Default::default());
    let world = owner.wait_active(LIMIT).await.unwrap().client;
    let host = world.host().unwrap();
    let accepted = host.with_world_map_shard_mut(MAP, CHANNEL, |s| {
        assert_eq!(s.poll_offline_archive(), Ok(true));
        s.flush_offline_archive().unwrap();
        // The manager already holds the shard when the proof expires.
        world.fence.revoke();
        (s.poll_offline_archive().is_ok(), s.flush_offline_archive().is_ok(),
         s.drain_archive_step(true).is_ok(), s.ensure_archive_clean().is_ok(),
         s.begin_archive_unload().is_ok())
    });
    drop(host);
    owner.shutdown().await;
    lab.stop().await;
    assert_eq!(accepted, Some((false, false, false, false, false)));
}

#[tokio::test]
async fn retained_host_cannot_issue_entries_or_redirects_after_revocation() {
    let mut lab = Lab::new(Layout::World).await;
    let mut owner = candidate(&lab.group, config(1, lab.dir.clone()), Default::default());
    let world = owner.wait_active(LIMIT).await.unwrap().client;
    let host = world.host().unwrap();
    let ticket = world.grant(PLAYER).await.unwrap();
    let _live = socket(&world, ticket.token_bytes, true).await;
    timeout(LIMIT, async {
        while host.online_sessions() != 1 { tokio::task::yield_now().await; }
    }).await.unwrap();

    // A worker may still hold the old host after quorum service was revoked.
    // Do not yield to the normal cleanup tasks until all operations finish.
    world.fence.revoke();
    let entry = host.issue_direct_map_entry_session(PLAYER.account, 111, MAP, CHANNEL, ENTRY_TTL_MS);
    let redirect = host.push_local_map_cutover(PLAYER.account, 112, MAP, CHANNEL, ENTRY_TTL_MS);
    let remote = infinite_cluster::MapEntryRoute {
        map_id: MAP, channel_id: CHANNEL, map_epoch: world.epoch() + 1,
        authority_node: NodeId(2), ingress_gateway_node: NodeId(2),
        ws_endpoint: "ws://127.0.0.1:8123".into(), via_vpc_overflow_relay: false,
    };
    let migration = host.push_map_cutover_redirect(PLAYER.account, 113, &remote, host.now_ms(), ENTRY_TTL_MS);
    let issued = (entry.is_ok(), redirect.is_some(), migration.is_some());
    drop(host);
    owner.shutdown().await;
    lab.stop().await;
    assert_eq!(issued, (false, false, false));
}

async fn request(url:&str,auth:&str)->std::io::Result<String> {
    use tokio::io::{AsyncReadExt,AsyncWriteExt};
    let addr=url.strip_prefix("http://").unwrap().split('/').next().unwrap();
    let mut tcp=TcpStream::connect(addr).await?;
    let raw=format!("GET /session?account=999 HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://client.test\r\nAuthorization: Bearer {auth}\r\nConnection: close\r\n\r\n");
    tcp.write_all(raw.as_bytes()).await?;
    let mut response=String::new();
    timeout(Duration::from_secs(4),tcp.read_to_string(&mut response)).await??;
    Ok(response)
}

#[tokio::test]
async fn authenticated_session_is_scoped_and_cross_origin_requires_explicit_allowlist() {
    let mut lab=Lab::new(Layout::World).await;
    let mut c=config(1,lab.dir.clone());
    c.edge.allowed_origins=Some(vec!["https://client.test".into()]);
    let mut first=candidate(&lab.group,c,Default::default());
    let active=first.wait_active(LIMIT).await.unwrap().client;
    let addr=active.host.upgrade().unwrap().http_endpoint();
    assert!(request(&addr,"invalid").await.unwrap().starts_with("HTTP/1.1 401"));
    let response=request(&addr,"local-drill").await.unwrap();
    assert!(response.starts_with("HTTP/1.1 200"));
    let lower=response.to_lowercase();
    assert!(lower.contains("access-control-allow-origin: https://client.test"));
    assert!(lower.contains("cache-control: no-store"));
    assert!(response.contains(&format!(r#""ticketTtlMs":{ENTRY_TTL_MS}"#)));
    let token=response.split("\"token\":\"").nth(1).unwrap().split('"').next().unwrap();
    let bytes=Base64::decode_vec(token).unwrap();
    let decoded=infinite_protocol::cluster::ClientRedirectResumeWire::decode(&bytes).unwrap();
    assert_eq!(decoded.account_id,PLAYER.account);
    assert_eq!(decoded.epoch,active.epoch());
    first.shutdown().await;
    lab.stop().await;
}

// Exercise the same HTTP and WebSocket services on Rust-only CI hosts.
async fn native_probe(primary:String,backup:String) {
    eprintln!("Node unavailable, using the native WebSocket drill client");
    for (i,url) in [primary,backup].into_iter().enumerate() {
        let addr=url.strip_prefix("http://").unwrap().split('/').next().unwrap();
        let response=timeout(LIMIT,async {
            loop {
                if let Ok(response)=request(&url,"local-drill").await {
                    if response.starts_with("HTTP/1.1 200") { break response; }
                }
                sleep(Duration::from_millis(120)).await;
            }
        }).await.unwrap();
        let field=|key:&str|response.split(&format!("\"{key}\":\"")).nth(1).unwrap().split('"').next().unwrap();
        let bytes=Base64::decode_vec(field("token")).unwrap();
        let ticket=infinite_protocol::cluster::ClientRedirectResumeWire::decode(&bytes).unwrap();
        assert_eq!(ticket.target_node_id,i as u32+1);
        assert_eq!(ticket.account_id,PLAYER.account);
        let tcp=TcpStream::connect(addr).await.unwrap();
        let (mut ws,_)=client_async(field("ws"),tcp).await.unwrap();
        ws.send(Message::Binary(bytes.into())).await.unwrap();
        assert!(matches!(timeout(LIMIT,ws.next()).await.unwrap(),Some(Ok(Message::Binary(_)))));
        eprintln!("native world welcome from node {} epoch {}",ticket.target_node_id,ticket.epoch);
        if i==0 {
            while matches!(ws.next().await,Some(Ok(Message::Binary(_)))) {}
        }
    }
}

mod crowd;

#[tokio::test]
async fn full_world_keeps_session_route_available_for_retry_advice() {
    let mut lab=Lab::new(Layout::World).await;
    let mut c=config(1,lab.dir.clone());
    c.edge.max_connections=8;
    c.edge.allowed_origins=Some(vec!["https://client.test".into()]);
    let mut first=candidate(&lab.group,c,Default::default());
    let world=first.wait_active(LIMIT).await.unwrap().client;
    let addr=world.host.upgrade().unwrap().http_endpoint();
    let mut live=Vec::new();
    for account in 1..=8 {
        let ticket=world.grant(Admission {account,..PLAYER}).await.unwrap();
        live.push(socket(&world,ticket.token_bytes,true).await);
    }
    timeout(LIMIT,async {
        while world.reconnect_stats().pressure!=ReconnectPressure::Full { sleep(Duration::from_millis(20)).await; }
    }).await.unwrap();
    let response=request(&addr,"local-drill").await.unwrap().to_ascii_lowercase();
    assert!(response.starts_with("http/1.1 429"));
    for header in ["cache-control: no-store","retry-after: ","x-reconnect-ms: ","x-reconnect-queue: 0",
        "access-control-expose-headers: retry-after, x-reconnect-ms, x-reconnect-queue"] {
        assert!(response.contains(header));
    }
    assert_eq!(world.reconnect_stats().issued,8);
    drop(live.pop());
    timeout(LIMIT,async {
        while world.reconnect_stats().pressure==ReconnectPressure::Full { sleep(Duration::from_millis(20)).await; }
    }).await.unwrap();
    let next=world.grant(PLAYER).await.unwrap();
    let _restored=socket(&world,next.token_bytes,true).await;
    first.shutdown().await;
    lab.stop().await;
}

#[tokio::test]
async fn stale_local_world_reuses_map_blocks_and_repairs_a_returning_peer() {
    let mut lab = Lab::new(Layout::World).await;
    let hp = Arc::new(Mutex::new(Vec::new()));
    let mut first = candidate(&lab.group, config(1,lab.dir.clone()), hp.clone());
    let old = first.wait_active(LIMIT).await.unwrap().client;
    old.checkpoint().await.unwrap();
    timeout(LIMIT, async {
        loop {
            let states = lab.group.inspect().await;
            if states[0].is_some() && states[0]==states[1] && states[0]==states[2] { break; }
            sleep(Duration::from_millis(50)).await;
        }
    }).await.unwrap();

    // Member 0 has the complete map but does not see the new role.
    lab.down(0).await;
    let ticket = old.grant(PLAYER).await.unwrap();
    let _ws = socket(&old,ticket.token_bytes,true).await;
    first.drain_world(LIMIT).await.unwrap();
    lab.down(2).await;
    let g = Group::new(lab.group.history,Layout::World,lab.group.members.clone()).unwrap();
    let listener = TcpListener::bind(g.members[0].address).await.unwrap();
    let local = g.open_replica(0,lab.dir.join("0"),listener).await.unwrap();
    let mut next = candidate(&g,config(2,lab.dir.clone()),hp.clone());
    let world = next.wait_active(LIMIT).await.unwrap().client;
    let bootstrap = g.snapshot_transfers();
    assert_eq!((bootstrap.delta_fetches,bootstrap.delta_installs,bootstrap.full),(1,1,0));
    assert_eq!(world.archive_recovery().shared_roles,1);
    let _restored = socket(&world,world.grant(PLAYER).await.unwrap().token_bytes,true).await;
    assert_eq!(*hp.lock().unwrap(),[93,93]);

    // Member 2 missed the election and the new world binding. There is no
    // common replay prefix in this term, so the background repair uses blocks.
    lab.up(2).await;
    timeout(LIMIT,async {
        while g.snapshot_transfers().delta_installs < 2 {
            sleep(Duration::from_millis(50)).await;
        }
    }).await.unwrap();
    let stats = g.snapshot_transfers();
    assert!(stats.payload_bytes < stats.image_bytes / 10);
    assert_eq!(stats.full,0);
    eprintln!("world bootstrap {bootstrap:?}, with background repair {stats:?}");
    next.drain_world(LIMIT).await.unwrap();
    local.shutdown().await;
    lab.stop().await;
}

#[tokio::test]
async fn connected_player_can_return_under_load_but_new_grants_wait() {
    let mut lab=Lab::new(Layout::World).await;
    let mut first=candidate(&lab.group,config(1,lab.dir.clone()),Default::default());
    let world=first.wait_active(LIMIT).await.unwrap().client;
    let mut ws=socket(&world,world.grant(PLAYER).await.unwrap().token_bytes,true).await;
    ws.close(None).await.unwrap();
    timeout(Duration::from_secs(5),async {
        while world.host().unwrap().online_sessions()!=0 {sleep(Duration::from_millis(10)).await;}
    }).await.unwrap();
    assert!(world.queue.entry_json().contains(r#""peer":1"#));
    world.queue.protect_for_test();
    assert!(world.entry_hint().contains(r#""closed":true"#));
    assert_eq!(world.session(Admission{account:79,..PLAYER}).await.status,429);
    let ticket=world.grant(PLAYER).await.unwrap();
    let _restored=socket(&world,ticket.token_bytes,true).await;
    first.shutdown().await;
    lab.stop().await;
}

mod checkpoints;
mod ownership;

#[tokio::test]
async fn slow_local_append_keeps_drain_retryable_without_early_confirmation() {
    let mut lab=Lab::new(Layout::World).await;
    let health=Arc::new(Mutex::new(Vec::new()));
    let mut c=config(1,lab.dir.clone());
    c.checkpoint_interval=Duration::from_secs(60);
    let mut first=candidate(&lab.group,c,health.clone());
    let old=first.wait_active(LIMIT).await.unwrap().client;
    let ticket=old.grant(PLAYER).await.unwrap();
    let _live=socket(&old,ticket.token_bytes,true).await;
    for link in &lab.group.tail.local {
        *link.lock().unwrap().upgrade().unwrap().pause.lock().unwrap()=Some(Duration::from_secs(5));
    }
    // Wait longer than both the usual RPC and the serving window.
    assert!(first.drain_world(Duration::from_millis(3300)).await.is_err());
    assert_eq!(first.active().unwrap().client.epoch(),old.epoch());
    assert!(old.grant(PLAYER).await.is_err());
    first.drain_world(LIMIT).await.unwrap();
    let mut second=candidate(&lab.group,config(2,lab.dir.clone()),health.clone());
    let new=second.wait_active(LIMIT).await.unwrap().client;
    assert!(new.epoch()>old.epoch());
    let ticket=new.grant(PLAYER).await.unwrap();
    let _again=socket(&new,ticket.token_bytes,true).await;
    assert_eq!(*health.lock().unwrap(),[93,93]);
    second.drain_world(LIMIT).await.unwrap();
    lab.stop().await;
}

#[tokio::test]
async fn prolonged_local_stall_fences_the_old_world_even_if_votes_finish_later() {
    let mut lab=Lab::new(Layout::World).await;
    let mut c=config(1,lab.dir.clone());
    c.checkpoint_interval=Duration::from_secs(60);
    let mut first=candidate(&lab.group,c,Arc::default());
    let old=first.wait_active(LIMIT).await.unwrap().client;
    for link in &lab.group.tail.local {
        *link.lock().unwrap().upgrade().unwrap().pause.lock().unwrap()=Some(Duration::from_secs(9));
    }
    let start=Instant::now();
    assert!(first.retire(old.epoch(),Duration::from_secs(12)).await.is_err());
    assert!(start.elapsed()>=Duration::from_secs(7));
    assert!(!old.fence.valid());
    assert!(first.active().is_none());
    sleep(Duration::from_secs(2)).await;
    assert!(!old.fence.valid());
    assert!(old.checkpoint().await.is_err());
    lab.stop().await;
}
