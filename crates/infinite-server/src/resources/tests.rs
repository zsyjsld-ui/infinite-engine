use super::*;
use crate::{UnifiedEdgeConfig, UnifiedEdgeHost, sync_http_handler};
use infinite_cluster::NodeId;
use tokio::{io::{AsyncReadExt,AsyncWriteExt},net::TcpStream,time::{timeout,sleep}};

async fn request(addr: SocketAddr, method: &str, path: &str, header: &str) -> (String,Vec<u8>) {
    let mut socket = TcpStream::connect(addr).await.unwrap();
    socket.write_all(format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n{header}Connection: close\r\n\r\n").as_bytes()).await.unwrap();
    let mut wire = Vec::new();
    timeout(Duration::from_secs(10),socket.read_to_end(&mut wire)).await.unwrap().unwrap();
    let at = wire.windows(4).position(|w|w==b"\r\n\r\n").unwrap()+4;
    (String::from_utf8(wire[..at].to_vec()).unwrap(),wire[at..].to_vec())
}

#[tokio::test]
async fn public_assets_take_a_separate_link_and_game_credentials_stay_local() {
    let root = std::env::temp_dir().join(format!("assets-{:x}",getrandom::u64().unwrap()));
    std::fs::create_dir(&root).unwrap();
    let data = vec![37; 512 * 1024];
    let file = root.join("scene 1.glb");
    std::fs::write(&file,&data).unwrap();
    let server = ResourceServer::start("127.0.0.1:0".parse().unwrap(), &root, 200).await.unwrap();
    let addr = server.local_addr();
    let origin = format!("http://{addr}");
    let mut cfg = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1),[9;32]);
    cfg.capacity = cfg.capacity.with_egress_mbps(1).unwrap();
    let fallback = sync_http_handler(|req| {
        assert_eq!(req.path,"/session");
        Response::text(200,"session")
    });
    cfg.http_handler = Some(offload(&origin,Some(fallback)).unwrap());
    let host = UnifiedEdgeHost::start(cfg).await.unwrap();
    let game = host.local_addr();
    let path = "/assets/scene%201.glb";
    let (redirect,empty) = request(game,"GET",&format!("{path}?private=omit"),"").await;
    assert!(redirect.starts_with("HTTP/1.1 307") && empty.is_empty());
    assert!(redirect.contains(&format!("Location: {origin}{path}\r\n")));
    assert!(!redirect.contains("omit"));
    assert!(request(game,"GET",path,"Authorization: Bearer test\r\n").await.0.starts_with("HTTP/1.1 400"));
    assert!(request(game,"POST",path,"").await.0.starts_with("HTTP/1.1 405"));
    assert!(request(addr,"GET","/session","").await.0.starts_with("HTTP/1.1 404"));
    let (head,empty) = request(addr,"HEAD",path,"").await;
    assert!(head.contains("Content-Length: 524288") && empty.is_empty());
    let (head,slice) = request(addr,"GET",path,"Range: bytes=7-16\r\n").await;
    assert_eq!(slice, data[7..17]);
    assert!(head.contains("206 Partial Content") && head.contains("Access-Control-Allow-Origin: *"));
    assert!(head.contains("Content-Type: model/gltf-binary"));
    assert!(!head.contains("X-Accel-Buffering"));
    std::fs::create_dir(root.join("blocks")).unwrap();
    std::fs::write(root.join("blocks/test.bin"), &data).unwrap();
    let (head, slice) = request(addr, "GET", "/assets/blocks/test.bin", "Range: bytes=7-16\r\n").await;
    assert!(head.contains("X-Accel-Buffering: no"));
    assert_eq!(slice, data[7..17]);
    for bad in ["/assets/%2e%2e/config","/assets/.private","/assets/a%5Cb","/assets/a%0D%0A"] {
        assert!(request(addr,"GET",bad,"").await.0.starts_with("HTTP/1.1 404"));
    }
    let before = Instant::now();
    let (a,b,c) = tokio::join!(request(addr,"GET",path,""), request(addr,"GET",path,""), request(game,"GET","/session",""));
    assert_eq!(a.1,data);
    assert_eq!(b.1,data);
    assert_eq!(c.1,b"session");
    let elapsed = before.elapsed();
    assert!(elapsed >= Duration::from_millis(26));
    let stats = server.stats();
    let budget = crate::machine::status();
    eprintln!("independent origins {stats:?} {budget:?} elapsed {elapsed:?}");
    assert_eq!((stats.target_kbps,budget.ceiling_kbps),(176_000,880));
    assert!(stats.sent_bytes > 1_048_576);
    server.shutdown().await;
    assert_eq!(request(game,"GET","/session","").await.1,b"session");
    assert!(request(game,"GET",path,"").await.0.starts_with("HTTP/1.1 307"));
    host.shutdown().await;
    std::fs::remove_file(root.join("blocks/test.bin")).unwrap();
    std::fs::remove_dir(root.join("blocks")).unwrap();
    std::fs::remove_file(file).unwrap();
    std::fs::remove_dir(root).unwrap();
}

#[tokio::test]
async fn colocated_downloads_share_the_game_budget_and_count_before_close() {
    let mut cfg = UnifiedEdgeConfig::loopback_2c_5m(NodeId(17), [3;32]);
    cfg.capacity = cfg.capacity.with_egress_mbps(1).unwrap();
    let data: Arc<[u8]> = vec![14; 65_536].into();
    cfg.http_handler = Some(sync_http_handler(move |req| {
        if req.path == "/session" { Response::text(200,"ready") }
        else { Response::shared_bytes(200,"application/octet-stream",data.clone()) }
    }));
    let host = UnifiedEdgeHost::start(cfg).await.unwrap();
    let addr = host.local_addr();
    let start = Instant::now();
    let a = tokio::spawn(request(addr,"GET","/a",""));
    let b = tokio::spawn(request(addr,"GET","/b",""));
    sleep(Duration::from_millis(850)).await;
    assert!(!a.is_finished() && !b.is_finished());
    let health = host.egress_health();
    assert!(health.payload_kbps > 0);
    let at = Instant::now();
    let (_, result) = request(addr,"GET","/session","").await;
    assert_eq!(result,b"ready");
    let control = at.elapsed();
    assert!(control < Duration::from_secs(1));
    assert_eq!(a.await.unwrap().1.len()+b.await.unwrap().1.len(),131_072);
    eprintln!("game 1 Mbps simultaneous large replies {:?}, /session {control:?}, live {health:?}",start.elapsed());
    assert!(start.elapsed() >= Duration::from_millis(2300));
    host.shutdown().await;
}

#[test]
fn shared_origin_backs_off_and_recovers_gradually() {
    for invalid in ["http://assets.invalid", "https://user@assets.invalid", "https://assets.invalid/a", "https://assets.invalid/?x"] {
        assert!(offload(invalid,None).is_err());
    }
    assert!(offload("https://assets.invalid", None).is_ok());
    let link = Delivery::new(200).unwrap();
    let stall = Duration::from_millis(90);
    link.sent(1024,stall);
    link.window.lock().unwrap().start -= Duration::from_secs(1);
    link.sent(1024,stall);
    assert_eq!(link.window.lock().unwrap().stats.target_kbps,132_000);
    for _ in 0..3 {
        link.window.lock().unwrap().start -= Duration::from_secs(1);
        link.sent(2048,Duration::ZERO);
    }
    assert_eq!(link.window.lock().unwrap().stats.target_kbps,148_500);
}

#[test]
fn crowd_backoff_needs_independent_recipients_and_ignores_old_queues() {
    let link = Delivery::new(200).unwrap();
    let account = |i| allocation::Player::Signed([i; 16]);
    for i in 1..=100 {
        link.window.lock().unwrap().allocation.players.insert(account(i), Default::default());
    }
    let flush = || {
        link.window.lock().unwrap().start -= Duration::from_secs(1);
        link.sent(0, Duration::ZERO);
        link.window.lock().unwrap().stats.target_kbps
    };
    let stall = Duration::from_millis(90);
    for _ in 0..40 { link.record(2048, stall, Some(account(1))); }
    assert_eq!(flush(), 176_000);
    for i in 1..=24 { link.record(2048, stall, Some(account(i))); }
    assert_eq!(flush(), 176_000);
    for i in 1..=25 { link.record(2048, stall, Some(account(i))); }
    let reduced = flush();
    assert_eq!(reduced, 176_000 / 3);
    for i in 1..=100 { link.record(2048, stall, Some(account(i))); }
    assert_eq!(flush(), reduced);
    for _ in 0..4 {
        link.sent(22_000_000, Duration::ZERO);
        flush();
    }
    assert_eq!(link.window.lock().unwrap().stats.target_kbps, 176_000);
}

#[test]
fn live_pacing_groups_connections_and_preserves_global_backoff() {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    let policy=allocation::Policy::parse(&format!("\"IEAS1 abcdef012345 123456789abcdef0 2048 {}\"","11".repeat(32))).unwrap();
    let d=Delivery::new(5).unwrap();
    d.window.lock().unwrap().allocation.policy=Some(policy);
    let request=|player: u8, ttl: u64| {
        let expires=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()+ttl;
        let body=format!("{player:032x}.{expires}");
        let mut mac=Hmac::<Sha256>::new_from_slice(&[17;32]).unwrap();
        mac.update(body.as_bytes());
        EdgeHttpRequest {
            method:"GET".into(),path:"/assets/blocks/ab/test.bin".into(),
            headers:vec![("x-infinite-delivery".into(),format!("{body}.{:x}",mac.finalize().into_bytes()))],
            raw_target:String::new(),body:vec![],peer_addr:"127.0.0.1:9000".parse().unwrap(),
            query:None,version:"HTTP/1.1".into(),
        }
    };
    let a=d.begin(&request(1,10)).unwrap();
    let b=d.begin(&request(1,90)).unwrap();
    assert!(Arc::ptr_eq(&a.clock,&b.clock));
    assert_eq!(a.rate(),2048);
    let c=d.begin(&request(2,90)).unwrap();
    assert!(!Arc::ptr_eq(&a.clock,&c.clock));
    let expired=d.begin(&request(3,0)).unwrap();
    let mut wrong=request(4,10);
    wrong.headers[0].1.push('0');
    let anonymous=d.begin(&wrong).unwrap();
    assert!(Arc::ptr_eq(&expired.clock,&anonymous.clock));
    assert_eq!(c.rate(),4400/3);
    drop(expired);
    drop(anonymous);
    d.window.lock().unwrap().allocation.policy.as_mut().unwrap().floor=0;
    assert_eq!(a.rate(),2200);
    d.window.lock().unwrap().stats.target_kbps=600;
    assert_eq!(b.rate(),300);
    drop(c);
    assert_eq!(a.rate(),600);
    drop(a);
    drop(b);
    assert!(d.window.lock().unwrap().allocation.players.is_empty());
    // Reusing a socket immediately preserves the measured target. A new burst
    // after an idle interval can probe again, still bound by the group ceiling.
    let next=d.begin(&request(4,90)).unwrap();
    assert_eq!(next.rate(),600);
    drop(next);
    d.window.lock().unwrap().allocation.idle_since=Some(Instant::now()-Duration::from_secs(2));
    let next=d.begin(&request(4,90)).unwrap();
    assert_eq!(next.rate(),4400);
    drop(next);
}

#[test]
fn automatic_origin_cap_expires_even_when_reload_stops() {
    let parse=|version:&str,rate:&str,suffix:&str|allocation::Policy::parse(&format!(
        "\"{version} abcdef012345 123456789abcdef0 {rate} {}{suffix}\"","11".repeat(32)));
    let auto=parse("IEAS2","1024"," 170").unwrap();
    assert_eq!(auto.effective_at(109),0);
    assert_eq!(auto.effective_at(110),1024);
    assert_eq!(auto.effective_at(169),1024);
    assert_eq!(auto.effective_at(170),0);
    assert_eq!(parse("IEAS1","1024","").unwrap().effective_at(9999),1024);
    assert_eq!(parse("IEAS2","0"," 0").unwrap().effective_at(11),0);
    for (v,r,t) in [("IEAS1","512"," 170"),("IEAS2","1024",""),("IEAS2","1024"," 0"),
                    ("IEAS2","0"," 50"),("IEAS2","256"," 12x"),("IEAS2","255"," 12")] {
        assert!(parse(v,r,t).is_none());
    }
}
