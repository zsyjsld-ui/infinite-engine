use infinite_core::*;use std::{cell::Cell,num::NonZeroU32};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn actor(w:&mut World,hp:u32)->EntityId{let e=w.spawn(GridPosition::default()).unwrap();w.configure_health(e,hp,n(100)).unwrap();e}
#[test]fn lethal_reflector_is_allowed_and_both_deaths_follow_both_hits(){
 let mut w=World::default();let a=actor(&mut w,20);let b=actor(&mut w,30);let calls=Cell::new(0);
 let result=w.apply_damage_exchange(a,b,n(99),|world,hit|{calls.set(calls.get()+1);assert_eq!(world.health(b).unwrap().current,0);assert_eq!(hit.health.before.current-hit.health.after.current,30);30}).unwrap();
 assert_eq!(calls.get(),1);assert_eq!(w.health(a).unwrap().current,0);let mut events=vec![];result.visit(|e|events.push(e));assert_eq!(events.len(),4);
 assert!(matches!(events[0],DamageExchangeEvent::Damage{source,target,reflected:false,..} if source==a&&target==b));assert!(matches!(events[1],DamageExchangeEvent::Damage{source,target,reflected:true,..} if source==b&&target==a));
 assert_eq!(events[2],DamageExchangeEvent::Depleted{entity:b,source:a});assert_eq!(events[3],DamageExchangeEvent::Depleted{entity:a,source:b});
}
#[test]fn reflect_uses_actual_hp_loss_and_normal_target_shield_on_each_leg(){
 let mut w=World::default();let a=actor(&mut w,100);let b=actor(&mut w,100);
 w.grant_shield(ShieldSpec{source:b,target:b,duration:None,profile:ShieldProfile::Absorb{capacity:n(7)}}).unwrap();w.grant_shield(ShieldSpec{source:a,target:a,duration:None,profile:ShieldProfile::Absorb{capacity:n(20)}}).unwrap();
 let result=w.apply_damage_exchange(a,b,n(17),|_,h|h.health.before.current-h.health.after.current).unwrap();assert_eq!(result.primary.absorbed,7);assert_eq!(result.reflected.unwrap().absorbed,10);assert_eq!(w.health(a).unwrap().current,100);assert_eq!(w.health(b).unwrap().current,90);
 let mut count=0;result.visit(|_|count+=1);assert_eq!(count,2);
}
#[test]fn invalid_identity_or_dead_target_never_partially_consumes_shield(){
 let mut w=World::default();let a=actor(&mut w,100);let b=actor(&mut w,100);w.grant_shield(ShieldSpec{source:b,target:b,duration:None,profile:ShieldProfile::Absorb{capacity:n(50)}}).unwrap();let shield=w.shield(b).unwrap();
 let stale=EntityId{generation:a.generation+1,..a};assert!(matches!(w.apply_damage_exchange(stale,b,n(20),|_,_|panic!()),Err(DamageExchangeError::Source(HealthError::InvalidEntity))));assert_eq!(w.shield(b).unwrap(),shield);assert_eq!(w.health(b).unwrap().current,100);
 assert_eq!(w.apply_damage_exchange(a,a,n(20),|_,_|panic!()),Err(DamageExchangeError::SelfTarget));w.apply_damage(b,1000).unwrap();assert!(matches!(w.apply_damage_exchange(a,b,n(20),|_,_|panic!()),Err(DamageExchangeError::Target(HealthError::Depleted))));assert_eq!(w.health(a).unwrap().current,100);
}
#[test]fn committed_dead_source_can_damage_but_cannot_be_killed_or_reflected_again(){
 let mut w=World::default();let a=actor(&mut w,0);let b=actor(&mut w,20);let result=w.apply_damage_exchange(a,b,n(5),|_,_|panic!("no reflection onto a dead source")).unwrap();assert!(result.reflected.is_none());let mut events=vec![];result.visit(|e|events.push(e));assert_eq!(events.len(),1);assert_eq!(w.health(b).unwrap().current,15);
}
