//! Explicit opt-in synthetic benchmarks. No proprietary application code/data.
use super::*;
use std::{num::NonZeroU32,time::Instant,hint::black_box};
use infinite_core::{CadenceGrace,CadenceTiming,CombatQueryBudget};
use crate::area_attack::AreaResolver;
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn token(id:u64)->ControlToken{ControlToken{id,epoch:1}}
fn rule()->AreaRule{AreaRule{shape:AreaShape::ForwardHalf,target_mask:1,scale_per_mille:[1000,750,500,250],overlap_direction:GridPosition{x:1,y:0}}}
fn runtime(count:usize,dense:bool,attackers:usize)->(MovementRuntime,Vec<EntityId>){
 let mut r=MovementRuntime::new(CollisionMap::new(GridPosition{x:0,y:0},n(128),n(128),n(256)).unwrap(),Config{max_controllers:1024,..Config::default()}).unwrap();let mut ids=Vec::new();
 for i in 0..attackers+count{let p=if i<attackers{GridPosition{x:4096,y:4096}}else{let j=i-attackers;let span=if dense{256}else{2048};let(dx,dy)=if j==0{(100,0)}else{(((j*73)%span)as i32-span as i32/2,((j*97)%span)as i32-span as i32/2)};GridPosition{x:4096+dx,y:4096+dy}};let t=token(i as u64+1);ids.push(r.attach(t,p,0).unwrap());r.configure_health(t,1_000_000_000,n(1_000_000_000)).unwrap();}(r,ids)
}
#[test]#[ignore]
fn area_comparable_benchmark(){
 for(count,dense)in[(32,false),(128,false),(512,false),(512,true)]{
  let(mut r,ids)=runtime(count,dense,1);let mut selector=AreaResolver::new();for i in 1..ids.len(){selector.targets.insert((ids[i].index,ids[i].generation),(1,i as u64));}let mut times=Vec::new();let mut digest=0u32;let mut ordered=Vec::new();
  r.step_with(|f|{f.advance_to(37000).unwrap();let mut budget=CombatQueryBudget::new(u32::MAX);for round in 0..8{let start=Instant::now();for _ in 0..1000{selector.collect(f,token(1),ids[1],1024,false,rule(),&mut budget,0,&infinite_core::OpenInteractions).unwrap();let damage=rule().damage(n(101),selector.hits.len()).get();let mut hash=2166136261u32;for h in &selector.hits{hash=(hash^h.entity.index).wrapping_mul(16777619);hash=(hash^damage).wrapping_mul(16777619);}digest=black_box(hash);}if round>0{times.push(start.elapsed().as_nanos()as u64);}}ordered=selector.hits.iter().map(|h|h.entity.index).collect();}).unwrap();
  println!("AREA_KERNEL {{\"count\":{count},\"dense\":{dense},\"iterations\":1000,\"ns\":{times:?},\"digest\":{digest},\"ordered\":{ordered:?},\"area_payload_bytes\":{}}}",selector.retained_payload_bytes());
 }
}
#[test]#[ignore]
fn area_runtime_benchmark(){
 for dense in [false,true]{let(mut r,ids)=runtime(128,dense,16);let mut a=AttackActions::with_hit_capacity(144,CadenceGrace{maximum:0,divisor:n(10)},4096).unwrap();let mut log=ImpactLog::new(4096).unwrap();let p=TargetedAttack{skill:0,timing_ms:CadenceTiming{cooldown:50,recovery:None},windup_ms:37,range:1024,damage:n(101),require_sight:false};for id in 1..=16{a.bind(&r,token(id)).unwrap();}for &id in &ids[16..]{a.set_area_target(&mut r,id,1,u64::from(id.index)).unwrap();}
  let mut samples=Vec::new();let mut digest=0u32;let mut total_hits=0;let mut step_ns=0u128;let mut submit_ns=0u128;
  for seq in 1..=701{let begin=Instant::now();for id in 1..=16{a.submit_area(&mut r,token(id),seq,ids[16],p,rule()).unwrap();}let admitted=Instant::now();a.step(&mut r,&mut log).unwrap();let end=Instant::now();if seq>1{samples.push(end.duration_since(begin).as_nanos()as u64);submit_ns+=admitted.duration_since(begin).as_nanos();step_ns+=end.duration_since(admitted).as_nanos();}for h in log.events(){digest=(digest^h.target.index).wrapping_mul(16777619);digest=(digest^h.outcome.health.after.current).wrapping_mul(16777619);total_hits+=1;}a.clear_resolutions();log.clear();}
  samples.sort_unstable();println!("AREA_RUNTIME {{\"dense\":{dense},\"ticks\":700,\"casts_per_tick\":16,\"p50_ns\":{},\"p95_ns\":{},\"p99_ns\":{},\"submit_ns\":{submit_ns},\"step_ns\":{step_ns},\"hits\":{total_hits},\"digest\":{digest},\"queue_payload_bytes\":{},\"log_payload_bytes\":{},\"area_payload_bytes\":{}}}",samples[350],samples[665],samples[693],a.queue_capacity_bytes(),log.retained_payload_bytes(),a.area_capacity_bytes());
 }
}
