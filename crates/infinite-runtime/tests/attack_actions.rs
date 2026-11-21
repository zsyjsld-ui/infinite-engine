use std::num::NonZeroU32;
use infinite_core::{CollisionMap,GridPosition as P,CadenceGrace,CadenceTiming,EntityId};
use infinite_runtime::{MovementRuntime,Config,ControlToken as T,Input,AttackActions,
    AttackActionError as E,AttackAdmission as A,TargetedAttack,ImpactLog,ImpactError};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn t(id:u64)->T{T{id,epoch:1}}
fn profile()->TargetedAttack{TargetedAttack{skill:0,timing_ms:CadenceTiming{cooldown:100,recovery:None},windup_ms:37,range:1000,damage:n(10),require_sight:false}}
fn setup(cap:usize)->(MovementRuntime,AttackActions,EntityId,EntityId){
    let mut r=MovementRuntime::new(CollisionMap::new(P{x:0,y:0},n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();
    let a=r.attach(t(1),P{x:512,y:512},3200).unwrap();let b=r.attach(t(2),P{x:800,y:512},3200).unwrap();
    r.configure_health(t(1),100,n(100)).unwrap();r.configure_health(t(2),100,n(100)).unwrap();
    let mut actions=AttackActions::new(cap,CadenceGrace{maximum:80,divisor:n(10)}).unwrap();actions.bind(&r,t(1)).unwrap();if cap>1{actions.bind(&r,t(2)).unwrap();}(r,actions,a,b)
}
#[test]
fn duplicate_and_cancellation_preserve_cooldown_and_do_not_resurrect_cast(){
    let(mut r,mut a,_,target)=setup(2);let p=profile();let accepted=a.submit(&mut r,t(1),1,target,p).unwrap();assert!(matches!(accepted,A::Accepted(_)));
    assert!(matches!(a.submit(&mut r,t(1),1,target,p),Ok(A::Duplicate(_))));
    assert!(matches!(a.submit(&mut r,t(1),1,target,TargetedAttack{windup_ms:2,..p}),Err(E::Sequence)));
    assert!(a.cancel(t(1)).unwrap().is_some());assert_eq!(a.pending(),0);
    assert!(matches!(a.submit(&mut r,t(1),1,target,p),Ok(A::Duplicate(_))));assert_eq!(a.pending(),0);
    assert!(matches!(a.submit(&mut r,t(1),2,target,p),Err(E::Cooldown)));
}
#[test]
fn timed_lethal_cast_stops_target_at_37ms(){
    let(mut r,mut a,_,target)=setup(2);r.submit(t(2),1,Input::Direction{x:32767,y:0}).unwrap();let mut log=ImpactLog::new(2).unwrap();
    a.submit(&mut r,t(1),1,target,TargetedAttack{damage:n(100),..profile()}).unwrap();a.step(&mut r,&mut log).unwrap();
    assert_eq!(r.view(2).unwrap().position,P{x:918,y:512});assert_eq!(r.world().health(target).unwrap().current,0);
    assert_eq!(a.resolutions()[0].request.due_ms,37);assert_eq!(log.events()[0].offset_micros,37000);assert_eq!(a.pending(),0);
}
#[test]
fn future_deadline_and_zero_windup_use_one_clock(){
    let(mut r,mut a,_,target)=setup(2);let mut log=ImpactLog::new(4).unwrap();
    a.submit(&mut r,t(1),1,target,TargetedAttack{windup_ms:87,..profile()}).unwrap();a.step(&mut r,&mut log).unwrap();assert!(log.events().is_empty());
    a.step(&mut r,&mut log).unwrap();assert_eq!(log.events()[0].tick.0,2);assert_eq!(log.events()[0].offset_micros,37000);
    a.clear_resolutions();a.submit(&mut r,t(1),2,target,TargetedAttack{windup_ms:0,..profile()}).unwrap();a.step(&mut r,&mut log).unwrap();assert_eq!(log.events()[1].tick.0,3);assert_eq!(log.events()[1].offset_micros,0);
}
#[test]
fn output_pressure_does_not_advance_world_or_consume_attacks(){
    let(mut r,mut a,first,target)=setup(2);let mut log=ImpactLog::new(1).unwrap();
    a.submit(&mut r,t(1),1,target,profile()).unwrap();a.submit(&mut r,t(2),1,first,profile()).unwrap();
    assert!(matches!(a.step(&mut r,&mut log),Err(E::Impact(ImpactError::Full))));assert_eq!(r.tick().0,0);assert_eq!(a.pending(),2);
    let mut log=ImpactLog::new(4).unwrap();a.step(&mut r,&mut log).unwrap();assert_eq!(log.events().len(),2);
    r.step().unwrap();a.submit(&mut r,t(1),2,target,profile()).unwrap();assert!(matches!(a.step(&mut r,&mut log),Err(E::OutputFull)));assert_eq!(r.tick().0,2);assert_eq!(a.pending(),1);
    a.clear_resolutions();a.step(&mut r,&mut log).unwrap();assert_eq!(a.pending(),0);
}
#[test]
fn reconnect_retains_cooldown_and_cancels_uncommitted_windup(){
    let(mut r,mut a,_,target)=setup(2);a.submit(&mut r,t(1),1,target,profile()).unwrap();let fresh=T{id:1,epoch:2};r.renew(fresh).unwrap();a.bind(&r,fresh).unwrap();assert_eq!(a.pending(),0);
    assert!(matches!(a.submit(&mut r,fresh,1,target,profile()),Err(E::Cooldown)));assert!(matches!(a.cancel(t(1)),Err(E::Identity)));assert!(matches!(a.remove_despawned(&r,1),Err(E::Identity)));
}
#[test]
fn recycled_attacker_cannot_inherit_pending_damage(){
    let(mut r,mut a,old,target)=setup(2);a.submit(&mut r,t(1),1,target,profile()).unwrap();r.detach(1).unwrap();let fresh=r.attach(t(1),P{x:512,y:512},3200).unwrap();assert_ne!(old,fresh);r.configure_health(t(1),100,n(100)).unwrap();
    let mut log=ImpactLog::new(2).unwrap();a.step(&mut r,&mut log).unwrap();assert!(log.events().is_empty());assert_eq!(r.world().health(target).unwrap().current,100);assert!(matches!(a.resolutions()[0].result,Err(ImpactError::AttackerUnavailable)));
}
#[test]
fn same_time_acceptance_order_and_departing_target_have_explicit_results(){
    let(mut r,mut a,first,target)=setup(2);let lethal=TargetedAttack{damage:n(100),..profile()};let mut log=ImpactLog::new(2).unwrap();
    a.submit(&mut r,t(2),1,first,lethal).unwrap();a.submit(&mut r,t(1),1,target,lethal).unwrap();a.step(&mut r,&mut log).unwrap();
    assert_eq!(log.events()[0].attacker,target);assert_eq!(a.resolutions().len(),2);assert!(matches!(a.resolutions()[1].result,Err(ImpactError::AttackerUnavailable)));
    let(mut r,mut a,_,target)=setup(2);r.submit(t(2),1,Input::Direction{x:32767,y:0}).unwrap();a.submit(&mut r,t(1),1,target,TargetedAttack{range:350,..profile()}).unwrap();let mut log=ImpactLog::new(2).unwrap();a.step(&mut r,&mut log).unwrap();assert!(matches!(a.resolutions()[0].result,Err(ImpactError::OutOfRange)));assert_eq!(r.view(2).unwrap().position.x,960);
}
#[test]
fn bypassed_clock_is_rejected_before_advancing_again(){
    let(mut r,mut a,_,target)=setup(1);a.submit(&mut r,t(1),1,target,profile()).unwrap();r.step().unwrap();let mut log=ImpactLog::new(1).unwrap();assert!(matches!(a.step(&mut r,&mut log),Err(E::Time)));assert_eq!(r.tick().0,1);
}
