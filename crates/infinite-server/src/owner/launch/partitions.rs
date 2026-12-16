//! Opt-in partitioning, with no reinterpretation of existing world journals.
use super::*;
use crate::quorum::Error;
use sha2::{Digest,Sha256};

pub(super) struct Services {
    pub lanes:Vec<Failover<World>>,
    // Keep the exact set of epochs across unconfirmed partial drains.
    retiring:Option<Vec<u64>>,
    configs:Vec<(Group,Config)>,
    pub raced:bool,
    pub cpu:u32,
    pub net:u32,
}

fn offset(mut addr:SocketAddr,i:usize)->Result<SocketAddr,u16> {
    if addr.port()!=0 {addr.set_port(addr.port().checked_add(i as u16).ok_or(422u16)?)}
    Ok(addr)
}

#[cfg(feature="webtransport")]
async fn reserve_udp(base:SocketAddr,count:usize)->Result<Vec<tokio::net::UdpSocket>,u16> {
    let mut sockets=Vec::with_capacity(count);
    for i in 0..count {
        sockets.push(tokio::net::UdpSocket::bind(offset(base,i)?).await.map_err(|_|423u16)?);
    }
    Ok(sockets)
}

impl Station {
    pub(super) fn partition_groups(&self,root:&Group)->Result<Vec<Group>,u16>{
        let count=if self.split {self.config.maps.len()} else {1};
        (0..count).map(|i|{
            let group=root.partition(i as u16).map_err(|_|422u16)?;
            group.set_node_capacity(self.config.edge.capacity);
            Ok(group)
        }).collect()
    }

    pub(super) async fn check_ports(&self,addr:SocketAddr)->Result<(),u16>{
        let mut open=Vec::new();
        let count=if self.split {self.config.maps.len()} else {1};
        for i in 0..count {
            open.push(TcpListener::bind(offset(addr,i)?).await.map_err(|_|423u16)?);
        }
        #[cfg(feature="webtransport")]
        if let Some(wt)=self.config.edge.webtransport_bind_addr {
            reserve_udp(wt,count).await?;
        }
        Ok(())
    }

    pub(super) async fn verify_groups(&self,needed:usize)->Result<(),u16>{
        let groups=self.state.lock().unwrap().mounted.as_ref().ok_or(409u16)?.groups.clone();
        Self::verify_replicas(groups,needed).await
    }

    // At most eight channels with three voters each. Avoid adding up WAN
    // round trips across channels while keeping the quorum check per lane.
    pub(super) async fn verify_replicas(groups:Vec<Group>,needed:usize)->Result<(),u16> {
        if groups.is_empty() {return Err(503)}
        let mut probes=JoinSet::new();
        for group in groups {
            probes.spawn(async move {group.inspect().await.iter().flatten().count()});
        }
        while let Some(reply)=probes.join_next().await {
            if reply.map_err(|_|503u16)?<needed {return Err(503)}
        }
        Ok(())
    }

    pub(super) fn partition_json(&self,state:&State)->String {
        if !self.split {return "[]".into()}
        let service=state.mounted.as_ref().and_then(|m|m.service.as_ref());
        let rows=self.config.maps.iter().enumerate().map(|(i,map)|{
            let spec=map.archive;
            let world=service.and_then(|s|s.lanes.get(i)?.active()).map(|a|a.client);
            let epoch=world.as_ref().map_or(0,World::epoch);
            let host=world.as_ref().and_then(World::host);
            let entry=host.as_ref().map_or_else(||"null".to_owned(),|h|h.entry_json());
            let queue=host.as_deref().map_or_else(||"null".to_owned(),combat_queue_json);
            let ingress=host.as_deref().map_or_else(||"null".to_owned(),ingress_json);
            let assessment=host.as_ref().and_then(|h|h.owner_capacity().0);
            let cpu=assessment.map_or(0,|a|a.compute_bps);
            let (online,out,socket,paused)=host.map_or((0,0,String::new(),false),|h|(
                h.online_sessions(),h.egress_health().payload_kbps,h.local_addr().to_string(),h.in_maintenance()));
            // Only publish a comparable estimate. Connections admitted since
            // the last window already consume part of the headroom.
            let spare=assessment.filter(|a|!paused && !a.motion_thinned && a.pressure.is_none() && a.players>=8)
                .and_then(|a|a.recommended_players.map(|n|(n as usize).saturating_sub(online.max(a.players as usize))))
                .map_or_else(||"null".to_owned(),|n|n.to_string());
            let archive=world.as_ref().and_then(World::host).map_or("null".into(),|h|{
                let a=h.storage_health();
                let stats=world.as_ref().unwrap().reconnect_stats();
                format!(r#"{{"pending":{},"oldest":{},"overdue":{},"blocked":{},"failed":{},"storage":"{:?}","waiting":{},"rate":{},"deferred":{}}}"#,
                    a.pending,a.oldest_pending_ms,a.checkpoint_overdue(),a.memory.blocked,a.failed_archives,a.phase,
                    stats.waiting,stats.grants_per_second,stats.deferred)
            });
            format!(r#"{{"archive":{archive},"entry":{entry},"ingress":{ingress},"combatQueue":{queue},"spare":{spare},"slot":{},"map":{},"channel":{},"epoch":"{epoch}","players":{online},"out":{out},"cpu":{cpu},"socket":"{socket}","maintenance":{paused}}}"#,spec.slot,spec.map.0,spec.channel.0)
        }).collect::<Vec<_>>();
        format!("[{}]",rows.join(","))
    }
}

fn token(epochs:&[u64])->u64 {
    if epochs.len()==1 {return epochs[0]}
    if epochs.iter().all(|v|*v==0) {return 0}
    let mut digest=Sha256::new();
    for epoch in epochs {digest.update(epoch.to_le_bytes());}
    u64::from_le_bytes(digest.finalize()[..8].try_into().unwrap()).max(1)
}

impl Services {
    pub fn start(site:&Station,groups:Vec<Group>,config:Config,index:usize)->Result<Self,u16>{
        let cpu=config.edge.capacity.safe_cpu_ceiling_mcpu();
        let net=config.edge.capacity.safe_egress_ceiling_kbps();
        let mut configs=Vec::new();
        for (i,group) in groups.into_iter().enumerate() {
            let mut c=config.clone();
            if site.split {
                c.maps=vec![config.maps[i].clone()];
                c.cache_parent.push(format!("channel-{}",c.maps[0].archive.slot));
                fs::create_dir_all(&c.cache_parent).map_err(|_|500u16)?;
                c.edge.bind_addr=offset(c.edge.bind_addr,i)?;
                #[cfg(feature="webtransport")]
                if let Some(wt)=c.edge.webtransport_bind_addr {
                    c.edge.webtransport_bind_addr=Some(offset(wt,i)?);
                }
                c.check().map_err(|_|422u16)?;
                // Stagger the first election. A late or missing preferred
                // candidate cannot stop the other two from taking over.
                if i%3!=index {group.defer_election(Duration::from_secs(3));}
            }
            configs.push((group,c));
        }
        let lanes=configs.iter().map(|(g,c)|(site.start)(g,c.clone())).collect::<Result<_,_>>()?;
        Ok(Self {lanes,configs,retiring:None,raced:false,cpu,net})
    }

    fn epochs(&self)->Vec<u64>{
        self.lanes.iter().map(|s|s.active().map_or(0,|a|a.client.epoch())).collect()
    }

    pub fn generation(&self)->u64 {token(&self.epochs())}
    pub fn active(&self)->Vec<World> {
        self.lanes.iter().filter_map(|s|s.active().map(|s|s.client)).collect()
    }

    pub fn observe(&self)->Result<Option<Active>,()> {
        let mut active=None;
        for s in &self.lanes {
            if let Some((host,_,world))=s.observe_host()()? {
                let node=active.get_or_insert_with(||Active {
                    host,epoch:self.generation(),checkpoints:Vec::new(),
                    recovery:Some((world.reconnect_stats(),world.archive_recovery())),
                });
                node.checkpoints.extend(world.checkpoint_health());
            }
        }
        Ok(active)
    }

    pub fn maintain(&self,epoch:u64,pause:bool)->Result<(),u16> {
        let active=self.active();
        if epoch!=self.generation() || active.is_empty() {return Err(409)}
        for client in active {
            if client.maintenance()!=pause {client.maintenance_mode(pause)?;}
        }
        Ok(())
    }

    pub async fn retire(&mut self,site:&Station,epoch:u64,limit:Duration)->Result<(),Error> {
        self.raced=false;
        if self.retiring.is_none() {
            let epochs=self.epochs();
            if token(&epochs)!=epoch {
                self.raced=true;
                return Err(Error::Stopped)
            }
            self.retiring=Some(epochs);
        }
        let epochs=self.retiring.as_mut().unwrap();
        let mut stopped=Vec::<usize>::new();
        // Stop standbys first. A racing promotion must be reconfirmed.
        for idle in [true,false] {
            for (i,expected) in epochs.iter_mut().enumerate() {
                if (*expected==0)!=idle {continue}
                if let Err(e)=self.lanes[i].retire(*expected,limit).await {
                    if idle && self.lanes[i].active().is_some() {
                        // An in-flight election became live. Re-arm only
                        // standbys that already completed this cancellation.
                        for j in stopped {
                            let (group,config)=&self.configs[j];
                            self.lanes[j]=(site.start)(group,config.clone()).map_err(|_|Error::Stopped)?;
                        }
                        self.raced=true;
                        self.retiring=None;
                    }
                    return Err(e)
                }
                if idle {stopped.push(i)}
                *expected=0;
            }
        }
        Ok(())
    }
}

// Reserve all consecutive private ports before publishing an offer. In
// loopback demos retry ephemeral allocations if a neighbour is occupied.
pub(super) async fn reserve(bind:SocketAddr,count:usize,reopen:bool)->io::Result<(TcpListener,Vec<TcpListener>)> {
    // A previous listener may still be winding down on a fast restart.
    // Keep the signed address and exclusive binding. Never replace a peer
    // or wait indefinitely on an unrelated process occupying its port.
    if reopen {
        for delay in [50,100,200,400,800,1000] {
            match bind_range(bind,count).await {
                Err(e) if e.kind()==io::ErrorKind::AddrInUse=>
                    tokio::time::sleep(Duration::from_millis(delay)).await,
                result=>return result,
            }
        }
    }
    bind_range(bind,count).await
}

async fn bind_range(bind:SocketAddr,count:usize)->io::Result<(TcpListener,Vec<TcpListener>)> {
    // On Windows outgoing test connections can fragment the ephemeral
    // range for minutes. Try the OS first, then a bounded set of exclusive
    // loopback ranges below the usual ephemeral pool. Never move a signed
    // or explicitly requested endpoint.
    let fallback=cfg!(windows) && bind.ip().is_loopback() && bind.port()==0 && count>1;
    for attempt in 0..if fallback {64} else {32} {
        let mut candidate=bind;
        if fallback && attempt>=8 {
            let random=getrandom::u32().map_err(|_|io::Error::other("loopback port allocation"))?;
            candidate.set_port(20000+(random%28000) as u16);
        }
        let first=match TcpListener::bind(candidate).await {
            Ok(listener)=>listener,
            Err(e) if fallback && matches!(e.kind(),io::ErrorKind::AddrInUse|io::ErrorKind::PermissionDenied)=>continue,
            Err(e)=>return Err(e),
        };
        let mut rest=Vec::new();
        for i in 1..count {
            let Ok(addr)=offset(first.local_addr()?,i) else {break};
            match TcpListener::bind(addr).await {
                Ok(listener)=>rest.push(listener),
                Err(e) if bind.port()!=0=>return Err(e),
                Err(_)=>break,
            }
        }
        if rest.len()+1==count {return Ok((first,rest))}
    }
    Err(io::Error::other("consecutive voter ports unavailable"))
}

#[cfg(feature="webtransport")]
#[tokio::test]
async fn udp_preflight_checks_each_game_lane_and_releases_partial_reservations() {
    let any="127.0.0.1:0".parse().unwrap();
    let pair=reserve_udp(any,2).await.unwrap();
    assert_ne!(pair[0].local_addr().unwrap(),pair[1].local_addr().unwrap());
    assert_eq!(offset("127.0.0.1:65535".parse().unwrap(),1),Err(422));
    for _ in 0..16 {
        let second=tokio::net::UdpSocket::bind(any).await.unwrap();
        let mut base=second.local_addr().unwrap();
        base.set_port(base.port()-1);
        if reserve_udp(base,1).await.is_err() {continue}
        assert_eq!(reserve_udp(base,2).await.unwrap_err(),423);
        let first=reserve_udp(base,1).await.unwrap();
        assert_eq!(first[0].local_addr().unwrap(),base);
        assert_eq!(second.local_addr().unwrap(),offset(base,1).unwrap());
        return
    }
    panic!("no free adjacent UDP port");
}

#[tokio::test]
async fn dynamic_loopback_ranges_are_contiguous_and_never_relocated_on_reopen() {
    let bind="127.0.0.1:0".parse().unwrap();
    let (first,rest)=bind_range(bind,20).await.unwrap();
    let original=first.local_addr().unwrap();
    assert_eq!(rest.len(),19);
    for (i,socket) in rest.iter().enumerate() {
        assert_eq!(socket.local_addr().unwrap(),offset(original,i+1).unwrap());
    }
    assert!(bind_range(original,20).await.is_err());
    drop(first);
    // Even if the first port is available, neighbours cannot be taken over.
    assert!(bind_range(original,20).await.is_err());
    drop(rest);
}
