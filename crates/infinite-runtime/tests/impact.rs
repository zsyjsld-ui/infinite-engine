use std::num::NonZeroU32;
use infinite_core::{CollisionMap,GridPosition as P,EntityId,HealthError};
use infinite_runtime::{Config,ControlToken as T,MovementRuntime,Input,Phase,Impact,ImpactError,ImpactLog,RuntimeError};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn token(id:u64)->T{T{id,epoch:1}}
fn runtime()->MovementRuntime{MovementRuntime::new(CollisionMap::new(P{x:0,y:0},n(64),n(64),n(256)).unwrap(),Config::default()).unwrap()}
fn actor(r:&mut MovementRuntime,id:u64,p:P,hp:u32)->EntityId{let e=r.attach(token(id),p,3200).unwrap();r.configure_health(token(id),hp,n(100)).unwrap();e}
fn hit(target:EntityId,damage:u32)->Impact{Impact{attacker:token(1),target,range:1000,damage:n(damage),require_sight:false}}

#[test]
fn lethal_37ms_hit_stops_remaining_motion_and_dead_input_cannot_restart_it(){
 let mut r=runtime();actor(&mut r,1,P{x:512,y:512},100);let target=actor(&mut r,2,P{x:800,y:512},20);let mut log=ImpactLog::new(4).unwrap();r.submit(token(2),1,Input::Direction{x:32767,y:0}).unwrap();
 r.step_with(|f|{f.advance_to(37_000).unwrap();let event=f.apply_impact(hit(target,25),&mut log).unwrap();assert_eq!(event.offset_micros,37_000);assert_eq!(event.outcome.health.after.current,0);assert!(event.outcome.health.depleted());}).unwrap();
 assert_eq!(r.view(2).unwrap().position,P{x:918,y:512});assert_eq!(r.view(2).unwrap().phase,Phase::Cancelled);assert_eq!(log.events().len(),1);
 assert!(matches!(r.submit(token(2),2,Input::RouteGoal(P{x:2000,y:512})),Err(RuntimeError::Health(HealthError::Depleted))));r.step().unwrap();assert_eq!(r.view(2).unwrap().position,P{x:918,y:512});
}

#[test]
fn range_uses_target_position_at_event_time_and_not_interval_end(){
 let mut r=runtime();actor(&mut r,1,P{x:512,y:512},100);let target=actor(&mut r,2,P{x:800,y:512},100);let mut log=ImpactLog::new(4).unwrap();r.submit(token(2),1,Input::Direction{x:32767,y:0}).unwrap();let request=Impact{range:350,..hit(target,10)};
 r.step_with(|f|{f.advance_to(10_000).unwrap();f.apply_impact(request,&mut log).unwrap();f.advance_to(37_000).unwrap();assert!(matches!(f.apply_impact(request,&mut log),Err(ImpactError::OutOfRange)));}).unwrap();
 assert_eq!(r.world().health(target).unwrap().current,90);assert_eq!(r.view(2).unwrap().position,P{x:960,y:512});assert_eq!(log.events().len(),1);
}

#[test]
fn full_event_log_preflights_damage_and_clear_retains_event_sequence(){
 let mut r=runtime();actor(&mut r,1,P{x:512,y:512},100);let target=actor(&mut r,2,P{x:800,y:512},100);let mut log=ImpactLog::new(1).unwrap();r.submit(token(2),1,Input::Direction{x:32767,y:0}).unwrap();
 r.step_with(|f|{f.apply_impact(hit(target,5),&mut log).unwrap();f.advance_to(37_000).unwrap();assert!(matches!(f.apply_impact(hit(target,100),&mut log),Err(ImpactError::Full)));}).unwrap();
 assert_eq!(r.world().health(target).unwrap().current,95);assert_eq!(r.view(2).unwrap().position,P{x:960,y:512});assert_eq!(log.events()[0].sequence,1);
 log.clear();r.step_with(|f|{f.apply_impact(hit(target,5),&mut log).unwrap();}).unwrap();assert_eq!(log.events()[0].sequence,2);assert_eq!(r.world().health(target).unwrap().current,90);
}

#[test]
fn equal_time_lethal_hits_follow_call_order_and_dead_attacker_cannot_reply(){
 let mut r=runtime();let a=actor(&mut r,1,P{x:512,y:512},10);let b=actor(&mut r,2,P{x:600,y:512},10);let mut log=ImpactLog::new(4).unwrap();
 r.step_with(|f|{f.advance_to(31_000).unwrap();f.apply_impact(hit(b,10),&mut log).unwrap();assert!(matches!(f.apply_impact(Impact{attacker:token(2),target:a,..hit(b,10)},&mut log),Err(ImpactError::AttackerUnavailable)));}).unwrap();
 assert_eq!(r.world().health(a).unwrap().current,10);assert_eq!(r.world().health(b).unwrap().current,0);assert_eq!(log.events().len(),1);
}

#[test]
fn recycled_target_slot_and_old_attacker_epoch_are_rejected(){
 let mut r=runtime();actor(&mut r,1,P{x:512,y:512},100);let old=actor(&mut r,2,P{x:600,y:512},100);r.detach(2).unwrap();let new=actor(&mut r,3,P{x:600,y:512},100);assert_eq!(old.index,new.index);assert_ne!(old.generation,new.generation);assert_eq!(r.control_for(old),None);assert_eq!(r.control_for(new),Some(token(3)));
 r.renew(T{id:1,epoch:2}).unwrap();let mut log=ImpactLog::new(4).unwrap();
 r.step_with(|f|{assert!(matches!(f.apply_impact(hit(new,10),&mut log),Err(ImpactError::Runtime(RuntimeError::Epoch))));let fresh=Impact{attacker:T{id:1,epoch:2},..hit(old,10)};assert!(matches!(f.apply_impact(fresh,&mut log),Err(ImpactError::TargetUnavailable)));f.apply_impact(Impact{target:new,..fresh},&mut log).unwrap();}).unwrap();assert_eq!(r.world().health(new).unwrap().current,90);assert_eq!(log.events().len(),1);
}

#[test]
fn sight_is_explicit_and_self_target_is_rejected(){
 let mut map=CollisionMap::new(P{x:0,y:0},n(16),n(16),n(256)).unwrap();map.set_blocked(3,2,true).unwrap();let mut r=MovementRuntime::new(map,Config::default()).unwrap();let a=actor(&mut r,1,P{x:600,y:600},100);let b=actor(&mut r,2,P{x:1100,y:600},100);let mut log=ImpactLog::new(4).unwrap();
 r.step_with(|f|{assert!(matches!(f.apply_impact(Impact{require_sight:true,..hit(b,10)},&mut log),Err(ImpactError::Occluded)));assert!(matches!(f.apply_impact(hit(a,10),&mut log),Err(ImpactError::SelfTarget)));f.apply_impact(hit(b,10),&mut log).unwrap();}).unwrap();assert_eq!(r.world().health(b).unwrap().current,90);
}

#[test]
fn health_setup_checks_epoch_and_dead_initial_state_never_moves(){
 let mut r=runtime();r.attach(token(1),P{x:512,y:512},3200).unwrap();assert!(matches!(r.configure_health(T{id:1,epoch:2},1,n(100)),Err(RuntimeError::Epoch)));
 r.submit(token(1),1,Input::Direction{x:32767,y:0}).unwrap();r.configure_health(token(1),0,n(100)).unwrap();r.step().unwrap();assert_eq!(r.view(1).unwrap().position,P{x:512,y:512});
}
