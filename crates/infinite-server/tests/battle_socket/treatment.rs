use super::*;
use infinite_core::*;
use infinite_runtime::*;
use infinite_server::battle_application::{BattleApplication,OwnerProjection};
use std::{num::NonZeroU16,sync::{Arc,Mutex}};
struct TreatmentApp{events:Arc<Mutex<Vec<CombatFeedback>>>}
impl InteractionPolicy for TreatmentApp{
 fn permits(&self,_:&World,_:Interaction)->bool{true}
 fn treatment(&mut self,_:&World,r:ApplicationTreatmentRequest)->Result<ApplicationTreatment,DamageRuleRejected>{
  if r.skill!=16||r.resource_cost!=10{return Err(DamageRuleRejected);}
  Ok(ApplicationTreatment{target:r.source,amount:20,shield:None})
 }
}
impl BattleApplication for TreatmentApp{
 fn interaction_policy(&mut self)->Option<&mut dyn InteractionPolicy>{Some(self)}
 fn can_spawn(&self,_:usize)->bool{true}
 fn born(&mut self,_:&[EntityId])->Result<(),String>{Ok(())}
 fn joined(&mut self,_:u64,_:EntityId)->Result<(),String>{Ok(())}
 fn admit_session(&mut self,b:&mut BattleRuntime,_:u64,t:ControlToken,e:EntityId)->Result<bool,String>{
  let n=|v|NonZeroU32::new(v).unwrap();
  if b.movement().world().resource(e).is_err(){b.configure_resource(t,100,100).map_err(|e|format!("{e:?}"))?;}
  b.grant_skill(t,BattleSkill::Treatment(TreatmentSkill{id:16,resource_cost:10,timing_ms:CadenceTiming{cooldown:1000,recovery:Some((1,700))}})).map_err(|e|format!("{e:?}"))?;
  b.apply_periodic(PeriodicEffect{source:e,target:e,key:16,kind:PeriodicKind::Damage,amount:n(30),first_delay:0,interval:NonZeroU16::new(1).unwrap(),pulses:NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}).map_err(|e|format!("{e:?}"))?;
  Ok(true)
 }
 fn observe(&mut self,b:&BattleRuntime)->Result<(),String>{self.events.lock().unwrap().extend_from_slice(b.timeline());Ok(())}
 fn projections(&self)->&[OwnerProjection]{&[]}
}
#[tokio::test(flavor="current_thread")]
async fn actual_socket_delivers_treatment_once_with_lost_ack_and_no_fake_hit(){
 let dir=PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.local/g3-treatment-wire-20261113").join(format!("socket-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()));std::fs::create_dir_all(&dir).unwrap();let stop=Stop(dir.join("stop"));let ready=dir.join("ready.json");
 let n=|v|NonZeroU32::new(v).unwrap();let events=Arc::new(Mutex::new(vec![]));
 let attack=TargetedAttack{skill:0,timing_ms:CadenceTiming{cooldown:500,recovery:None},windup_ms:37,range:1536,damage:n(10),require_sight:true};
 let service=tokio::spawn(battle_service::run_training_application(Options{map:MapAsset::decode(&asset()).unwrap(),accounts:vec![Account{id:1,secret:[7;32],position:P{x:2000,y:2000},speed:3200}],origin:"http://127.0.0.1:59991".into(),port:0,instance:9000,ready:ready.clone(),stop:stop.0.clone(),metrics:dir.join("metrics.json")},vec![Target{position:P{x:2200,y:2000},health:n(100)}],None,attack,Box::new(TreatmentApp{events:events.clone()})));
 let deadline=Instant::now()+Duration::from_secs(5);while !ready.exists(){assert!(Instant::now()<deadline);if service.is_finished(){panic!("startup {:?}",service.await);}sleep(Duration::from_millis(10)).await;}
 let text=std::fs::read_to_string(&ready).unwrap();let port=text.split("\"port\":").nth(1).unwrap().split(',').next().unwrap().parse().unwrap();let mut ws=connect(port).await;let mut c=BattleClient::new(MapAsset::decode(&asset()).unwrap());let mut p=Pump{start:Instant::now(),events:vec![],hold:false,duplicate:false,delta:false,rejections:0};
 while c.owner().and_then(|e|c.vital(e)).is_none_or(|v|v.health.unwrap().current!=70)||c.movement().authority().is_none(){assert!(Instant::now()<deadline);p.one(&mut ws,&mut c).await;}
 let owner=c.owner().unwrap();p.send(&mut ws,&mut c,1,BattleInput::Skill(16)).await;
 while !p.events.iter().any(|e|matches!(e.kind,K::Treatment{..})){assert!(Instant::now()<deadline);p.hold=true;p.one(&mut ws,&mut c).await;}
 p.duplicate=false;while !p.duplicate{assert!(Instant::now()<deadline);p.one(&mut ws,&mut c).await;}
 assert_eq!(p.events.iter().filter(|e|matches!(e.kind,K::Treatment{..})).count(),1);assert_eq!(p.events.iter().filter(|e|matches!(e.kind,K::Hit{..})).count(),1);assert!(matches!(p.events.last().unwrap().kind,K::Treatment{skill:16,amount:20,remaining:90}));assert_eq!(c.vital(owner).unwrap().health.unwrap().current,90);assert_eq!(p.rejections,0);
 assert_eq!(*events.lock().unwrap(),p.events);
 ws.close(None).await.unwrap();std::fs::write(&stop.0,b"stop").unwrap();timeout(Duration::from_secs(3),service).await.unwrap().unwrap().unwrap();
}
