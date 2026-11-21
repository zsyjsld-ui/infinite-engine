use infinite_core::*;use std::{num::NonZeroU32,time::Instant};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}fn p(x:i32,y:i32)->GridPosition{GridPosition{x,y}}
fn main(){let mode=std::env::args().nth(1).unwrap_or("static".into());let mut w=World::default();let(mut monsters,mut players)=(vec![],vec![]);
 for i in 0..256{let e=w.spawn(p(1000+i%16*10,1000+i/16*10)).unwrap();w.configure_health(e,100,n(100)).unwrap();w.register_ai_decision_actor(e,AiSenses{aggro_radius:5000,leash_radius:15000,bonus_radius:400,attack_range:10,attack_break_range:30}).unwrap();monsters.push(e);}
 for i in 0..128{let e=w.spawn(p(2000+i*10,2000)).unwrap();w.configure_health(e,100,n(100)).unwrap();w.register_ai_target(e,true).unwrap();players.push(e);}
 for (i,&m)in monsters.iter().enumerate(){for j in 0..4{w.add_ai_damage_threat(m,players[(i+j*7)%128],(j+1)as u32).unwrap();}}
 let mut system=AiSystem::new(n(1024));let(mut events,mut times)=(vec![],vec![]);let mut digest=2166136261u32;let mut work=0u64;
 for tick in 0..1200{w.advance_tick().unwrap();if mode=="moving"{for (i,&e)in players.iter().enumerate(){w.set_position(e,p(2000+i as i32*10+(tick%80)*16,2000)).unwrap();}}if mode=="retarget"&&tick%20==0{for (i,&m)in monsters.iter().enumerate(){w.add_ai_damage_threat(m,players[(i+(tick/20)as usize)%128],7).unwrap();}}
 let start=Instant::now();let report=system.resolve(&mut w,4096,&mut CombatQueryBudget::new(1000000),&mut events).unwrap();let elapsed=start.elapsed().as_nanos();assert!(report.deferred.is_none());assert_eq!(report.remaining,0);if tick>=200{times.push(elapsed);work+=u64::from(report.work.candidates);}for &m in &monsters{digest=(digest^w.ai_state(m).unwrap().target.unwrap().index).wrapping_mul(16777619);}}
 let total:u128=times.iter().sum();times.sort();println!("{{\"us\":{},\"p95_us\":{},\"digest\":{},\"candidate_work\":{},\"cache_bytes\":{}}}",total as f64/1000000.0,times[949]as f64/1000.0,digest,work,system.retained_payload_bytes()+w.ai_retained_payload_bytes());}
