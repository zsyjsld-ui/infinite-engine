use super::*;
use infinite_core::{AttributeBuff,BuffModifiers,PeriodicEffect,PeriodicKind,PeriodicRefresh,EffectEventKind,EffectEnd,CombatFeedbackKind};
fn periodic(ids:&[EntityId],target:usize,kind:PeriodicKind,amount:u32,delay:u16,interval:u16,pulses:u16)->PeriodicEffect{PeriodicEffect{source:ids[0],target:ids[target],key:20,kind,amount:n(amount),first_delay:delay,interval:NonZeroU16::new(interval).unwrap(),pulses:NonZeroU16::new(pulses).unwrap(),refresh:PeriodicRefresh::Replace}}
fn buff(ids:&[EntityId],duration:u16,kind:AttributeKind,value:i32)->AttributeBuff{let mut modifiers=BuffModifiers::default();modifiers.flat[kind as usize]=value;AttributeBuff{source:ids[0],target:ids[1],key:21,duration:NonZeroU16::new(duration).unwrap(),modifiers}}
#[test]fn expiry_precedes_equal_time_impact_and_updates_live_defense(){
 let(mut b,ids)=setup(100);b.apply_buff(buff(&ids,87,AttributeKind::Defense,1000)).unwrap();b.submit(t(1),1,BattleInput::Attack(ids[1])).unwrap();b.step().unwrap();b.clear_feedback();b.step().unwrap();assert_eq!(b.effect_events()[0].scheduled_at.0,87);assert_eq!(b.impacts()[0].outcome.health.after.current,900);assert_eq!(b.movement().world().combat_attributes(ids[1]).unwrap().defense,0);
}
#[test]fn periodic_death_cancels_both_windups_before_equal_time_attacks(){
 let(mut b,ids)=setup(100);b.apply_periodic(periodic(&ids,1,PeriodicKind::Damage,1000,87,50,1)).unwrap();b.submit(t(1),1,BattleInput::Attack(ids[1])).unwrap();b.submit(t(2),1,BattleInput::Attack(ids[0])).unwrap();b.step().unwrap();b.clear_feedback();b.step().unwrap();assert!(b.impacts().is_empty());assert_eq!(b.view(1).unwrap().phase,infinite_runtime::BattlePhase::TargetLost);assert_eq!(b.view(2).unwrap().phase,infinite_runtime::BattlePhase::Dead);assert!(b.timeline().iter().all(|e|e.tick.0==87));assert!(matches!(b.timeline()[0].kind,CombatFeedbackKind::Hit{damage:1000,remaining:0}));assert_eq!(b.timeline().iter().filter(|e|matches!(e.kind,CombatFeedbackKind::WindupCancelled{..})).count(),2);assert_eq!(b.movement().world().health(ids[0]).unwrap().current,1000);
}
#[test]fn zero_delay_resource_restore_precedes_new_cast_cost(){
 let(mut b,ids)=setup(0);b.apply_periodic(periodic(&ids,0,PeriodicKind::RestoreResource,30,0,50,1)).unwrap();b.submit(t(1),1,BattleInput::Attack(ids[1])).unwrap();b.step().unwrap();assert_eq!(b.view(1).unwrap().windup.unwrap().accepted_ms,0);assert_eq!(b.effect_events()[0].scheduled_at.0,0);assert_eq!(b.movement().world().resource(ids[0]).unwrap().current,0);
}
#[test]fn same_time_effects_keep_acceptance_order_and_do_not_resurrect(){
 for damage_first in [true,false]{let(mut b,ids)=setup(100);let damage=periodic(&ids,1,PeriodicKind::Damage,1000,37,50,1);let heal=PeriodicEffect{key:22,..periodic(&ids,1,PeriodicKind::Heal,1000,37,50,1)};for effect in if damage_first{[damage,heal]}else{[heal,damage]}{b.apply_periodic(effect).unwrap();}b.step().unwrap();let events=b.effect_events();assert_eq!(events.len(),2);assert_eq!(events[0].key,if damage_first{20}else{22});assert_eq!(b.movement().world().health(ids[1]).unwrap().current,0);if damage_first{assert!(matches!(events[1].kind,EffectEventKind::Ended(EffectEnd::TargetDepleted)));}}
}
#[test]fn cancellation_removes_buff_once_and_never_expires_again(){
 let(mut b,ids)=setup(100);let application=b.apply_buff(buff(&ids,37,AttributeKind::Defense,1000)).unwrap();b.resolve_attributes();assert_eq!(b.movement().world().combat_attributes(ids[1]).unwrap().defense,1000);b.cancel_effect(application.id).unwrap();assert_eq!(b.movement().world().combat_attributes(ids[1]).unwrap().defense,0);assert!(b.cancel_effect(application.id).is_err());b.step().unwrap();assert_eq!(b.effect_events().len(),1);assert_eq!(b.effect_events()[0].ended,Some(EffectEnd::Manual));
}
#[test]fn periodic_kill_stops_motion_at_exact_37ms_and_never_moves_remaining_interval(){
 let(mut b,ids)=setup(100);let before=b.movement().view(2).unwrap().position;b.submit(t(2),1,BattleInput::Move(infinite_runtime::Input::Direction{x:32767,y:0})).unwrap();b.apply_periodic(periodic(&ids,1,PeriodicKind::Damage,1000,37,50,1)).unwrap();b.step().unwrap();assert_eq!(b.movement().view(2).unwrap().position.x,before.x+118);b.clear_feedback();b.step().unwrap();assert_eq!(b.movement().view(2).unwrap().position.x,before.x+118);
}
#[test]fn repeats_preserve_subtick_timestamps_without_extra_world_steps(){
 let(mut b,ids)=setup(100);b.apply_periodic(periodic(&ids,1,PeriodicKind::Damage,7,7,13,4)).unwrap();b.step().unwrap();assert_eq!(b.effect_events().iter().map(|e|e.scheduled_at.0).collect::<Vec<_>>(),vec![7,20,33,46]);assert_eq!(b.movement().tick().0,1);assert_eq!(b.movement().world().health(ids[1]).unwrap().current,972);
}
#[test]fn work_overflow_rejects_before_world_cost_or_health_mutation(){
 let(mut b,ids)=setup(100);for target in 0..2{for key in 0..64{b.apply_periodic(PeriodicEffect{key,..periodic(&ids,target,PeriodicKind::Heal,1,0,1,100)}).unwrap();}}b.submit(t(1),1,BattleInput::Attack(ids[1])).unwrap();assert!(b.step().is_err());assert_eq!(b.movement().tick().0,0);assert_eq!(b.movement().world().resource(ids[0]).unwrap().current,100);assert!(b.effect_events().is_empty());assert!(b.view(1).unwrap().windup.is_none());
}
#[test]fn expiry_clamps_maximum_before_later_same_time_heal(){
 let(mut b,ids)=setup(100);b.apply_buff(buff(&ids,37,AttributeKind::MaximumHealth,1000)).unwrap();b.apply_periodic(periodic(&ids,1,PeriodicKind::Heal,1000,37,50,1)).unwrap();b.step().unwrap();assert_eq!(b.movement().world().health(ids[1]).unwrap().current,1000);assert!(matches!(b.effect_events()[1].kind,EffectEventKind::Health{outcome,..} if outcome.after.maximum.get()==1000));
}
#[test]fn dense_batch_keeps_expiry_damage_heal_and_attack_order(){
 let(mut b,ids)=setup(100);let mut attack=skill();attack.profile.windup_ms=37;b.bind_skill(t(1),attack).unwrap();b.apply_buff(buff(&ids,37,AttributeKind::MaximumHealth,1000)).unwrap();b.apply_periodic(periodic(&ids,1,PeriodicKind::Damage,1000,37,50,1)).unwrap();b.apply_periodic(PeriodicEffect{key:22,..periodic(&ids,1,PeriodicKind::Heal,1000,37,50,1)}).unwrap();for target in 0..2{for key in 100..if target==0{164}else{161}{b.apply_periodic(PeriodicEffect{key,..periodic(&ids,target,PeriodicKind::Heal,1,37,50,1)}).unwrap();}}
 assert_eq!(b.movement().world().active_effects(),128);b.submit(t(1),1,BattleInput::Attack(ids[1])).unwrap();b.step().unwrap();assert_eq!(b.effect_events().len(),128);assert_eq!(b.effect_events()[0].ended,Some(EffectEnd::Expired));assert!(matches!(b.effect_events()[1].kind,EffectEventKind::Health{outcome,..} if outcome.before.maximum.get()==1000&&outcome.after.current==0));assert_eq!(b.effect_events()[2].ended,Some(EffectEnd::TargetDepleted));assert!(b.impacts().is_empty());assert_eq!(b.view(1).unwrap().phase,infinite_runtime::BattlePhase::TargetLost);
}
