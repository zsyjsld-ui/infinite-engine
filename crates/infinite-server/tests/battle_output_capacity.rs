use infinite_core::*;
use infinite_runtime::*;
use infinite_server::visibility::BattleVisibility;
use infinite_client::visibility::CombatSet;
use std::num::{NonZeroU16,NonZeroU32};
use tokio::sync::mpsc;
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn t(id:u64)->ControlToken{ControlToken{id,epoch:1}}
fn view()->ViewRect{ViewRect{min:GridPosition::default(),max:GridPosition{x:8192,y:8192}}}
fn burst(pulses:u16)->(BattleRuntime,Vec<EntityId>){
 let movement=MovementRuntime::new(CollisionMap::new(GridPosition::default(),n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();
 let mut b=BattleRuntime::with_hit_capacity(movement,65,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:8,..ChasePolicy::default()},256).unwrap();
 b.configure_effect_work_limit(n(4096)).unwrap();let mut entities=vec![];
 for id in 1..=65{entities.push(b.attach(t(id),GridPosition{x:1000+id as i32,y:1000},0,10_000,n(10_000),TargetedAttack{skill:1,timing_ms:CadenceTiming{cooldown:10_000,recovery:None},windup_ms:1000,range:1000,damage:n(1),require_sight:false}).unwrap());}
 for index in 0..4096{b.apply_periodic(PeriodicEffect{source:entities[0],target:entities[1+index/64],key:(index%64)as u16,kind:PeriodicKind::Damage,amount:n(1),first_delay:1000,interval:NonZeroU16::new(1000).unwrap(),pulses:NonZeroU16::new(pulses).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap();}
 b.submit(t(1),1,BattleInput::Attack(entities[1])).unwrap();(b,entities)
}
#[test]
fn admitted_burst_fits_healthy_subscription_and_delivers_every_event(){
 let(mut b,entities)=burst(1);let mut v=BattleVisibility::for_battle(100,1,&b).unwrap();
 let(tx,mut rx)=mpsc::channel(2);let(id,stream)=v.attach(view(),tx).unwrap();
 let mut client=CombatSet::new(stream);let mut motion=Replica::new(stream);let mut expected=vec![];let mut received=vec![];
 for tick in 1..=21{
  b.step().unwrap();expected.extend_from_slice(b.timeline());v.capture(&mut b).unwrap();
  assert!(v.faults().is_empty(),"tick{tick}: {:?}",v.faults());b.clear_feedback();
  for _ in 0..96{
   v.poll(tick*50,&mut NetworkBudget{work:8,bytes:65536}).unwrap();
   assert!(v.notices().is_empty());
   while let Ok(packet)=rx.try_recv(){
    let ack=if packet.starts_with(b"IC"){let update=client.apply(&packet).unwrap();received.extend(update.events);update.acknowledgement}else{motion.apply(&packet).unwrap().acknowledgement()};
    v.acknowledge(id,&ack).unwrap();
   }
  }
 }
 assert_eq!(expected.len(),4098);assert_eq!(received,expected);
 assert_eq!(client.vital(entities[1]).unwrap().health.unwrap().current,9935);
 assert_eq!(b.movement().tick().0,21);
}
#[test]
fn slow_subscription_is_bounded_while_fast_client_completes_and_reconnects(){
 let(mut b,entities)=burst(2);let mut v=BattleVisibility::for_battle(100,2,&b).unwrap();
 let(slow_tx,_slow_rx)=mpsc::channel(1);let(slow,old_stream)=v.attach(view(),slow_tx).unwrap();
 let(tx,mut rx)=mpsc::channel(2);let(fast,stream)=v.attach(view(),tx).unwrap();
 let mut client=CombatSet::new(stream);let mut motion=Replica::new(stream);
 let(mut expected,mut received,mut faults,mut peak)=(vec![],vec![],0,0);
 for tick in 1..=41{
  b.step().unwrap();expected.extend_from_slice(b.timeline());v.capture(&mut b).unwrap();
  if !v.faults().is_empty(){
   assert_eq!(v.faults(),&[(slow,NetworkError::Sync(CombatSyncError::EventBackpressure))]);
   assert_eq!(tick,40);faults+=1;drop(v.remove(slow).unwrap());
  }
  b.clear_feedback();peak=peak.max(v.retained_payload_capacity_bytes());
  for _ in 0..96{
   v.poll(tick*50,&mut NetworkBudget{work:16,bytes:65536}).unwrap();assert!(v.notices().is_empty());
   while let Ok(packet)=rx.try_recv(){
    let ack=if packet.starts_with(b"IC"){let update=client.apply(&packet).unwrap();received.extend(update.events);update.acknowledgement}else{motion.apply(&packet).unwrap().acknowledgement()};
    v.acknowledge(fast,&ack).unwrap();
   }
  }
 }
 assert_eq!(faults,1);assert_eq!(received,expected);assert_eq!(received.len(),8194);
 assert_eq!(client.vital(entities[1]).unwrap().health.unwrap().current,9871);
 assert!(peak<16*1024*1024,"bounded two-subscriber payload: {peak}");
 let(tx,mut rx)=mpsc::channel(2);let(new,stream)=v.attach(view(),tx).unwrap();assert_ne!(stream,old_stream);
 assert!(v.acknowledge(slow,&[0;20]).is_err());
 let mut restored=CombatSet::new(stream);let mut motion=Replica::new(stream);b.step().unwrap();v.capture(&mut b).unwrap();assert!(v.faults().is_empty());
 for _ in 0..16{
  v.poll(2101,&mut NetworkBudget{work:16,bytes:65536}).unwrap();
  while let Ok(packet)=rx.try_recv(){let ack=if packet.starts_with(b"IC"){let update=restored.apply(&packet).unwrap();assert!(update.events.is_empty(),"reconnect restores current state, not discarded animation history");update.acknowledgement}else{motion.apply(&packet).unwrap().acknowledgement()};v.acknowledge(new,&ack).unwrap();}
 }
 assert_eq!(restored.vital(entities[1]).unwrap().health,client.vital(entities[1]).unwrap().health);
}
