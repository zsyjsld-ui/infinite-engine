use super::*;
use crate::UnifiedEdgeConfig;
use infinite_cluster::NodeId;
use tokio::{io::{AsyncReadExt,AsyncWriteExt},net::TcpStream};
use std::{fs,path::PathBuf};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("owner-test-{:016x}",getrandom::u64().unwrap()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn config(&self) -> UnifiedEdgeConfig { UnifiedEdgeConfig::loopback_2c_5m(NodeId(7),[9;32]) }
    fn file(&self) -> PathBuf { self.0.join("infinite-deploy-node-7.toml") }
}
impl Drop for Fixture {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

async fn request(server: &Console, method: &str, path: &str, key: &str, host: &str, body: &str) -> String {
    let mut socket=TcpStream::connect((std::net::Ipv4Addr::LOCALHOST,server.port())).await.unwrap();
    let raw=format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {key}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
    socket.write_all(raw.as_bytes()).await.unwrap();
    let mut s=String::new();
    tokio::time::timeout(Duration::from_secs(5),socket.read_to_string(&mut s)).await.unwrap().unwrap();
    s
}

#[tokio::test]
async fn local_only_authenticated_and_bounded() {
    let f=Fixture::new();
    let mut config=f.config();
    let prepared=Prepared::load(&f.0,&mut config).unwrap();
    let host=Arc::new(Host::start(config).await.unwrap());
    let key=Key::generate().unwrap();
    let console=Console::start(0,key.clone(),vec![prepared.edge("zone \"A\"",&host)]).await.unwrap();
    let get=|p,k,h|request(&console,"GET",p,k,h,"");
    let reply=get("/","","localhost").await;
    assert!(reply.contains("Content-Security-Policy:") && !reply.contains(key.expose()));
    for (path,auth,origin,code) in [
        ("/api/nodes","","localhost",401),
        ("/api/pair/info","","localhost",401),
        ("/api/pair/issue",key.expose(),"localhost",405),
        ("/api/0/state","bad","localhost",401),
        ("/api/0/log","bad","localhost",401),
        ("/api/0/incidents","bad","localhost",401),
        ("/api/0/incidents?path=accounts",key.expose(),"localhost",403),
        ("/api/0/log?file=accounts","bad","localhost",403),
        ("/api/0/state",key.expose(),"example.test",403),
        ("/api/0/state",key.expose(),"localhost\r\nOrigin: https://example.test",403),
        ("/api/0/state",key.expose(),"localhost\r\nSec-Fetch-Site: cross-site",403),
        ("/api/0/state?key=bad",key.expose(),"localhost",403),
        ("/api/0/save",key.expose(),"localhost",405),
        ("/api/5/state",key.expose(),"localhost",404),
    ] {
        assert!(get(path,auth,origin).await.starts_with(&format!("HTTP/1.1 {code}")));
    }
    for (auth,host,code) in [("","localhost",401),(key.expose(),"localhost\r\nSec-Fetch-Site: cross-site",403),(key.expose(),"localhost",403)] {
        let reply=request(&console,"POST","/api/pair/issue",auth,host,"").await;
        assert!(reply.starts_with(&format!("HTTP/1.1 {code}")));
    }
    let reply=get("/api/nodes",key.expose(),"localhost").await;
    assert!(reply.contains(r#"["zone \"A\""]"#));
    let report=get("/api/0/incidents",key.expose(),"localhost").await;
    assert!(report.starts_with("HTTP/1.1 200") && report.contains("infinite-incident"));
    assert!(!report.contains(key.expose()) && !report.contains("zone"));
    assert!(request(&console,"POST","/api/0/incidents",key.expose(),"localhost","").await.starts_with("HTTP/1.1 405"));
    let log=get("/api/0/log",key.expose(),"localhost").await;
    assert!(log.starts_with("HTTP/1.1 200") && log.contains(r#""event":"start""#));
    assert!(!log.contains(key.expose()) && !log.contains("zone") && !log.contains("socket"));
    assert!(request(&console,"POST","/api/0/log",key.expose(),"localhost","").await.starts_with("HTTP/1.1 405"));
    let reply=get("/api/0/state",key.expose(),"localhost").await;
    assert!(reply.contains(r#""id":7"#) && !reply.contains("cluster_secret"));
    assert!(reply.contains(r#""ingress":{"base":512,"limit":512,"reduced":false"#));
    assert!(reply.contains(r#""active":0,"bans":0,"invalid":0,"rate":0,"untracked":0}"#));
    for field in ["warningKind", "motionQuality", "effort", "packingPressure", "delayed", "late", "thinned", "sizing", "paceSeconds", "batch", "checkpoints", "recovery"] {
        assert!(reply.contains(&format!("\"{field}\":")), "{field}");
    }
    assert!(get("/health.mjs","","localhost").await.contains("export function assess"));
    assert!(reply.contains("Cache-Control: no-store") && !reply.contains(key.expose()));
    drop(host);
    assert!(get("/api/0/state",key.expose(),"localhost").await.contains(r#""stopped":true"#));
}

#[tokio::test]
async fn fixed_tunnel_updates_local_switches_once_and_never_exports_credentials() {
    let f=Fixture::new();
    let mut config=f.config();
    let p=Prepared::load(&f.0,&mut config).unwrap();
    let revision=p.saved.revision;
    let host=Arc::new(Host::start(config).await.unwrap());
    let peer=Key::generate().unwrap();
    let agent=Console::start(0,peer.clone(),vec![p.edge("source",&host)]).await.unwrap();
    let key=Key::generate().unwrap();
    let hub=Console::start(0,key.clone(),vec![Node::tunnel("relay",agent.port(),peer.clone())]).await.unwrap();
    let pack=request(&hub,"GET","/api/0/incidents",key.expose(),"localhost","").await;
    assert!(pack.contains("infinite-incident") && !pack.contains(peer.expose()));
    let log=request(&hub,"GET","/api/0/log",key.expose(),"localhost","").await;
    assert!(log.contains(r#""side":"server""#) && !log.contains(peer.expose()));
    let state=request(&hub,"GET","/api/0/state",key.expose(),"localhost","").await;
    assert!(state.contains(r#""switches":[true, true, true]"#) && !state.contains(peer.expose()));
    let command=format!("{revision}/0/111/010");
    for code in [200,409] {
        let reply=request(&hub,"POST","/api/0/live",key.expose(),"localhost",&command).await;
        assert!(reply.starts_with(&format!("HTTP/1.1 {code}")));
        assert_eq!(host.owner_switches(),[false,true,false]);
    }
    let pace = |rev: u64, action: &str| format!("{rev}/0/pace/{action}");
    let start = pace(revision.wrapping_add(1), "start");
    for code in [200, 409] {
        let reply = request(&hub,"POST","/api/0/live",key.expose(),"localhost",&start).await;
        assert!(reply.starts_with(&format!("HTTP/1.1 {code}")));
        assert_eq!(host.admission_stats().batch_per_50ms, 4);
        assert!(host.owner_pacing() > 0);
    }
    let stop = pace(revision.wrapping_add(2), "stop");
    assert!(request(&hub,"POST","/api/0/live",key.expose(),"localhost",&stop).await.starts_with("HTTP/1.1 200"));
    assert_eq!(host.owner_pacing(), 0);
    assert!(host.admission_stats().batch_per_50ms >= 10);
    assert_eq!(host.owner_switches(),[false,true,false]);
    assert!(request(&hub,"GET","/api/local/state",key.expose(),"localhost","").await.starts_with("HTTP/1.1 403"));
    assert!(!f.file().exists());
}

#[tokio::test]
async fn edits_preview_validate_compare_and_apply_only_after_reopening() {
    let f=Fixture::new();
    let mut config=f.config();
    let mut p=Prepared::load(&f.0,&mut config).unwrap();
    // A random revision can itself contain the numbers edited below.
    p.saved.revision=72_001_500;
    let rev=p.saved.revision;
    let edge=Arc::new(Host::start(config.clone()).await.unwrap());
    let Source::Local(local)=p.edge("demo",&edge).source else {unreachable!()};
    for (op, code) in [("0/pace/start",503), ("0/pace/start/1",400), ("1/pace/start",409)] {
        assert_eq!(local.checked("live",&format!("{rev}/{op}"),||false).await,Err(code));
        assert_eq!(edge.owner_pacing(),0);
    }
    let profile=crate::DeploymentProfile::new(1,1500,None,7200).unwrap().to_string();
    let line=format!("{rev}\n{profile}");
    for (edit,code) in [(profile.replace("7200","9900"),422),
        (profile.replace("1500","0"),400),(format!("{profile}port = 42"),400)] {
        assert_eq!(local.handle("save",&format!("{rev}\n{edit}")).await.unwrap_err(),code);
    }
    let data=local.handle("preview",&line).await.unwrap();
    assert!(data.contains("total_egress_kbps = 5000") && !f.file().exists());
    assert_eq!(local.checked("save",&line,||false).await,Err(503));
    assert!(!f.file().exists());
    assert_eq!(local.saved.lock().await.revision,rev);
    let (a,b)=tokio::join!(local.handle("save",&line),local.handle("save",&line));
    assert!(matches!((a,b),(Ok(_),Err(409))|(Err(409),Ok(_))));
    assert_eq!(fs::read_to_string(f.file()).unwrap(),data);
    assert_eq!(config.capacity.total_cpu_millicores,2000);
    let next=Prepared::load(&f.0,&mut config).unwrap();
    assert_eq!((config.worker_threads.get(),config.capacity.total_cpu_millicores),(1,1500));
    assert_eq!(config.cluster_secret,[9;32]);
    fs::write(f.file(),"invalid").unwrap();
    let mut saved=next.saved;
    let edit=format!("{}\n{data}",saved.revision);
    assert_eq!(saved.update(&edit,true).unwrap_err(),409);
    assert!(Prepared::load(&f.0,&mut config).is_err());
    assert_eq!(fs::read_to_string(f.file()).unwrap(),"invalid");
}

#[test]
fn cannot_save_a_profile_that_would_prevent_the_current_world_from_starting() {
    use crate::quorum::{world::{Config,Map},ArchiveSpec};
    use infinite_cluster::{MapId,ChannelId,WorkloadDemand};
    let f=Fixture::new();
    let map=Map {
        archive:ArchiveSpec {slot:1,map:MapId(1),channel:ChannelId::PRIMARY,hash:[2;32]},
        demand:WorkloadDemand::dedicated_open_world_map(20,0,20),initial:Arc::from([1]),
    };
    let mut world=Config::new(f.config(),f.0.clone(),vec![map]);
    let mut saved=Prepared::load_world(&f.0,&mut world).unwrap().saved;
    for (cpu,net) in [(2,5000),(2000,525)] {
        let cmd=format!("{}\n{}",saved.revision,crate::DeploymentProfile::new(2,cpu,Some(net),8500).unwrap());
        assert_eq!(saved.update(&cmd,true).unwrap_err(),422);
    }
    assert!(!f.file().exists());
}

#[tokio::test]
async fn discovery_follows_only_valid_local_pairings_and_forgets_removed_peers() {
    let f=Fixture::new();
    let mut config=f.config();
    let prepared=Prepared::load(&f.0,&mut config).unwrap();
    let host=Arc::new(Host::start(config).await.unwrap());
    let peer=Key::generate().unwrap();
    let agent=Console::start(0,peer.clone(),vec![prepared.edge("local",&host)]).await.unwrap();
    let key=Key::generate().unwrap();
    let path=f.0.join("west.peer");
    fs::write(&path,format!("{} {}",agent.port(),peer.expose())).unwrap();
    fs::write(f.0.join("bad.peer"),format!("example.org:80 {}",peer.expose())).unwrap();
    let hub=Console::discover(0,key.clone(),vec![],f.0.clone()).await.unwrap();
    for expected in [r#"["west"]"#,"[]"] {
        tokio::time::timeout(Duration::from_secs(10),async {
            loop {
                let list=request(&hub,"GET","/api/nodes",key.expose(),"localhost","").await;
                if list.ends_with(expected) {break}
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }).await.unwrap();
        if expected!="[]" {
            let reply=request(&hub,"GET","/api/0/state",key.expose(),"localhost","").await;
            assert!(reply.contains(r#""id":7"#) && !reply.contains(peer.expose()));
            fs::remove_file(&path).unwrap();
        }
    }
}

#[test]
fn bounded_map_summary_prioritizes_unhealthy_slots_and_counts_all() {
    use crate::quorum::world::CheckpointState;
    let mut rows:Vec<_>=(1..=1000).map(|slot|CheckpointHealth {
        slot, map:slot.into(), channel:1, required:false, state:CheckpointState::Confirmed,
        confirmed_age_ms:Some(100),consecutive_failures:0,
    }).collect();
    rows.last_mut().unwrap().state=CheckpointState::Overdue;
    let report=checkpoint_json(rows);
    assert!(report.starts_with(r#"{"count":1000,"blocked":1,"rows":[[1000,1000,1,"Overdue""#));
    assert!(report.len()<17*1024 && report.ends_with("]]}"));
}
