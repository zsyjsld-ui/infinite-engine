//! Standalone owner launcher. Only synthetic maps and loopback game entry.
//! Embed Launch::enroll in your host to supply real resources and identity.
#[path="common/owner_world.rs"]
mod owner_world;
use infinite_cluster::{NodeId,MapId,ChannelId,WorkloadDemand};
use infinite_server::{owner::{Console,Key,Launch}, UnifiedEdgeConfig,WorldShardSpec,
    quorum::{ArchiveSpec,world::{Config,Map,Admission}}};
use std::{fs,io::{self,Write},net::SocketAddr,num::NonZeroUsize,path::{Path,PathBuf},
    sync::Arc,time::{Duration,Instant}};

fn key(path:&Path)->io::Result<Key> {
    match fs::read_to_string(path) {
        Ok(s)=>Key::parse(s.trim()),
        Err(e) if e.kind()==io::ErrorKind::NotFound=>{
            let value=Key::generate()?;
            let mut options=fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options,0o600);
            let mut f=options.open(path)?;
            f.write_all(value.expose().as_bytes())?;
            f.sync_all()?;
            Ok(value)
        }
        Err(e)=>Err(e),
    }
}

fn invalid()->io::Error {
    io::Error::other("usage: launch [--data DIR] [--port PORT] [--node ID --voter PRIVATE_IP:PORT] [--bots 0..24] [--seconds N]")
}

#[tokio::main(flavor="current_thread")]
async fn main()->io::Result<()> {
    let mut root=PathBuf::from(".infinite-owner");
    let mut port=0u16;
    let mut node=None;
    let mut bind:SocketAddr="127.0.0.1:0".parse().unwrap();
    let mut count=0u64;
    let mut duration=None;
    let mut args=std::env::args().skip(1);
    while let Some(flag)=args.next() {
        let v=args.next().ok_or_else(invalid)?;
        match flag.as_str() {
            "--data"=>root=PathBuf::from(v),
            "--port"=>port=v.parse().map_err(|_|invalid())?,
            "--node"=>node=Some(v.parse::<u32>().map_err(|_|invalid())?),
            "--voter"=>bind=v.parse().map_err(|_|invalid())?,
            "--seconds"=>duration=Some(v.parse::<u64>().map_err(|_|invalid())?),
            "--bots"=>count=v.parse().map_err(|_|invalid())?,
            _=>return Err(invalid()),
        }
    }
    if node==Some(0) || (node.is_none() && (bind.port()!=0 || !bind.ip().is_loopback())) || count>24 {
        return Err(invalid())
    }
    fs::create_dir_all(&root)?;
    let root=root.canonicalize()?;
    let stop=root.join("STOP");
    let drain=root.join("DRAIN");
    let drained=root.join("DRAINED");
    if stop.try_exists()? || drain.try_exists()? || drained.try_exists()? {
        return Err(io::Error::other("previous shutdown marker still present"))
    }
    let secret=key(&root.join("group.key"))?;
    let admin=key(&root.join("admin.key"))?;
    let player=key(&root.join("player.key"))?;
    let mut bytes=[0;32];
    for (i,b) in bytes.iter_mut().enumerate() {
        *b=u8::from_str_radix(&secret.expose()[i*2..i*2+2],16).unwrap();
    }
    if bytes==[0;32] || admin.expose()==secret.expose() || player.expose()==admin.expose() ||
        player.expose()==secret.expose() {return Err(io::Error::other("independent keys required"))}

    let mut handles=Vec::new();
    let mut nodes=Vec::new();
    let cores=std::thread::available_parallelism().map_or(1,NonZeroUsize::get).min(8);
    for id in node.map_or(1..=3,|id|id..=id) {
        let mut edge=UnifiedEdgeConfig::loopback_2c_5m(NodeId(id),bytes);
        edge.worker_threads=NonZeroUsize::new(cores.min(2)).unwrap();
        edge.capacity.total_cpu_millicores=cores as u32*1000;
        let maps=(1..=2).map(|slot|Map {
            archive:ArchiveSpec {slot,map:MapId(u32::from(slot)),channel:ChannelId::PRIMARY,hash:[7;32]},
            demand:WorkloadDemand::dedicated_open_world_map(13,0,13),initial:Arc::from([1]),
        }).collect();
        let config=Config::new(edge,root.join(format!("node-{id}")),maps);
        let label=if node.is_some() {format!("服务器 {id:02}")} else {format!("本机节点 {id:02}")};
        let auth=player.clone();
        let (handle,entry)=Launch::enroll(&label,config,bind,
            |_|Ok((WorldShardSpec::new(owner_world::map()),Box::new(owner_world::Sample))),
            move |request|(request.bearer_token()==Some(auth.expose())).then_some(Admission {account:100,slot:1})).await?;
        nodes.push(entry);
        handles.push(handle);
    }
    let panel=Console::discover(port,admin.clone(),nodes,root.join("peers")).await?;
    println!("http://127.0.0.1:{}/",panel.port());
    println!("{}",admin.expose());
    io::stdout().flush()?;
    eprintln!("管理密钥仅供本机使用。演示地图与玩家入口仅在回环地址运行。数据目录 {}",root.display());
    eprintln!("本机退出请在数据目录中新建空文件 STOP。整组停机需先在各机创建 DRAIN，全部出现 DRAINED 后再创建 STOP。");

    let started=Instant::now();
    let mut epochs=vec![None;handles.len()];
    let mut clients=tokio::task::JoinSet::new();
    while !stop.try_exists()? && !drain.try_exists()? && !duration.is_some_and(|t|started.elapsed().as_secs()>=t) {
        while clients.try_join_next().is_some() {}
        for (site,previous) in handles.iter().zip(&mut epochs) {
            if let Some(world)=site.active() {
                if *previous!=Some(world.epoch()) {
                    eprintln!("节点 {} 已接管，玩家入口 {}",world.node().0,world.ws_endpoint());
                    *previous=Some(world.epoch());
                    for i in 1..=count {clients.spawn(owner_world::player(world.clone(),i));}
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    drop(panel);
    let limit=Duration::from_secs(30);
    handles.sort_by_key(|n|n.active().is_some());
    for site in &handles {
        while let Err(error)=site.stop_candidate(limit).await {
            eprintln!("等待存档确认，将重试停机。{error:?}");
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    clients.shutdown().await;
    // Keep voters alive through a coordinated shutdown across machines.
    if drain.try_exists()? {
        fs::File::create_new(&drained)?.sync_all()?;
        eprintln!("已排空，仍在为其他节点提供存档副本。整组排空后请创建 STOP。");
        while !stop.try_exists()? {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        fs::remove_file(drained)?;
        fs::remove_file(drain)?;
    }
    if stop.try_exists()? {fs::remove_file(stop)?}
    Ok(())
}
