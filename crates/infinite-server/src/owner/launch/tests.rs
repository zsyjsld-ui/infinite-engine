use super::*;
use crate::{UnifiedEdgeConfig, battle_application::NoApplication,quorum::{ArchiveSpec,world::Map}};
use infinite_cluster::{NodeId, WorkloadDemand,MapId,ChannelId};
use infinite_core::{GridPosition,CollisionMap};
use infinite_protocol::asset::MapAsset;
use std::num::NonZeroU32;

pub(super) struct Lab(PathBuf);
impl Lab {
    pub(super) fn new()->Self {
        let path=std::env::temp_dir().join(format!("infinite-launch-{:016x}",getrandom::u64().unwrap()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    pub(super) async fn enroll(&self,id:u32,secret:u8)->io::Result<(Launch,Node)> {
        self.with_partitions(id,secret,false).await
    }
    pub(super) async fn with_partitions(&self,id:u32,secret:u8,split:bool)->io::Result<(Launch,Node)> {
        self.with_voter(id,secret,split,"127.0.0.1:0".parse().unwrap()).await
    }
    pub(super) async fn with_voter(&self,id:u32,secret:u8,split:bool,bind:SocketAddr)->io::Result<(Launch,Node)> {
        let edge=UnifiedEdgeConfig::loopback_2c_5m(NodeId(id),[secret;32]);
        let map=Map {
            archive:ArchiveSpec {slot:1,map:MapId(1),channel:ChannelId::PRIMARY,hash:[1;32]},
            demand:WorkloadDemand::dedicated_open_world_map(8,0,8),initial:Arc::from([0]),
        };
        let mut maps=vec![map.clone()];
        if split {
            for slot in 2..=4 {
                let mut m=map.clone();
                m.archive.slot=slot;
                m.archive.map=MapId(slot.into());
                maps.push(m);
            }
        }
        let cfg=Config::new(edge,self.0.join(id.to_string()),maps);
        Launch::enroll_with_partitions("test",cfg,bind,split, |_|{
            let n=|i|NonZeroU32::new(i).unwrap();
            let map=CollisionMap::new(GridPosition::default(),n(8),n(8),n(256)).unwrap();
            Ok((WorldShardSpec::new(MapAsset {map,hash:[1;32]}),Box::new(NoApplication)))
        }, |_|None).await
    }
}
impl Drop for Lab {fn drop(&mut self){let _=fs::remove_dir_all(&self.0);}}

fn local(node:&Node)->&Local {
    match &node.source {Source::Local(l)=>l,_=>panic!()}
}

async fn request_list(nodes:&[Arc<Node>])->String {
    let mut parts=Vec::new();
    for (i,node) in nodes.iter().enumerate() {
        parts.push(format!("{i}/{}",local(node).saved.lock().await.revision));
    }
    parts.join(",")
}

const LIMIT:Duration=Duration::from_secs(30);
async fn leader(all:&[Launch])->(usize,World) {
    tokio::time::timeout(LIMIT,async {
        loop {
            let live:Vec<_>=all.iter().enumerate().filter_map(|(i,n)|Some((i,n.active()?))).collect();
            assert!(live.len()<=1);
            if let Some(first)=live.into_iter().next() {return first}
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
    }).await.unwrap()
}

#[tokio::test]
async fn quick_restart_waits_for_original_ports_without_changing_identity() {
    let lab=Lab::new();
    let (old,node)=lab.with_partitions(1,2,true).await.unwrap();
    let offer=old.0.offer.clone();
    let (reopened,())=tokio::join!(lab.with_partitions(1,2,true),async move {
        tokio::time::sleep(Duration::from_millis(90)).await;
        drop((old,node));
    });
    let (site,_)=reopened.unwrap();
    assert_eq!(site.0.offer,offer);
    assert_eq!(site.0.state.lock().unwrap().reserved.len(),3);
}

#[tokio::test]
async fn single_machine_reopens_original_history_and_rejects_lost_member() {
    let lab=Lab::new();
    let first;
    {
        let (site,node)=lab.enroll(1,2).await.unwrap();
        let all=[Arc::new(node)];
        let body=request_list(&all).await;
        deploy(&all,&body,true).await.unwrap();
        assert!(!site.0.dir.join("plan").exists());
        deploy(&all,&body,false).await.unwrap();
        let (_,world)=leader(std::slice::from_ref(&site)).await;
        first=world.epoch();
        let json=local(&all[0]).snapshot().unwrap();
        let stats=world.archive_recovery();
        assert!(json.contains(r#""transfers":{"local":1,"received":0,"sent":0,"full":0,"image":0,"payload":0,"streams":0,"resumed":0,"prefix":0,"kbps":null}"#));
        assert!(json.contains(&format!(r#""archives":{{"restoreUs":{},"shared":0,"disk":0"#,stats.restore_us)));
        assert!(json.contains(&format!(r#""pinned":0,"charged":0,"budget":{}"#,stats.budget_bytes)));
        deploy(&all,&body,false).await.unwrap();
        assert_eq!(site.active().unwrap().epoch(),first);
        site.stop_candidate(LIMIT).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(350)).await;
    {
        let (site,_)=lab.enroll(1,2).await.unwrap();
        let (_,world)=leader(std::slice::from_ref(&site)).await;
        assert!(world.epoch()>first);
        site.stop_candidate(LIMIT).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(350)).await;
    let dir=lab.0.join("1/membership");
    fs::rename(dir.join("voter-0"),dir.join("offline")).unwrap();
    assert!(lab.enroll(1,2).await.is_err());
    assert!(!dir.join("voter-0").exists());
}

#[tokio::test]
async fn mismatched_or_duplicate_sites_cannot_start_or_leave_partial_plans() {
    let lab=Lab::new();
    let mut nodes=Vec::new();
    for i in 1..=3 {nodes.push(Arc::new(lab.enroll(i,if i==3 {5} else {3}).await.unwrap().1));}
    let selection=request_list(&nodes).await;
    assert_eq!(deploy(&nodes,&selection,false).await.unwrap_err(),422);
    assert_eq!(deploy(&nodes,"0/1,0/1,0/1",false).await.unwrap_err(),400);
    assert_eq!(deploy(&nodes,"1/0",false).await.unwrap_err(),409);
    for i in 1..=3 {assert!(!lab.0.join(format!("{i}/membership/plan")).exists());}
}

#[tokio::test]
async fn partial_staging_can_resume_through_a_tunnel_and_take_over() {
    let lab=Lab::new();
    let mut sites=Vec::new();
    let mut nodes=Vec::new();
    for i in 1..=3 {
        let (site,node)=lab.enroll(i,2).await.unwrap();
        sites.push(site);
        nodes.push(Arc::new(node));
    }
    let selection=request_list(&nodes).await;
    let plan=sites.iter().map(|s|s.0.offer.as_str()).collect::<Vec<_>>().join(";");
    let rev=local(&nodes[0]).saved.lock().await.revision;
    request(&nodes[0],"stage",&format!("{rev}/{plan}")).await.unwrap();
    assert!(sites[0].active().is_none());
    assert_eq!(deploy(&nodes,&format!("0/{rev}"),false).await.unwrap_err(),409);
    let key=Key::generate().unwrap();
    let node=Arc::try_unwrap(nodes.pop().unwrap()).ok().unwrap();
    let remote=Console::start(0,key.clone(),vec![node]).await.unwrap();
    nodes.push(Arc::new(Node::tunnel("third",remote.port(),key)));
    deploy(&nodes,&selection,false).await.unwrap();
    let (first,w)=leader(&sites).await;
    assert_eq!(sites[first].0.group().unwrap().inspect().await.iter().flatten().count(),3);
    sites[first].stop_candidate(LIMIT).await.unwrap();
    let (second,new)=leader(&sites).await;
    assert_ne!(first,second);
    assert!(new.epoch()>w.epoch());
    for (i,site) in sites.iter().enumerate() {
        if i!=second {site.stop_candidate(LIMIT).await.unwrap();}
    }
    sites[second].stop_candidate(LIMIT).await.unwrap();
}

#[tokio::test]
async fn wrong_listener_fails_preflight_before_any_membership_is_written() {
    let lab=Lab::new();
    let mut nodes=Vec::new();
    for id in 1..=3 {nodes.push(Arc::new(lab.enroll(id,7).await.unwrap().1));}
    let selection=request_list(&nodes).await;
    let third=local(&nodes[2]).station.as_ref().unwrap();
    let socket=third.state.lock().unwrap().socket.take().unwrap();
    let impostor=ready::Ready::listen(socket.take().await.unwrap(),"different enrollment");
    third.state.lock().unwrap().socket=Some(impostor);
    assert_eq!(deploy(&nodes,&selection,false).await.unwrap_err(),503);
    for id in 1..=3 {assert!(!lab.0.join(format!("{id}/membership/plan")).exists());}
}

#[tokio::test]
async fn parked_single_keeps_voters_and_needs_a_fresh_revision_after_restart() {
    let lab=Lab::new();
    let (site,node)=lab.enroll(1,2).await.unwrap();
    let all=[Arc::new(node)];
    deploy(&all,&request_list(&all).await,false).await.unwrap();
    let (_,world)=leader(std::slice::from_ref(&site)).await;
    let epoch=world.epoch();
    let revision=||site.0.state.lock().unwrap().revision;
    for action in ["maintain","leave"] {
        let request=format!("host/1/{}/{epoch}/{action}",revision());
        local(&all[0]).handle("live",&request).await.unwrap();
    }
    tokio::time::timeout(LIMIT,async {
        while !site.0.status().contains(r#""phase":"parked""#) {tokio::time::sleep(Duration::from_millis(50)).await;}
    }).await.unwrap();
    let stale=format!("host/1/{}/0/join",revision());
    drop((all,world,site));
    tokio::time::sleep(Duration::from_millis(350)).await;
    let (site,node)=lab.enroll(1,2).await.unwrap();
    assert!(site.0.status().contains(r#""phase":"parked""#));
    assert!(site.active().is_none());
    assert_eq!(site.0.group().unwrap().inspect().await.iter().flatten().count(),3);
    assert_eq!(local(&node).handle("live",&stale).await,Err(409));
    let request=format!("host/1/{}/0/join",site.0.state.lock().unwrap().revision);
    local(&node).handle("live",&request).await.unwrap();
    let (_,world)=leader(std::slice::from_ref(&site)).await;
    assert!(world.epoch()>epoch);
    site.stop_candidate(LIMIT).await.unwrap();
}

#[tokio::test]
async fn starter_recovery_checks_every_lane_and_reopens_the_original_history() {
    use sha2::{Digest,Sha256};
    let source=Lab::new();
    let target=Lab::new();
    let (first,node)=source.with_partitions(1,11,true).await.unwrap();
    let all=[Arc::new(node)];
    deploy(&all,&request_list(&all).await,false).await.unwrap();
    tokio::time::timeout(LIMIT,async {
        while first.active_worlds().len()!=4 {tokio::time::sleep(Duration::from_millis(25)).await;}
    }).await.unwrap();
    let epochs=first.active_worlds().iter().map(World::epoch).collect::<Vec<_>>();
    for w in first.active_worlds() {w.checkpoint().await.unwrap();}
    let state=local(&all[0]).snapshot().unwrap();
    assert!(state.contains(r#""checkpoints":{"count":4,"blocked":0,"rows":["#));
    let mut histories=Vec::new();
    let label=first.0.state.lock().unwrap().mounted.as_ref().unwrap().plan.label.clone();
    assert!(first.0.capture("invalid/0",true).await.is_err());
    let dir=target.0.join("2/recover");
    fs::create_dir_all(&dir).unwrap();
    let mut index=String::new();
    for lane in 0..4 {
        let stable=lane!=0;
        let head=first.0.capture(&format!("{label}/{lane}"),stable).await.unwrap();
        let fields=head.lines().next().unwrap().split(' ').collect::<Vec<_>>();
        assert_eq!(fields[0],if stable {"IEB2"} else {"IEB1"});
        if lane==0 {index=fields[..5].join(" ")+"\n";}
        let hash=fields[8];
        index.push_str(&format!("{hash}\n"));
        let mut image=Vec::new();
        for (n,line) in head.lines().skip(1).enumerate() {
            let request=format!("{hash}/{n}");
            assert!(first.0.block(&request,!stable).is_err());
            let chunk=first.0.block(&request,stable).unwrap();
            let digest=plan::hex(&Sha256::digest(&chunk));
            assert_eq!(line,if stable {format!("{} {digest}",chunk.len())} else {digest});
            image.extend(chunk);
        }
        assert_eq!(hash,plan::hex(&Sha256::digest(&image)));
        histories.push(std::str::from_utf8(image.split(|&b|b==b'\n').next().unwrap())
            .unwrap().split_whitespace().nth(6).unwrap().to_owned());
        fs::write(dir.join(format!("{lane}.ieb")),image).unwrap();
    }
    let key=format!("{} {}",index.lines().next().unwrap(),histories.join(" "));
    let backup_id=plan::hex(&Sha256::digest(key.as_bytes()));
    assert!(state.contains(&format!(r#""backupId":"{backup_id}""#)));
    fs::write(dir.join("index"),index).unwrap();
    first.stop_candidate(LIMIT).await.unwrap();
    let (second,entry)=target.with_partitions(2,12,true).await.unwrap();
    let nodes=[Arc::new(entry)];
    let body=request_list(&nodes).await;
    let last=dir.join("3.ieb");
    let good=fs::read(&last).unwrap();
    fs::write(&last,b"short").unwrap();
    assert_eq!(deploy(&nodes,&body,false).await,Err(422));
    assert!(!target.0.join("2/membership/voter-0").exists());
    fs::write(last,good).unwrap();
    deploy(&nodes,&body,false).await.unwrap();
    tokio::time::timeout(LIMIT,async {
        while second.active_worlds().len()!=4 {tokio::time::sleep(Duration::from_millis(25)).await;}
    }).await.unwrap();
    for (i,w) in second.active_worlds().iter().enumerate(){assert!(w.epoch()>epochs[i]);}
    assert_eq!(first.0.group().unwrap().history_id(),second.0.group().unwrap().history_id());
    second.stop_candidate(LIMIT).await.unwrap();
    drop(nodes);
    drop(second);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (third,_)=target.with_partitions(2,12,true).await.unwrap();
    assert_eq!(first.0.group().unwrap().history_id(),third.0.group().unwrap().history_id());
    third.stop_candidate(LIMIT).await.unwrap();
}

#[tokio::test]
async fn cancelling_the_waiter_keeps_the_stop_guard_and_supervisors() {
    let lab=Lab::new();
    let (site,node)=lab.enroll(1,2).await.unwrap();
    let all=[Arc::new(node)];
    let body=request_list(&all).await;
    deploy(&all,&body,true).await.unwrap();
    deploy(&all,&body,false).await.unwrap();
    let (_,world)=leader(std::slice::from_ref(&site)).await;
    {
        let mut wait=Box::pin(site.stop_candidate(LIMIT));
        assert!(futures_util::poll!(&mut wait).is_pending());
    }
    // On this current-thread runtime the drain has not had a turn yet.
    // Losing its waiter must not make an empty service look like success.
    assert!(site.0.changes.try_lock().is_err());
    site.stop_candidate(LIMIT).await.unwrap();
    assert!(site.active().is_none());
    assert!(world.checkpoint().await.is_err());
}

#[tokio::test]
async fn node_log_samples_a_live_lane_then_records_the_confirmed_drain() {
    let lab=Lab::new();
    let (site,node)=lab.enroll(1,2).await.unwrap();
    let all=[Arc::new(node)];
    deploy(&all,&request_list(&all).await,false).await.unwrap();
    leader(std::slice::from_ref(&site)).await;
    let task=tokio::spawn(logging::observe(all[0].clone()));
    let log=&local(&all[0]).log;
    tokio::time::timeout(LIMIT,async {
        while !log.snapshot().contains(r#""event":"lane""#) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    task.abort();
    let _=task.await;
    site.stop_candidate(LIMIT).await.unwrap();
    assert!(log.wait_for_writer(Duration::from_secs(2)));
    let text=fs::read_to_string(lab.0.join("1/runtime-node-1/current.jsonl")).unwrap();
    assert!(text.contains("queueP95Us") && text.contains("writeMs"));
    assert!(!text.contains("127.0.0.1") && !text.contains("secret"));
    assert!(text.find("drain_begin").unwrap()<text.find("drain_ok").unwrap());
    assert!(text.lines().all(|line|line.starts_with(r#"{"schema":1,"#) && line.ends_with("}}")));
}
