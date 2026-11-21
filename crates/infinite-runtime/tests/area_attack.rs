use std::num::NonZeroU32;
use infinite_core::{CollisionMap,GridPosition as P,CadenceGrace,CadenceTiming,EntityId,CombatFeedbackKind as K,CombatFrame};
use infinite_runtime::{MovementRuntime,Config,ControlToken as T,Input,AttackActions,AttackActionError as E,AttackAdmission as A,TargetedAttack,ImpactLog,ImpactError,AreaRule,AreaShape,BattleRuntime,BattleInput as I,BattlePhase,ChasePolicy};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn t(id:u64)->T{T{id,epoch:1}}
fn grace()->CadenceGrace{CadenceGrace{maximum:0,divisor:n(10)}}
fn profile()->TargetedAttack{TargetedAttack{skill:0,timing_ms:CadenceTiming{cooldown:100,recovery:None},windup_ms:37,range:500,damage:n(100),require_sight:false}}
fn rule()->AreaRule{AreaRule{shape:AreaShape::ForwardHalf,target_mask:1,scale_per_mille:[1000,750,500,250],overlap_direction:P{x:1,y:0}}}
fn setup(points:&[P],hits:usize)->(MovementRuntime,AttackActions,Vec<EntityId>){
 let mut r=MovementRuntime::new(CollisionMap::new(P{x:0,y:0},n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();
 let mut a=AttackActions::with_hit_capacity(points.len(),grace(),hits).unwrap();let mut ids=Vec::new();
 for(i,&p)in points.iter().enumerate(){let token=t(i as u64+1);let id=r.attach(token,p,3200).unwrap();r.configure_health(token,100,n(100)).unwrap();a.bind(&r,token).unwrap();if i>0{a.set_area_target(&mut r,id,1,10000-i as u64).unwrap();}ids.push(id);}(r,a,ids)
}
#[test]fn geometry_priority_order_masks_and_count_multiplier(){
 let(mut r,mut a,ids)=setup(&[P{x:1024,y:1024},P{x:1400,y:1024},P{x:1200,y:1024},P{x:1024,y:1200},P{x:900,y:1024},P{x:1600,y:1024},P{x:1100,y:1024}],8);
 a.set_area_target(&mut r,ids[6],2,0).unwrap();a.submit_area(&mut r,t(1),1,ids[1],profile(),rule()).unwrap();let mut log=ImpactLog::new(8).unwrap();a.step(&mut r,&mut log).unwrap();
 assert_eq!(log.events().iter().map(|h|h.target).collect::<Vec<_>>(),vec![ids[1],ids[3],ids[2]]);
 for hit in log.events(){assert_eq!(hit.offset_micros,37000);assert_eq!(hit.outcome.health.after.current,50);}
 for &i in &[4,5,6]{assert_eq!(r.world().health(ids[i]).unwrap().current,100);}
}
#[test]fn movement_is_materialized_at_impact_not_start_or_end_of_tick(){
 let(mut r,mut a,ids)=setup(&[P{x:1024,y:1024},P{x:1200,y:1024},P{x:1420,y:1024},P{x:1610,y:1024}],4);
 r.submit(t(3),1,Input::Direction{x:32767,y:0}).unwrap();r.submit(t(4),1,Input::Direction{x:-32767,y:0}).unwrap();
 a.submit_area(&mut r,t(1),1,ids[1],profile(),rule()).unwrap();let mut log=ImpactLog::new(4).unwrap();a.step(&mut r,&mut log).unwrap();
 assert_eq!(log.events().iter().map(|h|h.target).collect::<Vec<_>>(),vec![ids[1],ids[3]]);
 assert_eq!(r.view(3).unwrap().position.x,1580);assert_eq!(r.view(4).unwrap().position.x,1450);assert_eq!(r.world().health(ids[3]).unwrap().current,25);
}
#[test]fn area_and_single_share_cooldown_duplicate_cancel_and_reconnect(){
 let(mut r,mut a,ids)=setup(&[P{x:1024,y:1024},P{x:1200,y:1024}],2);
 a.submit_area(&mut r,t(1),1,ids[1],profile(),rule()).unwrap();a.cancel(t(1)).unwrap();a.set_area_target(&mut r,ids[1],0,0).unwrap();
 assert!(matches!(a.submit_area(&mut r,t(1),1,ids[1],profile(),rule()),Ok(A::Duplicate(_))));assert_eq!(a.pending(),0);
 assert!(matches!(a.submit(&mut r,t(1),2,ids[1],profile()),Err(E::Cooldown)));
 let fresh=T{id:1,epoch:2};r.renew(fresh).unwrap();a.bind(&r,fresh).unwrap();assert!(matches!(a.submit(&mut r,fresh,1,ids[1],profile()),Err(E::Cooldown)));
 r.step().unwrap();r.step().unwrap();a.submit(&mut r,fresh,1,ids[1],profile()).unwrap();let mut log=ImpactLog::new(2).unwrap();a.step(&mut r,&mut log).unwrap();assert_eq!(log.events().len(),1);
}
#[test]fn output_pressure_leaves_clock_queue_and_health_untouched(){
 let(mut r,mut a,ids)=setup(&[P{x:1024,y:1024},P{x:1200,y:1024},P{x:1300,y:1024}],3);
 a.submit_area(&mut r,t(1),1,ids[1],profile(),rule()).unwrap();let mut small=ImpactLog::new(1).unwrap();assert!(matches!(a.step(&mut r,&mut small),Err(E::Impact(ImpactError::Full))));assert_eq!(r.tick().0,0);assert_eq!(a.pending(),1);assert_eq!(r.world().health(ids[1]).unwrap().current,100);
 let mut log=ImpactLog::new(3).unwrap();a.step(&mut r,&mut log).unwrap();assert_eq!(log.events().len(),2);
}
#[test]fn despawned_locked_target_does_not_redirect_the_cast(){
 let(mut r,mut a,ids)=setup(&[P{x:1024,y:1024},P{x:1200,y:1024},P{x:1300,y:1024}],3);
 a.submit_area(&mut r,t(1),1,ids[1],profile(),rule()).unwrap();r.detach(2).unwrap();a.set_area_target(&mut r,ids[1],0,0).unwrap();let mut log=ImpactLog::new(3).unwrap();a.step(&mut r,&mut log).unwrap();assert!(log.events().is_empty());assert!(matches!(a.resolutions()[0].result,Err(ImpactError::TargetUnavailable)));
}
#[test]fn all_damage_bands_round_half_up_and_overlap_uses_explicit_direction(){
 for count in 1..=5{let mut points=vec![P{x:1024,y:1024};count+1];points.push(P{x:900,y:1024});let(mut r,mut a,ids)=setup(&points,points.len());let mut log=ImpactLog::new(points.len()).unwrap();a.submit_area(&mut r,t(1),1,ids[1],TargetedAttack{damage:n(10),..profile()},rule()).unwrap();a.step(&mut r,&mut log).unwrap();assert_eq!(log.events().len(),count);let damage=[10,8,5,3,3][count-1];assert!(log.events().iter().all(|h|h.outcome.health.after.current==100-damage));}
}
#[test]fn equal_deadline_lethal_area_cancels_later_caster(){
 let(r,_,ids)=setup(&[P{x:1024,y:1024},P{x:1200,y:1024}],4);let mut b=BattleRuntime::with_hit_capacity(r,2,grace(),ChasePolicy{route_updates_per_step:2,..ChasePolicy::default()},4).unwrap();for id in 1..=2{b.bind(t(id),profile()).unwrap();b.set_area_rule(t(id),Some(rule())).unwrap();b.set_area_target(ids[id as usize-1],1,id).unwrap();}
 b.submit(t(2),1,I::Attack(ids[0])).unwrap();b.submit(t(1),1,I::Attack(ids[1])).unwrap();b.step().unwrap();assert_eq!(b.impacts().len(),1);assert_eq!(b.impacts()[0].attacker,ids[1]);assert_eq!(b.view(1).unwrap().phase,BattlePhase::Dead);
}
#[test]fn revoked_eligibility_cancels_pending_area_without_refunding_cooldown(){
 let(mut r,mut a,ids)=setup(&[P{x:1024,y:1024},P{x:1200,y:1024},P{x:1300,y:1024}],3);a.submit_area(&mut r,t(1),1,ids[1],profile(),rule()).unwrap();a.set_area_target(&mut r,ids[1],0,0).unwrap();let mut log=ImpactLog::new(3).unwrap();a.step(&mut r,&mut log).unwrap();assert!(log.events().is_empty());assert!(matches!(a.resolutions()[0].result,Err(ImpactError::TargetUnavailable)));assert!(matches!(a.submit(&mut r,t(1),2,ids[2],profile()),Err(E::Cooldown)));
}
#[test]fn sight_filters_secondary_targets_before_count_scaling(){
 let mut map=CollisionMap::new(P{x:0,y:0},n(64),n(64),n(256)).unwrap();map.set_blocked(5,4,true).unwrap();let mut r=MovementRuntime::new(map,Config::default()).unwrap();let mut ids=Vec::new();let mut a=AttackActions::with_hit_capacity(3,grace(),3).unwrap();
 for(i,p)in [P{x:1100,y:1100},P{x:1100,y:1200},P{x:1700,y:1200}].into_iter().enumerate(){let token=t(i as u64+1);let id=r.attach(token,p,0).unwrap();r.configure_health(token,100,n(100)).unwrap();a.bind(&r,token).unwrap();if i>0{a.set_area_target(&mut r,id,1,i as u64).unwrap();}ids.push(id);}
 a.submit_area(&mut r,t(1),1,ids[1],TargetedAttack{require_sight:true,range:800,..profile()},rule()).unwrap();let mut log=ImpactLog::new(3).unwrap();a.step(&mut r,&mut log).unwrap();assert_eq!(log.events().len(),1);assert_eq!(log.events()[0].outcome.health.after.current,0);assert_eq!(r.world().health(ids[2]).unwrap().current,100);
}
#[test]fn same_deadline_batch_shares_materialization_budget(){
 let points=vec![P{x:1024,y:1024};288];let(r,_,ids)=setup(&points,4096);let mut b=BattleRuntime::with_hit_capacity(r,288,grace(),ChasePolicy::default(),4096).unwrap();for id in 1..=64{b.bind(t(id),TargetedAttack{damage:n(1),..profile()}).unwrap();b.set_area_rule(t(id),Some(rule())).unwrap();}for i in 64..96{b.set_area_target(ids[i],1,i as u64).unwrap();}for id in 1..=64{b.submit(t(id),1,I::Attack(ids[64])).unwrap();}b.step().unwrap();assert_eq!(b.impacts().len(),2048);assert_eq!(b.movement().world().health(ids[64]).unwrap().current,36);
}
#[test]fn rejected_area_target_does_not_replace_existing_intent(){
 let(r,_,ids)=setup(&[P{x:1024,y:1024},P{x:1200,y:1024},P{x:1300,y:1024}],6);let mut b=BattleRuntime::with_hit_capacity(r,3,grace(),ChasePolicy{route_updates_per_step:3,..ChasePolicy::default()},6).unwrap();b.bind(t(1),TargetedAttack{windup_ms:87,..profile()}).unwrap();b.set_area_rule(t(1),Some(rule())).unwrap();b.set_area_target(ids[1],1,0).unwrap();b.submit(t(1),1,I::Attack(ids[1])).unwrap();b.step().unwrap();b.clear_feedback();assert!(b.submit(t(1),2,I::Attack(ids[2])).is_err());assert_eq!(b.view(1).unwrap().received_sequence,1);b.step().unwrap();assert_eq!(b.impacts()[0].target,ids[1]);
}
#[test]fn lethal_batch_finishes_but_cancels_victim_windups_and_followers(){
 let(r,_,ids)=setup(&[P{x:4000,y:1024},P{x:4100,y:1024},P{x:4200,y:1024},P{x:1024,y:1024}],8);
 let mut b=BattleRuntime::with_hit_capacity(r,4,grace(),ChasePolicy{route_updates_per_step:4,repath_ticks:4,retarget_distance:128},8).unwrap();
 for id in 1..=4{b.bind(t(id),TargetedAttack{windup_ms:if id==1{37}else{87},..profile()}).unwrap();}
 b.set_area_rule(t(1),Some(AreaRule{scale_per_mille:[1000;4],..rule()})).unwrap();for i in 1..=2{b.set_area_target(ids[i],1,i as u64).unwrap();}
 b.submit(t(1),1,I::Attack(ids[1])).unwrap();b.submit(t(2),1,I::Attack(ids[0])).unwrap();b.submit(t(3),1,I::Attack(ids[0])).unwrap();b.submit(t(4),1,I::Attack(ids[2])).unwrap();b.step().unwrap();
 assert_eq!(b.impacts().iter().map(|h|h.target).collect::<Vec<_>>(),vec![ids[1],ids[2]]);assert_eq!(b.view(2).unwrap().phase,BattlePhase::Dead);assert_eq!(b.view(3).unwrap().phase,BattlePhase::Dead);assert_eq!(b.view(4).unwrap().phase,BattlePhase::TargetLost);assert_eq!(b.movement().view(4).unwrap().position.x,1142);
 assert_eq!(b.timeline().iter().filter(|e|matches!(e.kind,K::WindupCancelled{..})).count(),2);assert!(b.timeline().windows(2).all(|w|w[0].tick<=w[1].tick));let mut frame=CombatFrame::new_milliseconds(n(4096));b.capture_combat(&mut frame).unwrap();
 b.clear_feedback();b.step().unwrap();assert!(b.impacts().is_empty());b.revive(t(2),n(100)).unwrap();assert_eq!(b.view(2).unwrap().target,None);
}
