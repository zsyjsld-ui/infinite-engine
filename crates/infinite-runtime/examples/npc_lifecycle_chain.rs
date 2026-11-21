use infinite_core::*;use infinite_runtime::*;use std::{num::NonZeroU32,time::Instant};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}fn p(x:i32,y:i32)->GridPosition{GridPosition{x,y}}
fn main(){let count:usize=std::env::args().nth(1).unwrap_or("128".into()).parse().unwrap();assert!(count%4==0&&count<=512);
 let r=MovementRuntime::new(CollisionMap::new(p(0,0),n(128),n(256),n(64)).unwrap(),Config{max_controllers:count+1,commands_per_tick:128,..Config::default()}).unwrap();
 let mut b=BattleRuntime::with_hit_capacity(r,count+1,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:16,..ChasePolicy::default()},4096).unwrap();b.enable_autonomy(AutonomyConfig{visits_per_step:1024,..AutonomyConfig::default()}).unwrap();b.enable_npc_lifecycle(4096).unwrap();b.resize_npc_population(count/4).unwrap();
 let attack=TargetedAttack{skill:1,timing_ms:CadenceTiming{cooldown:50,recovery:None},windup_ms:0,range:3000,damage:n(100),require_sight:true};let owner=ControlToken{id:1,epoch:1};b.attach(owner,p(1000,1000),0,100,n(100),attack).unwrap();b.set_area_rule(owner,Some(AreaRule{shape:AreaShape::Circle,target_mask:1,scale_per_mille:[1000;4],overlap_direction:p(1,0)})).unwrap();
 let npc=NpcGroupProfile{life:SpawnTemplate{maximum_health:n(10),corpse_ticks:3,respawn_ticks:5,ai:None},senses:AiSenses{aggro_radius:1,leash_radius:3,bonus_radius:1,attack_range:1,attack_break_range:1},attack:TargetedAttack{range:1,damage:n(1),..attack},speed:0};
 let view=ViewRect{min:p(0,0),max:p(32768,65536)};
 let mut cf=CombatFrame::new_milliseconds(n(4096));let mut pf=ComponentFrame::new(n(4096));
 let mut cs:Vec<_>=(1..=4).map(|id|CombatSyncSender::new_milliseconds(id,CombatSyncConfig::default()).unwrap()).collect();
 let mut cr:Vec<_>=(1..=4).map(CombatReplica::new_milliseconds).collect();
 let mut ps:Vec<_>=(1..=4).map(|id|ComponentSender::new_with_definitions(id,None)).collect();let mut pr:Vec<_>=(1..=4).map(ComponentReplica::new_with_definitions).collect();
 let mut ms:Vec<_>=(1..=4).map(SyncSender::new).collect();let mut mr:Vec<_>=(1..=4).map(Replica::new).collect();

 let(mut sim,mut capture,mut encode,mut decode,mut birth)=(0u128,0u128,0u128,0u128,0u128);let mut bytes=[0usize;3];let mut times=vec![];let mut digest=2166136261u32;let mut hits=0;let mut removed=0;let mut peak_cache=0;let mut phase_sim=[0u128;6];
 for cycle in 0..300u64{let measured=cycle>=50;b.clear_feedback();let at=Instant::now();let mut entities=vec![];let mut budget=SpawnBudget::new(count,count/4).unwrap();for g in 0..count/4{let tokens:Vec<_>=(0..4).map(|i|ControlToken{id:(g*4+i+2)as u64,epoch:cycle+1}).collect();let positions:Vec<_>=(0..4).map(|i|p(1100+(i*16)as i32,1000+(g*16)as i32)).collect();let mut out=vec![];b.spawn_npc_group(1,None,npc,&tokens,&positions,&mut budget,&mut out).unwrap();for &e in &out{b.set_area_target(e,1,e.index as u64).unwrap();}entities.extend(out);}if measured{birth+=at.elapsed().as_nanos();}b.submit(owner,cycle+1,BattleInput::Attack(entities[0])).unwrap();
 for phase_index in 0..6{let begin=Instant::now();let at=Instant::now();b.step().unwrap();if measured{let elapsed=at.elapsed().as_nanos();sim+=elapsed;phase_sim[phase_index]+=elapsed;}removed+=b.npc_lifecycle_report().unwrap().removed;
 for e in b.timeline(){if let CombatFeedbackKind::Hit{damage,remaining}=e.kind{hits+=1;for v in [e.tick.0 as u32,e.target.index,e.target.generation,damage,remaining]{digest=(digest^v).wrapping_mul(16777619);}}}
 let at=Instant::now();b.publish_components().unwrap();pf.capture(b.movement().world()).unwrap();b.capture_combat(&mut cf).unwrap();if measured{capture+=at.elapsed().as_nanos();}
  for i in 0..4{
   let at=Instant::now();cs[i].observe(&cf,view).unwrap();let c=cs[i].prepare().unwrap().map(|p|p.to_vec());let s=ms[i].prepare(cf.motion_frame(),view).unwrap().map(|p|p.to_vec());let p=ps[i].prepare(&pf,view).unwrap().map(|p|p.to_vec());if measured{encode+=at.elapsed().as_nanos();}
   let at=Instant::now();if let Some(packet)=c{let ack=cr[i].apply(&packet).unwrap().acknowledgement();cr[i].drain_feedback().for_each(drop);cs[i].acknowledge_packet(&ack).unwrap();if measured{bytes[0]+=packet.len()+ack.len();}}
   if let Some(packet)=s{let ack=mr[i].apply(&packet).unwrap().acknowledgement();ms[i].acknowledge_packet(&ack).unwrap();if measured{bytes[1]+=packet.len()+ack.len();}}
   if let Some(packet)=p{let ack=pr[i].apply(&packet).unwrap().acknowledgement();ps[i].acknowledge_packet(&ack).unwrap();if measured{bytes[2]+=packet.len()+ack.len();}}
   if measured{decode+=at.elapsed().as_nanos();}
  }

 if measured{times.push(begin.elapsed().as_nanos());}peak_cache=peak_cache.max(b.npc_retained_payload_bytes()+b.autonomy_retained_payload_bytes()+b.movement().world().component_payload_capacity_bytes());b.clear_feedback();}
 assert_eq!(b.movement().world().len(),1);assert!(pr.iter().all(|r|r.states().is_empty()));assert!(cr.iter().all(|r|r.states().len()==1));
 }eprintln!("phase_sim_us={:?}",phase_sim.map(|ns|ns as f64/250000.0));times.sort();println!("{{\"count\":{},\"digest\":{},\"birth_us\":{},\"sim_us\":{},\"capture_us\":{},\"encode_us\":{},\"decode_ack_us\":{},\"p95_total_us\":{},\"p99_total_us\":{},\"ic_bytes\":{},\"is_bytes\":{},\"ip_bytes\":{},\"npc_cache_peak_bytes\":{},\"hits\":{},\"removed\":{}}}",count,digest,birth as f64/250000.0,sim as f64/1500000.0,capture as f64/1500000.0,encode as f64/1500000.0,decode as f64/1500000.0,times[1424]as f64/1000.0,times[1484]as f64/1000.0,bytes[0],bytes[1],bytes[2],peak_cache,hits,removed);
}
