use std::{num::NonZeroU32,path::PathBuf,time::{Duration,Instant}};
use futures_util::{SinkExt,StreamExt};
use infinite_core::{GridPosition as P,CombatFeedback,CombatFeedbackKind as K};
use infinite_protocol::{asset::MapAsset,battle};
use infinite_runtime::{BattleInput,Input};
use infinite_client::{battle::{BattleClient,Update},replica::Receipt};
use infinite_server::{battle_service::{self,Target},service::{Options,Account}};
use tokio::{net::TcpStream,time::{timeout,sleep}};
use tokio_tungstenite::{WebSocketStream,tungstenite::{Message,client::IntoClientRequest}};
#[path="battle_socket/admission.rs"]mod admission;
#[path="battle_socket/treatment.rs"]mod treatment;
fn asset()->Vec<u8>{let mut b=vec![0;544];b[..8].copy_from_slice(b"IMAP\x01\x00\x03\x00");for(o,n)in[(8,64u32),(12,64),(16,768),(20,192)]{b[o..o+4].copy_from_slice(&n.to_le_bytes());}b}
struct Stop(PathBuf);impl Drop for Stop{fn drop(&mut self){let _=std::fs::write(&self.0,b"stop");}}
type Socket=WebSocketStream<TcpStream>;
struct RefuseFirstJoin{attempts:std::sync::Arc<std::sync::atomic::AtomicUsize>,closed:std::sync::Arc<std::sync::atomic::AtomicUsize>}
impl infinite_server::battle_application::BattleApplication for RefuseFirstJoin{
 fn can_spawn(&self,_:usize)->bool{true}
 fn born(&mut self,_:&[infinite_core::EntityId])->Result<(),String>{Ok(())}
 fn joined(&mut self,_:u64,_:infinite_core::EntityId)->Result<(),String>{Ok(())}
 fn admit_session(&mut self,_:&mut infinite_runtime::BattleRuntime,_:u64,_:infinite_runtime::ControlToken,_:infinite_core::EntityId)->Result<bool,String>{Ok(self.attempts.fetch_add(1,std::sync::atomic::Ordering::SeqCst)>0)}
 fn session_closed(&mut self,_:infinite_runtime::ControlToken,_:infinite_core::EntityId)->Result<(),String>{self.closed.fetch_add(1,std::sync::atomic::Ordering::SeqCst);Ok(())}
 fn observe(&mut self,_:&infinite_runtime::BattleRuntime)->Result<(),String>{Ok(())}
 fn projections(&self)->&[infinite_server::battle_application::OwnerProjection]{&[]}
}
#[tokio::test(flavor="current_thread")]
async fn unavailable_application_refuses_before_welcome_and_later_join_succeeds(){
 use std::sync::{Arc,atomic::{AtomicUsize,Ordering}};
 let dir=PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.local/g3-network-admission-20261113").join(format!("socket-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()));std::fs::create_dir_all(&dir).unwrap();let stop=Stop(dir.join("stop"));let ready=dir.join("ready.json");
 let n=|v|NonZeroU32::new(v).unwrap();let attempts=Arc::new(AtomicUsize::new(0));let closed=Arc::new(AtomicUsize::new(0));
 let attack=infinite_runtime::TargetedAttack{skill:0,timing_ms:infinite_core::CadenceTiming{cooldown:500,recovery:None},windup_ms:37,range:1536,damage:n(10),require_sight:true};
 let service=tokio::spawn(battle_service::run_training_application(Options{map:MapAsset::decode(&asset()).unwrap(),accounts:vec![Account{id:1,secret:[7;32],position:P{x:2000,y:2000},speed:3200}],origin:"http://127.0.0.1:59991".into(),port:0,instance:8000,ready:ready.clone(),stop:stop.0.clone(),metrics:dir.join("metrics.json")},vec![Target{position:P{x:2200,y:2000},health:n(100)}],None,attack,Box::new(RefuseFirstJoin{attempts:attempts.clone(),closed:closed.clone()})));
 let deadline=Instant::now()+Duration::from_secs(5);while !ready.exists(){assert!(Instant::now()<deadline);if service.is_finished(){panic!("startup {:?}",service.await);}sleep(Duration::from_millis(10)).await;}
 let text=std::fs::read_to_string(&ready).unwrap();let port=text.split("\"port\":").nth(1).unwrap().split(',').next().unwrap().parse().unwrap();
 let mut denied=connect(port).await;
 let message=timeout(Duration::from_secs(2),denied.next()).await.unwrap().unwrap().unwrap();
 let Message::Close(Some(close))=message else{panic!("refused session received welcome/data: {message:?}");};
 assert_eq!(u16::from(close.code),1013);assert_eq!(close.reason,"battle admission unavailable; retry later");assert_eq!(closed.load(Ordering::SeqCst),1);
 let mut ws=connect(port).await;let mut client=BattleClient::new(MapAsset::decode(&asset()).unwrap());let mut pump=Pump{start:Instant::now(),events:Vec::new(),hold:false,duplicate:false,delta:false,rejections:0};
 while client.movement().authority().is_none(){assert!(Instant::now()<deadline);pump.one(&mut ws,&mut client).await;}
 assert_eq!(attempts.load(Ordering::SeqCst),2);assert!(client.owner().is_some());
 ws.close(None).await.unwrap();std::fs::write(&stop.0,b"stop").unwrap();timeout(Duration::from_secs(3),service).await.unwrap().unwrap().unwrap();
}
// Synthetic trusted policy exercises transport provenance without private rules.
struct ReflectingApplication;
impl infinite_core::InteractionPolicy for ReflectingApplication{
 fn permits(&self,_:&infinite_core::World,_:infinite_core::Interaction)->bool{true}
 // The training target has a 20-point shield: 40 damage must kill its 8 HP.
 fn prepare_damage(&self,_:&infinite_core::World,_:infinite_core::Interaction,_:NonZeroU32)->Result<NonZeroU32,infinite_core::DamageRuleRejected>{Ok(NonZeroU32::new(40).unwrap())}
 fn may_reflect(&self)->bool{true}
 fn reflected_damage(&self,_:&infinite_core::World,_:infinite_core::Interaction,_:infinite_core::DamageOutcome)->u32{100}
}
impl infinite_server::battle_application::BattleApplication for ReflectingApplication{
 fn interaction_policy(&mut self)->Option<&mut dyn infinite_core::InteractionPolicy>{Some(self)}
 fn can_spawn(&self,_:usize)->bool{true}
 fn born(&mut self,_:&[infinite_core::EntityId])->Result<(),String>{Ok(())}
 fn joined(&mut self,_:u64,_:infinite_core::EntityId)->Result<(),String>{Ok(())}
 fn observe(&mut self,_:&infinite_runtime::BattleRuntime)->Result<(),String>{Ok(())}
 fn projections(&self)->&[infinite_server::battle_application::OwnerProjection]{&[]}
}
#[tokio::test(flavor="current_thread")]
async fn actual_websocket_keeps_lethal_reaction_provenance_and_retry_order(){
 let dir=PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.local/g3-pvp-reaction-wire-20261112").join(format!("socket-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()));std::fs::create_dir_all(&dir).unwrap();let stop=Stop(dir.join("stop"));let ready=dir.join("ready.json");
 let n=|v|NonZeroU32::new(v).unwrap();let attack=infinite_runtime::TargetedAttack{skill:0,timing_ms:infinite_core::CadenceTiming{cooldown:500,recovery:None},windup_ms:37,range:1536,damage:n(10),require_sight:true};
 let service=tokio::spawn(battle_service::run_training_application(Options{map:MapAsset::decode(&asset()).unwrap(),accounts:vec![Account{id:1,secret:[7;32],position:P{x:2000,y:2000},speed:3200}],origin:"http://127.0.0.1:59991".into(),port:0,instance:7000,ready:ready.clone(),stop:stop.0.clone(),metrics:dir.join("metrics.json")},vec![Target{position:P{x:2200,y:2000},health:n(8)}],None,attack,Box::new(ReflectingApplication)));
 let deadline=Instant::now()+Duration::from_secs(5);while !ready.exists(){assert!(Instant::now()<deadline);if service.is_finished(){panic!("startup {:?}",service.await);}sleep(Duration::from_millis(10)).await;}
 let text=std::fs::read_to_string(&ready).unwrap();let port=text.split("\"port\":").nth(1).unwrap().split(',').next().unwrap().parse().unwrap();let mut ws=connect(port).await;let mut c=BattleClient::new(MapAsset::decode(&asset()).unwrap());let mut p=Pump{start:Instant::now(),events:Vec::new(),hold:false,duplicate:false,delta:false,rejections:0};while c.movement().authority().is_none(){p.one(&mut ws,&mut c).await;}
 let owner=c.owner().unwrap();while c.vitals().len()<2{assert!(Instant::now()<deadline);p.one(&mut ws,&mut c).await;}let target=c.vitals().iter().find(|s|s.entity!=owner).unwrap().entity;
 // Drain the initial baseline before holding ACKs, so the duplicate is a
 // reaction-bearing packet rather than an unrelated welcome snapshot.
 while c.vital(owner).is_none()||c.vital(target).is_none(){assert!(Instant::now()<deadline);p.one(&mut ws,&mut c).await;}
 assert_eq!(c.vital(target).unwrap().health.unwrap().current,8);assert_eq!(c.vital(owner).unwrap().health.unwrap().current,100);
 p.send(&mut ws,&mut c,1,BattleInput::Attack(target)).await;
 while !p.events.iter().any(|e|matches!(e.kind,K::ReflectedHit{..})){assert!(Instant::now()<deadline,"reaction delivery timeout");p.hold=true;p.one(&mut ws,&mut c).await;}
 // A windup packet may have retried first; hold the reaction packet itself.
 p.duplicate=false;p.hold=true;
 while !p.duplicate{assert!(Instant::now()<deadline,"reaction retry timeout");p.one(&mut ws,&mut c).await;}
 let hits=p.events.iter().filter(|e|matches!(e.kind,K::Hit{..}|K::ReflectedHit{..})).collect::<Vec<_>>();assert_eq!(hits.len(),2);assert_eq!((hits[0].attacker,hits[0].target),(owner,target));assert_eq!((hits[1].attacker,hits[1].target),(target,owner));assert!(matches!(hits[0].kind,K::Hit{damage:8,remaining:0}),"hits: {hits:?}");assert!(matches!(hits[1].kind,K::ReflectedHit{damage:100,remaining:0}));assert_eq!(hits[0].tick,hits[1].tick);assert_eq!(c.vital(owner).unwrap().health.unwrap().current,0);assert_eq!(c.vital(target).unwrap().health.unwrap().current,0);assert_eq!(p.rejections,0);
 ws.close(None).await.unwrap();std::fs::write(&stop.0,b"stop").unwrap();timeout(Duration::from_secs(3),service).await.unwrap().unwrap().unwrap();
}
#[tokio::test(flavor="current_thread")]
async fn area_command_uses_existing_wire_ordered_events_and_ack_retransmission(){
 let dir=PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.local/g3-area-20261111").join(format!("socket-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()));std::fs::create_dir_all(&dir).unwrap();let stop=Stop(dir.join("stop"));let ready=dir.join("ready.json");
 let area=infinite_runtime::AreaRule{shape:infinite_runtime::AreaShape::ForwardHalf,target_mask:1,scale_per_mille:[1000,750,500,250],overlap_direction:P{x:1,y:0}};
 let service=tokio::spawn(battle_service::run_with_area(Options{map:MapAsset::decode(&asset()).unwrap(),accounts:vec![Account{id:1,secret:[7;32],position:P{x:2000,y:2000},speed:3200}],origin:"http://127.0.0.1:59991".into(),port:0,instance:6000,ready:ready.clone(),stop:stop.0.clone(),metrics:dir.join("metrics.json")},vec![Target{position:P{x:2300,y:2000},health:NonZeroU32::new(8).unwrap()},Target{position:P{x:2200,y:2000},health:NonZeroU32::new(8).unwrap()},Target{position:P{x:1800,y:2000},health:NonZeroU32::new(8).unwrap()}],Some(area)));
 let deadline=Instant::now()+Duration::from_secs(4);while !ready.exists(){assert!(Instant::now()<deadline);if service.is_finished(){panic!("startup {:?}",service.await);}sleep(Duration::from_millis(10)).await;}
 let text=std::fs::read_to_string(&ready).unwrap();let port=text.split("\"port\":").nth(1).unwrap().split(',').next().unwrap().parse().unwrap();let mut ws=connect(port).await;let mut c=BattleClient::new(MapAsset::decode(&asset()).unwrap());let mut p=Pump{start:Instant::now(),events:Vec::new(),hold:true,duplicate:false,delta:false,rejections:0};while c.movement().authority().is_none(){p.one(&mut ws,&mut c).await;}
 let ids=c.targets().to_vec();let command=c.command(1,BattleInput::Attack(ids[0])).unwrap();ws.send(Message::Binary(command.clone().into())).await.unwrap();c.commit(&command,p.start.elapsed().as_micros()as u64).unwrap();ws.send(Message::Binary(command.into())).await.unwrap();
 while p.events.iter().filter(|e|matches!(e.kind,K::Hit{..})).count()<2||!p.duplicate||c.vital(ids[2]).is_none(){assert!(Instant::now()<deadline,"area delivery timeout");p.one(&mut ws,&mut c).await;}
 let hits=p.events.iter().filter(|e|matches!(e.kind,K::Hit{..})).collect::<Vec<_>>();assert_eq!(hits.iter().map(|h|h.target).collect::<Vec<_>>(),vec![ids[0],ids[1]]);assert_eq!(hits[0].tick,hits[1].tick);assert!(hits.iter().all(|e|matches!(e.kind,K::Hit{damage:8,remaining:0})));assert_eq!(c.vital(ids[2]).unwrap().health.unwrap().current,8);assert!(p.events.windows(2).all(|w|w[0].tick<=w[1].tick));assert_eq!(p.rejections,0);
 ws.close(None).await.unwrap();std::fs::write(&stop.0,b"stop").unwrap();timeout(Duration::from_secs(3),service).await.unwrap().unwrap().unwrap();
}
async fn connect(port:u16)->Socket{let mut req=format!("ws://127.0.0.1:{port}/ws").into_client_request().unwrap();req.headers_mut().insert("origin","http://127.0.0.1:59991".parse().unwrap());let stream=TcpStream::connect(("127.0.0.1",port)).await.unwrap();let(mut ws,_)=tokio_tungstenite::client_async(req,stream).await.unwrap();ws.send(Message::Binary(battle::hello([7;32]).into())).await.unwrap();ws}
struct Pump{start:Instant,events:Vec<CombatFeedback>,hold:bool,duplicate:bool,delta:bool,rejections:usize}
impl Pump{
 async fn one(&mut self,ws:&mut Socket,c:&mut BattleClient){
  let Message::Binary(bytes)=timeout(Duration::from_secs(3),ws.next()).await.expect("packet timeout").expect("closed").expect("socket")else{panic!("binary expected")};
  if bytes.starts_with(b"NB01")&&bytes[4]==129{self.delta|=bytes[battle::OWNER_HEADER+4]==131;}
  match c.receive(&bytes,self.start.elapsed().as_micros()as u64).expect("client decode"){
   Update::Combat(u)=>{if u.duplicate{assert!(u.events.is_empty());self.duplicate=true;self.hold=false;}self.events.extend(u.events);if !self.hold{ws.send(Message::Binary(u.acknowledgement.to_vec().into())).await.unwrap();}},
   Update::Movement(Receipt::Visibility)=>{ws.send(Message::Binary(c.movement().visibility_ack().unwrap().to_vec().into())).await.unwrap();},
   Update::Movement(Receipt::Applied|Receipt::PreservedPending|Receipt::Relocated)=>{ws.send(Message::Binary(c.acknowledgement().unwrap().to_vec().into())).await.unwrap();},
   Update::Rejected{..}=>self.rejections+=1,_=>{},
  }
 }
 async fn send(&self,ws:&mut Socket,c:&mut BattleClient,seq:u64,input:BattleInput){let b=c.command(seq,input).unwrap();ws.send(Message::Binary(b.clone().into())).await.unwrap();c.commit(&b,self.start.elapsed().as_micros()as u64).unwrap();}
}
#[tokio::test(flavor="current_thread")]
async fn actual_websocket_chase_hit_ack_retry_manual_takeover_and_reconnect(){
 let dir=PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.local/native-combat").join(format!("socket-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()));std::fs::create_dir_all(&dir).unwrap();let stop=Stop(dir.join("stop"));let ready=dir.join("ready.json");
 let service=tokio::spawn(battle_service::run(Options{map:MapAsset::decode(&asset()).unwrap(),accounts:vec![Account{id:1,secret:[7;32],position:P{x:2000,y:2000},speed:3200}],origin:"http://127.0.0.1:59991".into(),port:0,instance:5000,ready:ready.clone(),stop:stop.0.clone(),metrics:dir.join("metrics.json")},vec![Target{position:P{x:7000,y:2000},health:NonZeroU32::new(20).unwrap()}]));
 let deadline=Instant::now()+Duration::from_secs(3);while !ready.exists(){assert!(Instant::now()<deadline,"ready timeout");if service.is_finished(){panic!("host startup: {:?}",service.await);}sleep(Duration::from_millis(10)).await;}
 let text=std::fs::read_to_string(&ready).unwrap();let port=text.split("\"port\":").nth(1).unwrap().split(',').next().unwrap().parse().unwrap();
 let mut ws=connect(port).await;let mut c=BattleClient::new(MapAsset::decode(&asset()).unwrap());let mut p=Pump{start:Instant::now(),events:Vec::new(),hold:true,duplicate:false,delta:false,rejections:0};
 while c.movement().authority().is_none(){p.one(&mut ws,&mut c).await;}let target=c.targets()[0];let owner=c.owner().unwrap();
 p.send(&mut ws,&mut c,1,BattleInput::Move(Input::RouteGoal(P{x:1000,y:2000}))).await;p.send(&mut ws,&mut c,2,BattleInput::Attack(target)).await;
 let deadline=Instant::now()+Duration::from_secs(5);while !p.events.iter().any(|e|matches!(e.kind,K::Hit{remaining:0,..})){assert!(Instant::now()<deadline,"first kill timeout");p.one(&mut ws,&mut c).await;}
 assert!(p.duplicate&&p.delta);assert_eq!(c.vital(target).unwrap().health.unwrap().current,0);assert_eq!(p.events.iter().filter(|e|matches!(e.kind,K::Hit{..})).count(),2);assert!(p.events.windows(2).all(|w|w[0].tick<=w[1].tick));assert!(c.movement().authority().unwrap().position.x>2000);
 p.send(&mut ws,&mut c,3,BattleInput::Attack(infinite_core::EntityId{generation:target.generation+1,..target})).await;while p.rejections==0{p.one(&mut ws,&mut c).await;}
 p.send(&mut ws,&mut c,4,BattleInput::Move(Input::RouteGoal(P{x:9000,y:2000}))).await;p.send(&mut ws,&mut c,5,BattleInput::CancelAttack).await;
 while c.movement().authority().unwrap().intent_seq<4{p.one(&mut ws,&mut c).await;}assert_eq!(c.movement_mut().sample(p.start.elapsed().as_micros()as u64).unwrap().pending,0);
 ws.close(None).await.unwrap();c.disconnect().unwrap();let previous_epoch=c.movement().epoch();let mut ws=connect(port).await;
 while c.movement().epoch()==previous_epoch||c.movement().authority().is_none()||c.vital(target).is_none(){p.one(&mut ws,&mut c).await;}
 assert_eq!(c.owner(),Some(owner));assert_eq!(c.vital(target).unwrap().health.unwrap().current,0);assert_eq!(c.movement().sent_sequence(),0);assert_eq!(c.movement().authority().unwrap().input,Input::Stop);
 let deadline=Instant::now()+Duration::from_secs(5);while c.vital(target).unwrap().health.unwrap().current==0{assert!(Instant::now()<deadline,"target recovery timeout");p.one(&mut ws,&mut c).await;}assert_eq!(c.vital(target).unwrap().health.unwrap().current,20);let before=p.events.len();
 p.send(&mut ws,&mut c,1,BattleInput::Attack(target)).await;while !p.events[before..].iter().any(|e|matches!(e.kind,K::Hit{remaining:10,..})){assert!(Instant::now()<deadline,"second life hit timeout");p.one(&mut ws,&mut c).await;}
 ws.close(None).await.unwrap();std::fs::write(&stop.0,b"stop").unwrap();timeout(Duration::from_secs(3),service).await.unwrap().unwrap().unwrap();assert!(dir.join("metrics.json").exists());
}
