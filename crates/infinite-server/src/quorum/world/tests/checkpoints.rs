use super::*;
use std::sync::atomic::{AtomicUsize,Ordering};

struct Dynamic {
    // The first map fails independently of the second map's state.
    first: bool,
    fault: Arc<AtomicUsize>,
    saves: Arc<AtomicUsize>,
}
impl BattleApplication for Dynamic {
    fn can_spawn(&self,_:usize)->bool {true}
    fn born(&mut self,_:&[EntityId])->Result<(),String>{Ok(())}
    fn joined(&mut self,_:u64,_:EntityId)->Result<(),String>{Ok(())}
    fn observe(&mut self,_:&BattleRuntime)->Result<(),String>{Ok(())}
    fn projections(&self)->&[OwnerProjection]{&[]}
    fn world_checkpoint(&mut self,_:&BattleRuntime)->Result<Option<Vec<u8>>,String>{
        if self.first {
            match self.fault.load(Ordering::Relaxed) {
                1=>return Err("synthetic callback error".into()),
                2=>return Ok(Some(vec![0;images::LIMIT+1])),
                3=>return Ok(None),
                _=>return Ok(Some(vec![7])),
            }
        }
        let n=self.saves.fetch_add(1,Ordering::Relaxed)+1;
        Ok(Some(vec![n as u8]))
    }
}

fn two(node:u32,root:PathBuf)->Config {
    let mut c=config(node,root);
    c.checkpoint_interval=Duration::from_secs(600);
    c.maps.push(Map {
        archive:ArchiveSpec {map:MapId(19),slot:3,channel:CHANNEL,hash:[7;32]},
        initial:Arc::from([1]),demand:WorkloadDemand::dedicated_open_world_map(16,0,16),
    });
    c
}

#[tokio::test]
async fn failed_map_does_not_starve_later_maps_or_allow_drain(){
    let mut lab=Lab::new(Layout::World).await;
    let fault=Arc::new(AtomicUsize::new(1));
    let saves=Arc::new(AtomicUsize::new(0));
    let (problem,count)=(fault.clone(),saves.clone());
    let mut first=lab.group.worlds(two(1,lab.dir.clone()),move |image| {
        Ok((spec(),Box::new(Dynamic {first:image.stamp.authority.key.map==MAP,
            fault:problem.clone(),saves:count.clone()})))
    },authorize).unwrap();
    let world=first.wait_active(LIMIT).await.unwrap().client;
    for n in 1..=10 {
        assert!(world.checkpoint().await.is_err());
        assert_eq!(saves.load(Ordering::Relaxed),n);
        let status=world.checkpoint_health();
        assert_eq!(status[0].state,CheckpointState::Application);
        assert_eq!(status[0].consecutive_failures,n as u64);
        assert!(status[0].blocks_release() && status[0].confirmed_age_ms.is_none());
        assert_eq!(status[1].state,CheckpointState::Confirmed);
        assert!(status[1].confirmed_age_ms.is_some() && !status[1].blocks_release());
    }
    fault.store(2,Ordering::Relaxed);
    assert!(world.checkpoint().await.is_err());
    assert_eq!(world.checkpoint_health()[0].state,CheckpointState::InvalidSize);
    assert!(first.drain_world(LIMIT).await.is_err());
    assert_eq!(saves.load(Ordering::Relaxed),12);
    first.shutdown().await;
    lab.down(0).await;
    let mut next=lab.group.worlds(two(2,lab.dir.clone()),|image| {
        assert_eq!(image.bytes,if image.stamp.authority.key.map==MAP {[1]} else {[12]});
        Ok((spec(),Box::new(NoApplication)))
    },authorize).unwrap();
    next.wait_active(LIMIT).await.unwrap();
    next.shutdown().await;
    lab.stop().await;
}

#[tokio::test]
async fn periodic_fault_stays_visible_until_a_complete_image_is_saved(){
    let mut lab=Lab::new(Layout::World).await;
    let fault=Arc::new(AtomicUsize::new(1));
    let problem=fault.clone();
    let mut first=lab.group.worlds(config(1,lab.dir.clone()),move |_| {
        Ok((spec(),Box::new(Dynamic {first:true,fault:problem.clone(),
            saves:Arc::new(AtomicUsize::new(0))})))
    },authorize).unwrap();
    let world=first.wait_active(LIMIT).await.unwrap().client;
    timeout(LIMIT,async {
        while world.checkpoint_health()[0].state!=CheckpointState::Application {
            sleep(Duration::from_millis(30)).await;
        }
    }).await.unwrap();
    assert_eq!(world.host().unwrap().storage_health().failed_archives,0);
    fault.store(3,Ordering::Relaxed);
    assert!(world.checkpoint().await.is_err());
    assert!(world.checkpoint_health()[0].blocks_release());
    fault.store(0,Ordering::Relaxed);
    world.checkpoint().await.unwrap();
    let row=world.checkpoint_health()[0];
    assert_eq!(row.consecutive_failures,0);
    assert!(row.confirmed_age_ms.is_some() && !row.blocks_release());
    first.drain_world(LIMIT).await.unwrap();
    lab.stop().await;
}

struct Required;
impl BattleApplication for Required {
    fn can_spawn(&self,_:usize)->bool {true}
    fn born(&mut self,_:&[EntityId])->Result<(),String>{Ok(())}
    fn joined(&mut self,_:u64,_:EntityId)->Result<(),String>{Ok(())}
    fn observe(&mut self,_:&BattleRuntime)->Result<(),String>{Ok(())}
    fn projections(&self)->&[OwnerProjection]{&[]}
    fn requires_world_checkpoint(&self)->bool {true}
}

#[tokio::test]
async fn missing_required_image_blocks_release_and_drain(){
    let mut lab=Lab::new(Layout::World).await;
    let mut first=lab.group.worlds(config(1,lab.dir.clone()),|_|Ok((spec(),Box::new(Required))),authorize).unwrap();
    let world=first.wait_active(LIMIT).await.unwrap().client;
    assert!(world.checkpoint_health()[0].blocks_release());
    assert!(world.checkpoint().await.is_err());
    assert_eq!(world.checkpoint_health()[0].state,CheckpointState::Missing);
    assert!(first.drain_world(LIMIT).await.is_err());
    first.shutdown().await;
    lab.stop().await;
}
