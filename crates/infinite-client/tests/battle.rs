use std::num::NonZeroU32;
use infinite_core::{GridPosition as P,CadenceGrace,CadenceTiming};
use infinite_runtime::{BattleRuntime,BattleInput as I,ControlToken as T,MovementRuntime,Config,ChasePolicy,TargetedAttack,Input};
use infinite_protocol::{asset::MapAsset,battle as wire,wire as motion};
use infinite_client::battle::BattleClient;
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn asset()->Vec<u8>{let mut b=vec![0;544];b[..8].copy_from_slice(b"IMAP\x01\x00\x03\x00");for(o,n)in[(8,64u32),(12,64),(16,768),(20,192)]{b[o..o+4].copy_from_slice(&n.to_le_bytes());}b}
fn token()->T{T{id:1,epoch:19}}
#[test]fn death_denial_retires_prediction_and_keeps_soft_correction_after_revive(){
 use infinite_core::{PeriodicEffect,PeriodicKind,PeriodicRefresh};use infinite_runtime::BattleError;use std::num::NonZeroU16;
 let(mut b,mut c,source)=setup();let owner=b.movement().view(1).unwrap().entity;
 b.apply_periodic(PeriodicEffect{source,target:owner,key:7,kind:PeriodicKind::Damage,amount:n(100),first_delay:1,interval:NonZeroU16::new(1000).unwrap(),pulses:NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap();b.step().unwrap();
 // The client has not received the death snapshot: its in-flight movement
 // is legitimate, then rejected at the authoritative command boundary.
 let input=I::Move(Input::Direction{x:32767,y:0});let command=c.command(1,input).unwrap();c.commit(&command,0).unwrap();let before=c.movement_mut().sample(50_000).unwrap();assert!(before.logical.x>2000);
 assert!(matches!(b.submit(token(),1,input),Err(BattleError::Dead)));c.receive(&wire::rejected(19,1,1),50_000).unwrap();receive(&b,&mut c);
 let stopped=c.movement_mut().sample(50_000).unwrap();assert_eq!(stopped.pending,0);assert_eq!(stopped.logical.x,2000);assert_eq!(stopped.presentation,before.presentation);assert!(c.movement().can_send());assert_eq!(c.metadata().unwrap().retired,1);
 b.revive(token(),n(100)).unwrap();assert!(matches!(b.submit(token(),1,input),Err(BattleError::Dead)));send(&mut b,&mut c,2,input);b.clear_feedback();b.step().unwrap();receive(&b,&mut c);assert!(c.movement_mut().sample(100_000).unwrap().authoritative.x>2000);
}
#[test]fn controlled_denial_retires_prediction_without_disconnect_or_teleport(){
 use infinite_core::{ControlKind,ControlSpec};use infinite_runtime::{ControlInterruption,BattleError};
 let(mut b,mut c,source)=setup();let input=I::Move(Input::Direction{x:32767,y:0});let command=c.command(1,input).unwrap();c.commit(&command,0).unwrap();
 b.apply_control(source,token(),ControlSpec{kind:ControlKind::Stun,duration_ms:n(50),move_bps:0},ControlInterruption::Pending).unwrap();assert!(matches!(b.submit(token(),1,input),Err(BattleError::Controlled)));
 c.receive(&wire::rejected(19,1,2),0).unwrap();let before=c.movement_mut().sample(50_000).unwrap();assert!(before.logical.x>2000);assert_eq!(before.pending,1);
 b.step().unwrap();receive(&b,&mut c);let stopped=c.movement_mut().sample(50_000).unwrap();assert_eq!(stopped.pending,0);assert_eq!(stopped.logical.x,2000);assert_eq!(stopped.presentation,before.presentation);assert!(c.movement().can_send());assert_eq!(c.metadata().unwrap().retired,1);assert_eq!(c.movement().authority().unwrap().processed_seq,0);
 assert!(matches!(b.submit(token(),1,input),Err(BattleError::Controlled)));c.receive(&wire::rejected(19,1,2),50_000).unwrap();
 send(&mut b,&mut c,2,input);b.clear_feedback();b.step().unwrap();receive(&b,&mut c);assert!(c.movement_mut().sample(100_000).unwrap().authoritative.x>2000);
}
fn setup()->(BattleRuntime,BattleClient,infinite_core::EntityId){
 let map=MapAsset::decode(&asset()).unwrap();let hash=map.hash;let r=MovementRuntime::new(map.map,Config::default()).unwrap();let mut b=BattleRuntime::new(r,2,CadenceGrace{maximum:80,divisor:n(10)},ChasePolicy{route_updates_per_step:2,..ChasePolicy::default()}).unwrap();let p=TargetedAttack{skill:0,timing_ms:CadenceTiming{cooldown:500,recovery:None},windup_ms:87,range:256,damage:n(10),require_sight:true};let owner=b.attach(token(),P{x:2000,y:2000},3200,100,n(100),p).unwrap();let target=b.attach(T{id:2,epoch:1},P{x:8000,y:2000},0,100,n(100),p).unwrap();let mut c=BattleClient::new(MapAsset::decode(&asset()).unwrap());c.receive(&wire::welcome(&wire::Welcome{epoch:19,actor:1,instance:17,map:hash,stream:100,owner,targets:vec![target]}).unwrap(),0).unwrap();receive(&b,&mut c);(b,c,target)
}
fn packet(b:&BattleRuntime)->Vec<u8>{wire::owner(b.view(1).unwrap().into(),&motion::state(b.movement().view(1).unwrap(),b.movement().checkpoint(1).unwrap().as_ref(),b.movement().tick().0*50_000)).unwrap()}
fn receive(b:&BattleRuntime,c:&mut BattleClient){c.receive(&packet(b),b.movement().tick().0*50_000).unwrap();}
fn send(b:&mut BattleRuntime,c:&mut BattleClient,seq:u64,i:I){let bytes=c.command(seq,i).unwrap();c.commit(&bytes,b.movement().tick().0*50_000).unwrap();let cmd=wire::decode_command(&bytes).unwrap();b.submit(token(),cmd.sequence,cmd.input).unwrap();}
#[test]fn application_requests_are_independent_retry_exact_bytes_and_deliver_once(){
 use infinite_protocol::application as a;use infinite_client::battle::Update;
 let(mut b,mut c,target)=setup();let request=c.application_command(1,1,7).unwrap();assert!(c.retry_application().unwrap().is_none());c.commit_application(&request).unwrap();assert_eq!(c.retry_application().unwrap(),Some(request.clone()));assert!(c.application_command(2,1,7).is_err());
 send(&mut b,&mut c,1,I::Attack(target));assert_eq!(c.movement().sent_sequence(),1);let reply=a::reply(&a::Reply::new(a::decode_command(&request).unwrap(),0,&[8,9]).unwrap()).unwrap();assert!(matches!(c.receive(&reply,0).unwrap(),Update::Application{duplicate:false,..}));assert!(c.retry_application().unwrap().is_none());assert!(matches!(c.receive(&reply,0).unwrap(),Update::Application{duplicate:true,..}));
 let next=c.application_command(2,1,7).unwrap();c.commit_application(&next).unwrap();assert!(matches!(c.receive(&reply,0).unwrap(),Update::Application{duplicate:true,..}));assert_eq!(c.retry_application().unwrap(),Some(next));assert_eq!(c.movement().sent_sequence(),1);
}
#[test]fn application_rejects_unsent_wrong_session_and_conflicting_reply(){
 use infinite_protocol::application as a;let(_,mut c,_)=setup();let command=a::Command{epoch:19,sequence:1,kind:1,argument:7};let reply=a::reply(&a::Reply::new(command,3,&[]).unwrap()).unwrap();assert!(c.receive(&reply,0).is_err());let request=c.application_command(1,1,7).unwrap();c.commit_application(&request).unwrap();let wrong=a::reply(&a::Reply::new(a::Command{epoch:20,..command},0,&[]).unwrap()).unwrap();assert!(c.receive(&wrong,0).is_err());assert!(c.retry_application().unwrap().is_some());c.receive(&reply,0).unwrap();let conflict=a::reply(&a::Reply::new(command,0,&[]).unwrap()).unwrap();assert!(c.receive(&conflict,0).is_err());c.disconnect().unwrap();assert!(c.application_command(1,1,7).is_err());assert!(c.receive(&reply,0).is_err());assert!(c.retry_application().unwrap().is_none());
}
#[test]fn attack_explicitly_retires_unexecuted_prediction_without_faking_execution_ack(){
 let(mut b,mut c,target)=setup();send(&mut b,&mut c,1,I::Move(Input::RouteGoal(P{x:1000,y:2000})));send(&mut b,&mut c,2,I::Attack(target));b.step().unwrap();receive(&b,&mut c);let s=c.movement_mut().sample(50_000).unwrap();assert_eq!(s.pending,0);assert!(s.authoritative.x>2000);assert_eq!(c.metadata().unwrap().retired,2);assert!(c.movement().authority().unwrap().intent_seq<2);let(e,t,r)=wire::decode_ack(c.acknowledgement().unwrap()).unwrap();assert_eq!((e,t,r),(19,1,2));
 send(&mut b,&mut c,3,I::Move(Input::RouteGoal(P{x:12000,y:2000})));send(&mut b,&mut c,4,I::CancelAttack);b.step().unwrap();receive(&b,&mut c);assert_eq!(c.metadata().unwrap().retired,2);assert_eq!(c.movement().authority().unwrap().intent_seq,3);assert_eq!(c.movement_mut().sample(100_000).unwrap().pending,0);
}
#[test]fn malformed_owner_and_old_protocol_cannot_advance_client_baseline(){
 let(mut b,mut c,target)=setup();send(&mut b,&mut c,1,I::Attack(target));b.step().unwrap();let mut p=packet(&b);p[8..16].copy_from_slice(&2u64.to_le_bytes());assert!(c.receive(&p,50_000).is_err());assert_eq!(c.movement().authority().unwrap().tick,0);receive(&b,&mut c);let inner=motion::state(b.movement().view(1).unwrap(),None,50_000);assert!(c.receive(&inner,50_000).is_err());let mut p=packet(&b);p[16..24].copy_from_slice(&2u64.to_le_bytes());assert!(c.receive(&p,50_000).is_err());assert_eq!(c.metadata().unwrap().received,1);
}
#[test]fn reconnect_resets_wire_sequence_but_keeps_same_world_identity(){
 let(mut b,mut c,target)=setup();send(&mut b,&mut c,1,I::Attack(target));b.step().unwrap();receive(&b,&mut c);let owner=c.owner().unwrap();c.disconnect().unwrap();b.renew(T{id:1,epoch:20}).unwrap();let hash=MapAsset::decode(&asset()).unwrap().hash;c.receive(&wire::welcome(&wire::Welcome{epoch:20,actor:1,instance:17,map:hash,stream:101,owner,targets:vec![target]}).unwrap(),50_000).unwrap();receive(&b,&mut c);assert_eq!(c.owner(),Some(owner));assert_eq!(c.movement().sent_sequence(),0);assert_eq!(c.metadata().unwrap().retired,0);
}
#[test]fn dynamic_actor_roster_removes_old_life_and_never_restores_bootstrap_targets(){
 use infinite_core::*;
 let(_,mut c,bootstrap)=setup();let mut w=World::default();let owner=w.spawn(P{x:0,y:0}).unwrap();let old=w.spawn(P{x:1,y:0}).unwrap();assert_eq!(old,bootstrap);
 let marker=ComponentRecord{key:ComponentKey{kind:ComponentKind::Actor,instance:0},scope:ComponentScope::Nearby,fields:ComponentFields::from_words(&[1,7,0,42,0]).unwrap()};
 assert!(w.set_component(owner,ComponentRecord{scope:ComponentScope::Owner,..marker}).is_err());w.set_component(old,marker).unwrap();
 let mut f=ComponentFrame::new(n(64));let mut s=ComponentSender::new_with_definitions(100,None);let view=ViewRect{min:P{x:-10,y:-10},max:P{x:10,y:10}};
 let deliver=|w:&mut World,f:&mut ComponentFrame,s:&mut ComponentSender,c:&mut BattleClient|{w.advance_tick().unwrap();f.capture(w).unwrap();let bytes=s.prepare(f,view).unwrap().unwrap().to_vec();let infinite_client::battle::Update::Components(report)=c.receive(&bytes,w.tick().0*50000).unwrap()else{panic!("component update")};s.acknowledge_packet(&report.acknowledgement()).unwrap();bytes};
 let first=deliver(&mut w,&mut f,&mut s,&mut c);assert_eq!(c.targets(),&[old]);c.receive(&first,50000).unwrap();assert_eq!(c.targets(),&[old]);
 w.despawn(old).unwrap();deliver(&mut w,&mut f,&mut s,&mut c);assert!(c.targets().is_empty());
 let fresh=w.spawn(P{x:1,y:0}).unwrap();assert_ne!(fresh,old);w.set_component(fresh,marker).unwrap();deliver(&mut w,&mut f,&mut s,&mut c);assert_eq!(c.targets(),&[fresh]);
 w.set_position(fresh,P{x:100,y:0}).unwrap();deliver(&mut w,&mut f,&mut s,&mut c);assert!(c.targets().is_empty());
 c.disconnect().unwrap();assert!(c.targets().is_empty());
}
#[test]fn online_player_candidates_exclude_owner_offline_hidden_and_unclassified_entities(){
 use infinite_core::*;let(_,mut c,_)=setup();let mut w=World::default();let owner=w.spawn(P{x:0,y:0}).unwrap();let player=w.spawn(P{x:1,y:0}).unwrap();let npc=w.spawn(P{x:2,y:0}).unwrap();let unknown=w.spawn(P{x:3,y:0}).unwrap();
 let marker=|class,online|if class==1{ActorState::Npc{species:n(7),ordinal:0,group:42}.record()}else{ComponentRecord{key:ComponentKey{kind:ComponentKind::Actor,instance:0},scope:ComponentScope::Nearby,fields:ComponentFields::from_words(&[class,0,0,0,0,2,online]).unwrap()}};
 for(e,kind)in[(owner,2),(player,2),(npc,1),(unknown,99)]{w.set_component(e,marker(kind,1)).unwrap();}
 let mut f=ComponentFrame::new(n(64));let mut s=ComponentSender::new_with_definitions(100,Some(owner));let view=ViewRect{min:P{x:-10,y:-10},max:P{x:10,y:10}};
 let deliver=|w:&mut World,f:&mut ComponentFrame,s:&mut ComponentSender,c:&mut BattleClient|{w.advance_tick().unwrap();f.capture(w).unwrap();let bytes=s.prepare(f,view).unwrap().unwrap().to_vec();let infinite_client::battle::Update::Components(report)=c.receive(&bytes,w.tick().0*50000).unwrap()else{panic!("component update")};s.acknowledge_packet(&report.acknowledgement()).unwrap();bytes};
 let first=deliver(&mut w,&mut f,&mut s,&mut c);assert_eq!(c.targets(),&[player,npc]);c.receive(&first,50000).unwrap();assert_eq!(c.targets(),&[player,npc]);
 w.set_component(player,marker(2,0)).unwrap();deliver(&mut w,&mut f,&mut s,&mut c);assert_eq!(c.targets(),&[npc]);w.set_component(player,marker(2,1)).unwrap();deliver(&mut w,&mut f,&mut s,&mut c);assert_eq!(c.targets(),&[player,npc]);
 w.set_position(player,P{x:100,y:0}).unwrap();deliver(&mut w,&mut f,&mut s,&mut c);assert_eq!(c.targets(),&[npc]);w.set_position(player,P{x:1,y:0}).unwrap();deliver(&mut w,&mut f,&mut s,&mut c);assert_eq!(c.targets(),&[player,npc]);
 w.despawn(player).unwrap();let next=w.spawn(P{x:1,y:0}).unwrap();assert_ne!(next,player);w.set_component(next,marker(2,1)).unwrap();deliver(&mut w,&mut f,&mut s,&mut c);assert!(c.targets().contains(&next));assert!(!c.targets().contains(&player));assert!(!c.targets().contains(&owner));
 let summon=w.spawn(P{x:4,y:0}).unwrap();w.set_component(summon,ActorState::Summon{species:n(7),phase:ActorPhase::Appearing}.record()).unwrap();deliver(&mut w,&mut f,&mut s,&mut c);
 assert!(!c.targets().contains(&summon));assert!(c.actors().contains(&(summon,ActorState::Summon{species:n(7),phase:ActorPhase::Appearing})));
 w.set_component(summon,ActorState::Summon{species:n(7),phase:ActorPhase::Active}.record()).unwrap();deliver(&mut w,&mut f,&mut s,&mut c);assert!(c.targets().contains(&summon));
 w.set_component(summon,marker(99,1)).unwrap();deliver(&mut w,&mut f,&mut s,&mut c);assert!(!c.targets().contains(&summon));assert!(!c.actors().iter().any(|(id,_)|*id==summon));
 c.disconnect().unwrap();assert!(c.actors().is_empty());
}

#[test]
fn extended_application_retries_preserve_the_full_tower_id_and_coordinates() {
    use infinite_protocol::application::Request;
    let (_,mut client,_)=setup();
    let bytes=client.application_request(1,103,(511<<16)|256,Some(u16::MAX)).unwrap();
    client.commit_application(&bytes).unwrap();
    assert_eq!(client.retry_application().unwrap().unwrap(),bytes);
    let request=Request::decode(&bytes).unwrap();
    assert_eq!(request.extra,Some(u16::MAX));
    assert_eq!(request.command.argument,(511<<16)|256);
}

#[test]
fn wave2_extended_cast_variable_na01_and_private_ib01_bundle_ack() {
    use infinite_client::battle::Update;
    use infinite_protocol::{
        application::{self, AnyRequest, Reply},
        battle::{self, ChargeAction, ExtendedBattleInput},
        bundle::{self, CombinedAck, ACK_MASK_PRIVATE_IB01},
        private_delta::{PrivateDeltaFrame, PRIVATE_FLAG_SNAPSHOT},
    };

    let (b, mut client, target) = setup();

    // 1. Extended 40B NB01 CastPoint / CastDirection / CastEntity / Charge(Start -> Cancel -> Fire)
    let cast_inputs = [
        ExtendedBattleInput::CastPoint { skill_id: 201, flags: 1, aim_x: 3200, aim_y: 2400 },
        ExtendedBattleInput::CastDirection { skill_id: 202, flags: 0, dx: 23169, dy: -23169 },
        ExtendedBattleInput::CastEntity { skill_id: 203, flags: 2, target },
        ExtendedBattleInput::Charge { skill_id: 204, flags: 0, action: ChargeAction::Start, aim_x: 4000, aim_y: 2000 },
        ExtendedBattleInput::Charge { skill_id: 204, flags: 0, action: ChargeAction::Fire, aim_x: 4200, aim_y: 2000 },
    ];
    for (idx, ext) in cast_inputs.into_iter().enumerate() {
        let seq = (idx + 1) as u64;
        let bytes = client.extended_command(seq, ext).unwrap();
        assert_eq!(bytes.len(), 40);
        assert_eq!(battle::decode_extended_command(&bytes).unwrap().input, ext);
        client.commit(&bytes, 10_000).unwrap();
        assert_eq!(client.movement().sent_sequence(), seq);
    }

    // 2. Variable-length NA01 (kind=3) PayloadRequest with optional wire EntityId target
    let payload = b"trade-offer:gold=5000";
    let var_bytes = client
        .variable_application_request(1, 51, 0x04, Some(target), payload)
        .unwrap();
    client.commit_application(&var_bytes).unwrap();
    assert_eq!(client.retry_application().unwrap().as_deref(), Some(var_bytes.as_slice()));
    match AnyRequest::decode(&var_bytes).unwrap() {
        AnyRequest::Variable(req) => {
            assert_eq!(req.kind, 51);
            assert_eq!(req.flags, 0x04);
            assert_eq!(req.target, Some(target));
            assert_eq!(req.payload, payload);
        }
        AnyRequest::Fixed(_) => panic!("expected variable NA01"),
    }
    let reply = application::reply(&Reply::for_sequence(19, 1, 0, &[42]).unwrap()).unwrap();
    assert!(matches!(
        client.receive(&reply, 20_000).unwrap(),
        Update::Application { duplicate: false, .. }
    ));
    assert!(client.retry_application().unwrap().is_none());

    // 3. Reliable private IB01 delta stream: standalone ACK + duplicate idempotency + ITB2 IACK folding
    let ib1 = PrivateDeltaFrame::new(19, 100, 1, 2, vec![0xaa, 0xbb, 0xcc]);
    let raw1 = ib1.encode().unwrap();
    assert!(matches!(
        client.receive(&raw1, 30_000).unwrap(),
        Update::PrivateDelta { duplicate: false, .. }
    ));
    assert_eq!(client.private_sequence(), 1);
    assert!(client.private_acknowledgement().is_some());

    // Retransmission of seq=1 is marked duplicate without regressing sequence
    assert!(matches!(
        client.receive(&raw1, 31_000).unwrap(),
        Update::PrivateDelta { duplicate: true, .. }
    ));
    assert_eq!(client.private_sequence(), 1);

    // ITB2 bundle carrying Owner + IB01 seq=2 folds ACK_MASK_PRIVATE_IB01 (0x10) into CombinedAck!
    let mut ib2 = PrivateDeltaFrame::new(19, 100, 2, 3, vec![1, 2, 3, 4]);
    ib2.flags = PRIVATE_FLAG_SNAPSHOT;
    let owner_frame = packet(&b);
    let ib2_frame = ib2.encode().unwrap();
    let bundle_bytes = bundle::encode_coalesced_or_single(&[owner_frame.as_slice(), ib2_frame.as_slice()]).unwrap();
    assert!(bundle_bytes.starts_with(b"ITB2"));
    let (updates, ack_opt) = client.receive_coalesced(&bundle_bytes, 40_000).unwrap();
    assert_eq!(updates.len(), 2);
    assert!(matches!(updates[1], Update::PrivateDelta { duplicate: false, .. }));
    let ack_bytes = ack_opt.expect("IACK must include IB01 ack");
    assert_ne!(ack_bytes[4] & ACK_MASK_PRIVATE_IB01, 0);
    let decoded_ack = CombinedAck::decode(&ack_bytes).unwrap();
    assert_eq!(decoded_ack.stream_id, 100);
    assert_eq!(decoded_ack.private_ib01_seq, Some(2));
}
