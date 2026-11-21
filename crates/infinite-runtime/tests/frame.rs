use std::num::NonZeroU32;
use infinite_core::{CollisionMap,GridPosition as P};
use infinite_runtime::{MovementRuntime,Config,ControlToken as T,Input,Phase,RuntimeError,MAX_FRAME_CUTS,MAX_FRAME_QUERIES};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn map()->CollisionMap{CollisionMap::new(P{x:0,y:0},n(128),n(128),n(256)).unwrap()}
fn token(id:u64)->T{T{id,epoch:1}}
fn runtime(map:CollisionMap)->MovementRuntime{MovementRuntime::new(map,Config{lease_ticks:1000,..Config::default()}).unwrap()}
fn add(r:&mut MovementRuntime,id:u64,speed:u16){r.attach(token(id),P{x:512,y:512},speed).unwrap();r.submit(token(id),1,Input::Direction{x:32767,y:0}).unwrap();}

#[test]
fn action_time_stops_only_its_actor_at_37ms_and_seals_one_interval(){
 let mut r=runtime(map());add(&mut r,1,3199);add(&mut r,2,3199);
 let(report,())=r.step_with(|f|{
  assert_eq!(f.tick().0,1);f.advance_to(17_000).unwrap();assert_eq!(f.position(token(1)).unwrap(),P{x:566,y:512});
  for _ in 0..20{assert_eq!(f.position(token(1)).unwrap(),P{x:566,y:512});}
  f.advance_to(37_000).unwrap();assert_eq!(f.position(token(2)).unwrap(),P{x:630,y:512});f.stop(token(1)).unwrap();
 }).unwrap();
 assert_eq!(r.tick().0,1);assert_eq!(report.moved,2);assert_eq!(report.interval_cuts,2);assert_eq!(r.view(1).unwrap().position,P{x:630,y:512});assert_eq!(r.view(2).unwrap().position,P{x:671,y:512});assert_eq!(r.view(1).unwrap().phase,Phase::Cancelled);
 r.step().unwrap();assert_eq!(r.view(1).unwrap().position,P{x:630,y:512});assert_eq!(r.view(2).unwrap().position,P{x:831,y:512});
}

#[test]
fn invalid_time_epoch_and_callback_error_do_not_replay_or_abandon_the_interval(){
 let mut r=runtime(map());add(&mut r,1,3200);
 let(_,result)=r.step_with(|f|->Result<(),RuntimeError>{
  f.advance_to(10_000)?;assert!(matches!(f.advance_to(9_999),Err(RuntimeError::IntervalTime)));assert!(matches!(f.advance_to(50_001),Err(RuntimeError::IntervalTime)));assert_eq!(f.offset_micros(),10_000);
  assert!(matches!(f.stop(T{id:1,epoch:2}),Err(RuntimeError::Epoch)));assert_eq!(f.position(token(1))?,P{x:544,y:512});Err(RuntimeError::Sequence)
 }).unwrap();
 assert!(matches!(result,Err(RuntimeError::Sequence)));assert_eq!(r.tick().0,1);assert_eq!(r.view(1).unwrap().position,P{x:672,y:512});assert_eq!(r.view(1).unwrap().phase,Phase::Running);
}

#[test]
fn directional_fraction_is_conserved_across_many_non_tick_deadlines(){
 let mut plain=runtime(map());let mut cut=runtime(map());
 for r in [&mut plain,&mut cut]{add(r,1,3199);r.submit(token(1),2,Input::Direction{x:23169,y:23169}).unwrap();}
 for _ in 0..60{
  plain.step().unwrap();cut.step_with(|f|{for t in [1,137,11_379,32_001,49_999,50_000]{f.advance_to(t).unwrap();f.position(token(1)).unwrap();}}).unwrap();
  assert_eq!(plain.view(1).unwrap(),cut.view(1).unwrap());
 }
}

#[test]
fn segmented_obstacle_route_preserves_checkpoint_budget_and_arrival(){
 fn obstacle()->CollisionMap{let mut m=map();for y in 0..12{m.set_blocked(8,y,true).unwrap();}m}
 let mut plain=runtime(obstacle());let mut cut=runtime(obstacle());
 for r in [&mut plain,&mut cut]{add(r,1,3199);r.submit(token(1),2,Input::RouteGoal(P{x:4000,y:512})).unwrap();}
 let mut arrived=false;
 for _ in 0..200{
  let a=plain.step().unwrap();let(b,())=cut.step_with(|f|{let mut last=f.position(token(1)).unwrap();for t in [137,13_379,31_001,49_999,50_000]{f.advance_to(t).unwrap();let p=f.position(token(1)).unwrap();assert!(obstacle().segment_is_clear(last,p));last=p;}}).unwrap();
  assert_eq!(a.navigation_work,b.navigation_work);assert_eq!(a.waiting,b.waiting);assert_eq!(plain.view(1).unwrap(),cut.view(1).unwrap());assert_eq!(plain.checkpoint(1).unwrap(),cut.checkpoint(1).unwrap());
  if plain.view(1).unwrap().phase==Phase::Arrived{arrived=true;break;}
 }assert!(arrived);
}

#[test]
fn event_query_and_cut_limits_never_skip_the_remaining_movement(){
 let mut r=runtime(map());add(&mut r,1,3200);
 let(report,())=r.step_with(|f|{
  for _ in 0..MAX_FRAME_QUERIES{assert_eq!(f.position(token(1)).unwrap(),P{x:512,y:512});}
  assert!(matches!(f.position(token(1)),Err(RuntimeError::IntervalBudget)));
  for t in 1..=MAX_FRAME_CUTS{f.advance_to(u32::from(t)).unwrap();}
  assert!(matches!(f.advance_to(u32::from(MAX_FRAME_CUTS)+1),Err(RuntimeError::IntervalBudget)));
 }).unwrap();
 assert_eq!(report.interval_cuts,MAX_FRAME_CUTS);assert_eq!(report.interval_queries,MAX_FRAME_QUERIES);assert_eq!(r.view(1).unwrap().position,P{x:672,y:512});
}

#[test]
fn paused_actor_does_not_bank_elapsed_subtick_time(){
 let mut r=runtime(map());add(&mut r,1,3200);r.set_motion_policy(1,3200,false).unwrap();
 for _ in 0..5{r.step_with(|f|{f.advance_to(37_000).unwrap();assert_eq!(f.position(token(1)).unwrap(),P{x:512,y:512});}).unwrap();}
 r.set_motion_policy(1,3200,true).unwrap();r.step().unwrap();assert_eq!(r.view(1).unwrap().position,P{x:672,y:512});
}
