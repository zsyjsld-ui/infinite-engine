use infinite_core::*;
use std::num::{NonZeroU16,NonZeroU32};

fn p(x:i32,y:i32)->GridPosition{GridPosition{x,y}}
fn world()->World{
    configured(NavigationConfig::default())
}
fn configured(config:NavigationConfig)->World{
    let n=|v|NonZeroU32::new(v).unwrap();
    let mut map=CollisionMap::new(p(0,0),n(64),n(64),n(64)).unwrap();
    for y in 0..60{map.set_blocked(32,y,true).unwrap();}
    map.prepare_navigation();World::with_map_and_navigation_config(DEFAULT_TICK_MS,map,config).unwrap()
}

fn finish(w:&mut World,ids:&[EntityId])->Vec<Vec<GridPosition>>{
    let mut traces=vec![Vec::new();ids.len()];let mut done=vec![false;ids.len()];
    for _ in 0..2000{
        step(w);
        for(i,&id)in ids.iter().enumerate(){
            if done[i]{continue;}
            let state=w.entity_state(id).unwrap();
            assert!(!matches!(state.navigation,NavigationStatus::Failed{..}));
            assert_ne!(state.movement,MovementStatus::Blocked);
            if matches!(state.navigation,NavigationStatus::Ready{..}){traces[i].push(state.position);}
            if state.movement==MovementStatus::Arrived{done[i]=true;}
        }
        if done.iter().all(|&v|v){return traces;}
    }
    panic!("retained followers did not finish");
}

#[test]
fn cancelling_started_leader_promotes_followers_without_changing_routes(){
    let mut isolated=world();let single=queue(&mut isolated);
    let expected=finish(&mut isolated,&[single]).pop().unwrap();
    let mut w=world();let ids:Vec<_>=(0..8).map(|_|queue(&mut w)).collect();
    for _ in 0..3{step(&mut w);}
    let leader=*ids.iter().find(|&&id|w.navigation_wait(id).unwrap().unwrap().work_used>0).unwrap();
    assert!(w.cancel_navigation(leader).unwrap());
    let follower=*ids.iter().find(|&&id|id!=leader).unwrap();w.despawn(follower).unwrap();
    let retained:Vec<_>=ids.into_iter().filter(|&id|id!=leader&&id!=follower).collect();
    for trace in finish(&mut w,&retained){assert_eq!(trace,expected);}
    assert_eq!(w.position(leader).unwrap(),p(544,544));
    assert!(matches!(w.entity_state(leader).unwrap().navigation,
        NavigationStatus::Cancelled{reason:NavigationCancelReason::Explicit,..}));
}

#[test]
fn deferred_followers_expire_individually_without_blocking_unrelated_work(){
    let config=NavigationConfig{max_wait_ticks:NonZeroU32::new(3),..NavigationConfig::default()};
    let mut w=configured(config);let ids:Vec<_>=(0..8).map(|_|queue(&mut w)).collect();
    step(&mut w);
    let unrelated=w.spawn(p(96,96)).unwrap();
    w.queue_navigation(unrelated,p(160,96),NonZeroU16::new(2240).unwrap()).unwrap();
    for _ in 0..3{step(&mut w);}
    for id in ids{assert!(matches!(w.entity_state(id).unwrap().navigation,
        NavigationStatus::Cancelled{reason:NavigationCancelReason::TimedOut,..}));}
    assert_eq!(w.position(unrelated).unwrap(),p(160,96));
    assert_eq!(w.entity_state(unrelated).unwrap().movement,MovementStatus::Arrived);
}
fn queue(w:&mut World)->EntityId{
    let id=w.spawn(p(544,544)).unwrap();
    w.queue_navigation(id,p(3616,544),NonZeroU16::new(2240).unwrap()).unwrap();id
}
fn step(w:&mut World){
    w.restrict_navigation_work(1024);w.advance_tick().unwrap();
    assert!(w.last_navigation_budget().used()<=1024);
}

#[test]
fn identical_pending_requests_spend_search_work_on_one_leader(){
    let mut w=world();let ids:Vec<_>=(0..8).map(|_|queue(&mut w)).collect();
    for _ in 0..3{step(&mut w);}
    let waits:Vec<_>=ids.iter().filter_map(|&id|w.navigation_wait(id).unwrap()).collect();
    assert_eq!(waits.len(),ids.len(),"fixture must still require resumable search");
    assert_eq!(waits.iter().filter(|w|w.work_used>0).count(),1,
        "identical pending requests must not each rebuild the same frontier");
    assert!(waits.iter().map(|w|w.work_used).sum::<u64>()>1024);
}
