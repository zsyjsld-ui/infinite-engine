use infinite_core::*;
use std::{num::{NonZeroU16,NonZeroU32},time::Instant};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn main(){
 let mode=std::env::args().nth(1).unwrap_or("sparse".into());let count=512;let mut w=World::default();
 let source=w.spawn(GridPosition::default()).unwrap();w.configure_health(source,100,n(100)).unwrap();w.use_millisecond_effects().unwrap();
 let interval=if mode=="sparse"{60000}else{1000};let status=HitStatus{key:11,damage:n(3),interval_ms:NonZeroU16::new(interval).unwrap(),duration_ms:n(600000)};
 let mut targets=vec![];for _ in 0..count{let e=w.spawn(GridPosition::default()).unwrap();w.configure_health(e,1000000,n(1000000)).unwrap();w.apply_hit_status_milliseconds(source,e,status,0).unwrap();targets.push(e);}
 let(mut out,mut combat,mut times)=(Vec::new(),Vec::new(),Vec::new());let(mut digest,mut hits)=(2166136261u32,0u32);
 for step in 0..2400{let now=(step+1)*50;combat.clear();let start=Instant::now();if (mode=="refresh"||mode=="burst")&&step%40==0{for &target in &targets{for _ in 0..if mode=="burst"{3}else{1}{w.apply_hit_status_milliseconds(source,target,HitStatus{damage:n(if step%80==0{5}else{2}),..status},now).unwrap();}}}
 let report=w.resolve_effects_milliseconds(now,MAX_EFFECT_WORK,&mut out,&mut combat).unwrap();assert!(report.blocked.is_none()&&report.overdue.is_none());if step>=400{times.push(start.elapsed().as_nanos());}
 for event in &out{if let EffectEventKind::Health{outcome,..}=event.kind{hits+=1;for v in [event.scheduled_at.0 as u32,event.target.index,outcome.before.current-outcome.after.current]{digest=(digest^v).wrapping_mul(16777619);}}}}
 let total: u128=times.iter().sum();times.sort();let hp:u64=targets.iter().map(|&e|u64::from(w.health(e).unwrap().current)).sum();println!("{{\"us\":{},\"p95_us\":{},\"digest\":{},\"hits\":{},\"hp\":{},\"cache_bytes\":{}}}",total as f64/2_000_000.0,times[1899] as f64/1000.0,digest,hits,hp,w.effect_capacity_bytes());
}
