use infinite_core::*;
use infinite_runtime::*;
use std::{num::NonZeroU32,time::Instant};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn p(x:i32,y:i32)->GridPosition{GridPosition{x,y}}
fn t(id:u64)->ControlToken{ControlToken{id,epoch:1}}
fn main(){
 let moving=std::env::args().nth(1).as_deref()==Some("moving");
 let r=MovementRuntime::new(CollisionMap::new(p(0,0),n(128),n(256),n(256)).unwrap(),Config::default()).unwrap();
 let mut b=BattleRuntime::with_hit_capacity(r,128,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:16,..ChasePolicy::default()},1024).unwrap();
 b.enable_autonomy(AutonomyConfig{visits_per_step:128,..AutonomyConfig::default()}).unwrap();
 let profile=TargetedAttack{skill:1,timing_ms:CadenceTiming{cooldown:1000,recovery:None},windup_ms:0,range:160,damage:n(2),require_sight:true};
 let senses=AiSenses{aggro_radius:2400,leash_radius:7200,bonus_radius:5000,attack_range:160,attack_break_range:240};
 let mut entities=vec![];
 for i in 0..32{let e=b.attach(t(i+1),p(1000,1000+i as i32*1024),800,1000000,n(1000000),profile).unwrap();b.set_perception_target(t(i+1),true).unwrap();b.enable_components(t(i+1),ComponentScope::Nearby).unwrap();entities.push(e);}
 for i in 0..96{let token=t(1000+i);let e=b.attach(token,p(1300+(i%3)as i32*200,1000+(i/3)as i32*1024),1280,1000000,n(1000000),profile).unwrap();b.register_monster(token,senses).unwrap();b.enable_components(token,ComponentScope::Nearby).unwrap();entities.push(e);}
 let view=ViewRect{min:p(0,0),max:p(32768,65536)};
 let mut cf=CombatFrame::new_milliseconds(n(4096));let mut pf=ComponentFrame::new(n(4096));
 let mut cs:Vec<_>=(1..=4).map(|id|CombatSyncSender::new_milliseconds(id,CombatSyncConfig::default()).unwrap()).collect();
 let mut cr:Vec<_>=(1..=4).map(CombatReplica::new_milliseconds).collect();
 let mut ps:Vec<_>=(1..=4).map(|id|ComponentSender::new_with_definitions(id,None)).collect();let mut pr:Vec<_>=(1..=4).map(ComponentReplica::new_with_definitions).collect();
 let mut ms:Vec<_>=(1..=4).map(SyncSender::new).collect();let mut mr:Vec<_>=(1..=4).map(Replica::new).collect();
 let(mut sim,mut capture,mut encode,mut decode)=(0u128,0u128,0u128,0u128);let mut bytes=[0usize;3];let mut times=vec![];let(mut hits,mut nav,mut waiting)=(0usize,0u64,0usize);let mut first=[None;96];let mut digest=2166136261u32;
 for tick in 0..1400{
  b.clear_feedback();if moving&&tick%40==0{for i in 0..32{b.submit(t(i+1),tick/40+1,BattleInput::Move(Input::Direction{x:if tick%80==0{32767}else{-32767},y:0})).unwrap();}}
  let begin=Instant::now();let at=Instant::now();let report=b.step().unwrap();if tick>=200{sim+=at.elapsed().as_nanos();nav+=u64::from(report.navigation_work);waiting+=report.waiting;}
  for e in b.timeline(){if let CombatFeedbackKind::Hit{damage,remaining}=e.kind{hits+=1;if e.attacker.index>=32{let i=e.attacker.index as usize-32;if i<96&&first[i].is_none(){first[i]=Some(e.tick.0);}}for value in [e.tick.0 as u32,e.attacker.index,e.target.index,damage,remaining]{digest=(digest^value).wrapping_mul(16777619);}}}
  let at=Instant::now();b.publish_components().unwrap();pf.capture(b.movement().world()).unwrap();b.capture_combat(&mut cf).unwrap();if tick>=200{capture+=at.elapsed().as_nanos();}
  for i in 0..4{
   let at=Instant::now();cs[i].observe(&cf,view).unwrap();let c=cs[i].prepare().unwrap().map(|p|p.to_vec());let s=ms[i].prepare(cf.motion_frame(),view).unwrap().map(|p|p.to_vec());let p=ps[i].prepare(&pf,view).unwrap().map(|p|p.to_vec());if tick>=200{encode+=at.elapsed().as_nanos();}
   let at=Instant::now();if let Some(packet)=c{let ack=cr[i].apply(&packet).unwrap().acknowledgement();cr[i].drain_feedback().for_each(drop);cs[i].acknowledge_packet(&ack).unwrap();if tick>=200{bytes[0]+=packet.len()+ack.len();}}
   if let Some(packet)=s{let ack=mr[i].apply(&packet).unwrap().acknowledgement();ms[i].acknowledge_packet(&ack).unwrap();if tick>=200{bytes[1]+=packet.len()+ack.len();}}
   if let Some(packet)=p{let ack=pr[i].apply(&packet).unwrap().acknowledgement();ps[i].acknowledge_packet(&ack).unwrap();if tick>=200{bytes[2]+=packet.len()+ack.len();}}
   if tick>=200{decode+=at.elapsed().as_nanos();}
  }
  if tick>=200{times.push(begin.elapsed().as_nanos());}
 }
 assert!(b.threat_rejections().is_empty());assert!(first.iter().all(Option::is_some));
 for r in &cr{for e in &entities{assert_eq!(r.states().iter().find(|s|s.entity==*e).unwrap().health,Some(b.movement().world().health(*e).unwrap()));}}
 times.sort();let cache=b.autonomy_retained_payload_bytes()+cf.retained_payload_capacity_bytes()+pf.retained_payload_capacity_bytes()+cs.iter().map(|s|s.retained_payload_capacity_bytes()).sum::<usize>()+cr.iter().map(|s|s.retained_payload_capacity_bytes()).sum::<usize>()+ps.iter().map(|s|s.retained_payload_capacity_bytes()).sum::<usize>()+pr.iter().map(|s|s.retained_payload_capacity_bytes()).sum::<usize>()+ms.iter().map(|s|s.retained_payload_capacity_bytes()).sum::<usize>();
 println!("{{\"moving\":{},\"digest\":{},\"sim_us\":{},\"capture_us\":{},\"encode_us\":{},\"decode_ack_us\":{},\"p95_total_us\":{},\"p99_total_us\":{},\"ic_bytes\":{},\"is_bytes\":{},\"ip_bytes\":{},\"cache_payload_bytes\":{},\"hits\":{},\"first_hit_max_ms\":{},\"navigation_work\":{},\"waiting_sum\":{}}}",moving,digest,sim as f64/1200000.0,capture as f64/1200000.0,encode as f64/1200000.0,decode as f64/1200000.0,times[1139]as f64/1000.0,times[1187]as f64/1000.0,bytes[0],bytes[1],bytes[2],cache,hits,first.iter().map(|v|v.unwrap()).max().unwrap(),nav,waiting);
}
