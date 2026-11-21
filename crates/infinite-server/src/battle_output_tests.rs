//! Actual paced host, bounded writer, deferred ACK and application observation.
use super::*;
use crate::battle_application::{BattleApplication,OwnerProjection};
use infinite_core::{PeriodicEffect,PeriodicKind,PeriodicRefresh,CombatFeedback,Replica};
use infinite_client::visibility::CombatSet;
use std::num::NonZeroU16;
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
struct BurstApplication{
 stop:Arc<AtomicBool>,packets:mpsc::Receiver<Vec<u8>>,inputs:mpsc::Sender<Inbound>,
 client:CombatSet,motion:Replica,target:EntityId,expected:Vec<CombatFeedback>,received:Vec<CombatFeedback>,
}
impl BattleApplication for BurstApplication{
 fn manages_population(&self)->bool{true}
 fn can_spawn(&self,_:usize)->bool{true}
 fn born(&mut self,_:&[EntityId])->Result<(),String>{Ok(())}
 fn joined(&mut self,_:u64,_:EntityId)->Result<(),String>{Ok(())}
 fn before_commands(&mut self,b:&mut BattleRuntime)->Result<(),String>{
  while let Ok(packet)=self.packets.try_recv(){
   let ack=if packet.starts_with(b"IC"){let update=self.client.apply(&packet).unwrap();self.received.extend(update.events);update.acknowledgement}else{self.motion.apply(&packet).unwrap().acknowledgement()};
   self.inputs.try_send(Inbound::Ack(ack)).unwrap();
  }
  if b.movement().tick().0==0{b.submit(ControlToken{id:1,epoch:2},1,BattleInput::Attack(self.target)).unwrap();}
  Ok(())
 }
 fn observe(&mut self,b:&BattleRuntime)->Result<(),String>{
  self.expected.extend_from_slice(b.timeline());
  if b.movement().tick().0==45{
   assert_eq!(self.expected.len(),4098);assert_eq!(self.received,self.expected);
   assert_eq!(self.client.vital(self.target).unwrap().health.unwrap().current,9935);
   self.stop.store(true,Ordering::Release);
  }
  Ok(())
 }
 fn projections(&self)->&[OwnerProjection]{&[]}
}
#[test]
fn paced_host_drains_admitted_burst_under_real_send_budget(){
 let movement=MovementRuntime::new(infinite_core::CollisionMap::new(GridPosition::default(),n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();
 let attack=TargetedAttack{skill:1,timing_ms:CadenceTiming{cooldown:10_000,recovery:None},windup_ms:1000,range:1000,damage:n(1),require_sight:false};
 let mut b=BattleRuntime::with_hit_capacity(movement,65,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:8,..ChasePolicy::default()},256).unwrap();b.configure_effect_work_limit(n(4096)).unwrap();
 let mut entities=vec![];for id in 1..=65{entities.push(b.attach(ControlToken{id,epoch:1},GridPosition{x:1000+id as i32,y:1000},0,10_000,n(10_000),attack).unwrap());}
 for i in 0..4096{b.apply_periodic(PeriodicEffect{source:entities[0],target:entities[1+i/64],key:(i%64)as u16,kind:PeriodicKind::Damage,amount:n(1),first_delay:1000,interval:NonZeroU16::new(1000).unwrap(),pulses:NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap();}
 let(joins,join_rx)=mpsc::channel(1);let(inputs,input_rx)=mpsc::channel(128);let(states,_state_rx)=watch::channel(None);let(packets,packet_rx)=mpsc::channel(2);let(reply,_reply_rx)=oneshot::channel();
 joins.try_send(Join{account:Account{id:1,secret:[0;32],position:GridPosition{x:1001,y:1000},speed:0},token:ControlToken{id:1,epoch:2},inputs:input_rx,states,packets,reply}).unwrap();
 let stop=Arc::new(AtomicBool::new(false));let app=BurstApplication{stop:stop.clone(),packets:packet_rx,inputs,client:CombatSet::new(100),motion:Replica::new(100),target:entities[1],expected:vec![],received:vec![]};
 let metrics=simulate_observed(b,join_rx,stop,Instant::now(),100,vec![],vec![],None,attack,0,Box::new(app)).unwrap();
 assert_eq!(metrics.ticks,45);assert_eq!(metrics.events,4098);assert_eq!(metrics.observe_failures,0);assert!(metrics.acks>=17);assert_eq!(metrics.notice_counts,[0;7]);
}
