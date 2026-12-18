use infinite_core::GridPosition as P;
use infinite_protocol::{asset::MapAsset,wire::{self,ServerFrame}};
use infinite_runtime::{Config,ControlToken,Input,MovementRuntime,Phase};
use infinite_client::replica::{Client,Error,Receipt};
fn asset()->Vec<u8>{let mut b=vec![0;32+64*64/8];b[..8].copy_from_slice(b"IMAP\x01\x00\x03\x00");for(o,n)in[(8,64u32),(12,64),(16,768),(20,192)]{b[o..o+4].copy_from_slice(&n.to_le_bytes());}for y in 8..22{let i=y*64+8;b[32+i/8]|=1<<(i%8);}b}
fn token()->ControlToken{ControlToken{id:1,epoch:19}}
fn setup(speed:u16)->(MovementRuntime,Client){let bytes=asset();let map=MapAsset::decode(&bytes).unwrap();let hash=map.hash;let mut r=MovementRuntime::new(map.map,Config{lease_ticks:10000,navigation_work:65536,..Config::default()}).unwrap();r.attach(token(),P{x:2000,y:2000},speed).unwrap();let mut c=Client::new(MapAsset::decode(&bytes).unwrap());c.receive(&wire::welcome(19,1,17,&hash),0).unwrap();receive(&r,&mut c,0);(r,c)}
fn packet(r:&MovementRuntime)->Vec<u8>{wire::state(r.view(1).unwrap(),r.checkpoint(1).unwrap().as_ref(),r.tick().0*50_000)}
fn receive(r:&MovementRuntime,c:&mut Client,t:u64)->Receipt{c.receive(&packet(r),t).unwrap()}
fn send(r:&mut MovementRuntime,c:&mut Client,seq:u64,input:Input,t:u64){let b=wire::command(19,seq,input).unwrap();assert!(wire::decode(&b).is_ok());c.commit_sent(seq,input,t).unwrap();r.submit(token(),seq,input).unwrap();}

#[test]
fn rounded_route_preview_blockage_keeps_authority_reception_and_collision_checks(){
 use infinite_core::{RouteCheckpoint,Tick};
 // The full segment skirts the blocked cell's lower-left corner. Its
 // 13-unit projection (49,15) makes a different chord that clips the cell.
 let mut bytes=vec![0;40];bytes[..8].copy_from_slice(b"IMAP\x01\x00\x03\x00");
 for(at,n)in [(8,8u32),(12,8),(16,16),(20,4)]{bytes[at..at+4].copy_from_slice(&n.to_le_bytes());}
 bytes[32+27/8]|=1<<(27%8);
 let map=MapAsset::decode(&bytes).unwrap();let hash=map.hash;
 let start=P{x:41,y:6};let goal=P{x:51,y:18};
 assert!(map.map.segment_is_clear(start,goal));assert!(!map.map.segment_is_clear(start,P{x:49,y:15}));
 let mut r=MovementRuntime::new(map.map,Config{arrival_radius:0,..Config::default()}).unwrap();r.attach(token(),start,1000).unwrap();
 let mut view=r.view(1).unwrap();view.input=Input::RouteGoal(goal);view.phase=Phase::Running;view.lease_left=u32::MAX;
 let cursor=RouteCheckpoint{position:start,origin:start,progress:0,remainder:0,radius:0,waypoints:vec![goal]};
 let packet=wire::state(view,Some(&cursor),0);
 // Cover both a render poll and receipt's internal pre-correction preview.
 for render_first in [false,true]{
  let mut c=Client::new(MapAsset::decode(&bytes).unwrap());c.receive(&wire::welcome(19,1,17,&hash),0).unwrap();c.receive(&packet,0).unwrap();
  if render_first{let s=c.sample(13_000).unwrap();assert_eq!(s.logical,start);assert_eq!(s.predicted_presentation,start);assert!(!s.moving);assert_eq!(c.sample(13_000).unwrap().presentation,s.presentation);}
  let mut stopped=view;stopped.tick=Tick(1);stopped.input=Input::Stop;stopped.phase=Phase::Blocked;
  assert_eq!(c.receive(&wire::state(stopped,None,50_000),13_000).unwrap(),Receipt::Applied);
  assert_eq!(c.sample(13_000).unwrap().logical,start);
  let mut invalid=stopped;invalid.tick=Tick(2);invalid.position=P{x:50,y:12};
  assert!(c.receive(&wire::state(invalid,None,100_000),14_000).is_err());assert_eq!(c.authority().unwrap().position,start);
  c.commit_sent(1,Input::Direction{x:-32767,y:0},15_000).unwrap();assert!(c.sample(30_000).unwrap().predicted_presentation.x<start.x);
 }
}

#[test]
fn committed_route_roundtrips_and_promotion_does_not_restart_prediction(){
 let(mut r,mut c)=setup(3200);let goal=P{x:12000,y:2000};send(&mut r,&mut c,1,Input::Goal(goal),0);
 r.step().unwrap();receive(&r,&mut c,50_000);let before=c.sample(75_000).unwrap();let work=c.total_navigation_work();
 send(&mut r,&mut c,2,Input::RouteGoal(goal),75_000);let after=c.sample(75_000).unwrap();
 assert_eq!(before.logical,after.logical);assert_eq!(before.predicted_presentation,after.predicted_presentation);assert_eq!(before.phase,after.phase);assert_eq!(work,c.total_navigation_work());
 r.step().unwrap();receive(&r,&mut c,100_000);assert_eq!(c.authority().unwrap().input,Input::RouteGoal(goal));assert_eq!(c.authority().unwrap().lease_left,u32::MAX);
 // Persistent authority is not permission for unbounded client prediction.
 let cap=c.sample(300_000).unwrap().logical;assert_eq!(c.sample(5_000_000).unwrap().logical,cap);
 let mut bad=packet(&r);bad[..4].copy_from_slice(b"NM03");assert!(wire::decode_server(&bad).is_err());
 let mut bad=packet(&r);bad[112..116].copy_from_slice(&0u32.to_le_bytes());assert!(wire::decode_server(&bad).is_err());
 c.disconnect().unwrap();assert_eq!(c.sample(5_050_000).unwrap().pending,0);
}

#[test]
fn committed_route_delta_stream_keeps_exact_positions_without_lease_countdown(){
 use infinite_protocol::state_delta::{StateEncoder,StateHistory};
 let (mut held,_)=setup(3200);let (mut click,_)=setup(3200);let goal=P{x:30000,y:2000};
 held.submit(token(),1,Input::Goal(goal)).unwrap();click.submit(token(),1,Input::Goal(goal)).unwrap();click.submit(token(),2,Input::RouteGoal(goal)).unwrap();
 let(mut seq,mut up_held,up_click)=(1,40,80);let mut enc=[StateEncoder::default(),StateEncoder::default()];let mut dec=[StateHistory::default(),StateHistory::default()];let mut bytes=[0usize;2];let mut memory=[0usize;2];
 for tick in 1..=100{
  if tick%5==0{seq+=1;held.submit(token(),seq,Input::KeepAlive).unwrap();up_held+=40;}
  held.step().unwrap();click.step().unwrap();assert_eq!(held.view(1).unwrap().position,click.view(1).unwrap().position);assert_eq!(held.checkpoint(1).unwrap(),click.checkpoint(1).unwrap());
  for(i,r)in [&held,&click].iter().enumerate(){let full:std::sync::Arc<[u8]>=packet(r).into();let delta=enc[i].encode(&full).unwrap();bytes[i]+=delta.len();let expanded=dec[i].expand(&delta).unwrap();assert_eq!(expanded,full);let ServerFrame::State(s)=wire::decode_server(&expanded).unwrap()else{panic!("state")};assert_eq!(s.input,if i==0{Input::Goal(goal)}else{Input::RouteGoal(goal)});enc[i].commit_sent(full).unwrap();dec[i].commit(expanded).unwrap();enc[i].acknowledge(19,tick).unwrap();memory[i]=memory[i].max(enc[i].retained_bytes());}
 }
 assert!(bytes[1]<bytes[0]);assert_eq!(memory[0],memory[1]);
 eprintln!("background_stream ticks=100 held_up={up_held} click_up={up_click} held_down={} click_down={} ack_each=3200 cache_each={}",bytes[0],bytes[1],memory[0]);
}

#[test]
fn explicit_relocation_crosses_obstacles_without_replaying_old_input_or_display_path(){
 let(mut r,mut c)=setup(3200);let start=c.sample(0).unwrap().presentation;
 send(&mut r,&mut c,1,Input::Goal(P{x:10000,y:2000}),0);r.step().unwrap();receive(&r,&mut c,50_000);c.sample(66_000).unwrap();
 c.commit_sent(2,Input::Direction{x:-32767,y:0},67_000).unwrap(); // Delayed in network.
 let target=P{x:11000,y:2000};assert!(!MapAsset::decode(&asset()).unwrap().map.segment_is_clear(start,target));
 r.relocate(token(),target).unwrap();r.step().unwrap();let displaced=packet(&r);receive(&r,&mut c,100_000);
 let s=c.sample(100_000).unwrap();assert_eq!(s.authoritative,target);assert_eq!(s.logical,target);assert_eq!(s.presentation,target);assert_eq!(s.pending,0);assert!(!s.moving);assert_eq!(s.display_work,0);assert_eq!(c.motion_revision(),1);
 assert_eq!(r.submit_at_revision(token(),0,2,Input::Direction{x:-32767,y:0}).unwrap(),infinite_runtime::Admission::RetiredMotion);
 assert_eq!(c.receive(&displaced,110_000).unwrap(),Receipt::Ignored);assert_eq!(c.sample(110_000).unwrap().presentation,target);
 c.commit_sent(3,Input::Direction{x:32767,y:0},111_000).unwrap();r.submit_at_revision(token(),1,3,Input::Direction{x:32767,y:0}).unwrap();r.step().unwrap();receive(&r,&mut c,150_000);assert!(c.sample(160_000).unwrap().logical.x>target.x);
}

#[test]
fn relocation_marker_survives_ack_delta_and_invalid_markers_cannot_clear_prediction(){
 use infinite_protocol::state_delta::StateEncoder;
 let(mut r,mut c)=setup(3200);let mut encoder=StateEncoder::default();encoder.commit_sent(packet(&r).into()).unwrap();encoder.acknowledge(19,0).unwrap();
 c.commit_sent(1,Input::Goal(P{x:11000,y:2000}),1_000).unwrap();let before=c.sample(16_000).unwrap();
 r.relocate(token(),P{x:11000,y:2000}).unwrap();r.step().unwrap();let valid=packet(&r);let mut bad=valid.clone();bad[48..52].copy_from_slice(&i32::MIN.to_le_bytes());assert!(c.receive(&bad,20_000).is_err());assert_eq!(c.motion_revision(),0);assert_eq!(c.sample(20_000).unwrap().pending,before.pending);
 let delta=encoder.encode(&valid).unwrap();assert_eq!(delta[4],131);c.receive(&delta,50_000).unwrap();assert_eq!(c.motion_revision(),1);assert_eq!(c.sample(50_000).unwrap().pending,0);
 r.step().unwrap();let mut regression=packet(&r);regression[64..72].fill(0);assert!(c.receive(&regression,100_000).is_err());assert_eq!(c.motion_revision(),1);assert_eq!(c.sample(100_000).unwrap().presentation,P{x:11000,y:2000});
}
#[test]
fn authority_stop_updates_logic_immediately_without_snapping_or_creeping_stationary_display(){
 let(mut r,mut c)=setup(3200);let origin=c.sample(0).unwrap().presentation;
 send(&mut r,&mut c,1,Input::Direction{x:32767,y:0},0);
 let before=c.sample(16_000).unwrap();assert_eq!(before.presentation,before.predicted_presentation);
 send(&mut r,&mut c,2,Input::Stop,16_000);
 r.step().unwrap();receive(&r,&mut c,50_000);
 let corrected=c.sample(50_000).unwrap();assert_eq!(corrected.logical,origin);assert_eq!(corrected.authoritative,origin);
 assert_eq!(corrected.presentation,before.presentation,"small unobstructed stop offset must stay rock-steady instead of snapping or gliding backward");
 assert!(!corrected.moving);
 for i in 1..=150{let s=c.sample(50_000+i*16_000).unwrap();assert_eq!(s.logical,origin);assert!(!s.moving);assert_eq!(s.presentation,before.presentation);}
 // Resuming movement after a fresh server tick moves responsively and smoothly dissolves the held offset.
 let resume_t=50_000+151*16_000;
 r.step().unwrap();receive(&r,&mut c,resume_t);
 send(&mut r,&mut c,3,Input::Direction{x:0,y:32767},resume_t);
 let resumed=c.sample(resume_t+16_000).unwrap();
 assert!(resumed.moving);assert!(resumed.presentation.y>before.presentation.y);
 assert!(resumed.presentation.x<before.presentation.x&&before.presentation.x-resumed.presentation.x<=13);
}

#[test]
fn mid_route_stop_holds_stationary_display_without_backward_creep_and_blends_on_resume(){
 let(mut r,mut c)=setup(3200);let _=c.sample(0).unwrap();
 send(&mut r,&mut c,1,Input::RouteGoal(P{x:11000,y:2000}),0);
 for i in 1..=4{r.step().unwrap();receive(&r,&mut c,i*50_000);let _=c.sample(i*50_000).unwrap();}
 // Client predicts 40ms into the next tick, then cancels movement mid-stride.
 let before=c.sample(240_000).unwrap();
 assert!(before.moving&&before.presentation.x>before.authoritative.x);
 send(&mut r,&mut c,2,Input::Stop,240_000);
 // Server processes Stop at the start of tick 5, halting at tick 4's position.
 r.step().unwrap();receive(&r,&mut c,250_000);
 let stopped=c.sample(250_000).unwrap();
 assert_eq!(stopped.logical,r.view(1).unwrap().position);
 assert!(!stopped.moving);
 assert_eq!(stopped.presentation,before.presentation,"mid-route stop must not creep backward while stationary");
 for i in 1..=60{
  let s=c.sample(250_000+i*16_000).unwrap();
  assert!(!s.moving);
  assert_eq!(s.presentation,before.presentation,"frame {i} drifted while stationary");
 }
 // Once the actor walks again, the small residual offset reconciles smoothly.
 let t0=250_000+61*16_000;
 send(&mut r,&mut c,3,Input::RouteGoal(P{x:11000,y:2000}),t0);
 let mut converged=false;
 for step in 1..=30{
  let ts=t0+step*50_000;
  r.step().unwrap();receive(&r,&mut c,ts);
  let s=c.sample(ts).unwrap();
  if s.presentation==s.predicted_presentation{converged=true;break;}
 }
 assert!(converged,"resumed locomotion must smoothly absorb the held stop offset");
}

#[test]
fn newer_stationary_ack_guides_pending_stop_without_changing_prediction(){
 let(mut r,mut c)=setup(3200);c.sample(0).unwrap();
 send(&mut r,&mut c,1,Input::Direction{x:32767,y:0},0);c.sample(16_000).unwrap();
 r.step().unwrap();receive(&r,&mut c,200_000);
 let before=c.sample(200_000).unwrap();
 assert_ne!(before.presentation,before.predicted_presentation,"fixture requires correction debt before stop");
 c.commit_sent(2,Input::Goal(P{x:11000,y:2000}),200_000).unwrap();c.commit_sent(3,Input::Stop,200_000).unwrap();
 let before_ack=c.sample(280_000).unwrap();
 let mut view=r.view(1).unwrap();view.tick=infinite_core::Tick(2);view.position=P{x:2480,y:2000};view.input=Input::Goal(P{x:11000,y:2000});view.phase=Phase::Waiting;view.received_seq=2;view.processed_seq=2;view.intent_seq=2;
 assert_eq!(c.receive(&wire::state(view,None,100_000),300_000).unwrap(),Receipt::PreservedPending);
 let pending=c.sample(300_000).unwrap();assert_eq!(pending.pending,1);assert_eq!(pending.logical,before.logical);assert_eq!(pending.predicted_presentation,before.predicted_presentation);assert!(!pending.moving);
 assert!(pending.presentation.x>before_ack.presentation.x,"newer confirmed waiting point must replace the obsolete visual correction target");
 assert!(pending.presentation.x-before_ack.presentation.x<=16,"confirmation must not grant normal-speed movement");
 view.tick=infinite_core::Tick(3);view.input=Input::Stop;view.phase=Phase::Cancelled;view.received_seq=3;view.processed_seq=3;view.intent_seq=3;
 c.receive(&wire::state(view,None,150_000),350_000).unwrap();let confirmed=c.sample(350_000).unwrap();
 assert_eq!(confirmed.pending,0);assert_eq!(confirmed.logical,view.position);assert!(!confirmed.moving);
 assert!(confirmed.presentation.x-pending.presentation.x<=40);
 for i in 1..=200{let s=c.sample(350_000+i*16_000).unwrap();assert!(!s.moving);}
 assert_eq!(c.sample(3_600_000).unwrap().presentation,confirmed.logical);
}

#[test]
fn older_stationary_ack_cannot_override_unacknowledged_movement_then_stop(){
 let(mut r,mut c)=setup(3200);c.sample(0).unwrap();send(&mut r,&mut c,1,Input::Direction{x:32767,y:0},0);c.sample(16_000).unwrap();
 r.step().unwrap();receive(&r,&mut c,200_000);let before=c.sample(200_000).unwrap();
 c.commit_sent(2,Input::Goal(P{x:11000,y:2000}),200_000).unwrap();c.commit_sent(3,Input::Direction{x:0,y:0},200_000).unwrap();
 let mut view=r.view(1).unwrap();view.tick=infinite_core::Tick(2);view.position=P{x:2480,y:2000};view.phase=Phase::Blocked;
 c.receive(&wire::state(view,None,100_000),216_000).unwrap();let stopped=c.sample(232_000).unwrap();
 assert!(stopped.presentation.x<before.presentation.x,"older stationary receipt must not replace a newer unacknowledged goal");assert!(!stopped.moving);
 c.commit_sent(4,Input::Direction{x:0,y:32767},240_000).unwrap();let resumed=c.sample(256_000).unwrap();
 assert!(resumed.moving);assert!(resumed.presentation.y>stopped.presentation.y,"new input must not wait for the old stop acknowledgement");assert!(resumed.presentation.y-stopped.presentation.y<=52);
 assert!(resumed.navigation_work<=8192);
}
#[test]
fn low_speed_diagonal_reconciliation_preserves_exact_fractional_carry(){
 let(mut r,mut c)=setup(3);assert!(wire::command(19,1,Input::Direction{x:23170,y:23170}).is_err());send(&mut r,&mut c,1,Input::Direction{x:23169,y:23169},0);r.step().unwrap();receive(&r,&mut c,50_000);assert_ne!(r.view(1).unwrap().direction_remainder.parts(),(0,0));
 for i in 2..=100{let predicted=c.sample(i*50_000).unwrap().logical;r.step().unwrap();assert_eq!(predicted,r.view(1).unwrap().position,"step {i}");receive(&r,&mut c,i*50_000);}
 assert!(r.view(1).unwrap().position.x>2000);
}
#[test]
fn exact_route_cursor_replay_keeps_corner_positions_and_arrival_equal(){
 let(mut r,mut c)=setup(3200);send(&mut r,&mut c,1,Input::Goal(P{x:11000,y:2000}),0);let mut compared=0;let mut arrived=false;
 for i in 1..=300{let was_running=r.view(1).unwrap().phase==Phase::Running;let predicted=c.sample(i*50_000).unwrap();r.step().unwrap();let actual=r.view(1).unwrap();if was_running{assert_eq!(predicted.logical,actual.position,"corner step {i}");compared+=1;}receive(&r,&mut c,i*50_000);if actual.phase==Phase::Arrived{arrived=true;break;}}
 assert!(arrived&&compared>30);
}
#[test]
fn arrival_animation_uses_route_tangent_and_stays_stopped_during_correction(){
 let(mut r,mut c)=setup(3200);send(&mut r,&mut c,1,Input::Goal(P{x:2800,y:2341}),0);
 let mut saw_running=false;let mut saw_terminal=false;let mut last=None;
 for i in 1..=40{r.step().unwrap();receive(&r,&mut c,i*50_000);
  let mut heading=None;
  for fraction in [0,1000,16000,32000,49000]{let s=c.sample(i*50_000+fraction).unwrap();
   if s.moving{saw_running=true;let tangent=(s.motion_to.x-s.motion_from.x,s.motion_to.y-s.motion_from.y);
    assert_ne!(tangent,(0,0));if let Some(previous)=heading{assert_eq!(tangent,previous,"subtick quantization must not change the route tangent");}heading=Some(tangent);
   }
   if s.authority_phase==Phase::Arrived{saw_terminal=true;assert!(!s.moving,"display settling must not restart walking");if let Some(p)=last{assert_eq!(s.logical,p);}last=Some(s.logical);}
  }
 }
 assert!(saw_running&&saw_terminal);
}
#[test]
fn low_speed_animation_does_not_toggle_idle_on_stationary_integer_frames(){
 let(mut r,mut c)=setup(3);send(&mut r,&mut c,1,Input::Direction{x:32767,y:0},0);r.step().unwrap();receive(&r,&mut c,50_000);
 let first=c.sample(50_000).unwrap();let next=c.sample(51_000).unwrap();assert_eq!(first.presentation,next.presentation);assert!(first.moving&&next.moving);
 c.commit_sent(2,Input::Stop,52_000).unwrap();assert!(!c.sample(53_000).unwrap().moving);
}
#[test]
fn old_authority_never_restarts_a_newer_stop_and_packets_alone_do_not_move(){
 let(mut r,mut c)=setup(3200);let idle=c.sample(0).unwrap().logical;let _unsent=wire::command(19,1,Input::Direction{x:32767,y:0}).unwrap();assert_eq!(c.sample(50_000).unwrap().logical,idle);
 send(&mut r,&mut c,1,Input::Goal(P{x:11000,y:2000}),50_000);r.step().unwrap();receive(&r,&mut c,50_000);
 c.commit_sent(2,Input::Stop,75_000).unwrap();let stopped=c.sample(75_000).unwrap().logical;
 r.step().unwrap();assert_eq!(receive(&r,&mut c,100_000),Receipt::PreservedPending);assert_eq!(c.sample(200_000).unwrap().logical,stopped);assert_eq!(c.sample(200_000).unwrap().phase,Phase::Cancelled);
 r.submit(token(),2,Input::Stop).unwrap();r.step().unwrap();receive(&r,&mut c,200_000);assert_eq!(c.sample(250_000).unwrap().logical,r.view(1).unwrap().position);
}
#[test]
fn repeated_input_and_render_calls_do_not_refill_unconfirmed_time_or_work(){
 let(_,mut c)=setup(3200);c.commit_sent(1,Input::Direction{x:32767,y:0},0).unwrap();
 for i in 1..=40{let t=i*10_000;c.commit_sent(i+1,Input::Direction{x:32767,y:0},t).unwrap();let s=c.sample(t).unwrap();assert!(s.logical.x<=2640);}
 let frozen=c.sample(900_000).unwrap();assert!(frozen.frozen);assert_eq!(frozen.logical,P{x:2640,y:2000});
 let(_,mut c)=setup(3200);c.commit_sent(1,Input::Goal(P{x:11000,y:2000}),0).unwrap();for _ in 0..1000{let s=c.sample(50_000).unwrap();assert!(s.navigation_work<=8192);}assert!(c.total_navigation_work()<=8192);
}
#[test]
fn short_goal_plans_before_first_tick_without_granting_extra_movement_time(){
 let(_,mut c)=setup(3200);let origin=c.sample(0).unwrap().logical;
 c.commit_sent(1,Input::Goal(P{x:2800,y:2000}),0).unwrap();
 let planned=c.sample(0).unwrap();assert_eq!(planned.logical,origin);assert_eq!(planned.predicted_presentation,origin);
 assert_eq!(planned.phase,Phase::Running);let work=c.total_navigation_work();assert!(work>0&&work<=8192);
 let early=c.sample(16_000).unwrap();assert!(early.presentation.x>origin.x);assert_eq!(early.logical,origin);
 assert!(early.predicted_presentation.x-origin.x<=52);
 for _ in 0..1000{assert!(c.sample(16_000).unwrap().navigation_work<=8192);}
 assert_eq!(c.total_navigation_work(),work);
 let tick=c.sample(50_000).unwrap();assert_eq!(tick.logical.x-origin.x,160);
 assert_eq!(c.total_navigation_work(),work,"preplanned work must not be counted twice at a world tick");
}
#[test]
fn early_planning_keeps_stop_direction_and_same_slot_replacement_bounded(){
 let(_,mut c)=setup(3200);let origin=c.sample(0).unwrap().logical;
 c.commit_sent(1,Input::Goal(P{x:2800,y:2000}),0).unwrap();
 let early=c.sample(16_000).unwrap();assert!(early.predicted_presentation.x>origin.x);
 c.commit_sent(2,Input::Stop,16_000).unwrap();let stopped=c.sample(16_000).unwrap();assert!(!stopped.moving);
 assert_eq!(c.sample(32_000).unwrap().logical,stopped.logical);
 c.commit_sent(3,Input::Direction{x:0,y:32767},32_000).unwrap();let direction=c.sample(48_000).unwrap();
 assert!(direction.predicted_presentation.y>stopped.logical.y);assert_eq!(direction.predicted_presentation.x,stopped.logical.x);
 assert!(direction.moving);assert_eq!(direction.motion_to,P{x:0,y:32767});
 let(_,mut c)=setup(3200);
 for seq in 1..=40{c.commit_sent(seq,Input::Goal(P{x:2800+(seq%2)as i32*100,y:2000}),0).unwrap();let s=c.sample(0).unwrap();assert_eq!(s.logical,origin);assert!(s.navigation_work<=8192);}
 assert!(c.total_navigation_work()<=8192,"target replacement must not replenish the frame allowance");
 let capped=c.sample(250_000).unwrap();assert!(capped.frozen);let total=c.total_navigation_work();
 c.sample(1_000_000).unwrap();assert_eq!(c.total_navigation_work(),total,"expired unconfirmed prediction must not keep planning");
}
#[test]
fn direction_changes_preserve_elapsed_subtick_motion(){
 let(_,mut c)=setup(3200);let origin=c.sample(0).unwrap().logical;
 c.commit_sent(1,Input::Direction{x:32767,y:0},0).unwrap();
 let before=c.sample(16_000).unwrap();assert!(before.predicted_presentation.x>origin.x);
 c.commit_sent(2,Input::Direction{x:0,y:32767},16_000).unwrap();
 let switched=c.sample(16_000).unwrap();assert_eq!(switched.logical,before.predicted_presentation,"input change must not erase the previous fractional step");
 let before_stop=c.sample(32_000).unwrap();c.commit_sent(3,Input::Stop,32_000).unwrap();
 let stopped=c.sample(32_000).unwrap();assert_eq!(stopped.logical,before_stop.predicted_presentation);assert!(!stopped.moving);
 assert_eq!(c.sample(200_000).unwrap().logical,stopped.logical);
}
#[test]
fn dragging_goal_faster_than_tick_still_advances_within_prediction_horizon(){
 let(_,mut c)=setup(3200);let origin=c.sample(0).unwrap().logical;
 c.commit_sent(1,Input::Goal(P{x:2800,y:2000}),0).unwrap();c.sample(0).unwrap();
 for seq in 2..=13{let at=(seq-1)*16_000;let before=c.sample(at).unwrap();
  c.commit_sent(seq,Input::Goal(P{x:2800+((seq+1)%2)as i32*100,y:2000}),at).unwrap();
  let after=c.sample(at).unwrap();assert_eq!(after.logical,before.predicted_presentation,"drag input {seq}");assert!(after.navigation_work<=8192);
 }
 let capped=c.sample(500_000).unwrap();assert!(capped.logical.x-origin.x>500,"dragging must not strand prediction at its original tick position");assert!(capped.logical.x-origin.x<=640);assert!(capped.frozen);
}
#[test]
fn corrupt_state_epoch_and_map_identity_do_not_replace_confirmed_copy(){
 let(mut r,mut c)=setup(3200);let p=c.sample(0).unwrap().logical;r.step().unwrap();let good=packet(&r);for len in 0..good.len(){assert!(wire::decode_server(&good[..len]).is_err());}
 let mut wrong=good.clone();wrong[8]=20;assert!(matches!(c.receive(&wrong,50_000),Err(Error::Session)));assert_eq!(c.authority().unwrap().tick,0);
 let mut bad=good.clone();bad[48..52].copy_from_slice(&(-999i32).to_le_bytes());assert!(c.receive(&bad,50_000).is_err());assert_eq!(c.authority().unwrap().tick,0);assert_eq!(c.sample(50_000).unwrap().logical,p);
 let mut carry=good;carry[84..92].copy_from_slice(&i64::MIN.to_le_bytes());assert!(wire::decode_server(&carry).is_err());
 c.disconnect().unwrap();assert!(c.receive(&wire::welcome(21,1,18,&[0;32]),50_000).is_err());
 let map=MapAsset::decode(&asset()).unwrap();c.receive(&wire::welcome(21,1,18,&map.hash),50_000).unwrap();assert_eq!(c.epoch(),21);assert!(c.authority().is_none());
}
#[test]
fn clock_echo_is_correlated_and_prediction_cannot_cross_lease_or_disconnect(){
 let(mut r,mut c)=setup(3200);c.ping(1000).unwrap();assert!(c.receive(&wire::pong(999,50_000),81_000).is_err());c.receive(&wire::pong(1000,50_000),81_000).unwrap();
 send(&mut r,&mut c,1,Input::Direction{x:32767,y:0},81_000);r.step().unwrap();let mut b=packet(&r);b[112..116].copy_from_slice(&1u32.to_le_bytes());c.receive(&b,81_000).unwrap();let a=c.sample(100_000).unwrap().logical;let later=c.sample(400_000).unwrap();assert_eq!(later.logical,a);assert!(later.frozen);
 c.disconnect().unwrap();assert_eq!(c.sample(1_000_000).unwrap().logical,a);assert!(c.commit_sent(2,Input::Direction{x:32767,y:0},1_000_000).is_err());
}
#[test]
fn delayed_correlated_clock_probe_after_browser_stall_is_discarded(){
 let(_,mut c)=setup(3200);let authority=c.authority().unwrap().position;
 c.ping(1000).unwrap();
 // A suspended UI can deliver an old, genuine pong after the RTT quality
 // window. Its timestamp must not recalibrate prediction or kill the session.
 c.receive(&wire::pong(1000,u64::MAX),12_001_000).unwrap();
 assert!(c.can_send());assert_eq!(c.sample(12_001_000).unwrap().authoritative,authority);
 assert!(c.receive(&wire::pong(999,12_001_000),12_001_000).is_err(),"unknown echo stays rejected");
 c.ping(12_002_000).unwrap();c.receive(&wire::pong(12_002_000,50_000),12_004_000).unwrap();
 assert_eq!(c.sample(12_004_000).unwrap().logical,authority);
 assert!(c.sample(12_003_000).is_err(),"backwards local clock stays rejected");
}
#[test]
fn pending_history_capacity_and_future_confirmation_are_rejected(){
 let(mut r,mut c)=setup(3200);for seq in 1..=64{c.commit_sent(seq,Input::Stop,0).unwrap();}assert!(!c.can_send());assert!(matches!(c.commit_sent(65,Input::Stop,0),Err(Error::Capacity)));
 r.step().unwrap();let mut b=packet(&r);b[24..32].copy_from_slice(&65u64.to_le_bytes());assert!(matches!(c.receive(&b,50_000),Err(Error::Sequence)));
 assert!(matches!(wire::decode_server(&wire::welcome(19,1,17,&[1;32])).unwrap(),ServerFrame::Welcome{..}));
}

#[test]
fn late_confirmation_of_server_lease_expiry_is_authoritative_cancellation(){
 let(mut r,mut c)=setup(3200);send(&mut r,&mut c,1,Input::Direction{x:32767,y:0},0);r.step().unwrap();r.revoke(token()).unwrap();r.step().unwrap();
 assert_eq!(receive(&r,&mut c,150_000),Receipt::Applied);let stopped=c.sample(150_000).unwrap();assert_eq!(stopped.phase,Phase::Cancelled);assert_eq!(stopped.pending,0);assert_eq!(c.sample(300_000).unwrap().logical,stopped.logical);
}

#[test]
fn acknowledged_delta_state_keeps_exact_replay_and_reconnect_resets_baseline(){
 use infinite_protocol::state_delta::StateEncoder;
 let(mut r,mut compressed)=setup(3200);let(_,mut full)=setup(3200);let mut encoder=StateEncoder::default();let initial:std::sync::Arc<[u8]>=packet(&r).into();encoder.commit_sent(initial).unwrap();encoder.acknowledge(19,0).unwrap();
 let input=Input::Goal(P{x:11000,y:2000});send(&mut r,&mut compressed,1,input,0);full.commit_sent(1,input,0).unwrap();let mut deltas=0;let mut last_delta=Vec::new();
 for i in 1..=120{r.step().unwrap();let b=packet(&r);let encoded=encoder.encode(&b).unwrap();if encoded[4]==131{deltas+=1;last_delta=encoded.clone();}
  compressed.receive(&encoded,i*50_000).unwrap();full.receive(&b,i*50_000).unwrap();encoder.commit_sent(b.into()).unwrap();if i%4==0{encoder.acknowledge(19,r.tick().0).unwrap();}
  let a=compressed.sample(i*50_000+16_000).unwrap();let z=full.sample(i*50_000+16_000).unwrap();assert_eq!(a.authoritative,z.authoritative);assert_eq!(a.logical,z.logical);assert_eq!(a.presentation,z.presentation);assert_eq!(a.phase,z.phase);
 }
 assert!(deltas>100);compressed.disconnect().unwrap();let map=MapAsset::decode(&asset()).unwrap();compressed.receive(&wire::welcome(20,1,17,&map.hash),6_100_000).unwrap();assert!(compressed.receive(&last_delta,6_100_000).is_err());assert!(compressed.authority().is_none());
}

#[test]
fn live_geometry_preserves_pending_input_click_fallback_and_stale_owner_recovery() {
    use infinite_protocol::map_delta::{DynamicMapDeltaWire, MapCellDelta};
    let mut bytes = b"IPACKMAP-V1:replica\0".to_vec();
    for word in [16u32, 16, 128, 1, 3, 0, 3, 0] { bytes.extend_from_slice(&word.to_le_bytes()); }
    let map = MapAsset::decode(&bytes).unwrap();
    let mut c = Client::new(MapAsset::decode(&bytes).unwrap());
    c.receive(&wire::welcome(19,1,17,&map.hash),0).unwrap();
    let mut server = MovementRuntime::new(map.map, Config::default()).unwrap();
    let start = P{x:448,y:448};
    server.attach(token(), start, 3200).unwrap();
    receive(&server,&mut c,0);
    let wall = P{x:448,y:64};
    let fallback = c.select_goal(wall,3).unwrap();
    let cell = |x,y,blocked| MapCellDelta{cell_x:x,cell_y:y,blocked};
    let delta = |geometry_epoch,changes| DynamicMapDeltaWire{geometry_epoch,map_width:16,changes};
    c.commit_sent(1, Input::Direction{x:32767,y:0},0).unwrap();
    let predicted = c.sample(100_000).unwrap().logical;
    assert_ne!(start,predicted);
    let (x,y) = (predicted.x as u32/128,predicted.y as u32/128);
    c.apply_dynamic_map_delta(&delta(2,vec![cell(x,y,true)])).unwrap();
    assert_eq!(c.sample(100_000).unwrap().logical,start);
    assert_eq!(c.select_goal(wall,3),Some(fallback));
    assert_eq!(c.sample(100_000).unwrap().pending,1);
    assert!(c.apply_dynamic_map_delta(&delta(3,vec![cell(x,y,false),cell(0,16,true)])).is_err());
    assert_eq!(c.is_map_cell_blocked(x,y),Some(true));
    // Terrain can reach both local copies before the owner's new position.
    c.apply_dynamic_map_delta(&delta(3,vec![cell(3,3,true)])).unwrap();
    c.apply_dynamic_map_delta(&delta(3,vec![cell(1,0,true)])).unwrap();
    // A late older chunk must not restart prediction or undo either block.
    let stale = delta(2,vec![cell(3,3,false),cell(1,0,false)]);
    assert_eq!(c.apply_dynamic_map_delta(&stale).unwrap(),0);
    assert_eq!(c.local_geometry_epoch(),3);
    assert_eq!(c.is_map_cell_blocked(3,3),Some(true));
    assert_eq!(c.is_map_cell_blocked(1,0),Some(true));
    c.commit_sent(2,Input::Direction{x:0,y:32767},125_000).unwrap();
    assert_eq!(c.sample(150_000).unwrap().logical,start);
    server.step().unwrap();
    let mut state = server.view(1).unwrap();
    state.position = P{x:192,y:192};
    c.receive(&wire::state(state,None,50_000),150_000).unwrap();
    let corrected = c.sample(150_000).unwrap();
    assert_eq!(corrected.logical,state.position);
    assert_eq!(corrected.pending,2);
    assert!(c.sample(200_000).unwrap().logical.y>state.position.y);
}

#[test]
fn windowed_clock_decay_and_positive_drift_never_freeze_local_prediction() {
    let (mut r, mut c) = setup(3200);
    // Initial lucky low-RTT probe (2ms RTT at t=10ms):
    c.ping(10_000).unwrap();
    c.receive(&wire::pong(10_000, 11_000), 12_000).unwrap();

    // 20 seconds later (past 15s window) + positive client clock drift (+350ms) and higher 40ms RTT:
    let t_base = 20_500_000u64;
    let server_us = 20_150_000u64;
    c.ping(t_base).unwrap();
    c.receive(&wire::pong(t_base, server_us + 20_000), t_base + 40_000).unwrap();

    // Server emits state at server_us + 50_000, client receives at t_base + 70_000:
    r.step().unwrap();
    let view = r.view(1).unwrap();
    c.receive(&wire::state(view, None, server_us + 50_000), t_base + 70_000).unwrap();

    // Even if a sudden pre-recalibration skew occurs right before new input,
    // prediction must NOT lock `deadline <= anchor` (`logical` must advance immediately!).
    let origin = c.sample(t_base + 70_000).unwrap().logical;
    c.commit_sent(1, Input::Direction { x: 32767, y: 0 }, t_base + 80_000).unwrap();
    r.submit(token(), 1, Input::Direction { x: 32767, y: 0 }).unwrap();
    let moved = c.sample(t_base + 130_000).unwrap();
    assert!(moved.logical.x > origin.x, "local prediction must stay responsive under drift/resume");

    // Also verify sudden OS suspend skew (+500ms before window expiry) still leaves >= 1 tick of prediction:
    let skew_now = t_base + 600_000;
    r.step().unwrap();
    let view2 = r.view(1).unwrap();
    c.receive(&wire::state(view2, None, server_us + 100_000), skew_now).unwrap();
    let before = c.sample(skew_now).unwrap().logical;
    c.commit_sent(2, Input::Direction { x: 0, y: 32767 }, skew_now + 5_000).unwrap();
    let after = c.sample(skew_now + 55_000).unwrap();
    assert!(after.logical.y > before.y, "bounded auth_age must prevent deadline <= anchor freeze");
}

#[test]
fn first_clock_sample_corrects_movement_stamps_between_sparse_owner_updates() {
    let (mut runtime, mut client) = setup(3200);
    client.set_catchup_mode(true);
    runtime.step().unwrap();
    // Server tick 1 (50 ms) arrives after 250 ms. No RTT estimate yet.
    receive(&runtime, &mut client, 300_000);
    assert_eq!(client.movement_stamp16(300_000), 51);
    client.ping(300_000).unwrap();
    client.receive(&wire::pong(300_000, 550_000), 800_000).unwrap();
    // The owner is stationary, so no further state packet is required.
    assert_eq!(client.movement_stamp16(900_000), 901);
}

#[test]
fn owner_prediction_before_clock_sync() {
    let (mut runtime, mut client) = setup(3200);
    // Start beyond the fixture wall so this trace measures only network jitter.
    runtime.relocate(token(), P { x: 12_000, y: 2000 }).unwrap();
    runtime.step().unwrap();
    receive(&runtime, &mut client, 0);
    client.set_catchup_mode(true);
    send(&mut runtime, &mut client, 1, Input::Direction { x: 32767, y: 0 }, 0);
    let start = client.sample(0).unwrap();
    let first = client.sample(16_667).unwrap();
    assert!(first.presentation.x > start.presentation.x);
    assert_eq!(first.authoritative, start.authoritative);
    let mut errors = Vec::new();
    let mut previous = first.presentation.x;
    let mut swings = Vec::new();
    let mut time = 16_667;
    for i in 1..=80 {
        runtime.step().unwrap();
        runtime.step().unwrap();
        let now = i * 100_000 + [0, 0, 40_000, 10_000, 80_000, 5_000][i as usize % 6];
        while time + 16_667 < now {
            time += 16_667;
            let pos = client.sample(time).unwrap().presentation.x;
            swings.push((pos - previous - 53).abs());
            previous = pos;
        }
        receive(&runtime, &mut client, now);
        time += 16_667;
        let sample = client.sample(time).unwrap();
        assert_eq!(sample.authoritative, runtime.view(1).unwrap().position);
        assert_eq!(sample.authoritative.x, 12_000 + i as i32 * 320);
        swings.push((sample.presentation.x - previous - 53).abs());
        previous = sample.presentation.x;
        errors.push(sample.replay_error_squared.isqrt());
    }
    errors.sort_unstable();
    swings.sort_unstable();
    let replay = errors[75];
    let step = swings[swings.len() * 95 / 100];
    println!("owner_replay_p95={replay} owner_step_error_p95={step}");
    assert_eq!(replay, 0);
    assert!(step <= 2);
}

#[test]
fn calibrated_owner_absorbs_a_server_scheduling_pause_while_running() {
    let (mut runtime, mut client) = setup(3200);
    client.set_catchup_mode(true);
    client.ping(0).unwrap();
    client.receive(&wire::pong(0, 0), 0).unwrap();
    send(&mut runtime, &mut client, 1, Input::Direction { x: 32767, y: 0 }, 0);
    let mut last = client.sample(0).unwrap().presentation.x;
    let mut backsteps = 0;
    let mut residual = 0;
    for i in 1..=72 {
        let now = i * 16_667;
        // 200 ms of CPU starvation after tick one. Packets are fresh, but
        // simulation is behind. Never add the clock-free jitter estimate here.
        if i % 3 == 0 && !(6..18).contains(&i) {
            runtime.step().unwrap();
            let view = runtime.view(1).unwrap();
            client.receive(&wire::state(view, None, now), now).unwrap();
        }
        let sample = client.sample(now).unwrap();
        if i % 3 == 0 && !(6..18).contains(&i) {
            assert_eq!(sample.predicted_presentation, runtime.view(1).unwrap().position);
        }
        backsteps += usize::from(sample.presentation.x < last);
        residual = sample.presentation.x.abs_diff(sample.predicted_presentation.x);
        last = sample.presentation.x;
    }
    println!("owner_backsteps={backsteps} residual={residual}");
    assert_eq!(backsteps, 0);
    assert!(residual <= 2);
}
