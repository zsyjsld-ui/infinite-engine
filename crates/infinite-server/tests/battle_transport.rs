use std::num::NonZeroU32;
use infinite_core::{CollisionMap,GridPosition as P,CadenceGrace,CadenceTiming,EntityId,ViewRect,NetworkBudget,Replica,CombatFeedbackKind as K};
use infinite_runtime::{MovementRuntime,Config,ControlToken as T,BattleRuntime,BattleInput as I,TargetedAttack,ChasePolicy};
use infinite_server::visibility::BattleVisibility;
use infinite_client::visibility::CombatSet;
use tokio::sync::mpsc;
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn token(id:u64)->T{T{id,epoch:1}}
fn view()->ViewRect{ViewRect{min:P{x:0,y:0},max:P{x:8192,y:8192}}}
fn setup(windup:u32,damage:u32)->(BattleRuntime,[EntityId;3]){
 let mut r=MovementRuntime::new(CollisionMap::new(P{x:0,y:0},n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();let mut ids=Vec::new();for(i,x)in [4000,4096,1024].into_iter().enumerate(){let t=token(i as u64+1);ids.push(r.attach(t,P{x,y:1024},3200).unwrap());r.configure_health(t,100,n(100)).unwrap();}
 let mut b=BattleRuntime::new(r,3,CadenceGrace{maximum:80,divisor:n(10)},ChasePolicy{route_updates_per_step:3,..ChasePolicy::default()}).unwrap();for i in 1..=3{b.bind(token(i),TargetedAttack{skill:0,timing_ms:CadenceTiming{cooldown:100,recovery:None},windup_ms:windup,range:256,damage:n(damage),require_sight:false}).unwrap();}(b,ids.try_into().unwrap())
}
fn collect(v:&mut BattleVisibility,rx:&mut mpsc::Receiver<Vec<u8>>,now:u64)->Vec<Vec<u8>>{let mut packets=Vec::new();for _ in 0..8{v.poll(now,&mut NetworkBudget{work:8,bytes:65536}).unwrap();while let Ok(p)=rx.try_recv(){packets.push(p);}}packets}

#[test]
fn subframe_control_reaches_native_client_and_presentation_abi_with_retry(){
 use infinite_core::{ControlKind,ControlSpec,Tick};use infinite_runtime::{AttackSkill,BattleSkill,HitControl,ControlInterruption};
 let(mut b,ids)=setup(17,10);b.configure_effect_work_limit(n(4096)).unwrap();let skill=AttackSkill{profile:TargetedAttack{skill:1,timing_ms:CadenceTiming{cooldown:1000,recovery:None},windup_ms:17,range:256,damage:n(10),require_sight:false},area:None,resource_cost:0,physical:None};b.grant_skill(token(1),BattleSkill::Attack(skill)).unwrap();b.bind_hit_control(token(1),1,HitControl{spec:ControlSpec{kind:ControlKind::Stun,duration_ms:n(10),move_bps:0},interruption:ControlInterruption::Pending}).unwrap();b.bind_skill(token(1),skill).unwrap();b.submit(token(1),1,I::Attack(ids[1])).unwrap();
 let mut v=BattleVisibility::for_battle(600,1,&b).unwrap();let(tx,mut rx)=mpsc::channel(4);let(id,stream)=v.attach(view(),tx).unwrap();let mut client=CombatSet::new(stream);let mut motion=Replica::new(stream);
 b.step().unwrap();let expected=b.timeline().to_vec();assert_eq!(expected.iter().map(|e|e.tick.0).collect::<Vec<_>>(),[0,17,17,27]);assert!(matches!(expected[2].kind,K::ControlApplied{kind:ControlKind::Stun,expires_at:Tick(27),..}));assert!(matches!(expected[3].kind,K::ControlEnded{..}));v.capture(&mut b).unwrap();assert!(v.faults().is_empty());b.clear_feedback();
 let mut first=None;let mut ack=None;for p in collect(&mut v,&mut rx,0){if p.starts_with(b"IC"){let u=client.apply(&p).unwrap();assert_eq!(u.events,expected);ack=Some(u.acknowledgement);first=Some(p);}else{v.acknowledge(id,&motion.apply(&p).unwrap().acknowledgement()).unwrap();}}
 let packet=first.unwrap();let retry=collect(&mut v,&mut rx,250).into_iter().find(|p|p.starts_with(b"IC")).unwrap();assert_eq!(retry,packet);let u=client.apply(&retry).unwrap();assert!(u.duplicate&&u.events.is_empty());v.acknowledge(id,&ack.unwrap()).unwrap();
 let mut abi=Vec::new();infinite_client::battle_events::encode(&expected,&mut abi);assert_eq!(&abi[..4],b"BE\x02\0");assert_eq!(abi.len(),8+4*64);assert_eq!(u32::from_le_bytes(abi[8+2*64+24..8+2*64+28].try_into().unwrap()),6);assert_eq!(u32::from_le_bytes(abi[8+3*64+24..8+3*64+28].try_into().unwrap()),7);
 if let Some(dir)=std::env::var_os("INFINITE_CONTROL_FIXTURE_DIR"){
  let dir=std::path::PathBuf::from(dir);std::fs::create_dir_all(&dir).unwrap();let mut map=vec![0;544];map[..8].copy_from_slice(b"IMAP\x01\0\x03\0");for(o,value)in[(8,64u32),(12,64),(16,768),(20,192)]{map[o..o+4].copy_from_slice(&value.to_le_bytes());}
  let welcome=infinite_protocol::battle::welcome(&infinite_protocol::battle::Welcome{epoch:19,actor:1,instance:17,map:infinite_protocol::asset::MapAsset::decode(&map).unwrap().hash,stream,owner:ids[0],targets:ids[1..].to_vec()}).unwrap();
  for(name,bytes)in[("map.bin",map),("welcome.bin",welcome),("combat.bin",packet),("events.bin",abi),("ack.bin",ack.unwrap().to_vec())]{std::fs::write(dir.join(name),bytes).unwrap();}
 }
}
#[test]
fn real_writer_and_client_keep_exact_ms_order_across_delayed_ack(){
 let(mut b,ids)=setup(87,10);b.submit(token(1),1,I::Attack(ids[1])).unwrap();let mut v=BattleVisibility::new(101,1).unwrap();let(tx,mut rx)=mpsc::channel(2);let(id,stream)=v.attach(view(),tx).unwrap();let mut client=CombatSet::new(stream);let mut motion=Replica::new(stream);
 b.step().unwrap();v.capture(&mut b).unwrap();assert!(v.faults().is_empty());b.clear_feedback();let packets=collect(&mut v,&mut rx,0);let mut first=None;let mut acknowledgement=None;
 for p in packets{if p.starts_with(b"IC"){assert_eq!(p[2],9);let update=client.apply(&p).unwrap();assert_eq!(update.sample_ms,50);assert!(matches!(update.events[0].kind,K::WindupStarted{hit_at,..}if hit_at.0==87));assert_eq!(client.vital(ids[0]).unwrap().windup.unwrap().hit_at.0,87);acknowledgement=Some(update.acknowledgement);first=Some(p);}else{let ack=motion.apply(&p).unwrap().acknowledgement();v.acknowledge(id,&ack).unwrap();}}
 b.step().unwrap();v.capture(&mut b).unwrap();b.clear_feedback();let packets=collect(&mut v,&mut rx,250);let retry=packets.iter().find(|p|p.starts_with(b"IC")).unwrap();assert_eq!(Some(retry),first.as_ref());let update=client.apply(retry).unwrap();assert!(update.duplicate&&update.events.is_empty());v.acknowledge(id,&acknowledgement.unwrap()).unwrap();
 let packets=collect(&mut v,&mut rx,251);let next=packets.iter().find(|p|p.starts_with(b"IC")).unwrap();let update=client.apply(next).unwrap();assert_eq!(update.sample_ms,100);assert_eq!(update.events.len(),1);assert_eq!(update.events[0].tick.0,87);assert!(matches!(update.events[0].kind,K::Hit{remaining:90,..}));assert_eq!(client.vital(ids[1]).unwrap().health.unwrap().current,90);assert!(client.vital(ids[0]).unwrap().windup.is_none());v.acknowledge(id,&update.acknowledgement).unwrap();
}
#[test]
fn death_cancels_pending_cast_and_followers_in_the_same_ordered_capture(){
 let(mut b,ids)=setup(87,10);b.bind(token(1),TargetedAttack{skill:0,timing_ms:CadenceTiming{cooldown:100,recovery:None},windup_ms:37,range:256,damage:n(100),require_sight:false}).unwrap();
 b.submit(token(1),1,I::Attack(ids[1])).unwrap();b.submit(token(2),1,I::Attack(ids[0])).unwrap();b.submit(token(3),1,I::Attack(ids[1])).unwrap();let mut v=BattleVisibility::new(200,1).unwrap();let(tx,mut rx)=mpsc::channel(2);let(id,stream)=v.attach(view(),tx).unwrap();let mut client=CombatSet::new(stream);
 b.step().unwrap();let expected=b.timeline().to_vec();assert_eq!(expected.iter().map(|e|e.tick.0).collect::<Vec<_>>(),vec![0,0,37,37,37,37,37]);assert!(matches!(expected[2].kind,K::Hit{remaining:0,..}));assert!(matches!(expected[3].kind,K::WindupCancelled{started_at}if started_at.0==0));assert_eq!(b.movement().view(3).unwrap().position.x,1142);v.capture(&mut b).unwrap();b.clear_feedback();
 for p in collect(&mut v,&mut rx,0){if p.starts_with(b"IC"){let update=client.apply(&p).unwrap();assert_eq!(update.events,expected);assert_eq!(client.vital(ids[1]).unwrap().health.unwrap().current,0);assert!(client.vital(ids[1]).unwrap().windup.is_none());v.acknowledge(id,&update.acknowledgement).unwrap();}}
 b.step().unwrap();assert!(b.timeline().is_empty());
}
#[test]
fn bounded_slow_writer_does_not_starve_fast_combat_and_motion(){
 let(mut b,ids)=setup(37,1);b.submit(token(1),1,I::Attack(ids[1])).unwrap();let mut v=BattleVisibility::new(300,2).unwrap();let(tx,mut slow)=mpsc::channel(1);let(slow_id,_)=v.attach(view(),tx).unwrap();let(tx,mut fast)=mpsc::channel(1);let(fast_id,stream)=v.attach(view(),tx).unwrap();let mut combat=CombatSet::new(stream);let mut motion=Replica::new(stream);let mut received=0;let mut hits=0;let mut blocked=0;
 for step in 0..30{b.step().unwrap();v.capture(&mut b).unwrap();assert!(v.faults().is_empty());b.clear_feedback();for _ in 0..4{let report=v.poll(step*50,&mut NetworkBudget{work:2,bytes:256}).unwrap();assert!(report.bytes<=256);blocked+=report.blocked;while let Ok(p)=fast.try_recv(){let ack=if p.starts_with(b"IC"){let u=combat.apply(&p).unwrap();received+=1;hits+=u.events.iter().filter(|e|matches!(e.kind,K::Hit{..})).count();u.acknowledgement}else{motion.apply(&p).unwrap().acknowledgement()};v.acknowledge(fast_id,&ack).unwrap();}}}
 assert!(received>=10&&hits>=10&&blocked>0);assert!(slow.try_recv().is_ok());let retained=v.remove(slow_id).unwrap();drop(retained);
}
#[test]
fn invalid_view_does_not_consume_the_only_connection_slot(){
 let mut v=BattleVisibility::new(400,1).unwrap();let(tx,_)=mpsc::channel(1);assert!(v.attach(ViewRect{min:P{x:1,y:0},max:P{x:0,y:0}},tx.clone()).is_err());assert!(v.attach(view(),tx).is_ok());
}
#[test]
fn skill_and_status_pipeline_preserves_client_death_order_across_ack_retry(){
 use std::num::NonZeroU16;
 use infinite_core::{CombatAttributes,ArmorCurve,AttributeBuff,AttributeKind,BuffModifiers,PeriodicEffect,PeriodicKind,PeriodicRefresh};
 use infinite_runtime::{AttackSkill,PhysicalSkill};
 let(mut b,ids)=setup(87,10);for i in 1..=3{b.configure_attributes(token(i),CombatAttributes{attack:100,defense:0,break_power:0,maximum_health:n(100),maximum_resource:100,level:NonZeroU16::new(10).unwrap()}).unwrap();}b.resolve_attributes();b.configure_resource(token(1),100,100).unwrap();
 b.bind_skill(token(1),AttackSkill{profile:TargetedAttack{skill:7,timing_ms:CadenceTiming{cooldown:500,recovery:None},windup_ms:87,range:256,damage:n(1),require_sight:false},area:None,resource_cost:30,physical:Some(PhysicalSkill{multiplier_bps:10000,flat_damage:0,ignore_defense_bps:0,armor:ArmorCurve{base:n(50),per_level:2,armor_rate_bps:600}})}).unwrap();
 let mut modifiers=BuffModifiers::default();modifiers.flat[AttributeKind::Defense as usize]=1000;b.apply_buff(AttributeBuff{source:ids[0],target:ids[1],key:1,duration:NonZeroU16::new(87).unwrap(),modifiers}).unwrap();
 b.apply_periodic(PeriodicEffect{source:ids[0],target:ids[1],key:2,kind:PeriodicKind::Damage,amount:n(20),first_delay:87,interval:NonZeroU16::new(50).unwrap(),pulses:NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap();
 b.submit(token(1),1,I::Attack(ids[1])).unwrap();b.submit(token(2),1,I::Attack(ids[0])).unwrap();b.submit(token(3),1,I::Attack(ids[1])).unwrap();
 let mut v=BattleVisibility::new(501,1).unwrap();let(tx,mut rx)=mpsc::channel(2);let(id,stream)=v.attach(view(),tx).unwrap();let mut client=CombatSet::new(stream);let mut motion=Replica::new(stream);
 b.step().unwrap();v.capture(&mut b).unwrap();b.clear_feedback();let mut initial=None;let mut held=None;for packet in collect(&mut v,&mut rx,0){if packet.starts_with(b"IC"){let update=client.apply(&packet).unwrap();held=Some(update.acknowledgement);initial=Some(packet);}else{v.acknowledge(id,&motion.apply(&packet).unwrap().acknowledgement()).unwrap();}}
 b.step().unwrap();let expected=b.timeline().to_vec();assert!(matches!(expected[0].kind,K::Hit{damage:20,remaining:80}));assert!(matches!(expected[1].kind,K::Hit{damage:80,remaining:0}));assert!(expected.iter().all(|e|e.tick.0==87));assert_eq!(b.movement().world().resource(ids[0]).unwrap().current,70);assert_eq!(b.movement().view(3).unwrap().position.x,1302);v.capture(&mut b).unwrap();assert!(v.faults().is_empty());b.clear_feedback();
 let retry=collect(&mut v,&mut rx,250).into_iter().find(|p|p.starts_with(b"IC")).unwrap();assert_eq!(Some(&retry),initial.as_ref());let update=client.apply(&retry).unwrap();assert!(update.duplicate&&update.events.is_empty());v.acknowledge(id,&held.unwrap()).unwrap();
 let packet=collect(&mut v,&mut rx,251).into_iter().find(|p|p.starts_with(b"IC")).unwrap();let update=client.apply(&packet).unwrap();assert_eq!(update.events,expected);assert_eq!(client.vital(ids[1]).unwrap().health.unwrap().current,0);assert!(client.vital(ids[0]).unwrap().windup.is_none());assert!(client.vital(ids[1]).unwrap().windup.is_none());v.acknowledge(id,&update.acknowledgement).unwrap();
}
