use std::{num::{NonZeroU16,NonZeroU32},time::Instant,hint::black_box};
use infinite_core::{CadenceGrace,CadenceTiming,CollisionMap,GridPosition as P,PeriodicEffect,PeriodicKind,PeriodicRefresh,CombatFeedbackKind};
use infinite_runtime::{BattleRuntime,MovementRuntime,Config,ChasePolicy,ControlToken as T,TargetedAttack,BattleInput};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn mix(h:&mut u64,v:u64){*h=(*h^v).wrapping_mul(1099511628211);}
fn main(){let mode=std::env::args().nth(1).unwrap_or("dense".into());let size=512;let r=MovementRuntime::new(CollisionMap::new(P{x:0,y:0},n(128),n(128),n(256)).unwrap(),Config::default()).unwrap();let mut b=BattleRuntime::new(r,size,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:1,..ChasePolicy::default()}).unwrap();let p=TargetedAttack{skill:1,timing_ms:CadenceTiming{cooldown:200,recovery:None},windup_ms:37,range:1000,damage:n(11),require_sight:false};let mut ids=Vec::new();for i in 0..size{ids.push(b.attach(T{id:i as u64+1,epoch:1},P{x:1024+(i%32)as i32,y:1024+(i/32)as i32},0,1_000_000,n(1_000_000),p).unwrap());}
for i in 0..size{for key in 0..if mode=="dense"{4}else{1}{b.apply_periodic(PeriodicEffect{source:ids[0],target:ids[i],key,kind:PeriodicKind::Damage,amount:n(7+i as u32%5),first_delay:if mode=="sparse"&&i>=10{60000}else{37},interval:NonZeroU16::new(53).unwrap(),pulses:NonZeroU16::new(1000).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap();}}
if mode=="mixed"{for i in 1..=128{b.submit(T{id:i,epoch:1},1,BattleInput::Attack(ids[i as usize+255])).unwrap();}}
let mut samples=Vec::new();let mut hash=1469598103934665603u64;let mut events=0;for step in 0..320{let started=Instant::now();black_box(b.step().unwrap());let ns=started.elapsed().as_nanos();if step>=20{samples.push(ns);}for e in b.timeline(){if let CombatFeedbackKind::Hit{damage,remaining}=e.kind{mix(&mut hash,e.tick.0);mix(&mut hash,u64::from(e.target.index));mix(&mut hash,u64::from(damage));mix(&mut hash,u64::from(remaining));events+=1;}}b.clear_feedback();}
let mut final_hash=1469598103934665603u64;for id in ids{mix(&mut final_hash,u64::from(b.movement().world().health(id).unwrap().current));}
println!("{{\"mode\":\"{}\",\"digest\":\"{}\",\"final_digest\":\"{}\",\"events\":{},\"world_effect_payload_bytes\":{},\"samples_ns\":{:?}}}",mode,hash,final_hash,events,b.movement().world().effect_capacity_bytes(),samples);
}
