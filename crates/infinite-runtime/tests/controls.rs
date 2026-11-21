use infinite_core::*;use infinite_runtime::*;use std::num::NonZeroU32;
#[test]fn dead_commands_are_retired_and_never_replay_after_revive(){
 for input_kind in 0..4{
  let(mut b,ids)=setup(TargetedAttack{windup_ms:0,damage:n(100),..profile()});
  b.submit(token(1),1,BattleInput::Attack(ids[1])).unwrap();b.step().unwrap();b.submit(token(1),2,BattleInput::CancelAttack).unwrap();b.clear_feedback();
  assert_eq!(b.movement().world().health(ids[1]).unwrap().current,0);
  let input=match input_kind{0=>BattleInput::Move(Input::Direction{x:32767,y:0}),1=>BattleInput::Move(Input::RouteGoal(GridPosition{x:2000,y:1000})),2=>BattleInput::Attack(ids[0]),_=>BattleInput::Skill(1)};
  assert!(b.submit(token(2),1,input).is_err());assert_eq!((b.view(2).unwrap().received_sequence,b.view(2).unwrap().retired_sequence),(1,1));
  b.revive(token(2),n(100)).unwrap();assert!(b.submit(token(2),1,input).is_err());assert!(matches!(b.submit(token(2),1,BattleInput::CancelAttack),Err(BattleError::Sequence)));
  b.step().unwrap();assert_eq!(b.movement().view(2).unwrap().position.x,1100);assert!(b.view(2).unwrap().target.is_none());b.clear_feedback();
  b.submit(token(2),2,BattleInput::Move(Input::Direction{x:32767,y:0})).unwrap();b.step().unwrap();assert_eq!(b.movement().view(2).unwrap().position.x,1260);
 }
}
#[test]fn denied_movement_is_retired_and_cannot_be_replayed_after_expiry(){
 let(mut b,ids)=setup(profile());let input=BattleInput::Move(Input::Direction{x:32767,y:0});b.apply_control(ids[1],token(1),control(ControlKind::Stun,50,0),ControlInterruption::Pending).unwrap();
 assert!(matches!(b.submit(ControlToken{epoch:2,..token(1)},1,input),Err(BattleError::Identity)));assert_eq!(b.view(1).unwrap().received_sequence,0);
 assert!(matches!(b.submit(token(1),1,input),Err(BattleError::Controlled)));assert_eq!((b.view(1).unwrap().received_sequence,b.view(1).unwrap().retired_sequence),(1,1));
 b.step().unwrap();assert!(matches!(b.submit(token(1),1,input),Err(BattleError::Controlled)));assert!(matches!(b.submit(token(1),1,BattleInput::Attack(ids[1])),Err(BattleError::Sequence)));b.clear_feedback();b.step().unwrap();assert_eq!(b.movement().view(1).unwrap().position.x,1000);
 b.submit(token(1),2,input).unwrap();b.step().unwrap();assert_eq!(b.movement().view(1).unwrap().position.x,1160);
 b.renew(ControlToken{epoch:2,..token(1)}).unwrap();assert_eq!(b.view(1).unwrap().received_sequence,0);assert!(b.submit(ControlToken{epoch:2,..token(1)},1,input).is_ok());
}
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}fn token(id:u64)->ControlToken{ControlToken{id,epoch:1}}
fn profile()->TargetedAttack{TargetedAttack{skill:1,timing_ms:CadenceTiming{cooldown:1000,recovery:None},windup_ms:137,range:256,damage:n(10),require_sight:false}}
fn setup(p:TargetedAttack)->(BattleRuntime,[EntityId;2]){let r=MovementRuntime::new(CollisionMap::new(GridPosition::default(),n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();let mut b=BattleRuntime::new(r,2,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:2,..ChasePolicy::default()}).unwrap();let mut ids=vec![];for id in 1..=2{ids.push(b.attach(token(id),GridPosition{x:1000+(id as i32-1)*100,y:1000},3200,100,n(100),p).unwrap());}(b,[ids[0],ids[1]])}
fn control(kind:ControlKind,ms:u32,bps:u16)->ControlSpec{ControlSpec{kind,duration_ms:n(ms),move_bps:bps}}

#[test]fn reliable_control_refresh_uses_merged_strength_and_manual_end_keeps_identity(){
 let(mut b,ids)=setup(profile());b.configure_effect_work_limit(n(4096)).unwrap();
 let first=b.apply_control(ids[1],token(1),control(ControlKind::Slow,75,2500),ControlInterruption::Pending).unwrap();
 let refreshed=b.apply_control(ids[0],token(1),control(ControlKind::Slow,100,7500),ControlInterruption::Pending).unwrap();assert_eq!(first.id,refreshed.id);
 assert!(matches!(b.timeline()[1].kind,CombatFeedbackKind::ControlApplied{effect,kind:ControlKind::Slow,move_bps:2500,expires_at:Tick(100)}if effect==first.id));assert_eq!(b.timeline()[1].attacker,ids[0]);
 b.cancel_effect(first.id).unwrap();assert!(matches!(b.timeline()[2].kind,CombatFeedbackKind::ControlEnded{effect,kind:ControlKind::Slow,reason:EffectEnd::Manual}if effect==first.id));assert_eq!(b.movement().view(1).unwrap().speed,3200);
 let len=b.timeline().len();assert!(b.cancel_effect(first.id).is_err());assert_eq!(b.timeline().len(),len);
}

#[test]fn direct_control_output_pressure_is_atomic_and_preserves_accepted_work(){
 let(mut b,ids)=setup(profile());b.configure_effect_work_limit(n(4096)).unwrap();b.submit(token(1),1,BattleInput::Attack(ids[1])).unwrap();b.step().unwrap();b.clear_feedback();
 let first=b.apply_control(ids[0],token(2),control(ControlKind::Slow,1000,5000),ControlInterruption::Pending).unwrap();
 let mut rejected=false;for i in 0..100{let before=b.movement().world().effect_state(first.id).unwrap();let len=b.timeline().len();match b.apply_control(ids[0],token(2),control(ControlKind::Slow,1001+i,4000),ControlInterruption::Pending){Ok(_)=>{},Err(BattleError::TimelineFull)=>{assert_eq!(b.movement().world().effect_state(first.id).unwrap(),before);assert_eq!(b.timeline().len(),len);rejected=true;break;},Err(e)=>panic!("unexpected {e:?}")}}
 assert!(rejected);b.step().unwrap();b.clear_feedback();b.step().unwrap();assert!(b.timeline().iter().any(|e|matches!(e.kind,CombatFeedbackKind::Hit{remaining:90,..})));assert!(b.timeline().len()<=b.feedback_capacity());
}

#[test]fn manual_control_cancel_reserves_output_before_removing_state(){
 let(mut b,ids)=setup(profile());b.configure_effect_work_limit(n(4096)).unwrap();
 let slow=b.apply_control(ids[0],token(2),control(ControlKind::Slow,1000,5000),ControlInterruption::Pending).unwrap();let hard=b.apply_control(ids[0],token(2),control(ControlKind::Stun,1000,0),ControlInterruption::Pending).unwrap();
 for _ in 0..100{if matches!(b.apply_control(ids[0],token(2),control(ControlKind::Slow,1000,5000),ControlInterruption::Pending),Err(BattleError::TimelineFull)){break;}}
 b.cancel_effect(slow.id).unwrap();let before=b.movement().world().effect_state(hard.id).unwrap();let len=b.timeline().len();assert!(matches!(b.cancel_effect(hard.id),Err(BattleError::TimelineFull)));assert_eq!(b.movement().world().effect_state(hard.id).unwrap(),before);assert_eq!(b.timeline().len(),len);assert_eq!(b.movement().view(2).unwrap().speed,0);
 b.clear_feedback();b.cancel_effect(hard.id).unwrap();assert_eq!(b.movement().view(2).unwrap().speed,3200);
}

#[test]fn short_controls_expire_in_order_and_death_has_no_late_control_end(){
 let(mut b,ids)=setup(TargetedAttack{windup_ms:17,damage:n(100),..profile()});b.configure_effect_work_limit(n(4096)).unwrap();
 let slow=b.apply_control(ids[0],token(2),control(ControlKind::Slow,10,5000),ControlInterruption::Pending).unwrap();
 let hard=b.apply_control(ids[0],token(2),control(ControlKind::Stun,1000,0),ControlInterruption::Pending).unwrap();b.submit(token(1),1,BattleInput::Attack(ids[1])).unwrap();b.step().unwrap();
 let end=b.timeline().iter().position(|e|matches!(e.kind,CombatFeedbackKind::ControlEnded{effect,..}if effect==slow.id)).unwrap();let death=b.timeline().iter().position(|e|matches!(e.kind,CombatFeedbackKind::Hit{remaining:0,..})).unwrap();assert!(end<death);assert_eq!(b.timeline()[end].tick,Tick(10));assert_eq!(b.timeline()[death].tick,Tick(17));assert!(b.movement().world().effect_state(hard.id).is_err());
 b.revive(token(2),n(100)).unwrap();for _ in 0..21{b.clear_feedback();b.step().unwrap();assert!(!b.timeline().iter().any(|e|matches!(e.kind,CombatFeedbackKind::ControlEnded{effect,..}if effect==hard.id)));}
}
#[test]fn slow_expiration_splits_integer_motion_at_its_exact_millisecond(){let(mut b,ids)=setup(profile());b.apply_control(ids[1],token(1),control(ControlKind::Slow,25,5000),ControlInterruption::Pending).unwrap();b.submit(token(1),1,BattleInput::Move(Input::Direction{x:32767,y:0})).unwrap();b.step().unwrap();assert_eq!(b.movement().view(1).unwrap().position.x,1120);assert_eq!(b.movement().view(1).unwrap().speed,3200);assert_eq!(b.effect_events()[0].scheduled_at,Tick(25));}
#[test]fn hard_control_cancels_windup_and_pending_input_without_refunding_cooldown(){let(mut b,ids)=setup(profile());b.submit(token(1),1,BattleInput::Attack(ids[1])).unwrap();b.step().unwrap();b.clear_feedback();b.apply_control(ids[1],token(1),control(ControlKind::Stun,125,0),ControlInterruption::Pending).unwrap();assert!(b.view(1).unwrap().windup.is_none());assert!(matches!(b.timeline()[0].kind,CombatFeedbackKind::WindupCancelled{..}));assert!(matches!(b.submit(token(1),2,BattleInput::Attack(ids[1])),Err(BattleError::Controlled)));assert!(matches!(b.submit(token(1),3,BattleInput::Move(Input::Direction{x:32767,y:0})),Err(BattleError::Controlled)));for _ in 0..3{b.clear_feedback();b.step().unwrap();assert!(b.impacts().is_empty());}b.submit(token(1),4,BattleInput::Attack(ids[1])).unwrap();b.clear_feedback();b.step().unwrap();assert!(b.view(1).unwrap().windup.is_none());assert_eq!(b.movement().world().health(ids[1]).unwrap().current,100);}
#[test]fn queued_movement_cannot_resume_after_control_expires(){let(mut b,ids)=setup(profile());b.submit(token(1),1,BattleInput::Move(Input::RouteGoal(GridPosition{x:2000,y:1000}))).unwrap();b.apply_control(ids[1],token(1),control(ControlKind::Freeze,75,0),ControlInterruption::Pending).unwrap();for _ in 0..3{b.step().unwrap();b.clear_feedback();}assert_eq!(b.movement().view(1).unwrap().position.x,1000);assert_eq!(b.movement().view(1).unwrap().speed,3200);b.submit(token(1),2,BattleInput::Move(Input::Direction{x:32767,y:0})).unwrap();b.step().unwrap();assert_eq!(b.movement().view(1).unwrap().position.x,1160);}
#[test]fn controlled_monster_keeps_threat_and_resumes_only_after_expiry(){let(mut b,ids)=setup(profile());b.enable_autonomy(AutonomyConfig::default()).unwrap();b.register_monster(token(2),AiSenses{aggro_radius:300,leash_radius:900,bonus_radius:300,attack_range:256,attack_break_range:280}).unwrap();b.set_perception_target(token(1),true).unwrap();b.apply_control(ids[0],token(2),control(ControlKind::Paralysis,125,0),ControlInterruption::Pending).unwrap();for _ in 0..3{b.step().unwrap();assert!(b.view(2).unwrap().windup.is_none());b.clear_feedback();}b.step().unwrap();assert_eq!(b.view(2).unwrap().target,Some(ids[0]));assert!(b.view(2).unwrap().windup.is_some());}
#[test]fn lethal_hit_clears_control_so_revived_actor_can_move(){let(mut b,ids)=setup(TargetedAttack{windup_ms:0,damage:n(100),..profile()});b.apply_control(ids[0],token(2),control(ControlKind::Stun,1000,0),ControlInterruption::Pending).unwrap();b.submit(token(1),1,BattleInput::Attack(ids[1])).unwrap();b.step().unwrap();assert_eq!(b.movement().world().health(ids[1]).unwrap().current,0);b.revive(token(2),n(100)).unwrap();b.submit(token(2),1,BattleInput::Move(Input::Direction{x:32767,y:0})).unwrap();b.clear_feedback();b.step().unwrap();assert_eq!(b.movement().view(2).unwrap().position.x,1260);}
