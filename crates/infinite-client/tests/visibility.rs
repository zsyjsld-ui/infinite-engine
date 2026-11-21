use infinite_client::visibility::RemoteSet;use infinite_core::{World,CollisionMap,GridPosition as P,SpatialFrame,SyncSender,ViewRect};use std::num::NonZeroU32;
#[test]
fn explicit_remote_relocation_resets_only_that_track_and_survives_lost_ack(){
 let n=|v|NonZeroU32::new(v).unwrap();let build=||{let mut map=CollisionMap::new(P{x:0,y:0},n(32),n(32),n(256)).unwrap();for y in 0..32{map.set_blocked(4,y,true).unwrap();}map.prepare_navigation();map};let map=build();
 let mut w=World::with_map(infinite_core::DEFAULT_TICK_MS,build());let owner=w.spawn(P{x:100,y:100}).unwrap();let other=w.spawn(P{x:512,y:512}).unwrap();let bystander=w.spawn(P{x:700,y:700}).unwrap();
 let mut remote=RemoteSet::new(30,owner);let mut frame=SpatialFrame::new(n(256));let mut sender=SyncSender::new(30);let view=ViewRect{min:P{x:0,y:0},max:P{x:4096,y:4096}};
 frame.capture(&w).unwrap();let first=sender.prepare(&frame,view).unwrap().unwrap().to_vec();let ack=remote.apply(&first,&map,0).unwrap();sender.acknowledge_packet(&ack).unwrap();remote.sample(&map,0,0).unwrap();
 let target=P{x:2048,y:512};assert!(!map.segment_is_clear(P{x:512,y:512},target));w.relocate(other,target).unwrap();w.advance_tick().unwrap();frame.capture(&w).unwrap();let packet=sender.prepare(&frame,view).unwrap().unwrap().to_vec();
 let ack=remote.apply(&packet,&map,50_000).unwrap();let (shown,work)=remote.sample(&map,50_000,0).unwrap();assert_eq!(work,0);assert_eq!(shown.iter().find(|s|s.entity==other).unwrap().position,target);assert_eq!(shown.iter().find(|s|s.entity==bystander).unwrap().position,P{x:700,y:700});
 w.relocate(other,P{x:2304,y:512}).unwrap();w.advance_tick().unwrap();frame.capture(&w).unwrap();assert_eq!(sender.pending_packet(),Some(packet.as_slice()));assert_eq!(remote.apply(&packet,&map,70_000).unwrap(),ack);assert_eq!(remote.sample(&map,70_000,0).unwrap().0.iter().find(|s|s.entity==other).unwrap().position,target);
 sender.acknowledge_packet(&ack).unwrap();let next=sender.prepare(&frame,view).unwrap().unwrap().to_vec();remote.apply(&next,&map,100_000).unwrap();assert_eq!(remote.sample(&map,100_000,0).unwrap().0.iter().find(|s|s.entity==other).unwrap().position,P{x:2304,y:512});
}
#[test]
fn remote_animation_heading_comes_from_confirmed_motion_not_display_recovery(){
 use infinite_core::MovementStatus;use std::num::NonZeroU16;
 let n=|v|NonZeroU32::new(v).unwrap();let map=CollisionMap::new(P{x:0,y:0},n(32),n(32),n(256)).unwrap();let mut world=World::default();let owner=world.spawn(P{x:100,y:100}).unwrap();let other=world.spawn(P{x:512,y:512}).unwrap();let mut remote=RemoteSet::new(21,owner);let mut frame=SpatialFrame::new(n(256));let mut sender=SyncSender::new(21);let view=ViewRect{min:P{x:0,y:0},max:P{x:4096,y:4096}};
 let mut sync=|world:&World,remote:&mut RemoteSet,t|{frame.capture(world).unwrap();let packet=sender.prepare(&frame,view).unwrap().unwrap().to_vec();let ack=remote.apply(&packet,&map,t).unwrap();sender.acknowledge_packet(&ack).unwrap();};
 sync(&world,&mut remote,0);remote.sample(&map,0,8192).unwrap();
 world.move_to(other,P{x:1500,y:900},NonZeroU16::new(3200).unwrap()).unwrap();world.advance_tick().unwrap();sync(&world,&mut remote,50_000);
 let (moving,_)=remote.sample(&map,50_000,8192).unwrap();assert_eq!(moving[0].movement,MovementStatus::Moving);let heading=(moving[0].motion_from,moving[0].motion_to);assert_ne!(heading.0,heading.1);
 world.advance_tick().unwrap();world.stop_moving(other).unwrap();world.advance_tick().unwrap();sync(&world,&mut remote,100_000);
 for i in 0..40{let (out,used)=remote.sample(&map,100_000+i*16_000,8192).unwrap();assert_eq!(out[0].movement,MovementStatus::Stopped);assert_eq!((out[0].motion_from,out[0].motion_to),heading);assert_eq!(out[0].failures,0);assert!(used<=8192);}
}
#[test]
fn remote_replica_excludes_owner_retires_leave_and_respects_collision_budget(){
 let n=|v|NonZeroU32::new(v).unwrap();let mut map=CollisionMap::new(P{x:0,y:0},n(32),n(32),n(256)).unwrap();map.set_blocked(4,2,true).unwrap();map.prepare_navigation();let mut world=World::default();let owner=world.spawn(P{x:100,y:100}).unwrap();let other=world.spawn(P{x:512,y:512}).unwrap();let mut remote=RemoteSet::new(20,owner);let mut frame=SpatialFrame::new(n(256));let mut sender=SyncSender::new(20);let view=ViewRect{min:P{x:0,y:0},max:P{x:4096,y:4096}};
 frame.capture(&world).unwrap();let packet=sender.prepare(&frame,view).unwrap().unwrap().to_vec();let ack=remote.apply(&packet,&map,0).unwrap();sender.acknowledge_packet(&ack).unwrap();let(out,work)=remote.sample(&map,0,8192).unwrap();assert_eq!(out.len(),1);assert_eq!(out[0].entity,other);assert_eq!(work,0);
 world.set_position(other,P{x:2048,y:512}).unwrap();world.advance_tick().unwrap();frame.capture(&world).unwrap();let packet=sender.prepare(&frame,view).unwrap().unwrap().to_vec();let ack=remote.apply(&packet,&map,50_000).unwrap();assert_eq!(remote.apply(&packet,&map,50_000).unwrap(),ack);sender.acknowledge_packet(&ack).unwrap();let(out,work)=remote.sample(&map,50_000,0).unwrap();assert_eq!(out[0].position,P{x:512,y:512});assert_eq!(work,0);let mut last=out[0].position;
 for i in 1..300{let(out,work)=remote.sample(&map,50_000+i*16_000,8192).unwrap();assert!(work<=8192);assert_eq!(out[0].failures,0);assert!(map.segment_is_clear(last,out[0].position));last=out[0].position;}assert_eq!(last,P{x:2048,y:512});
 world.despawn(other).unwrap();world.advance_tick().unwrap();frame.capture(&world).unwrap();let packet=sender.prepare(&frame,view).unwrap().unwrap().to_vec();remote.apply(&packet,&map,6_000_000).unwrap();assert!(remote.sample(&map,6_000_000,8192).unwrap().0.is_empty());assert!(RemoteSet::new(21,owner).apply(&packet,&map,6_000_000).is_err());
}

#[test]
fn outer_ring_lod_interpolates_smoothly_at_true_speed_and_tolerates_dynamic_obstacles(){
 use infinite_core::MotionLodPolicy;
 use std::num::NonZeroU16;
 let n=|v|NonZeroU32::new(v).unwrap();
 let build_map=||{
  let mut m=CollisionMap::new(P{x:0,y:0},n(64),n(64),n(256)).unwrap();
  m.prepare_navigation();
  m.prepare_target_selection();
  m
 };
 let map=build_map();
 let mut world=World::with_map(infinite_core::DEFAULT_TICK_MS,build_map());
 let owner=world.spawn(P{x:1024,y:1024}).unwrap();
 let inner=world.spawn(P{x:1280,y:1024}).unwrap();
 let outer=world.spawn(P{x:6000,y:1024}).unwrap();
 let lod=MotionLodPolicy{inner_half_width:2048,inner_half_height:2048,outer_stride_ticks:4};
 let mut sender=SyncSender::new_compact_v3(42,Some(lod));
 let mut remote=RemoteSet::new(42,owner);
 let mut frame=SpatialFrame::new(n(256));
 let view=ViewRect{min:P{x:0,y:0},max:P{x:12_000,y:4096}};

 let speed=NonZeroU16::new(3200).unwrap();
 world.move_to(inner,P{x:4000,y:1024},speed).unwrap();
 world.move_to(outer,P{x:11000,y:1024},speed).unwrap();

 // Tick 0 + Tick 1 (Moving transition always replicates immediately):
 frame.capture(&world).unwrap();
 let pkt0=sender.prepare(&frame,view).unwrap().unwrap().to_vec();
 let ack0=remote.apply(&pkt0,&map,0).unwrap();
 sender.acknowledge_packet(&ack0).unwrap();
 remote.sample(&map,0,8192).unwrap();

 world.advance_tick().unwrap();
 frame.capture(&world).unwrap();
 let pkt1=sender.prepare(&frame,view).unwrap().unwrap().to_vec();
 let ack1=remote.apply(&pkt1,&map,50_000).unwrap();
 sender.acknowledge_packet(&ack1).unwrap();
 for f in 1..=3{remote.sample(&map,50_000+f*16_000,8192).unwrap();}

 // Ticks 2, 3, 4: inner updates every 50ms, while outer is deferred until stride tick 4!
 for tick in 2..=4u64{
  world.advance_tick().unwrap();
  frame.capture(&world).unwrap();
  if let Some(pkt)=sender.prepare(&frame,view).unwrap(){
   let bytes=pkt.to_vec();
   let ack=remote.apply(&bytes,&map,tick*50_000).unwrap();
   sender.acknowledge_packet(&ack).unwrap();
  }
 }
 // Over the next 200ms (12 render frames at 16ms), outer must glide steadily (~54 units/frame)
 // instead of lunging 4x in 25ms and freezing for 175ms!
 let start_outer=remote.sample(&map,200_000,8192).unwrap().0.into_iter().find(|s|s.entity==outer).unwrap().position.x;
 let mut prev_x=start_outer;
 let mut moving_frames=0;
 for f in 1..=10u64{
  let samples=remote.sample(&map,200_000+f*16_000,8192).unwrap().0;
  let ox=samples.into_iter().find(|s|s.entity==outer).unwrap().position.x;
  let step=ox-prev_x;
  assert!(step<=80,"outer-ring step must not lunge at 4x speed: step={step}");
  if step>0{moving_frames+=1;}
  prev_x=ox;
 }
 assert!(moving_frames>=7,"outer-ring actor must keep moving across the 200ms window, got {moving_frames}");

 // Dynamic obstacle (`IM\x01`) lands on outer's deferred cell while outer already walked ahead on server:
 world.advance_tick().unwrap(); // Tick 5 (non-stride if stride=4 and last outer was 4): outer moved ahead on server!
 let stale_cell_x=(world.position(outer).unwrap().x as u32/256).saturating_sub(1);
 let stale_cell_y=world.position(outer).unwrap().y as u32/256;
 let mut client_map=build_map();
 client_map.set_blocked(stale_cell_x,stale_cell_y,true).unwrap();
 frame.capture(&world).unwrap();
 if let Some(pkt)=sender.prepare(&frame,view).unwrap(){
  let bytes=pkt.to_vec();
  // Must NOT fault or disconnect even when stale outer position overlaps a newly blocked cell!
  let ack=remote.apply(&bytes,&client_map,250_000).expect("dynamic obstacle must not fault RemoteSet");
  sender.acknowledge_packet(&ack).unwrap();
 }
 let (sampled,_)=remote.sample(&client_map,266_000,8192).expect("sample must succeed after dynamic obstacle");
 let outer_sample=sampled.into_iter().find(|s|s.entity==outer).unwrap();
 assert!(client_map.is_walkable(outer_sample.position),"clamped display position must remain walkable");
 assert_eq!(outer_sample.failures,0);
}
