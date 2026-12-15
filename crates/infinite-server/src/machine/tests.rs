use super::*;

#[test]
fn foreground_shares_one_ceiling_and_reclaims_an_idle_hosts_share() {
    let machine = Arc::new(Machine::default());
    let a = machine.register(4400,1700,true);
    let b = machine.register(4400,1700,true);
    assert_eq!((a.foreground_limit(),b.foreground_limit()), (2200,2200));
    a.sample.lock().unwrap().load.foreground=3000;
    assert_eq!((a.foreground_limit(),b.foreground_limit()), (4125,275));
    b.sample.lock().unwrap().load.foreground=1000;
    let (x,y)=(a.foreground_limit(),b.foreground_limit());
    assert!(x>y && x+y<=4400);
    assert_eq!(machine.status().bulk_kbps,200);
    drop(a);
    assert_eq!(b.foreground_limit(),4400);
}

#[test]
fn sum_demand_limit_repair_and_release_retired_hosts() {
    let machine = Arc::new(Machine::default());
    let a = machine.register(4400, 1700, true);
    let b = machine.register(4400, 1700, true);
    let voter = machine.register(4400, 0, false);
    a.sample.lock().unwrap().load.foreground = 1200;
    b.sample.lock().unwrap().load.foreground = 800;
    assert_eq!(machine.status().bulk_kbps, 1200);
    let first = machine.repair().unwrap();
    assert!(voter.machine.repair().is_none());
    drop(first);
    a.sample.lock().unwrap().load.cpu = 1000;
    b.sample.lock().unwrap().load.cpu = 750;
    assert_eq!(machine.status().bulk_kbps, 300);
    assert!(machine.status().cpu_pressure);
    for pressure in [MEMORY, DISK] {
        a.sample.lock().unwrap().load.flags = pressure;
        assert!(machine.repair().is_none());
    }
    a.sample.lock().unwrap().load.flags = CONGESTED;
    assert_eq!(machine.status().bulk_kbps, 0);
    drop(a);
    assert_eq!(machine.status().bulk_kbps, 1800);
    b.sample.lock().unwrap().at = Instant::now() - Duration::from_secs(4);
    assert!(machine.status().congested);
    drop(b);
    assert_eq!(machine.status().bulk_kbps, 4400);
}

#[tokio::test]
async fn two_background_flows_draw_from_one_clock() {
    let machine = Arc::new(Machine::default());
    let a = machine.register(880, 1700, true);
    let b = machine.register(880, 1700, true);
    async fn download(m: &Machine) {
        let mut left = 32_768;
        while left > 0 {
            let (n, _) = m.clock.grant(left, 0, || m.status().bulk_kbps).await;
            assert!(n != 0);
            left -= n;
        }
    }
    let t = Instant::now();
    tokio::join!(download(&a.machine), download(&b.machine));
    assert!(t.elapsed() >= Duration::from_millis(1150));
}

#[tokio::test]
async fn bulk_writes_follow_the_current_game_load_and_resume() {
    let machine=Arc::new(Machine::default());
    let host=machine.register(4400,1000,true);
    let grant=||machine.grant_bulk(64*1024);
    assert_eq!(grant().await,6600);
    host.sample.lock().unwrap().load.foreground=3600;
    assert_eq!(grant().await,1200);
    host.sample.lock().unwrap().load.flags=DISK;
    assert_eq!(grant().await,300);
    host.sample.lock().unwrap().load.flags=CONGESTED;
    let pending=grant();
    tokio::pin!(pending);
    assert!(tokio::time::timeout(Duration::from_millis(25),&mut pending).await.is_err());
    *host.sample.lock().unwrap()=Sample {load:Load {ceiling:4400,hosts:1,..Load::default()},
        at:Instant::now(),bytes:0,work_us:0};
    assert_eq!(tokio::time::timeout(Duration::from_secs(2),pending).await.unwrap(),6600);
}

#[tokio::test]
async fn management_streams_pace_only_bulk_responses() {
    use crate::edge_http::{serve_http_connection,sync_http_handler,EdgeHttpResponse,Traffic};
    use tokio::{io::{AsyncReadExt,AsyncWriteExt},net::{TcpListener,TcpStream},sync::watch};

    const SIZE:usize=32*1024;
    let machine=process();
    let host=machine.register(4400,1000,true);
    let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();
    for (foreground,bulk) in [(0,true),(3600,true),(4400,true),(4400,false)] {
        let mut client=TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (server,peer)=listener.accept().await.unwrap();
        let handler=sync_http_handler(move |_|{
            let response=EdgeHttpResponse::bytes(200,"application/octet-stream",vec![0;SIZE]);
            if bulk {response.with_header("X-Infinite-Archive","stable")} else {response}
        });
        let (_keep,stop)=watch::channel(false);
        let traffic=Traffic::Management(|r|r.headers.iter().any(|(k,_)|k=="X-Infinite-Archive"));
        client.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await.unwrap();
        {
            let mut sample=host.sample.lock().unwrap();
            sample.load.foreground=foreground;
            sample.at=Instant::now();
        }
        let mut received=Vec::new();
        let t=Instant::now();
        let (_,read)=tokio::join!(
            serve_http_connection(server,peer,handler,0,stop,traffic),
            client.read_to_end(&mut received)
        );
        read.unwrap();
        let elapsed=t.elapsed();
        let paused=bulk && foreground==4400;
        println!("foreground={foreground} bulk={bulk} paused={paused} elapsed={elapsed:?}");
        if paused {
            assert!(received.starts_with(b"HTTP/1.1 429 ") && received.len()<SIZE);
        } else {
            assert!(received.starts_with(b"HTTP/1.1 200 ") && received.len()>SIZE);
            if bulk {
                let ms=SIZE as u64*8/u64::from((4400-foreground)/2);
                assert!(elapsed>=Duration::from_millis(ms.saturating_sub(25)));
            }
        }
    }
}
