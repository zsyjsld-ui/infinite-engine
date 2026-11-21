//! Bounded native action-pipeline load; no network or legacy-engine claims.
use std::{num::NonZeroU32,time::Instant};
use infinite_core::{CollisionMap,GridPosition as P,CadenceGrace,CadenceTiming};
use infinite_runtime::{MovementRuntime,Config,ControlToken as T,Input,AttackActions,TargetedAttack,ImpactLog,AttackAdmission};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn main(){
 let args:Vec<_>=std::env::args().collect();let count:usize=args[1].parse().unwrap();assert!((2..=1024).contains(&count)&&count%2==0);
 let moving=args.get(2).is_some_and(|s|s=="moving");let attacks=args.get(3).is_none_or(|s|s!="movement-only");
 let mut r=MovementRuntime::new(CollisionMap::new(P{x:0,y:0},n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();
 let mut actions=AttackActions::new(count,CadenceGrace{maximum:80,divisor:n(10)}).unwrap();let mut entities=Vec::new();
 for i in 0..count{let token=T{id:i as u64+1,epoch:1};entities.push(r.attach(token,P{x:2048+(i%2)as i32*128,y:2048},3200).unwrap());r.configure_health(token,10_000_000,n(10_000_000)).unwrap();actions.bind(&r,token).unwrap();}
 let profile=TargetedAttack{skill:0,timing_ms:CadenceTiming{cooldown:100,recovery:None},windup_ms:37,range:512,damage:n(7),require_sight:false};
 let mut log=ImpactLog::new(count).unwrap();let mut samples=Vec::new();let mut hits=0u64;let mut hash=2166136261u32;let mut query_count=0u64;
 for step in 0..700u64{
  let start=Instant::now();
  if moving{for i in 0..count{r.submit(T{id:i as u64+1,epoch:1},step+1,Input::Direction{x:if step%20<10{32767}else{-32767},y:0}).unwrap();}}
  if attacks&&step%2==0{for i in 0..count{assert!(matches!(actions.submit(&mut r,T{id:i as u64+1,epoch:1},step/2+1,entities[i^1],profile).unwrap(),AttackAdmission::Accepted(_)));}}
  let report=if attacks{actions.step(&mut r,&mut log).unwrap()}else{r.step().unwrap()};
  let elapsed=start.elapsed().as_secs_f64()*1000.;if step>=100{samples.push(elapsed);query_count+=u64::from(report.interval_queries);}
  // Correctness digest and journal draining are outside the measured loop.
  for event in log.events(){assert_eq!(event.offset_micros,37000);assert_eq!(event.outcome.health.before.current-event.outcome.health.after.current,7);hits+=1;hash=(hash^event.target.index).wrapping_mul(16777619);hash=(hash^event.outcome.health.after.current).wrapping_mul(16777619);}
  assert!(actions.resolutions().iter().all(|r|r.result.is_ok()));actions.clear_resolutions();log.clear();
 }
 assert_eq!(hits,if attacks{350*count as u64}else{0});for entity in &entities{assert_eq!(r.world().health(*entity).unwrap().current,10_000_000-if attacks{350*7}else{0});}
 let expected_x=2048;for i in 0..count{assert_eq!(r.view(i as u64+1).unwrap().position,P{x:expected_x+(i%2)as i32*128,y:2048});}
 let total:f64=samples.iter().sum();let chronological=samples.clone();samples.sort_by(f64::total_cmp);let p=|v:f64|samples[(v*samples.len()as f64).ceil()as usize-1];
 println!("{{\"count\":{count},\"moving\":{moving},\"attacks\":{attacks},\"hits\":{hits},\"hash\":{hash},\"total_ms\":{total},\"p50_ms\":{},\"p99_ms\":{},\"max_ms\":{},\"queries\":{query_count},\"queue_capacity_bytes\":{},\"impact_payload_bytes\":{},\"binding_capacity_bytes\":{},\"samples_ms\":{chronological:?}}}",p(0.5),p(0.99),p(1.),actions.queue_capacity_bytes(),log.retained_payload_bytes(),r.control_binding_capacity_bytes());
}
