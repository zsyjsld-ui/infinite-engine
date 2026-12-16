//! Standalone owner launcher. Synthetic maps. Game entry defaults to loopback.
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

fn memory_ceiling(cores:usize) -> u32 {
    let mut mib=if cores==1 {2048} else {4096};
    if let Ok(info)=fs::read_to_string("/proc/meminfo") {
        if let Some(kib)=info.lines().find_map(|line|line.strip_prefix("MemTotal:")?
            .split_whitespace().next()?.parse::<u64>().ok()) {
            mib=mib.min(kib/1024);
        }
    }
    if let Ok(raw)=fs::read_to_string("/sys/fs/cgroup/memory.max") {
        if let Ok(limit)=raw.trim().parse::<u64>() {mib=mib.min(limit/(1024*1024));}
    }
    mib as u32
}

fn invalid()->io::Error {
    io::Error::other("usage: launch [--setup | --portal] [--partitioned] [--webtransport] [--join-file FILE] [--data DIR] [--port PORT] [--node ID --voter PRIVATE_IP:PORT [--pair-port PORT]] [--bots 0..24] [--seconds N] [--game-mbps N] [--entry-key FILE] [--preview-map FILE] [--assets-origin HTTPS_ORIGIN] [--machine-dir DIR]")
}

// The interactive preset uses its own directory, separate from local demos.
fn preset(root:&Path)->io::Result<(u32,SocketAddr)> {
    let path=root.join("node.conf");
    let parse=|text:&str| {
        let (id,ip)=text.trim().split_once(' ').ok_or_else(invalid)?;
        let id=id.parse::<u32>().map_err(|_|invalid())?;
        let ip=ip.parse::<std::net::IpAddr>().map_err(|_|invalid())?;
        if id==0 || !match ip {
            std::net::IpAddr::V4(v)=>v.is_private() || v.is_loopback(),
            std::net::IpAddr::V6(v)=>v.is_unique_local() || v.is_loopback(),
        } {return Err(invalid())}
        Ok((id,SocketAddr::new(ip,9100)))
    };
    if path.try_exists()? {return parse(&fs::read_to_string(path)?)}
    if fs::read_dir(root)?.next().is_some() {
        return Err(io::Error::other("use a dedicated directory or restore node.conf"))
    }
    loop {
        let mut id=String::new();
        let mut ip=String::new();
        eprintln!("本机节点编号（每台不同，例如 1、2、3）");
        if io::stdin().read_line(&mut id)?==0 {return Err(invalid())}
        eprintln!("本机私网 IP（例如 10.0.0.11，组内使用 TCP 9100、8911）");
        if io::stdin().read_line(&mut ip)?==0 {return Err(invalid())}
        let text=format!("{} {}",id.trim(),ip.trim());
        let Ok((id,addr))=parse(&text) else {
            eprintln!("编号须为正整数，地址须为本机私网 IP 或回环地址。请重试。");
            continue
        };
        if std::net::TcpListener::bind(addr).is_err() ||
            std::net::TcpListener::bind(SocketAddr::new(addr.ip(),8911)).is_err() {
            eprintln!("本机无法监听该地址或所需端口已占用，请重试。");
            continue
        }
        let mut file=fs::File::create_new(&path)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        return Ok((id,addr))
    }
}

#[tokio::main(flavor="current_thread")]
async fn main()->io::Result<()> {
    let mut root=None;
    let mut port=None;
    let mut setup=false;
    let mut split=false;
    #[cfg(feature="webtransport")]
    let mut webtransport=false;
    let mut join_file:Option<PathBuf>=None;
    let mut portal=false;
    let mut node=None;
    let mut pair_port=None;
    let mut bind:SocketAddr="127.0.0.1:0".parse().unwrap();
    let mut count=0u64;
    let mut duration=None;
    let mut assets=None;
    let mut machine=None;
    let mut game_mbps=None;
    let mut preview_map:Option<PathBuf>=None;
    let mut entry_file=std::env::var_os("INFINITE_ENTRY_KEY_FILE").map(PathBuf::from);
    let mut args=std::env::args().skip(1);
    while let Some(flag)=args.next() {
        if flag=="--portal" {portal=true;continue}
        if flag=="--partitioned" {split=true;continue}
        #[cfg(feature="webtransport")]
        if flag=="--webtransport" {webtransport=true;continue}
        if flag=="--setup" {setup=true;continue}
        let v=args.next().ok_or_else(invalid)?;
        match flag.as_str() {
            "--join-file"=>join_file=Some(PathBuf::from(v)),
            "--entry-key"=>entry_file=Some(PathBuf::from(v)),
            "--preview-map"=>preview_map=Some(PathBuf::from(v)),
            "--data"=>root=Some(PathBuf::from(v)),
            "--port"=>port=Some(v.parse::<u16>().map_err(|_|invalid())?),
            "--pair-port"=>pair_port=Some(v.parse::<u16>().map_err(|_|invalid())?),
            "--node"=>node=Some(v.parse::<u32>().map_err(|_|invalid())?),
            "--voter"=>bind=v.parse().map_err(|_|invalid())?,
            "--seconds"=>duration=Some(v.parse::<u64>().map_err(|_|invalid())?),
            "--bots"=>count=v.parse().map_err(|_|invalid())?,
            "--game-mbps"=>game_mbps=Some(v.parse::<u32>().map_err(|_|invalid())?),
            "--assets-origin"=>assets=Some(infinite_server::resources::offload(&v,None)?),
            "--machine-dir"=>machine=Some(PathBuf::from(v)),
            _=>return Err(invalid()),
        }
    }
    if (join_file.is_some() && node.is_none()) || (split && !setup && node.is_none()) {return Err(invalid())}
    if entry_file.is_some() && node.is_none() {return Err(invalid())}
    #[cfg(feature="webtransport")]
    if webtransport && entry_file.is_none() {return Err(invalid())}
    // A disposable browser exercise uses a tiny IMAP shared with the WASM
    // client. Never change the identity of a normal or restored sample map.
    let preview=if let Some(path)=preview_map {
        if !split || node!=Some(1) || setup || portal || join_file.is_some() ||
            !bind.ip().is_loopback() || bind.port()!=0 || pair_port!=Some(0) ||
            port!=Some(0) || entry_file.is_none() || machine.is_some() || assets.is_some() ||
            duration.is_none() || root.as_ref().ok_or_else(invalid)?.try_exists()? {
            return Err(invalid())
        }
        if fs::metadata(&path)?.len()!=64 {return Err(invalid())}
        let data:[u8;64]=fs::read(path)?.try_into().map_err(|_|invalid())?;
        let hash=infinite_protocol::asset::MapAsset::decode(&data).map_err(|_|invalid())?.hash;
        Some((data,hash))
    } else {None};
    if portal {
        if assets.is_some() || machine.is_some() || game_mbps.is_some() ||
            setup || node.is_some() || pair_port.is_some() || count!=0 ||
            bind!="127.0.0.1:0".parse::<SocketAddr>().unwrap() {return Err(invalid())}
        let root=root.unwrap_or_else(||PathBuf::from(".infinite-portal"));
        fs::create_dir_all(&root)?;
        let stop=root.join("STOP");
        if stop.try_exists()? {return Err(io::Error::other("previous shutdown marker still present"))}
        let admin=key(&root.join("portal.key"))?;
        let panel=Console::portal(port.unwrap_or(8920),admin.clone(),root.clone()).await?;
        println!("http://127.0.0.1:{}/",panel.port());
        println!("{}",admin.expose());
        io::stdout().flush()?;
        eprintln!("统一管理入口仅监听本机。首次登录请从当前管理主控生成一次性入口码。请妥善保管 {}。",root.display());
        let started=Instant::now();
        while !stop.try_exists()? && !duration.is_some_and(|t|started.elapsed().as_secs()>=t) {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        drop(panel);
        if stop.try_exists()? {fs::remove_file(stop)?}
        return Ok(())
    }
    let root=root.unwrap_or_else(||PathBuf::from(if setup {".infinite-fleet"} else {".infinite-owner"}));
    let port=port.unwrap_or(if setup {8910} else {0});
    let capacity=infinite_cluster::NodeCapacity::default()
        .with_egress_mbps(game_mbps.unwrap_or(5)).ok_or_else(invalid)?;
    let _coordination=if let Some(dir)=machine {
        fs::create_dir_all(&dir)?;
        Some(infinite_server::machine::coordinate(&dir)?)
    } else {None};
    if node==Some(0) || (node.is_none() && (pair_port.is_some() || bind.port()!=0 || !bind.ip().is_loopback())) || count>24 {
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
    if setup {
        if node.is_some() || pair_port.is_some() {return Err(invalid())}
        let (id,addr)=preset(&root)?;
        bind=addr;
        node=Some(id);
        pair_port=Some(8911);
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

    let login=if let Some(path)=entry_file {
        let text=fs::read_to_string(path)?;
        if [&admin,&secret,&player].iter().any(|k|k.expose().eq_ignore_ascii_case(text.trim())) {
            return Err(io::Error::other("independent login key required"))
        }
        Some(Arc::new(infinite_server::quorum::world::LoginKey::from_hex(text.trim()).ok_or_else(invalid)?))
    } else {None};
    // A missing environment variable must not silently resume a ticketed
    // deployment with the sample account handler.
    let required=root.join("entry-required");
    if login.is_some() {
        if !required.try_exists()? {fs::File::create_new(required)?.sync_all()?}
    } else if required.try_exists()? {return Err(io::Error::other("missing login key"))}
    let mut handles=Vec::new();
    let mut nodes=Vec::new();
    let cores=std::thread::available_parallelism().map_or(1,NonZeroUsize::get).min(8);
    for id in node.map_or(1..=3,|id|id..=id) {
        let mut edge=UnifiedEdgeConfig::loopback_2c_5m(NodeId(id),bytes);
        edge.capacity=capacity;
        let admission=login.clone();
        if admission.is_some() {
            // Enrollment requires a private or loopback address. Only the
            // per-game TLS proxy should expose the WebSocket to the public.
            edge.bind_addr=SocketAddr::new(bind.ip(),19100);
            #[cfg(feature="webtransport")]
            if webtransport {
                // Keep the listener on the private interface. The login broker
                // only publishes explicitly mapped public QUIC endpoints.
                edge.webtransport_bind_addr=Some(edge.bind_addr);
            }
        }
        edge.http_handler=assets.clone();
        edge.worker_threads=NonZeroUsize::new(cores.min(2)).unwrap();
        edge.capacity.total_cpu_millicores=cores as u32*1000;
        edge.capacity.total_memory_mib=memory_ceiling(cores);
        let maps=(1..=if split {4} else {2}).map(|slot|Map {
            archive:ArchiveSpec {slot,map:MapId(u32::from(slot)),channel:ChannelId::PRIMARY,hash:preview.map_or([7;32],|(_,hash)|hash)},
            demand:WorkloadDemand::dedicated_open_world_map(13,0,13),initial:Arc::from([1]),
        }).collect();
        let config=Config::new(edge,root.join(format!("node-{id}")),maps);
        let label=if node.is_some() {format!("服务器 {id:02}")} else {format!("本机节点 {id:02}")};
        let auth=player.clone();
        let (handle,entry)=Launch::enroll_with_partitions(&label,config,bind,split,
            move |_|{
                let map=match preview {
                    Some((data,_))=>infinite_protocol::asset::MapAsset::decode(&data)
                        .expect("validated immutable preview map"),
                    None=>owner_world::map(),
                };
                Ok((WorldShardSpec::new(map),Box::new(owner_world::Sample)))
            },
            move |request|{
                if let Some(key)=&admission {return key.authorize(request,id)}
                if request.bearer_token()!=Some(auth.expose()) {return None}
                // Only for this synthetic demo, with a distinct test account per slot.
                let slot=if split {request.header("x-demo-slot").unwrap_or("1").parse().ok()?} else {1};
                Some(Admission {account:99+u64::from(slot),slot})
            }).await?;
        if let Some(key)=&login {handle.require_ticketed_workers(key.clone());}
        nodes.push(entry);
        handles.push(handle);
    }
    let panel=if node.is_some() {
        Console::pairable(port,admin.clone(),nodes.remove(0),root.join("peers"),pair_port.unwrap_or(0)).await?
    } else {
        Console::discover(port,admin.clone(),nodes,root.join("peers")).await?
    };
    if let Some(file)=join_file {
        panel.join_group(&fs::read_to_string(file)?).await?;
    }
    println!("http://127.0.0.1:{}/",panel.port());
    println!("{}",admin.expose());
    io::stdout().flush()?;
    eprintln!("管理密钥仅供本机使用。演示地图默认仅在回环地址运行。数据目录 {}",root.display());
    eprintln!("本机退出请在数据目录中新建空文件 STOP。整组停机需先在各机创建 DRAIN，全部出现 DRAINED 后再创建 STOP。");

    let started=Instant::now();
    let mut epochs=vec![std::collections::BTreeMap::new();handles.len()];
    let mut clients=tokio::task::JoinSet::new();
    while !stop.try_exists()? && !drain.try_exists()? && !duration.is_some_and(|t|started.elapsed().as_secs()>=t) {
        while clients.try_join_next().is_some() {}
        for (site,previous) in handles.iter().zip(&mut epochs) {
            for world in site.active_worlds() {
                let first=world.archives()[0].slot;
                if previous.get(&first)!=Some(&world.epoch()) {
                    eprintln!("节点 {} 已接管，玩家入口 {}",world.node().0,world.ws_endpoint());
                    previous.insert(first,world.epoch());
                    for i in 1..=count {
                        if !split || first==1+(i%2) as u16 {clients.spawn(owner_world::player(world.clone(),i));}
                    }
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
