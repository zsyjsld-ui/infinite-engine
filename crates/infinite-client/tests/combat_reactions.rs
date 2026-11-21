use infinite_client::battle::{BattleClient,Update};
use infinite_core::*;
use infinite_protocol::{asset::MapAsset,battle};
use std::num::NonZeroU32;
#[test]
fn native_receiver_preserves_reaction_type_exact_time_and_duplicate_ack(){
 let n=|v|NonZeroU32::new(v).unwrap();let mut map=vec![0;544];map[..8].copy_from_slice(b"IMAP\x01\x00\x03\x00");for(o,v)in[(8,64u32),(12,64),(16,768),(20,192)]{map[o..o+4].copy_from_slice(&v.to_le_bytes());}
 let mut w=World::default();let a=w.spawn(GridPosition{x:2000,y:2000}).unwrap();let b=w.spawn(GridPosition{x:2200,y:2000}).unwrap();w.configure_health(a,0,n(100)).unwrap();w.configure_health(b,0,n(8)).unwrap();w.advance_tick().unwrap();
 let events=[CombatFeedback{tick:Tick(0),attacker:a,target:b,kind:CombatFeedbackKind::WindupStarted{started_at:Tick(0),hit_at:Tick(37)}},CombatFeedback{tick:Tick(37),attacker:a,target:b,kind:CombatFeedbackKind::Hit{damage:8,remaining:0}},CombatFeedback{tick:Tick(37),attacker:b,target:a,kind:CombatFeedbackKind::ReflectedHit{damage:100,remaining:0}},CombatFeedback{tick:Tick(37),attacker:a,target:b,kind:CombatFeedbackKind::Ended(CombatEndReason::TargetDepleted)}];
 let mut f=CombatFrame::new_milliseconds(n(512));f.capture_milliseconds(&w,&[],&events).unwrap();let mut s=CombatSyncSender::new_treatments_milliseconds(30,CombatSyncConfig::default()).unwrap();s.observe(&f,ViewRect{min:GridPosition{x:0,y:0},max:GridPosition{x:4000,y:4000}}).unwrap();let packet=s.prepare().unwrap().unwrap().to_vec();
 let welcome=battle::welcome(&battle::Welcome{epoch:19,actor:1,instance:17,map:MapAsset::decode(&map).unwrap().hash,stream:30,owner:a,targets:vec![b]}).unwrap();let mut c=BattleClient::new(MapAsset::decode(&map).unwrap());c.receive(&welcome,0).unwrap();let Update::Combat(first)=c.receive(&packet,50_000).unwrap()else{panic!("combat expected")};assert_eq!(first.events,events);assert_eq!(first.sample_ms,50);assert!(!first.duplicate);for e in [a,b]{assert_eq!(c.vital(e).unwrap().health.unwrap().current,0);}
 let Update::Combat(retry)=c.receive(&packet,70_000).unwrap()else{panic!("retry expected")};assert!(retry.duplicate);assert!(retry.events.is_empty());assert_eq!(first.acknowledgement,retry.acknowledgement);s.acknowledge_packet(&retry.acknowledgement).unwrap();
 // Optional binary fixtures feed the real WASM boundary in a separate runner.
 if let Some(dir)=std::env::var_os("INFINITE_REACTION_FIXTURE_DIR"){let dir=std::path::PathBuf::from(dir);std::fs::create_dir_all(&dir).unwrap();for(name,bytes)in[("map.bin",map),("welcome.bin",welcome),("combat.bin",packet),("ack.bin",first.acknowledgement.to_vec())]{std::fs::write(dir.join(name),bytes).unwrap();}}
}
