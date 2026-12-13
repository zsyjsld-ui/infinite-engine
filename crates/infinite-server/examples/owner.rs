//! Disposable loopback drill. No production data, ports or application secrets.
#[path="common/owner_world.rs"]
mod owner_world;
use owner_world::{Sample,map,player};
use infinite_cluster::{NodeId, MapId, ChannelId, WorkloadDemand};
use infinite_server::{
    UnifiedEdgeConfig, WorldShardSpec,
    owner::{Console, Key, Prepared},
    quorum::{Group, Member, Layout, ArchiveSpec, world::{Config, Map}},
};
use std::{fs, sync::Arc, time::Duration};
use tokio::{net::TcpListener, time::sleep};

fn random<const N:usize>() -> [u8;N] {
    let mut data=[0;N];
    getrandom::fill(&mut data).unwrap();
    data
}

#[tokio::main(flavor="current_thread")]
async fn main() {
    let seconds=std::env::args().nth(1).map(|s|s.parse::<u64>().expect("duration in seconds")).unwrap_or(3600);
    let dir=std::env::temp_dir().join(format!("infinite-owner-{:016x}",getrandom::u64().unwrap()));
    fs::create_dir(&dir).unwrap();
    let mut sockets=Vec::new();
    for _ in 0..3 { sockets.push(TcpListener::bind("127.0.0.1:0").await.unwrap()); }
    let members=std::array::from_fn(|i|Member {address:sockets[i].local_addr().unwrap(),key:random()});
    let group=Group::new(random(),Layout::World,members).unwrap();
    let mut voters=Vec::new();
    for (i,socket) in sockets.into_iter().enumerate() {
        voters.push(group.create_replica(i,dir.join(i.to_string()),socket).unwrap());
    }
    let secret=random();
    let candidate=|id| {
        let edge=UnifiedEdgeConfig::loopback_2c_5m(NodeId(id),secret);
        let maps=(1..=2).map(|slot|Map {
            archive:ArchiveSpec {slot,map:MapId(u32::from(slot)),channel:ChannelId::PRIMARY,hash:[7;32]},
            demand:WorkloadDemand::dedicated_open_world_map(12,0,12),initial:Arc::from([1])
        }).collect();
        let mut config=Config::new(edge,dir.clone(),maps);
        let settings=Prepared::load_world(&dir,&mut config).unwrap();
        let service=group.worlds(config,
            |_|Ok((WorldShardSpec::new(map()),Box::new(Sample))), |_|None).unwrap();
        (settings,service)
    };
    let (one,mut first)=candidate(1);
    let limit=Duration::from_secs(30);
    let world=first.wait_active(limit).await.unwrap().client;
    let (two,second)=candidate(2);
    let nodes=vec![one.world("演练服 · 东区 01",&group,&first),two.world("演练服 · 东区 02",&group,&second)];
    let key=Key::generate().unwrap();
    let console=Console::start(0,key.clone(),nodes).await.unwrap();
    println!("http://127.0.0.1:{}/",console.port());
    println!("{}",key.expose());
    std::io::Write::flush(&mut std::io::stdout()).unwrap();
    eprintln!("本机演练，运行 {seconds} 秒。配置仅保留到演练结束。");
    let mut clients=tokio::task::JoinSet::new();
    for id in 1..=24 {
        clients.spawn(player(world.clone(),id));
    }
    sleep(Duration::from_secs(seconds)).await;
    drop(console);
    second.shutdown().await;
    first.drain_world(limit).await.unwrap();
    clients.shutdown().await;
    for voter in voters { voter.shutdown().await; }
    fs::remove_dir_all(&dir).unwrap();
}
