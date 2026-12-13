use std::num::NonZeroU32;
use infinite_core::{CollisionMap,GridPosition as P,CadenceGrace,CadenceTiming,EntityId,within_attack_range};
use infinite_runtime::{MovementRuntime,Config,ControlToken as T,Input,BattleRuntime,BattleInput as I,BattlePhase as B,BattleError,ChasePolicy,TargetedAttack,Phase};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn t(id:u64)->T{T{id,epoch:1}}
fn profile()->TargetedAttack{TargetedAttack{skill:0,timing_ms:CadenceTiming{cooldown:100,recovery:None},windup_ms:37,range:256,damage:n(10),require_sight:false}}
fn setup(points:&[P],profiles:&[TargetedAttack],policy:ChasePolicy,wall:bool)->(BattleRuntime,Vec<EntityId>){
 let mut map=CollisionMap::new(P{x:0,y:0},n(64),n(64),n(256)).unwrap();if wall{for y in 0..64{map.set_blocked(8,y,true).unwrap();}}
 let mut r=MovementRuntime::new(map,Config::default()).unwrap();let mut ids=Vec::new();for(i,&point)in points.iter().enumerate(){let token=t(i as u64+1);ids.push(r.attach(token,point,3200).unwrap());r.configure_health(token,100,n(100)).unwrap();}
 let mut b=BattleRuntime::new(r,profiles.len(),CadenceGrace{maximum:80,divisor:n(10)},policy).unwrap();for(i,&p)in profiles.iter().enumerate(){b.bind(t(i as u64+1),p).unwrap();}(b,ids)
}
fn policy()->ChasePolicy{ChasePolicy{route_updates_per_step:1,repath_ticks:4,retarget_distance:128}}
#[test]
fn chase_reuses_controlled_motion_and_stops_in_range_before_attacking(){
 let(mut b,ids)=setup(&[P{x:1024,y:1024},P{x:4096,y:1024}],&[profile(),profile()],policy(),false);b.submit(t(1),1,I::Attack(ids[1])).unwrap();let mut previous=1024;let mut hit=false;
 for _ in 0..50{let report=b.step().unwrap();assert!(report.navigation_work<=8192);let position=b.movement().view(1).unwrap().position;assert!((position.x-previous).abs()<=160,"double integration");previous=position.x;if !b.impacts().is_empty(){assert!(within_attack_range(position,P{x:4096,y:1024},256));assert_eq!(b.movement().view(1).unwrap().phase,Phase::Cancelled);hit=true;break;}b.clear_feedback();}
 assert!(hit);assert_eq!(b.movement().world().health(ids[1]).unwrap().current,90);
}
#[test]
fn manual_takeover_cancels_windup_and_old_or_duplicate_commands_cannot_restart_it(){
 let p=TargetedAttack{windup_ms:137,..profile()};let(mut b,ids)=setup(&[P{x:1024,y:1024},P{x:1200,y:1024}],&[p,p],policy(),false);
 b.submit(t(1),1,I::Attack(ids[1])).unwrap();b.step().unwrap();assert!(b.view(1).unwrap().windup.is_some());b.clear_feedback();
 let move_command=I::Move(Input::Direction{x:32767,y:0});let receipt=b.submit(t(1),2,move_command).unwrap();assert!(receipt.cancelled_cast.is_some());assert!(b.submit(t(1),2,move_command).unwrap().duplicate);assert!(matches!(b.submit(t(1),1,I::Attack(ids[1])),Err(BattleError::Sequence)));
 for _ in 0..4{b.step().unwrap();assert!(b.impacts().is_empty());b.clear_feedback();}assert_eq!(b.movement().world().health(ids[1]).unwrap().current,100);assert_eq!(b.movement().view(1).unwrap().position.x,1664);assert_eq!(b.view(1).unwrap().target,None);
}
#[test]
fn cancelling_attack_does_not_stop_unrelated_manual_route(){
 let(mut b,_)=setup(&[P{x:1024,y:1024}],&[profile()],policy(),false);b.submit(t(1),1,I::Move(Input::RouteGoal(P{x:4096,y:1024}))).unwrap();b.submit(t(1),2,I::CancelAttack).unwrap();b.step().unwrap();assert!(b.movement().view(1).unwrap().position.x>1024);
}
#[test]
fn target_death_stops_reverse_follower_cohort_at_exact_impact_time(){
 let lethal=TargetedAttack{damage:n(100),..profile()};let(mut b,ids)=setup(&[P{x:4000,y:1024},P{x:4096,y:1024},P{x:1024,y:1024}],&[lethal,profile(),profile()],policy(),false);
 b.submit(t(1),1,I::Attack(ids[1])).unwrap();b.submit(t(3),1,I::Attack(ids[1])).unwrap();b.step().unwrap();assert_eq!(b.impacts().len(),1);assert_eq!(b.impacts()[0].offset_micros,37000);assert_eq!(b.movement().view(3).unwrap().position.x,1142);assert_eq!(b.view(3).unwrap().phase,B::TargetLost);assert_eq!(b.view(2).unwrap().phase,B::Dead);assert_eq!(b.view(3).unwrap().target,None);
 b.clear_feedback();b.step().unwrap();assert_eq!(b.movement().view(3).unwrap().position.x,1142);
}
#[test]
fn fair_route_admission_and_small_target_changes_keep_existing_navigation(){
 let(mut b,ids)=setup(&[P{x:1024,y:1024},P{x:1100,y:1024},P{x:1200,y:1024},P{x:7000,y:1024}],&[profile();4],policy(),false);
 for id in 1..=3{b.submit(t(id),1,I::Attack(ids[3])).unwrap();}b.submit(t(4),1,I::Move(Input::Direction{x:32767,y:0})).unwrap();
 for step in 0..3{let report=b.step().unwrap();assert!(report.navigation_work<=8192);let running=(1..=3).filter(|&id|b.movement().view(id).unwrap().input.goal().is_some()).count();assert_eq!(running,step+1);b.clear_feedback();}
 let report=b.step().unwrap();assert_eq!(report.navigation_work,0,"no eager replanning before four ticks");b.clear_feedback();let report=b.step().unwrap();assert!(report.navigation_work>0);
}
#[test]
fn unreachable_target_does_not_trigger_repeated_full_searches(){
 let(mut b,ids)=setup(&[P{x:1024,y:1024},P{x:4096,y:1024}],&[profile(),profile()],policy(),true);b.submit(t(1),1,I::Attack(ids[1])).unwrap();let mut failed=false;
 for _ in 0..40{b.step().unwrap();b.clear_feedback();if b.view(1).unwrap().phase==B::Unreachable{failed=true;break;}}
 assert!(failed);for _ in 0..5{let report=b.step().unwrap();assert_eq!(report.navigation_work,0);assert!(b.impacts().is_empty());b.clear_feedback();}
}
#[test]
fn heartbeat_does_not_cancel_attack_and_reconnect_cannot_reset_cooldown(){
 let(mut b,ids)=setup(&[P{x:1024,y:1024},P{x:1200,y:1024}],&[profile(),profile()],policy(),false);b.submit(t(1),1,I::Attack(ids[1])).unwrap();b.submit(t(1),2,I::Move(Input::KeepAlive)).unwrap();b.step().unwrap();assert_eq!(b.impacts().len(),1);b.clear_feedback();
 let fresh=T{id:1,epoch:2};b.renew(fresh).unwrap();b.submit(fresh,1,I::Attack(ids[1])).unwrap();b.step().unwrap();assert!(b.impacts().is_empty());assert_eq!(b.view(1).unwrap().phase,B::Cooling);b.clear_feedback();b.step().unwrap();assert_eq!(b.impacts().len(),1);assert!(matches!(b.submit(t(1),3,I::CancelAttack),Err(BattleError::Identity)));
}
#[test]
fn feedback_backpressure_preflights_time_and_admission(){
 let(mut b,ids)=setup(&[P{x:1024,y:1024},P{x:1200,y:1024}],&[profile()],policy(),false);b.submit(t(1),1,I::Attack(ids[1])).unwrap();b.step().unwrap();let tick=b.movement().tick();assert!(b.step().is_err());assert_eq!(b.movement().tick(),tick);assert_eq!(b.impacts().len(),1);b.clear_feedback();b.step().unwrap();assert_eq!(b.movement().tick().0,tick.0+1);
}
#[test]
fn rejected_commands_do_not_cancel_the_existing_windup_or_consume_sequence(){
 let p=TargetedAttack{windup_ms:87,..profile()};let(mut b,ids)=setup(&[P{x:1024,y:1024},P{x:1200,y:1024}],&[p,p],policy(),false);b.submit(t(1),1,I::Attack(ids[1])).unwrap();b.step().unwrap();b.clear_feedback();
 assert!(b.submit(t(1),2,I::Move(Input::Direction{x:32767,y:32767})).is_err());assert!(b.submit(t(1),2,I::Attack(ids[0])).is_err());assert_eq!(b.view(1).unwrap().received_sequence,1);assert!(b.view(1).unwrap().windup.is_some());b.submit(t(1),2,I::Move(Input::KeepAlive)).unwrap();b.step().unwrap();assert_eq!(b.impacts().len(),1);assert_eq!(b.impacts()[0].offset_micros,37000);
}
#[test]
fn missed_windup_resumes_chase_and_can_hit_after_target_stops(){
 let p=TargetedAttack{range:350,..profile()};let(mut b,ids)=setup(&[P{x:512,y:1024},P{x:800,y:1024}],&[p,p],policy(),false);b.submit(t(1),1,I::Attack(ids[1])).unwrap();b.submit(t(2),1,I::Move(Input::Direction{x:32767,y:0})).unwrap();b.step().unwrap();assert!(b.impacts().is_empty());assert!(matches!(b.resolutions()[0].result,Err(infinite_runtime::ImpactError::OutOfRange)));b.clear_feedback();
 b.submit(t(2),2,I::Move(Input::Stop)).unwrap();b.step().unwrap();assert!(b.movement().view(1).unwrap().position.x>512);b.clear_feedback();b.step().unwrap();assert_eq!(b.impacts().len(),1);assert_eq!(b.impacts()[0].tick.0,3);assert_eq!(b.impacts()[0].offset_micros,37000);
}

#[test]
fn offline_player_retire_restore_directional_status_and_projectile_windup_component_dirty(){
 use infinite_core::{CombatAttributes,ComponentKind,ComponentScope,ControlKind,ControlSpec,HitStatus,MovementStatus};
 use infinite_runtime::{AttackSkill,BattleSkill,ControlInterruption,HitControl,ProjectileRule};
 use std::num::NonZeroU16;
 let(mut b,ids)=setup(&[P{x:1024,y:1024},P{x:1500,y:1024}],&[profile(),profile()],policy(),false);
 b.set_area_target(ids[1],1,1).unwrap();
 b.configure_resource(t(1),100,100).unwrap();
 b.configure_attributes(t(1),CombatAttributes{attack:55,break_power:3,defense:7,maximum_health:n(100),maximum_resource:100,level:NonZeroU16::new(5).unwrap()}).unwrap();
 b.enable_components(t(1),ComponentScope::Nearby).unwrap();
 b.set_shield_break_survival_floor(t(1),true).unwrap();
 let skill_attack=AttackSkill{profile:TargetedAttack{skill:9,windup_ms:80,range:2000,..profile()},area:None,resource_cost:5,physical:None};
 let flight=ProjectileRule::single(n(2000),10,1);
 b.grant_skill(t(1),BattleSkill::Projectile{attack:skill_attack,flight}).unwrap();
 b.bind_hit_status(t(1),9,HitStatus{key:4,damage:n(2),interval_ms:NonZeroU16::new(250).unwrap(),duration_ms:n(500)}).unwrap();
 b.bind_hit_control(t(1),9,HitControl{spec:ControlSpec{kind:ControlKind::Slow,duration_ms:n(400),move_bps:5000},interruption:ControlInterruption::Pending}).unwrap();
 b.submit(t(1),1,I::Skill(9)).unwrap();

 // Directional movement replicates MovementStatus::Moving then Stopped.
 b.submit(t(1),2,I::Move(Input::Direction{x:32767,y:0})).unwrap();
 b.step().unwrap();b.clear_feedback();
 assert_eq!(b.movement().world().movement_status(ids[0]).unwrap(),MovementStatus::Moving);
 b.submit(t(1),3,I::Move(Input::Stop)).unwrap();
 b.step().unwrap();b.clear_feedback();
 assert_eq!(b.movement().world().movement_status(ids[0]).unwrap(),MovementStatus::Stopped);

 // Retire and restore player: skills, hit rules, attributes, component scope, and survival floor survive!
 b.revoke(t(1)).unwrap();
 let saved=b.retire_player(t(1)).unwrap();
 let bytes=saved.encode_snapshot();
 let saved=infinite_runtime::OfflinePlayer::decode_snapshot(&bytes,0).unwrap();
 assert_eq!(saved.encode_snapshot(),bytes);
 for n in 0..bytes.len(){
    assert!(infinite_runtime::OfflinePlayer::decode_snapshot(&bytes[..n],0).is_none());
 }
 let mut extra=bytes;extra.push(0);
 assert!(infinite_runtime::OfflinePlayer::decode_snapshot(&extra,0).is_none());
 let fresh=T{id:1,epoch:2};
 let restored_entity=b.attach(fresh,saved.position,3200,saved.health.current,saved.health.maximum,profile()).unwrap();
 b.restore_player(fresh,&saved).unwrap();
 assert!(b.movement().world().shield_break_survival_floor(restored_entity).unwrap());
 b.resolve_attributes();
 assert_eq!(b.movement().world().combat_attributes(restored_entity).unwrap().attack,55);

 // Projectile windup completion marks component_dirty so Skill pending flips 1 -> 0 immediately.
 b.submit(fresh,1,I::Attack(ids[1])).unwrap();
 b.step().unwrap();
 b.publish_components().unwrap();
 let pending_during=b.movement().world().components(restored_entity).unwrap().iter().find(|c|c.key.kind==ComponentKind::Skill&&c.key.instance==9).unwrap().fields.get(15);
 assert_eq!(pending_during,Some(1));
 b.clear_feedback();
 b.step().unwrap();
 assert!(b.impacts().is_empty(),"projectile just launched at 80ms and is still in flight");
 assert!(b.publish_components().unwrap()>0,"windup launch must dirty skill component");
 let pending_after=b.movement().world().components(restored_entity).unwrap().iter().find(|c|c.key.kind==ComponentKind::Skill&&c.key.instance==9).unwrap().fields.get(15);
 assert_eq!(pending_after,Some(0));
 b.clear_feedback();
 for _ in 0..10{b.step().unwrap();b.clear_feedback();}
 assert!(b.movement().world().health(ids[1]).unwrap().current<100);
}

#[test]
fn live_checkpoint_preserves_actions_and_tracks_only_relevant_cooldown_time() {
    let attack = TargetedAttack {
        timing_ms: CadenceTiming { cooldown: 1000, recovery: Some((1, 300)) },
        ..profile()
    };
    let (mut game, ids) = setup(&[P { x: 512, y: 512 }, P { x: 640, y: 512 }],
        &[attack, attack], policy(), false);
    game.submit(t(1), 1, I::Attack(ids[1])).unwrap();
    // Reading a pending command neither consumes it nor starts its cooldown.
    let before_step = game.snapshot_player(t(1)).unwrap();
    assert_eq!(before_step.recovery_clock_ms(100), 0);
    assert!(game.snapshot_player(T { id: 1, epoch: 2 }).is_err());
    game.step().unwrap();
    assert_eq!(game.impacts().len(), 1);
    let live = game.snapshot_player(t(1)).unwrap();
    assert_eq!(live.recovery_clock_ms(100), 100);
    assert_eq!(live.recovery_clock_ms(200), 200);
    assert_eq!(live.recovery_clock_ms(10_000), live.recovery_clock_ms(20_000));
    let bytes = live.encode_snapshot();
    let restored = |origin| infinite_runtime::OfflinePlayer::decode_snapshot(&bytes, origin).unwrap().encode_snapshot();
    assert_ne!(restored(100), restored(200));
    assert_eq!(restored(10_000), restored(20_000));
    game.revoke(t(1)).unwrap();
    assert_eq!(bytes, game.retire_player(t(1)).unwrap().encode_snapshot());
}
