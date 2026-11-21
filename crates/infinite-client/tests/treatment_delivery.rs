use infinite_client::battle::{BattleClient,Update};
use infinite_core::*;
use infinite_protocol::{asset::MapAsset,battle};
use std::num::NonZeroU32;
#[test]
fn native_treatment_stream_ack_and_presentation_abi_are_explicit(){
 let n=|v|NonZeroU32::new(v).unwrap();let mut map=vec![0;544];map[..8].copy_from_slice(b"IMAP\x01\x00\x03\x00");for(o,v)in[(8,64u32),(12,64),(16,768),(20,192)]{map[o..o+4].copy_from_slice(&v.to_le_bytes());}
 let mut w=World::default();let a=w.spawn(GridPosition{x:2000,y:2000}).unwrap();let b=w.spawn(GridPosition{x:2200,y:2000}).unwrap();for e in [a,b]{w.configure_health(e,100,n(100)).unwrap();}w.advance_tick().unwrap();
 let events=[CombatFeedback{tick:Tick(37),attacker:a,target:b,kind:CombatFeedbackKind::Hit{damage:20,remaining:80}},CombatFeedback{tick:Tick(37),attacker:b,target:b,kind:CombatFeedbackKind::Treatment{skill:16,amount:20,remaining:100}},CombatFeedback{tick:Tick(38),attacker:a,target:b,kind:CombatFeedbackKind::Treatment{skill:17,amount:0,remaining:100}}];
 let mut f=CombatFrame::new_milliseconds(n(512));f.capture_milliseconds(&w,&[],&events).unwrap();let mut s=CombatSyncSender::new_treatments_milliseconds(30,CombatSyncConfig::default()).unwrap();s.observe(&f,ViewRect{min:GridPosition{x:0,y:0},max:GridPosition{x:4000,y:4000}}).unwrap();let packet=s.prepare().unwrap().unwrap().to_vec();
 let welcome=battle::welcome(&battle::Welcome{epoch:19,actor:1,instance:17,map:MapAsset::decode(&map).unwrap().hash,stream:30,owner:a,targets:vec![b]}).unwrap();let mut c=BattleClient::new(MapAsset::decode(&map).unwrap());c.receive(&welcome,0).unwrap();let Update::Combat(first)=c.receive(&packet,50_000).unwrap()else{panic!("combat expected")};assert_eq!(first.events,events);assert_eq!(first.sample_ms,50);assert_eq!(c.vital(b).unwrap().health.unwrap().current,100);
 let mut abi=vec![];infinite_client::battle_events::encode(&first.events,&mut abi);assert_eq!(&abi[..4],b"BE\x03\0");assert_eq!(abi.len(),8+3*64);let treatment=8+64;assert_eq!(u32::from_le_bytes(abi[treatment+24..treatment+28].try_into().unwrap()),8);assert_eq!(u32::from_le_bytes(abi[treatment+44..treatment+48].try_into().unwrap()),16);
 let Update::Combat(retry)=c.receive(&packet,70_000).unwrap()else{panic!("retry expected")};assert!(retry.duplicate);assert!(retry.events.is_empty());assert_eq!(first.acknowledgement,retry.acknowledgement);s.acknowledge_packet(&retry.acknowledgement).unwrap();
 if let Some(dir)=std::env::var_os("INFINITE_TREATMENT_FIXTURE_DIR"){let dir=std::path::PathBuf::from(dir);std::fs::create_dir_all(&dir).unwrap();for(name,bytes)in[("map.bin",map),("welcome.bin",welcome),("combat.bin",packet),("ack.bin",first.acknowledgement.to_vec()),("events.bin",abi)]{std::fs::write(dir.join(name),bytes).unwrap();}}
}
