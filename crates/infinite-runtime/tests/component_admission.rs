use infinite_core::*;
use infinite_runtime::*;
use std::num::{NonZeroU16,NonZeroU32};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn token()->ControlToken{ControlToken{id:1,epoch:1}}
fn profile(skill:u16)->TargetedAttack{TargetedAttack{skill,timing_ms:CadenceTiming{cooldown:1000,recovery:None},windup_ms:37,range:1000,damage:n(1),require_sight:false}}
fn setup()->(BattleRuntime,EntityId){
 let m=MovementRuntime::new(CollisionMap::new(GridPosition::default(),n(32),n(32),n(256)).unwrap(),Config::default()).unwrap();
 let mut b=BattleRuntime::new(m,2,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:2,..ChasePolicy::default()}).unwrap();
 let e=b.attach(token(),GridPosition{x:1000,y:1000},0,100,n(100),profile(1)).unwrap();(b,e)
}
fn full_combat_layout(b:&mut BattleRuntime,e:EntityId){
 b.configure_attributes(token(),CombatAttributes{attack:10,defense:0,break_power:0,maximum_health:n(100),maximum_resource:100,level:NonZeroU16::new(1).unwrap()}).unwrap();
 b.resolve_attributes();b.configure_resource(token(),100,100).unwrap();
 b.enable_components(token(),ComponentScope::Nearby).unwrap();b.set_player_presence(token(),true).unwrap();
 b.grant_shield(token(),ShieldProfile::Absorb{capacity:n(10)},None).unwrap();
 for skill in 0..32{b.grant_skill(token(),BattleSkill::Attack(AttackSkill{profile:profile(skill),area:None,resource_cost:0,physical:None})).unwrap();}
 for key in 0..64{b.apply_periodic(PeriodicEffect{source:e,target:e,key,kind:PeriodicKind::Heal,amount:n(1),first_delay:1000,interval:NonZeroU16::new(1000).unwrap(),pulses:NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap();}
}
#[test]
fn admitted_combat_layout_can_publish_after_application_projections(){
 let(mut b,e)=setup();b.configure_effect_work_limit(n(128)).unwrap();
 let fields=ComponentFields::from_words(&[1]).unwrap();
 assert_eq!(BattleRuntime::APPLICATION_PROJECTION_LIMIT,28);
 for instance in 0..28{b.set_application_projection(e,instance,fields).unwrap();}
 assert!(matches!(b.set_application_projection(e,28,fields),Err(BattleError::Component(ComponentError::EntityLimit))));
 full_combat_layout(&mut b,e);
 b.publish_components().unwrap();
 assert_eq!(b.movement().world().components(e).unwrap().len(),128);
 let replacement=ComponentFields::from_words(&[2]).unwrap();assert!(b.set_application_projection(e,0,replacement).unwrap());
 let mut frame=ComponentFrame::new(n(256));frame.capture(b.movement().world()).unwrap();
 let view=ViewRect{min:GridPosition::default(),max:GridPosition{x:4096,y:4096}};
 assert_eq!(ComponentSelector::new(Some(e)).select(&frame,view).unwrap().len(),128);
 assert_eq!(ComponentSelector::new(None).select(&frame,view).unwrap().len(),66);
 for _ in 0..20{b.clear_feedback();b.step().unwrap();b.publish_components().unwrap();}
 assert_eq!(b.movement().world().components(e).unwrap().len(),64);
 assert!(matches!(b.set_application_projection(e,28,fields),Err(BattleError::Component(ComponentError::EntityLimit))),"expired effects keep capacity for future accepted effects");
}
#[test]
fn incompatible_initial_projection_layout_rejects_before_budget_mutation(){
 let(mut b,e)=setup();let fields=ComponentFields::from_words(&[1]).unwrap();
 for instance in 0..29{b.set_application_projection(e,instance,fields).unwrap();}
 let before=b.movement().world().components(e).unwrap().to_vec();
 assert!(matches!(b.configure_effect_work_limit(n(128)),Err(BattleError::Component(ComponentError::EntityLimit))));
 assert!(b.movement().world().effect_work_reservation().is_none());
 assert_eq!(b.movement().world().components(e).unwrap(),before);
}
#[test]
fn host_sized_dense_view_encodes_full_layout_without_disclosing_other_owners(){
 let m=MovementRuntime::new(CollisionMap::new(GridPosition::default(),n(32),n(32),n(256)).unwrap(),Config{max_controllers:288,commands_per_tick:256,..Config::default()}).unwrap();
 let mut b=BattleRuntime::with_hit_capacity(m,288,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:8,..ChasePolicy::default()},4096).unwrap();b.configure_effect_work_limit(n(4096)).unwrap();
 let mut entities=vec![];
 for id in 1..=288{
  let token=ControlToken{id,epoch:1};let e=b.attach(token,GridPosition{x:1000+id as i32,y:1000},0,100,n(100),profile(1)).unwrap();entities.push(e);
  b.enable_components(token,ComponentScope::Nearby).unwrap();b.set_player_presence(token,true).unwrap();
  b.configure_attributes(token,CombatAttributes{attack:1,defense:0,break_power:0,maximum_health:n(100),maximum_resource:100,level:NonZeroU16::new(1).unwrap()}).unwrap();
  b.grant_shield(token,ShieldProfile::Absorb{capacity:n(10)},None).unwrap();
  for skill in 0..32{b.grant_skill(token,BattleSkill::Attack(AttackSkill{profile:profile(skill),area:None,resource_cost:0,physical:None})).unwrap();}
  for instance in 0..28{b.set_application_projection(e,instance,ComponentFields::from_words(&[id as u32]).unwrap()).unwrap();}
  if id<=64{for key in 0..64{b.apply_periodic(PeriodicEffect{source:e,target:e,key,kind:PeriodicKind::Heal,amount:n(1),first_delay:1000,interval:NonZeroU16::new(1000).unwrap(),pulses:NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap();}}
 }
 b.resolve_attributes();for id in 1..=288{b.configure_resource(ControlToken{id,epoch:1},100,100).unwrap();}b.publish_components().unwrap();assert_eq!(b.movement().world().component_count(),22528);
 let mut frame=ComponentFrame::new(n(256));frame.capture(b.movement().world()).unwrap();
 let view=ViewRect{min:GridPosition::default(),max:GridPosition{x:4096,y:4096}};
 let mut sender=ComponentSender::new_with_definitions(1,Some(entities[0]));let mut replica=ComponentReplica::new_with_definitions(1);
 let packet=sender.prepare(&frame,view).unwrap().unwrap().to_vec();let ack=replica.apply(&packet).unwrap().acknowledgement();assert_eq!(replica.states().len(),4734);
 for state in replica.states(){if state.record.scope==ComponentScope::Owner{assert_eq!(state.entity,entities[0]);}}
 assert!(replica.apply(&packet).unwrap().duplicate);sender.acknowledge_packet(&ack).unwrap();
 for _ in 0..20{b.clear_feedback();b.step().unwrap();}
 assert_eq!(b.effect_events().len(),4096);b.publish_components().unwrap();frame.capture(b.movement().world()).unwrap();
 replica.apply(sender.prepare(&frame,view).unwrap().unwrap()).unwrap();assert_eq!(replica.states().len(),638);
 assert!(!replica.states().iter().any(|s|s.record.key.kind==ComponentKind::Effect));
}
