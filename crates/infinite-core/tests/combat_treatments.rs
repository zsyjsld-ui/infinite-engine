use infinite_core::*;
use std::num::NonZeroU32;
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn view()->ViewRect{ViewRect{min:GridPosition{x:-256,y:-256},max:GridPosition{x:256,y:256}}}
fn setup()->(World,EntityId,EntityId){let mut w=World::default();let a=w.spawn(GridPosition::default()).unwrap();let b=w.spawn(GridPosition{x:64,y:0}).unwrap();for e in [a,b]{w.configure_health(e,100,n(100)).unwrap();}w.advance_tick().unwrap();(w,a,b)}
fn heal(a:EntityId,b:EntityId,at:u64,amount:u32,remaining:u32)->CombatFeedback{CombatFeedback{tick:Tick(at),attacker:a,target:b,kind:CombatFeedbackKind::Treatment{skill:13,amount,remaining}}}
fn frame(w:&World,events:&[CombatFeedback])->CombatFrame{let mut f=CombatFrame::new_milliseconds(n(512));f.capture_milliseconds(w,&[],events).unwrap();f}
fn packet(f:&CombatFrame)->Vec<u8>{let mut s=CombatSyncSender::new_treatments_milliseconds(11,CombatSyncConfig::default()).unwrap();s.observe(f,view()).unwrap();s.prepare().unwrap().unwrap().to_vec()}

#[test]fn treatment_interleaves_with_damage_control_and_death_without_replay(){
    let(w,a,b)=setup();let events=[
        CombatFeedback{tick:Tick(37),attacker:a,target:b,kind:CombatFeedbackKind::Hit{damage:80,remaining:20}},
        heal(b,b,37,40,60),heal(a,b,37,0,60),
        CombatFeedback{tick:Tick(37),attacker:a,target:b,kind:CombatFeedbackKind::ControlApplied{effect:EffectId(TickTaskId{index:2,generation:7}),kind:ControlKind::Stun,move_bps:0,expires_at:Tick(43)}},
        CombatFeedback{tick:Tick(38),attacker:a,target:b,kind:CombatFeedbackKind::Hit{damage:60,remaining:0}},
        CombatFeedback{tick:Tick(38),attacker:b,target:a,kind:CombatFeedbackKind::ReflectedHit{damage:5,remaining:95}},
        CombatFeedback{tick:Tick(38),attacker:a,target:b,kind:CombatFeedbackKind::Ended(CombatEndReason::TargetDepleted)},
    ];
    let bytes=packet(&frame(&w,&events));assert_eq!(bytes[2],9);assert_eq!(bytes[3]&2,0);
    let mut r=CombatReplica::new_treatments_milliseconds(11);assert_eq!(r.apply(&bytes).unwrap().events,events.len());assert_eq!(r.drain_feedback().collect::<Vec<_>>(),events);assert!(r.apply(&bytes).unwrap().duplicate);assert_eq!(r.drain_feedback().count(),0);
    // Event HP is historical and must not overwrite the final captured state.
    assert!(r.states().iter().all(|s|s.health.unwrap().current==100));
}
#[test]fn v9_preserves_common_bytes_and_v8_explicitly_rejects_treatments(){
    let(w,a,b)=setup();let e=CombatFeedback{tick:Tick(50),attacker:a,target:b,kind:CombatFeedbackKind::Hit{damage:1,remaining:99}};let f=frame(&w,&[e]);
    let mut old=CombatSyncSender::new_controls_milliseconds(11,CombatSyncConfig::default()).unwrap();old.observe(&f,view()).unwrap();let prior=old.prepare().unwrap().unwrap().to_vec();let mut next=packet(&f);assert_eq!(next[2],9);next[2]=8;assert_eq!(next,prior);
    let f=frame(&w,&[heal(a,b,50,0,100)]);let mut old=CombatSyncSender::new_controls_milliseconds(11,CombatSyncConfig::default()).unwrap();assert_eq!(old.observe(&f,view()),Err(CombatSyncError::UnsupportedFeedback));
    let bytes=packet(&f);assert!(CombatReplica::new_controls_milliseconds(11).apply(&bytes).is_err());
    for version in 1..9{let mut bad=bytes.clone();bad[2]=version;assert!(CombatReplica::new_treatments_milliseconds(11).apply(&bad).is_err());}
}
#[test]fn malformed_treatment_payload_is_rejected_atomically(){
    let(w,a,b)=setup();let good=packet(&frame(&w,&[heal(a,b,50,4,10)]));
    // Independent minimal packet: no state rows, one event, no reused fields.
    let mut base=good[..40].to_vec();base[36..38].copy_from_slice(&0u16.to_le_bytes());base.push(0);
    let variants:Vec<Vec<u8>>=vec![vec![67,0,0,0,1,0,13,4,10],vec![98,0,0,0,1,0,13,4,10],vec![66,0,0,0,1,0,0x80,0x80,4,4,10],vec![66,0,0,0,1,0,13,11,10],vec![66,0,0,0,1,0,13,0,0],vec![70,0,0,0,1,0,13,4,10],vec![66,0,0,0,1,0,13,4]];
    let mut r=CombatReplica::new_treatments_milliseconds(11);
    for payload in variants{let mut bad=base.clone();bad.extend(payload);assert!(r.apply(&bad).is_err());assert_eq!(r.sequence(),0);assert!(r.states().is_empty());assert_eq!(r.drain_feedback().count(),0);}
    r.apply(&good).unwrap();assert_eq!(r.drain_feedback().collect::<Vec<_>>(),[heal(a,b,50,4,10)]);
    let mut f=CombatFrame::new_milliseconds(n(512));for bad in [heal(a,b,50,1,0),heal(a,b,50,11,10)]{assert_eq!(f.capture_milliseconds(&w,&[],&[bad]),Err(SyncError::Malformed));}f.capture_milliseconds(&w,&[],&[heal(a,b,50,4,10)]).unwrap();
}
#[test]fn visible_recipient_keeps_heal_feedback_without_leaking_hidden_healer(){
    let(w,a,b)=setup();let f=frame(&w,&[heal(a,b,50,20,100)]);
    let only_target=ViewRect{min:GridPosition{x:32,y:-128},max:GridPosition{x:128,y:128}};
    let mut s=CombatSyncSender::new_treatments_milliseconds(11,CombatSyncConfig::default()).unwrap();s.observe(&f,only_target).unwrap();let mut r=CombatReplica::new_treatments_milliseconds(11);r.apply(s.prepare().unwrap().unwrap()).unwrap();assert_eq!(r.drain_feedback().collect::<Vec<_>>(),[heal(b,b,50,20,100)]);assert!(r.states().iter().all(|s|s.entity!=a));
    let mut hidden=CombatSyncSender::new_treatments_milliseconds(12,CombatSyncConfig::default()).unwrap();hidden.observe(&f,ViewRect{min:GridPosition{x:-128,y:-128},max:GridPosition{x:0,y:128}}).unwrap();let mut r=CombatReplica::new_treatments_milliseconds(12);r.apply(hidden.prepare().unwrap().unwrap()).unwrap();assert_eq!(r.drain_feedback().count(),0);
}
#[test]fn treatment_queue_backpressure_and_lost_ack_preserve_exact_order(){
    let(mut w,a,b)=setup();let events=[heal(a,b,1,10,20),heal(b,b,2,0,20)];let mut f=frame(&w,&events);
    let mut s=CombatSyncSender::new_treatments_milliseconds(11,CombatSyncConfig{pending_events:2,events_per_packet:1}).unwrap();let mut r=CombatReplica::new_treatments_milliseconds(11);s.observe(&f,view()).unwrap();let first=s.prepare().unwrap().unwrap().to_vec();let ack=r.apply(&first).unwrap().acknowledgement();assert_eq!(r.drain_feedback().collect::<Vec<_>>(),events[..1]);
    w.advance_tick().unwrap();f.capture_milliseconds(&w,&[],&[heal(a,b,100,1,21)]).unwrap();assert_eq!(s.observe(&f,view()),Err(CombatSyncError::EventBackpressure));assert_eq!(s.pending_packet().unwrap(),first);
    assert!(r.apply(&first).unwrap().duplicate);assert_eq!(r.drain_feedback().count(),0);s.acknowledge_packet(&ack).unwrap();let second=s.prepare().unwrap().unwrap().to_vec();let ack=r.apply(&second).unwrap().acknowledgement();assert_eq!(r.drain_feedback().collect::<Vec<_>>(),events[1..]);s.acknowledge_packet(&ack).unwrap();
    s.observe(&f,view()).unwrap();r.apply(s.prepare().unwrap().unwrap()).unwrap();assert_eq!(r.drain_feedback().collect::<Vec<_>>(),[heal(a,b,100,1,21)]);
}
#[test]fn maximum_width_treatments_cross_buffers_and_keep_same_cache_capacity(){
    let(w,a,b)=setup();let events:Vec<_>=(0..256).map(|_|CombatFeedback{tick:Tick(1),attacker:a,target:b,kind:CombatFeedbackKind::Treatment{skill:u16::MAX,amount:u32::MAX,remaining:u32::MAX}}).collect();let f=frame(&w,&events);let bytes=packet(&f);assert!(bytes.len()>2048&&bytes.len()<=MAX_COMBAT_SYNC_PACKET_BYTES);let mut r=CombatReplica::new_treatments_milliseconds(11);r.apply(&bytes).unwrap();assert_eq!(r.drain_feedback().collect::<Vec<_>>(),events);
    let f=frame(&w,&[]);let mut a=CombatSyncSender::new_controls_milliseconds(11,CombatSyncConfig::default()).unwrap();let mut b=CombatSyncSender::new_treatments_milliseconds(11,CombatSyncConfig::default()).unwrap();for sender in [&mut a,&mut b]{sender.observe(&f,view()).unwrap();sender.prepare().unwrap();}assert_eq!(a.retained_payload_capacity_bytes(),b.retained_payload_capacity_bytes());
}
#[test]fn partial_write_retransmission_and_reset_keep_v9(){
    let(w,a,b)=setup();let events=[heal(a,b,1,20,100)];let f=frame(&w,&events);
    let mut net=CombatConnections::new_treatments_milliseconds(100,NetworkConfig{connections:1,quantum_bytes:7,retry_ms:10,ack_timeout_ms:1000,..Default::default()}).unwrap();let id=net.connect().unwrap();let mut old_ack:Option<[u8;20]>=None;
    for round in 0..2{
        if round!=0{net.detach(id).unwrap();net.reset_replica(id).unwrap();net.resume(id).unwrap();assert!(net.acknowledge(id,&old_ack.unwrap()).is_err());}
        let stream=net.status(id).unwrap().stream;net.observe(id,&f,view()).unwrap();let mut r=CombatReplica::new_treatments_milliseconds(stream);let mut first=vec![];
        for retry in 0..2{
            let mut bytes=vec![];for _ in 0..1000{net.poll(round*100+retry*10,&mut NetworkBudget{work:1,bytes:7},&mut vec![],|peer,data|{assert_eq!(peer,id);bytes.extend_from_slice(data);WriteProgress::Written(data.len())}).unwrap();if bytes.len()>=4&&bytes.len()==u32::from_le_bytes(bytes[..4].try_into().unwrap())as usize+4{break;}}
            assert_eq!(bytes[6],9);let result=r.apply(&bytes[4..]).unwrap();assert_eq!(result.duplicate,retry!=0);
            if retry==0{assert_eq!(r.drain_feedback().collect::<Vec<_>>(),events);first=bytes;}else{assert_eq!(first,bytes);assert_eq!(r.drain_feedback().count(),0);let ack=result.acknowledgement();net.acknowledge(id,&ack).unwrap();old_ack=Some(ack);}
        }
    }
}
