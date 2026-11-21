//! Original-map fixture supplied privately by the application. Each attacker
//! approaches one stationary target and completes one authoritative impact.
use std::{fs,num::NonZeroU32 as N,time::Instant};
use infinite_core::{CollisionMap,GridPosition as P,CadenceGrace,CadenceTiming,within_attack_range};
use infinite_runtime::{Config,ControlToken as T,MovementRuntime,BattleRuntime,BattleInput,BattlePhase,ChasePolicy,TargetedAttack};
fn n(v:u32)->N{N::new(v).unwrap()}
fn main(){
 let args:Vec<_>=std::env::args().collect();let data=fs::read_to_string(&args[1]).unwrap();let copies:usize=args[2].parse().unwrap();assert!((1..=64).contains(&copies));let count=16*copies;let routes:usize=args.get(3).map(|v|v.parse().unwrap()).unwrap_or(32);let mut lines=data.lines();let size:Vec<u32>=lines.next().unwrap().split_whitespace().map(|v|v.parse().unwrap()).collect();
 let mut map=CollisionMap::new_staggered_connected(P{x:0,y:0},n(size[0]),n(size[1]),n(768),n(192)).unwrap();for(i,v)in lines.next().unwrap().bytes().enumerate(){if v==b'1'{map.set_blocked(i as u32%size[0],i as u32/size[0],true).unwrap();}}map.prepare_navigation();let all:Vec<Vec<i32>>=lines.map(|l|l.split_whitespace().map(|v|v.parse().unwrap()).collect()).collect();let q:Vec<_>=(0..count).map(|i|&all[i%16*8]).collect();
 let mut r=MovementRuntime::new(map,Config{max_controllers:2048,lease_ticks:20000,navigation_work:65536,..Config::default()}).unwrap();let mut targets=Vec::new();
 for(i,q)in q.iter().enumerate(){let token=T{id:i as u64+1,epoch:1};r.attach(token,P{x:q[0],y:q[1]},3200).unwrap();r.configure_health(token,100,n(100)).unwrap();}
 for(i,q)in q.iter().enumerate(){let token=T{id:count as u64+i as u64+1,epoch:1};targets.push(r.attach(token,P{x:q[2],y:q[3]},0).unwrap());r.configure_health(token,100,n(100)).unwrap();}
 let mut b=BattleRuntime::new(r,count,CadenceGrace{maximum:80,divisor:n(10)},ChasePolicy{route_updates_per_step:routes.min(count),..ChasePolicy::default()}).unwrap();
 let profile=TargetedAttack{skill:0,timing_ms:CadenceTiming{cooldown:100,recovery:None},windup_ms:37,range:80,damage:n(100),require_sight:false};for(i,&target)in targets.iter().enumerate(){let token=T{id:i as u64+1,epoch:1};b.bind(token,profile).unwrap();b.submit(token,1,BattleInput::Attack(target)).unwrap();}
 let mut first=vec![0u64;count];let mut done=vec![0u64;count];let mut hits=vec![0u64;count];let mut previous=q.iter().map(|q|P{x:q[0],y:q[1]}).collect::<Vec<_>>();let mut traces=vec![14695981039346656037u64;count];let(mut steps,mut work,mut waiting,mut moved)=(0u64,0u64,0u64,0u64);let mut samples=Vec::new();let mut total=0.;
 while hits.contains(&0){let start=Instant::now();let report=b.step().unwrap();let ms=start.elapsed().as_secs_f64()*1000.;samples.push(ms);total+=ms;steps+=1;work+=u64::from(report.navigation_work);waiting+=report.waiting as u64;moved+=report.moved as u64;assert!(steps<20000&&report.navigation_work<=65536);
  for event in b.impacts(){let i=event.attacker.index as usize;assert_eq!(event.target,targets[i]);assert!(event.outcome.health.depleted());assert_eq!(event.offset_micros,37000);assert_eq!(hits[i],0);hits[i]=(event.tick.0-1)*50+37;}
  for i in 0..count{let s=b.movement().view(i as u64+1).unwrap();assert_ne!(b.view(i as u64+1).unwrap().phase,BattlePhase::Unreachable);assert!(b.movement().world().collision_map().unwrap().is_walkable(s.position));let dx=i64::from(s.position.x)-i64::from(previous[i].x);let dy=i64::from(s.position.y)-i64::from(previous[i].y);assert!(dx*dx+dy*dy<=162*162);if s.position!=previous[i]{if first[i]==0{first[i]=steps;}for v in [s.position.x,s.position.y]{traces[i]=(traces[i]^u64::from(v as u32)).wrapping_mul(1099511628211);}previous[i]=s.position;}if done[i]==0&&within_attack_range(s.position,P{x:q[i][2],y:q[i][3]},80){done[i]=steps;}}
  b.clear_feedback();
 }
 for(i,&target)in targets.iter().enumerate(){assert_eq!(b.movement().world().health(target).unwrap().current,0);assert_eq!(hits[i],done[i]*50+37);}
 let mut sorted=samples.clone();sorted.sort_by(f64::total_cmp);println!("{{\"requests\":{count},\"completed\":{count},\"work\":{work},\"waiting_ticks\":{waiting},\"moved\":{moved},\"step_cpu_ms\":{total},\"step_p99_ms\":{},\"max_ms\":{},\"first_ticks\":{first:?},\"arrival_ticks\":{done:?},\"first_hit_ms\":{hits:?},\"traces\":{traces:?},\"samples_ms\":{samples:?}}}",sorted[(sorted.len()*99/100).min(sorted.len()-1)],sorted.last().unwrap());
}
