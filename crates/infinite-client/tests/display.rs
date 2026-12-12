use infinite_client::display::DisplayTrack;use infinite_core::{CollisionMap,GridPosition as P};use std::num::NonZeroU32;
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
#[test]
fn prediction_motion_is_immediate_but_reconciliation_is_slow(){
 let map=CollisionMap::new(P{x:0,y:0},n(64),n(64),n(256)).unwrap();let mut d=DisplayTrack::default();
 let start=P{x:2000,y:2000};d.update_prediction(&map,start,0,3200,8192);
 let moved=P{x:2051,y:2000};assert_eq!(d.update_prediction(&map,moved,16_000,3200,8192).position,moved);
 let corrected=P{x:3011,y:2000};d.rebase_prediction(moved,corrected);
 assert_eq!(d.update_prediction(&map,corrected,16_000,3200,8192).position,moved,"receipt alone cannot move the display");
 let slow=d.update_prediction(&map,corrected,32_000,3200,8192).position;
 assert!(slow.x>moved.x&&slow.x-moved.x<=13,"60px correction must not be treated as normal motion");
 let turn=P{x:corrected.x,y:corrected.y+51};let shown=d.update_prediction(&map,turn,48_000,3200,8192).position;
 assert_eq!(shown.y,turn.y,"a new perpendicular input must not be slowed by the correction");assert!(shown.x-slow.x<=13);
 let mut last=shown;for i in 4..=500{let s=d.update_prediction(&map,turn,i*16_000,3200,8192);assert!(s.position.x>=last.x&&s.position.x-last.x<=13);last=s.position;}
 assert_eq!(last,turn);
}
#[test]
fn multiple_authority_updates_between_frames_preserve_normal_motion(){
 let map=CollisionMap::new(P{x:0,y:0},n(64),n(64),n(256)).unwrap();let mut d=DisplayTrack::default();
 d.update_prediction(&map,P{x:2000,y:2000},0,3200,8192);
 d.rebase_prediction(P{x:2016,y:2000},P{x:2216,y:2000});
 d.rebase_prediction(P{x:2232,y:2000},P{x:2432,y:2000});
 let s=d.update_prediction(&map,P{x:2451,y:2000},16_000,3200,8192);
 assert!(s.position.x>=2051&&s.position.x<=2064,"two corrections cannot erase or multiply 51 units of normal movement");
}
#[test]
fn confirmed_continuation_follows_progress_but_never_speeds_up_a_pullback(){
 let map=CollisionMap::new(P{x:0,y:0},n(64),n(64),n(256)).unwrap();let mut d=DisplayTrack::default();
 let start=P{x:2000,y:2000};d.update_prediction(&map,start,0,3200,8192);let ahead=P{x:2160,y:2000};d.rebase_prediction(start,ahead);
 let first=d.update_local(&map,ahead,16_000,3200,8192,Some((1,0)));assert!(first.normal_motion);assert!(first.position.x>=2051&&first.position.x<=2064);
 let behind=P{x:1500,y:2000};d.rebase_prediction(ahead,behind);
 let corrected=d.update_local(&map,behind,32_000,3200,8192,Some((1,0)));assert!(!corrected.normal_motion);assert!(first.position.x-corrected.position.x<=13);
}
#[test]
fn advancing_prediction_does_not_restart_a_budgeted_obstacle_recovery(){
 let mut map=CollisionMap::new(P{x:0,y:0},n(32),n(32),n(256)).unwrap();for y in 0..8{map.set_blocked(4,y,true).unwrap();}map.prepare_navigation();
 let start=P{x:512,y:512};let mut target=P{x:2048,y:512};let mut d=DisplayTrack::default();d.update_prediction(&map,start,0,3200,128);d.rebase_prediction(start,target);
 let mut last=start;let mut left_for_opening=false;let mut work=0;let mut waiting=0;
 // 128 units cover atomic search stages but require multiple frames here. A
 // moving target must not restart it just because normal motion is available.
 for i in 1..=200{target.x+=1;let s=d.update_prediction(&map,target,i*16_000,3200,128);assert!(s.work<=128);assert!(map.segment_is_clear(last,s.position));left_for_opening|=s.position.y>start.y+64;last=s.position;work+=s.work;waiting+=u32::from(s.waiting);}
 assert!(left_for_opening,"a feasible recovery must leave for the wall opening while the target continues moving: last={last:?}, work={work}, waiting={waiting}");
}
#[test]
fn soft_recovery_rounds_low_speed_diagonals_and_stays_at_rest(){
 let map=CollisionMap::new(P{x:0,y:0},n(64),n(64),n(256)).unwrap();let mut d=DisplayTrack::default();let start=P{x:512,y:512};let end=P{x:544,y:544};
 d.update_prediction(&map,start,0,0,8192);d.rebase_prediction(start,end);let mut last=start;
 for i in 1..=400{let s=d.update_prediction(&map,end,i*16_000,0,8192);assert!(s.position.x>=last.x&&s.position.y>=last.y);last=s.position;}
 assert_eq!(last,end);for i in 401..=420{assert_eq!(d.update_prediction(&map,end,i*16_000,0,8192).position,end);}
}
#[test]
fn soft_correction_routes_around_wall_with_bounded_work_and_no_rendered_cut(){
 let mut map=CollisionMap::new(P{x:0,y:0},n(32),n(32),n(256)).unwrap();for y in 0..8{map.set_blocked(4,y,true).unwrap();}map.prepare_navigation();
 let start=P{x:512,y:512};let end=P{x:2048,y:512};let mut d=DisplayTrack::default();d.update_prediction(&map,start,0,3200,8192);d.rebase_prediction(start,end);let mut last=start;
 for i in 1..=900{let s=d.update_prediction(&map,end,i*16_000,3200,8192);assert!(map.segment_is_clear(last,s.position));assert!(s.work<=8192);assert_eq!(s.failures,0);last=s.position;if last==end{break;}}
 assert_eq!(last,end);
}
#[test]
fn unobstructed_corrections_are_rate_limited_and_converge(){
 let map=CollisionMap::new(P{x:0,y:0},n(64),n(64),n(256)).unwrap();let mut d=DisplayTrack::default();let from=P{x:512,y:512};d.update(&map,from,0,3200,8192);let target=P{x:2112,y:2112};let mut last=from;
 for i in 1..=300{let s=d.update(&map,target,i*16_000,3200,8192);assert!(map.segment_is_clear(last,s.position));let dx=i64::from(s.position.x)-i64::from(last.x);let dy=i64::from(s.position.y)-i64::from(last.y);assert!(dx*dx+dy*dy<=105*105);assert_eq!(s.work,0);last=s.position;}
 assert_eq!(last,target);
}
#[test]
fn obstructed_correction_uses_bounded_continuation_without_cutting_wall(){
 let mut map=CollisionMap::new(P{x:0,y:0},n(32),n(32),n(256)).unwrap();for y in 0..8{map.set_blocked(4,y,true).unwrap();}map.prepare_navigation();
 let from=P{x:512,y:512};let target=P{x:2048,y:512};assert!(!map.segment_is_clear(from,target));let mut d=DisplayTrack::default();d.update(&map,from,0,3200,8192);let mut last=from;let mut work=0;
 for i in 1..=700{let s=d.update(&map,target,i*16_000,3200,8192);assert!(s.work<=8192);assert_eq!(s.failures,0);assert!(map.segment_is_clear(last,s.position),"frame {i}: {last:?} -> {:?}",s.position);work+=s.work;last=s.position;if last==target{break;}}
 assert!(work>0);assert_eq!(last,target);
}
#[test]
fn repeated_zero_budget_polls_do_not_move_through_an_obstacle(){
 let mut map=CollisionMap::new(P{x:0,y:0},n(16),n(16),n(256)).unwrap();map.set_blocked(4,2,true).unwrap();map.prepare_navigation();let mut d=DisplayTrack::default();let start=P{x:512,y:512};d.update(&map,start,0,3200,8192);
 for i in 1..=100{let s=d.update(&map,P{x:2048,y:512},i*1000,3200,0);assert_eq!(s.position,start);assert_eq!(s.work,0);assert!(s.waiting);}
 let mut end=start;for i in 1..=500{let s=d.update(&map,P{x:2048,y:512},100_000+i*16_000,3200,8192);assert!(map.segment_is_clear(end,s.position));end=s.position;if end==(P{x:2048,y:512}){break;}}assert_eq!(end,P{x:2048,y:512});
}
#[test]
fn stationary_hold_suppresses_small_stop_creep_but_recovers_large_and_obstructed_desyncs(){
 let mut map=CollisionMap::new(P{x:0,y:0},n(64),n(64),n(256)).unwrap();
 let mut d=DisplayTrack::default();
 let start=P{x:2000,y:2000};
 d.update_local_with_hold(&map,start,0,3200,8192,None,0);
 let mut moved=start;
 for step in 1..=5{
  moved=P{x:2000+step*48,y:2000};
  assert_eq!(d.update_local_with_hold(&map,moved,step as u64*16_000,3200,8192,None,0).position,moved);
 }
 // Small stop-timing offset (240 <= 640) on a clear walkable segment holds steady.
 d.rebase_prediction(moved,start);
 for i in 6..=60{
  let s=d.update_local_with_hold(&map,start,i*16_000,3200,8192,None,640);
  assert_eq!(s.position,moved,"small unobstructed stop offset must not drift while stationary");
 }
 // Large stationary desync (> 640) recovers all the way to exact target without halting at the hold radius.
 let far=P{x:900,y:2000};
 d.rebase_prediction(start,far);
 let mut last=moved;
 for i in 61..=600{
  let s=d.update_local_with_hold(&map,far,i*16_000,3200,8192,None,640);
  assert!(s.position.x<=last.x);
  last=s.position;
  if last==far{break;}
 }
 assert_eq!(last,far,"large stationary desync must converge completely to target");
 // Dynamic obstacle placed between a held position (cell 5) and target (cell 3) immediately triggers safe path recovery.
 let mut held_pos=far;
 for step in 1..=10{
  held_pos=P{x:900+step*50,y:2000};
  assert_eq!(d.update_local_with_hold(&map,held_pos,10_000_000+step as u64*16_000,3200,8192,None,0).position,held_pos);
 }
 d.rebase_prediction(held_pos,far);
 assert_eq!(d.update_local_with_hold(&map,far,10_176_000,3200,8192,None,640).position,held_pos);
 map.set_blocked(4,7,true).unwrap();map.prepare_navigation();
 assert!(map.is_walkable(held_pos)&&!map.segment_is_clear(held_pos,far));
 let mut cur=held_pos;
 for i in 12..=700{
  let s=d.update_local_with_hold(&map,far,10_000_000+i*16_000,3200,8192,None,640);
  assert!(map.segment_is_clear(cur,s.position));
  cur=s.position;
  if cur==far{break;}
 }
 assert_eq!(cur,far,"obstructed held offset must route safely to target");
}
