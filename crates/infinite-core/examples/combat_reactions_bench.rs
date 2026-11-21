//! Comparable IC v6/v7/v8 codec work. Damage arithmetic and capture are outside
//! timers; v6 carries the same inverse hit without v7's reaction provenance.
use infinite_core::*;
use std::{hint::black_box,num::NonZeroU32,time::Instant};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn main(){
 let args:Vec<_>=std::env::args().collect();let treatments=args.get(1).map(String::as_str)==Some("v9");let controls=treatments||args.get(1).map(String::as_str)==Some("v8");let reactions=controls||args.get(1).map(String::as_str)==Some("v7");let exact=args.get(2).map(String::as_str)==Some("exact");
 let mut w=World::default();let mut entities=Vec::new();for i in 0..256{let e=w.spawn(GridPosition{x:(i%16)*64,y:(i/16)*64}).unwrap();w.configure_health(e,1_000_000,n(1_000_000)).unwrap();entities.push(e);}
 let view=ViewRect{min:GridPosition{x:0,y:0},max:GridPosition{x:1024,y:1024}};let mut f=CombatFrame::new_milliseconds(n(512));let config=CombatSyncConfig{events_per_packet:64,pending_events:4096};
 let mut s=if treatments{CombatSyncSender::new_treatments_milliseconds(1,config)}else if controls{CombatSyncSender::new_controls_milliseconds(1,config)}else if reactions{CombatSyncSender::new_reactions_milliseconds(1,config)}else{CombatSyncSender::new_milliseconds(1,config)}.unwrap();let mut r=if treatments{CombatReplica::new_treatments_milliseconds(1)}else if controls{CombatReplica::new_controls_milliseconds(1)}else if reactions{CombatReplica::new_reactions_milliseconds(1)}else{CombatReplica::new_milliseconds(1)};
 let mut expected=Vec::with_capacity(256);let mut received=Vec::with_capacity(256);let mut samples=Vec::new();let(mut send_ns,mut decode_ns,mut bytes,mut packets)=(0u128,0u128,0u64,0u64);let mut digest=0u64;
 for frame_index in 0..3200u32{
  w.advance_tick().unwrap();let tick=Tick(w.tick().0*50-if exact{13}else{0});expected.clear();received.clear();
  for pair in entities.chunks_exact(2){for direction in 0..2{let a=pair[direction];let b=pair[1-direction];let outcome=w.apply_damage(b,1).unwrap();let remaining=outcome.health.after.current;expected.push(CombatFeedback{tick,attacker:a,target:b,kind:if reactions&&direction==1{CombatFeedbackKind::ReflectedHit{damage:1,remaining}}else{CombatFeedbackKind::Hit{damage:1,remaining}}});}}
  f.capture_milliseconds(&w,&[],&expected).unwrap();let t=Instant::now();s.observe(&f,view).unwrap();let mut send=t.elapsed().as_nanos();let mut decode=0u128;let(mut frame_bytes,mut frame_packets)=(0u64,0u64);let mut first=true;
  while first||s.queued_events()>0{first=false;let t=Instant::now();let packet=s.prepare().unwrap().unwrap();send+=t.elapsed().as_nanos();frame_bytes+=packet.len()as u64+20;frame_packets+=1;
   let t=Instant::now();let applied=r.apply(black_box(packet)).unwrap();received.extend(r.drain_feedback());decode+=t.elapsed().as_nanos();let ack=applied.acknowledgement();let t=Instant::now();s.acknowledge_packet(&ack).unwrap();send+=t.elapsed().as_nanos();
  }
  // Complete ordered event and final-life checks deliberately outside timers.
  assert_eq!(received,expected);assert_eq!(frame_packets,4);assert_eq!(r.states().len(),entities.len());for row in r.states(){assert_eq!(row.health,Some(w.health(row.entity).unwrap()));}
  if frame_index>=200{send_ns+=send;decode_ns+=decode;bytes+=frame_bytes;packets+=frame_packets;for e in &received{let(CombatFeedbackKind::Hit{damage,remaining}|CombatFeedbackKind::ReflectedHit{damage,remaining})=e.kind else{unreachable!()};digest=digest.wrapping_add(e.tick.0+u64::from(e.attacker.index)*17+u64::from(e.target.index)*31+u64::from(damage)+u64::from(remaining));}if (frame_index-199)%100==0{samples.push((send_ns,decode_ns,bytes,packets));(send_ns,decode_ns,bytes,packets)=(0,0,0,0);}}
 }
 print!("{{\"version\":{},\"exact\":{},\"pairs\":128,\"warmup_frames\":200,\"sample_frames\":100,\"sender_capacity_bytes\":{},\"receiver_capacity_bytes\":{},\"frame_capacity_bytes\":{},\"digest\":{},\"samples\":[",if treatments{9}else if controls{8}else if reactions{7}else{6},exact,s.retained_payload_capacity_bytes(),r.retained_payload_capacity_bytes(),f.retained_payload_capacity_bytes(),digest);
 for(i,(send,decode,bytes,packets))in samples.iter().enumerate(){if i>0{print!(",");}print!("{{\"send_ns\":{send},\"decode_ns\":{decode},\"bytes_including_ack\":{bytes},\"packets\":{packets}}}");}println!("]}}");
}
