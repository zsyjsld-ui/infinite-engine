use std::num::{NonZeroU16,NonZeroU32};
use infinite_core::{ArmorCurve,AttributeModifiers,AttributeKind,CadenceGrace,CadenceTiming,CollisionMap,CombatAttributes,EntityId,GridPosition as P,ResourceError};
use infinite_runtime::{AttackActions,AttackActionError,AttackAdmission,AttackSkill,BattleRuntime,BattleInput,ChasePolicy,Config,ControlToken as T,MovementRuntime,PhysicalSkill,TargetedAttack,ImpactLog};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn t(id:u64)->T{T{id,epoch:1}}
fn stats(attack:u32,defense:u32)->CombatAttributes{CombatAttributes{attack,defense,break_power:0,maximum_health:n(1000),maximum_resource:100,level:NonZeroU16::new(10).unwrap()}}
fn skill()->AttackSkill{AttackSkill{profile:TargetedAttack{skill:7,timing_ms:CadenceTiming{cooldown:200,recovery:None},windup_ms:87,range:500,damage:n(1),require_sight:false},area:None,resource_cost:30,physical:Some(PhysicalSkill{multiplier_bps:10000,flat_damage:0,ignore_defense_bps:0,armor:ArmorCurve{base:n(50),per_level:2,armor_rate_bps:600}})}}
fn setup(resource:u32)->(BattleRuntime,Vec<EntityId>){
 let r=MovementRuntime::new(CollisionMap::new(P{x:0,y:0},n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();let mut b=BattleRuntime::new(r,2,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:2,..ChasePolicy::default()}).unwrap();let mut ids=Vec::new();
 for id in 1..=2{ids.push(b.attach(t(id),P{x:1000+id as i32*100,y:1024},3200,1000,n(1000),skill().profile).unwrap());b.configure_attributes(t(id),stats(100,0)).unwrap();}b.resolve_attributes();b.configure_resource(t(1),resource,100).unwrap();b.bind_skill(t(1),skill()).unwrap();(b,ids)
}
#[test]fn attacker_snapshot_and_live_defender_use_dirty_only_attributes(){
 let(mut b,ids)=setup(100);b.submit(t(1),1,BattleInput::Attack(ids[1])).unwrap();b.step().unwrap();assert_eq!(b.movement().world().resource(ids[0]).unwrap().current,70);b.clear_feedback();
 b.set_base_attributes(t(1),stats(150,0)).unwrap();b.set_base_attributes(t(1),stats(200,0)).unwrap();b.set_base_attributes(t(2),stats(100,1000)).unwrap();assert_eq!(b.resolve_attributes().recomputed,2);assert_eq!(b.resolve_attributes().recomputed,0);
 b.step().unwrap();assert_eq!(b.impacts()[0].offset_micros,37000);assert_eq!(b.impacts()[0].outcome.health.after.current,946,"100 cast snapshot versus current 1000 defense at level10 =54");assert_eq!(b.movement().world().resource(ids[0]).unwrap().current,70);
}
#[test]fn duplicate_cancel_and_reconnect_cannot_refund_cost_or_cooldown(){
 let(mut b,ids)=setup(100);let input=BattleInput::Attack(ids[1]);b.submit(t(1),1,input).unwrap();b.step().unwrap();assert!(b.submit(t(1),1,input).unwrap().duplicate);b.submit(t(1),2,BattleInput::CancelAttack).unwrap();let fresh=T{id:1,epoch:2};b.renew(fresh).unwrap();b.submit(fresh,1,input).unwrap();b.clear_feedback();b.step().unwrap();assert!(b.impacts().is_empty());assert_eq!(b.movement().world().resource(ids[0]).unwrap().current,70);
 for _ in 0..2{b.clear_feedback();b.step().unwrap();assert!(b.impacts().is_empty());}b.clear_feedback();b.step().unwrap();assert_eq!(b.movement().world().resource(ids[0]).unwrap().current,40);assert_eq!(b.view(1).unwrap().windup.unwrap().accepted_ms,200);
}
#[test]fn insufficient_resource_does_not_start_a_cooldown(){
 let(mut b,ids)=setup(20);b.submit(t(1),1,BattleInput::Attack(ids[1])).unwrap();b.step().unwrap();assert!(b.view(1).unwrap().windup.is_none());assert_eq!(b.movement().world().resource(ids[0]).unwrap().current,20);b.restore_resource(t(1),10).unwrap();b.clear_feedback();b.step().unwrap();assert_eq!(b.view(1).unwrap().windup.unwrap().accepted_ms,50);assert_eq!(b.movement().world().resource(ids[0]).unwrap().current,0);
}
#[test]fn modifier_updates_clamp_maxima_without_healing(){
 let(mut b,ids)=setup(80);let mut modifiers=AttributeModifiers::default();modifiers.set(AttributeKind::MaximumHealth,-900,0);modifiers.set(AttributeKind::MaximumResource,-70,0);b.set_attribute_modifiers(t(1),modifiers).unwrap();let report=b.resolve_attributes();assert_eq!(report.recomputed,1);assert_eq!(b.movement().world().health(ids[0]).unwrap().current,100);assert_eq!(b.movement().world().resource(ids[0]).unwrap().current,30);b.set_attribute_modifiers(t(1),AttributeModifiers::default()).unwrap();b.resolve_attributes();assert_eq!(b.movement().world().health(ids[0]).unwrap().current,100);assert_eq!(b.movement().world().resource(ids[0]).unwrap().current,30);
}
#[test]fn fixed_zero_cost_skills_replay_without_attribute_or_resource_components(){
 let map=CollisionMap::new(P{x:0,y:0},n(64),n(64),n(256)).unwrap();let mut r=MovementRuntime::new(map,Config::default()).unwrap();for id in 1..=2{r.attach(t(id),P{x:1000+id as i32*100,y:1024},0).unwrap();r.configure_health(t(id),1000,n(1000)).unwrap();}
 // Fixed-damage zero-cost API remains usable without attribute/resource columns.
 let mut a=AttackActions::new(2,CadenceGrace{maximum:0,divisor:n(10)}).unwrap();a.bind(&r,t(1)).unwrap();let target=r.view(2).unwrap().entity;let fixed=AttackSkill{physical:None,resource_cost:0,..skill()};assert!(matches!(a.submit_skill(&mut r,t(1),1,target,fixed),Ok(AttackAdmission::Accepted(_))));a.cancel(t(1)).unwrap();assert!(matches!(a.submit_skill(&mut r,t(1),1,target,fixed),Ok(AttackAdmission::Duplicate(_))));let costly=AttackSkill{resource_cost:30,..fixed};assert!(matches!(a.submit_skill(&mut r,t(1),2,target,costly),Err(AttackActionError::Resource(ResourceError::Unconfigured))));let mut log=ImpactLog::new(2).unwrap();a.step(&mut r,&mut log).unwrap();assert!(log.events().is_empty());
}

#[path="abilities/effects.rs"] mod effects;

#[test]fn area_skill_resolves_each_defender_before_count_scaling(){
 let r=MovementRuntime::new(CollisionMap::new(P{x:0,y:0},n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();let mut b=BattleRuntime::with_hit_capacity(r,3,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:3,..ChasePolicy::default()},6).unwrap();let mut ids=Vec::new();
 for id in 1..=3{let entity=b.attach(t(id),P{x:1000+id as i32*100,y:1024},0,1000,n(1000),skill().profile).unwrap();ids.push(entity);b.configure_attributes(t(id),stats(100,if id==3{1000}else{0})).unwrap();if id>1{b.set_area_target(entity,1,id).unwrap();}}
 b.resolve_attributes();b.configure_resource(t(1),100,100).unwrap();let area=infinite_runtime::AreaRule{shape:infinite_runtime::AreaShape::Circle,target_mask:1,scale_per_mille:[1000,750,500,250],overlap_direction:P{x:1,y:0}};b.bind_skill(t(1),AttackSkill{area:Some(area),..skill()}).unwrap();b.submit(t(1),1,BattleInput::Attack(ids[1])).unwrap();b.step().unwrap();b.clear_feedback();b.step().unwrap();assert_eq!(b.impacts().len(),2);assert_eq!(b.movement().world().health(ids[1]).unwrap().current,925);assert_eq!(b.movement().world().health(ids[2]).unwrap().current,959);assert_eq!(b.movement().world().resource(ids[0]).unwrap().current,70);
}
