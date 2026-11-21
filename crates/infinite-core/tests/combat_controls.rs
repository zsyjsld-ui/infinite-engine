use infinite_core::*;
use std::num::NonZeroU32;

fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn view()->ViewRect{ViewRect{min:GridPosition{x:-256,y:-256},max:GridPosition{x:256,y:256}}}
fn setup()->(World,EntityId,EntityId){let mut w=World::default();let a=w.spawn(GridPosition::default()).unwrap();let b=w.spawn(GridPosition{x:64,y:0}).unwrap();for e in [a,b]{w.configure_health(e,100,n(100)).unwrap();}w.advance_tick().unwrap();(w,a,b)}
fn effect(generation:u32)->EffectId{EffectId(TickTaskId{index:3,generation})}
fn applied(a:EntityId,b:EntityId,at:u64,until:u64)->CombatFeedback{CombatFeedback{tick:Tick(at),attacker:a,target:b,kind:CombatFeedbackKind::ControlApplied{effect:effect(1),kind:ControlKind::Slow,move_bps:2500,expires_at:Tick(until)}}}
fn ended(a:EntityId,b:EntityId,at:u64,reason:EffectEnd)->CombatFeedback{CombatFeedback{tick:Tick(at),attacker:a,target:b,kind:CombatFeedbackKind::ControlEnded{effect:effect(1),kind:ControlKind::Slow,reason}}}
fn frame(w:&World,events:&[CombatFeedback])->CombatFrame{let mut f=CombatFrame::new_milliseconds(n(512));f.capture_milliseconds(w,&[],events).unwrap();f}
fn packet(f:&CombatFrame)->Vec<u8>{let mut s=CombatSyncSender::new_controls_milliseconds(11,CombatSyncConfig::default()).unwrap();s.observe(f,view()).unwrap();s.prepare().unwrap().unwrap().to_vec()}

#[test]
fn sub_frame_start_refresh_end_and_recycled_identity_survive_without_component_snapshot(){
    let(w,a,b)=setup();let mut hard=applied(a,b,37,43);hard.kind=CombatFeedbackKind::ControlApplied{effect:effect(2),kind:ControlKind::Stun,move_bps:0,expires_at:Tick(43)};
    let mut hard_end=ended(a,b,43,EffectEnd::Expired);hard_end.kind=CombatFeedbackKind::ControlEnded{effect:effect(2),kind:ControlKind::Stun,reason:EffectEnd::Expired};
    let events=[applied(a,b,1,17),applied(b,b,10,30),ended(b,b,30,EffectEnd::Manual),hard,hard_end];
    let bytes=packet(&frame(&w,&events));assert_eq!(bytes[2],8);assert_eq!(bytes[3]&2,0);
    let mut r=CombatReplica::new_controls_milliseconds(11);assert_eq!(r.apply(&bytes).unwrap().events,5);assert_eq!(r.drain_feedback().collect::<Vec<_>>(),events);
    assert!(r.states().iter().all(|s|s.health.unwrap().current==100&&s.windup.is_none()));assert!(r.apply(&bytes).unwrap().duplicate);assert_eq!(r.drain_feedback().count(),0);
}

#[test]
fn exact_deadlines_select_time_scale_and_all_reasons_roundtrip(){
    let(w,a,b)=setup();for until in [100,101]{let e=applied(a,b,50,until);let bytes=packet(&frame(&w,&[e]));assert_eq!(bytes[3]&2,if until==100{2}else{0});let mut r=CombatReplica::new_controls_milliseconds(11);r.apply(&bytes).unwrap();assert_eq!(r.drain_feedback().collect::<Vec<_>>(),[e]);}
    let reasons=[EffectEnd::Completed,EffectEnd::Expired,EffectEnd::Manual,EffectEnd::SourceGone,EffectEnd::TargetDepleted,EffectEnd::ResourceDepleted,EffectEnd::StateUnavailable,EffectEnd::PolicyDenied];
    let events:Vec<_>=reasons.into_iter().map(|reason|ended(a,b,50,reason)).collect();let mut r=CombatReplica::new_controls_milliseconds(11);r.apply(&packet(&frame(&w,&events))).unwrap();assert_eq!(r.drain_feedback().collect::<Vec<_>>(),events);
}

#[test]
fn controls_require_explicit_v8_sender_and_receiver(){
    let(w,a,b)=setup();let f=frame(&w,&[applied(a,b,1,17)]);
    for mut s in [CombatSyncSender::new_milliseconds(11,CombatSyncConfig::default()).unwrap(),CombatSyncSender::new_reactions_milliseconds(11,CombatSyncConfig::default()).unwrap()]{assert_eq!(s.observe(&f,view()),Err(CombatSyncError::UnsupportedFeedback));assert!(matches!(s.prepare(),Err(CombatSyncError::State(SyncError::NoFrame))));}
    let bytes=packet(&f);for mut r in [CombatReplica::new(11),CombatReplica::new_milliseconds(11),CombatReplica::new_reactions_milliseconds(11)]{assert!(r.apply(&bytes).is_err());assert!(r.states().is_empty());}
    for version in [1,2,3,4,5,6,7]{let mut bad=bytes.clone();bad[2]=version;let mut r=CombatReplica::new_controls_milliseconds(11);assert!(r.apply(&bad).is_err());assert!(r.states().is_empty());}
}

#[test]
fn ordinary_v7_work_has_identical_v8_payload_bytes_and_cache_capacities(){
    let(w,a,b)=setup();for at in [37,50]{let events=[CombatFeedback{tick:Tick(at),attacker:a,target:b,kind:CombatFeedbackKind::WindupStarted{started_at:Tick(at),hit_at:Tick(at+100)}},CombatFeedback{tick:Tick(at),attacker:a,target:b,kind:CombatFeedbackKind::Hit{damage:3,remaining:97}},CombatFeedback{tick:Tick(at),attacker:b,target:a,kind:CombatFeedbackKind::ReflectedHit{damage:1,remaining:99}}];let f=frame(&w,&events);
        let mut v7=CombatSyncSender::new_reactions_milliseconds(11,CombatSyncConfig::default()).unwrap();let mut v8=CombatSyncSender::new_controls_milliseconds(11,CombatSyncConfig::default()).unwrap();v7.observe(&f,view()).unwrap();v8.observe(&f,view()).unwrap();let old=v7.prepare().unwrap().unwrap().to_vec();let mut new=v8.prepare().unwrap().unwrap().to_vec();assert_eq!(new[2],8);new[2]=7;assert_eq!(old,new);assert_eq!(v7.retained_payload_capacity_bytes(),v8.retained_payload_capacity_bytes());
    }
}

#[test]
fn visible_target_gets_control_end_after_source_leaves_without_hidden_identity(){
 let(mut w,a,b)=setup();let target_view=ViewRect{min:GridPosition{x:32,y:-128},max:GridPosition{x:128,y:128}};let mut f=frame(&w,&[applied(a,b,1,70)]);let mut s=CombatSyncSender::new_controls_milliseconds(11,CombatSyncConfig::default()).unwrap();let mut r=CombatReplica::new_controls_milliseconds(11);
 s.observe(&f,target_view).unwrap();let ack=r.apply(s.prepare().unwrap().unwrap()).unwrap().acknowledgement();let first=r.drain_feedback().collect::<Vec<_>>();assert_eq!(first,[applied(b,b,1,70)]);assert!(r.states().iter().all(|row|row.entity!=a));s.acknowledge_packet(&ack).unwrap();
 w.despawn(a).unwrap();w.advance_tick().unwrap();f.capture_milliseconds(&w,&[],&[ended(a,b,70,EffectEnd::Expired)]).unwrap();s.observe(&f,target_view).unwrap();r.apply(s.prepare().unwrap().unwrap()).unwrap();assert_eq!(r.drain_feedback().collect::<Vec<_>>(),[ended(b,b,70,EffectEnd::Expired)]);
 let mut hidden=CombatSyncSender::new_controls_milliseconds(12,CombatSyncConfig::default()).unwrap();hidden.observe(&f,ViewRect{min:GridPosition{x:-128,y:-128},max:GridPosition{x:0,y:0}}).unwrap();let mut hidden_r=CombatReplica::new_controls_milliseconds(12);hidden_r.apply(hidden.prepare().unwrap().unwrap()).unwrap();assert_eq!(hidden_r.drain_feedback().count(),0);
}

#[test]
fn malformed_control_payloads_and_flags_do_not_commit_state_or_events(){
    let(w,a,b)=setup();let event=applied(a,b,1,17);let bytes=packet(&frame(&w,&[event]));
    // tag, age, source(2), target(2), effect(2), kind, strength(2), duration.
    let tag=bytes.len()-12;assert_eq!(bytes[tag],64);let mut variants=vec![];
    for value in [64|32,64|128,66,67,64|4,64|8,64|16]{let mut bad=bytes.clone();bad[tag]=value;variants.push(bad);}
    let mut bad=bytes.clone();bad[tag+8]=4;variants.push(bad);
    let mut bad=bytes.clone();bad[tag+8]=1;variants.push(bad); // Hard control cannot carry a movement multiplier.
    let mut bad=bytes.clone();*bad.last_mut().unwrap()=0;variants.push(bad);
    let mut bad=bytes.clone();bad[tag+9]=0;bad.remove(tag+10);variants.push(bad); // Slow requires nonzero strength.
    let end=packet(&frame(&w,&[ended(a,b,17,EffectEnd::Expired)]));let mut bad=end.clone();*bad.last_mut().unwrap()=8;variants.push(bad);
    for len in 0..bytes.len(){variants.push(bytes[..len].to_vec());}
    let mut r=CombatReplica::new_controls_milliseconds(11);for bad in variants{assert!(r.apply(&bad).is_err());assert!(r.states().is_empty());assert_eq!(r.sequence(),0);assert_eq!(r.drain_feedback().count(),0);}
    r.apply(&bytes).unwrap();assert_eq!(r.drain_feedback().collect::<Vec<_>>(),[event]);
}

#[test]
fn split_ack_retry_backpressure_and_visibility_keep_control_and_hit_order(){
    let(mut w,a,b)=setup();let events=[applied(a,b,1,17),ended(a,b,17,EffectEnd::Expired),CombatFeedback{tick:Tick(17),attacker:a,target:b,kind:CombatFeedbackKind::Hit{damage:5,remaining:95}}];
    let mut f=frame(&w,&events);let mut s=CombatSyncSender::new_controls_milliseconds(11,CombatSyncConfig{pending_events:3,events_per_packet:1}).unwrap();let mut r=CombatReplica::new_controls_milliseconds(11);s.observe(&f,view()).unwrap();
    let first=s.prepare().unwrap().unwrap().to_vec();let ack=r.apply(&first).unwrap().acknowledgement();assert_eq!(r.drain_feedback().collect::<Vec<_>>(),[events[0]]);assert!(r.apply(&first).unwrap().duplicate);assert_eq!(r.drain_feedback().count(),0);
    w.advance_tick().unwrap();f.capture_milliseconds(&w,&[],&[applied(a,b,51,67)]).unwrap();assert_eq!(s.observe(&f,view()),Err(CombatSyncError::EventBackpressure));assert_eq!(s.pending_packet().unwrap(),first);s.acknowledge_packet(&ack).unwrap();
    for event in &events[1..]{let bytes=s.prepare().unwrap().unwrap().to_vec();let ack=r.apply(&bytes).unwrap().acknowledgement();assert_eq!(r.drain_feedback().collect::<Vec<_>>(),[*event]);s.acknowledge_packet(&ack).unwrap();}
    s.observe(&f,view()).unwrap();let bytes=s.prepare().unwrap().unwrap().to_vec();r.apply(&bytes).unwrap();assert_eq!(r.drain_feedback().collect::<Vec<_>>(),[applied(a,b,51,67)]);
    let mut hidden=CombatSyncSender::new_controls_milliseconds(12,CombatSyncConfig::default()).unwrap();hidden.observe(&f,ViewRect{min:GridPosition{x:1000,y:1000},max:GridPosition{x:2000,y:2000}}).unwrap();let mut r=CombatReplica::new_controls_milliseconds(12);r.apply(hidden.prepare().unwrap().unwrap()).unwrap();assert!(r.states().is_empty());assert_eq!(r.drain_feedback().count(),0);
}

#[test]
fn invalid_trusted_control_states_are_rejected_before_capture_advances(){
    let(w,a,b)=setup();let mut f=CombatFrame::new_milliseconds(n(512));for (kind,bps,end) in [(ControlKind::Slow,0,17),(ControlKind::Slow,10001,17),(ControlKind::Freeze,1,17),(ControlKind::Slow,100,1)]{let mut e=applied(a,b,1,17);e.kind=CombatFeedbackKind::ControlApplied{effect:effect(1),kind,move_bps:bps,expires_at:Tick(end)};assert_eq!(f.capture_milliseconds(&w,&[],&[e]),Err(SyncError::Malformed));}
    f.capture_milliseconds(&w,&[],&[applied(a,b,1,17)]).unwrap();assert!(!packet(&f).is_empty());
}

#[test]
fn wide_effect_ids_and_deadlines_cross_encoder_buffers_losslessly(){
    let(w,a,b)=setup();let events:Vec<_>=(0..MAX_COMBAT_EVENTS_PER_PACKET).map(|i|CombatFeedback{tick:Tick(1),attacker:a,target:b,kind:CombatFeedbackKind::ControlApplied{effect:EffectId(TickTaskId{index:u32::MAX-i as u32,generation:u32::MAX}),kind:ControlKind::Slow,move_bps:10_000,expires_at:Tick(u64::MAX)}}).collect();
    let bytes=packet(&frame(&w,&events));assert!(bytes.len()>4096);assert!(bytes.len()<=MAX_COMBAT_SYNC_PACKET_BYTES);let mut r=CombatReplica::new_controls_milliseconds(11);r.apply(&bytes).unwrap();assert_eq!(r.drain_feedback().collect::<Vec<_>>(),events);
}

#[test]
fn partial_writes_lost_ack_and_new_stream_preserve_v8(){
    let(w,a,b)=setup();let events=[applied(a,b,1,17),ended(a,b,17,EffectEnd::Expired)];let f=frame(&w,&events);
    let config=NetworkConfig{connections:1,quantum_bytes:7,retry_ms:10,ack_timeout_ms:1000,..Default::default()};let mut net=CombatConnections::new_controls_milliseconds(100,config).unwrap();let id=net.connect().unwrap();let mut stale_ack:Option<[u8;20]>=None;
    for round in 0..2{
        if round!=0{net.detach(id).unwrap();net.reset_replica(id).unwrap();net.resume(id).unwrap();assert!(net.acknowledge(id,&stale_ack.unwrap()).is_err());}
        let stream=net.status(id).unwrap().stream;net.observe(id,&f,view()).unwrap();let mut r=CombatReplica::new_controls_milliseconds(stream);let mut first=vec![];
        for retry in 0..2{
            let mut bytes=vec![];let now=round*100+retry*10;
            for _ in 0..1000{
                net.poll(now,&mut NetworkBudget{work:1,bytes:7},&mut vec![],|peer,data|{assert_eq!(peer,id);assert!(data.len()<=7);bytes.extend_from_slice(data);WriteProgress::Written(data.len())}).unwrap();
                if bytes.len()>=4{let size=u32::from_le_bytes(bytes[..4].try_into().unwrap())as usize;if bytes.len()==size+4{break;}}
            }
            assert_eq!(u32::from_le_bytes(bytes[..4].try_into().unwrap())as usize+4,bytes.len());assert_eq!(bytes[6],8);
            let report=r.apply(&bytes[4..]).unwrap();assert_eq!(report.duplicate,retry!=0);
            if retry==0{assert_eq!(r.drain_feedback().collect::<Vec<_>>(),events);first=bytes;}else{assert_eq!(bytes,first);assert_eq!(r.drain_feedback().count(),0);let ack=report.acknowledgement();net.acknowledge(id,&ack).unwrap();stale_ack=Some(ack);}
        }
    }
}
