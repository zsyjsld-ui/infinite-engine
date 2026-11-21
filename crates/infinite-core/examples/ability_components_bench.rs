//! Opt-in synthetic common-rule benchmark; no application resources or services.
use std::{num::{NonZeroU16,NonZeroU32},time::Instant,hint::black_box};
use infinite_core::*;
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn u(v:u16)->NonZeroU16{NonZeroU16::new(v).unwrap()}
fn add(hash:&mut u32,v:u32){*hash=(*hash^v).wrapping_mul(16777619);}
fn main(){
 let mode=std::env::args().nth(1).expect("damage, dense, sparse");
 if mode=="damage"{
  let curve=ArmorCurve{base:n(50),per_level:2,armor_rate_bps:600};let mut samples=Vec::new();let mut digest=0;
  for round in 0..8{let mut hash=2166136261;let start=Instant::now();for _ in 0..100{for i in 0..4096u32{let raw=(i*97)%10000+1;let defense=(i*31)%7000;let power=(i*13)%2000;let level=u((i%100+1)as u16);let ignore=[0,2500,5000,10000][i as usize%4];let value=physical_damage(black_box(raw),defense,power,level,ignore,curve).unwrap();add(&mut hash,value);}}let ns=start.elapsed().as_nanos();if round>0{samples.push(ns);}digest=black_box(hash);}
  println!("{{\"mode\":\"damage\",\"operations\":409600,\"ns\":{samples:?},\"digest\":{digest}}}");return;
 }
 let(count,active)=match mode.as_str(){"dense"=>(4096,4096),"sparse"=>(10000,10),_=>panic!("mode")};
 let mut w=World::new(n(50));let source=w.spawn(GridPosition{x:0,y:0}).unwrap();w.configure_health(source,1_000_000,n(1_000_000)).unwrap();w.use_millisecond_effects().unwrap();let mut targets=Vec::new();
 for i in 0..count{let target=w.spawn(GridPosition{x:i as i32+1,y:0}).unwrap();w.configure_health(target,1_000_000,n(1_000_000)).unwrap();w.apply_periodic_milliseconds(PeriodicEffect{source,target,key:1,kind:PeriodicKind::Damage,amount:n(7+(i%5)as u32),first_delay:if i<active{37}else{60000},interval:u(53),pulses:u(1000),refresh:PeriodicRefresh::Replace},0).unwrap();targets.push(target);}
 let(mut events,mut combat)=(Vec::new(),Vec::new());let mut samples=Vec::new();let mut hash=2166136261;let mut total=0;
 for step in 0..220{let now=37+step*53;combat.clear();let start=Instant::now();let work=w.effect_work_through_milliseconds(now).unwrap();let report=w.resolve_effects_milliseconds(now,4096,&mut events,&mut combat).unwrap();let ns=start.elapsed().as_nanos();assert_eq!(work,active);assert_eq!(report.processed,active);assert_eq!(report.overdue,None);if step>=20{samples.push(ns);add(&mut hash,events.len()as u32);for e in &events{let EffectEventKind::Health{outcome,..}=e.kind else{panic!("health")};add(&mut hash,e.target.index-1);add(&mut hash,outcome.before.current);add(&mut hash,outcome.after.current);}total+=events.len();}}
 let final_health:Vec<_>=targets.iter().map(|&id|w.health(id).unwrap().current).collect();let mut final_hash=2166136261;for hp in final_health{add(&mut final_hash,hp);}println!("{{\"mode\":\"{mode}\",\"count\":{count},\"active\":{active},\"samples_ns\":{samples:?},\"digest\":{hash},\"final_digest\":{final_hash},\"events\":{total},\"effect_payload_bytes\":{}}}",w.effect_capacity_bytes());
}
