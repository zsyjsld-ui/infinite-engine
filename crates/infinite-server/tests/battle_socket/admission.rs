use super::*;use futures_util::FutureExt;
use infinite_core::*;
use infinite_runtime::*;
use infinite_server::battle_application::{BattleApplication,OwnerProjection};
use std::{num::NonZeroU16,sync::{Arc,Mutex}};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn t(id:u64)->ControlToken{ControlToken{id,epoch:1}}
fn attack()->TargetedAttack{TargetedAttack{skill:7,timing_ms:CadenceTiming{cooldown:10_000,recovery:None},windup_ms:17,range:1024,damage:n(10),require_sight:false}}
#[derive(Default)]struct Evidence{initialized:bool,done:bool,waiters:usize,expired:usize,starts:usize,events:Vec<CombatFeedback>,target:Option<EntityId>,health:u32,energy:Vec<u32>}
struct MixedAdmission{evidence:Arc<Mutex<Evidence>>,online:bool,start:Option<u64>,target:Option<EntityId>,blockers:Vec<EffectId>}
impl BattleApplication for MixedAdmission{
 fn manages_population(&self)->bool{true}
 fn can_spawn(&self,_:usize)->bool{true}
 fn born(&mut self,_:&[EntityId])->Result<(),String>{Ok(())}
 fn joined(&mut self,_:u64,_:EntityId)->Result<(),String>{self.online=true;Ok(())}
 fn initialize(&mut self,b:&mut BattleRuntime)->Result<(),String>{
  assert_eq!(b.movement().world().effect_work_reservation().unwrap().limit,n(8));
  let target=b.attach(t(110),P{x:2200,y:2000},0,10_000,n(10_000),attack()).unwrap();self.target=Some(target);b.set_area_target(target,1,110).unwrap();b.grant_shield(t(110),ShieldProfile::Absorb{capacity:n(5)},None).unwrap();
  for id in 100..105{
   b.attach(t(id),P{x:2000,y:2000},0,100,n(100),attack()).unwrap();b.configure_resource(t(id),100,100).unwrap();
   let shape=AreaRule{shape:AreaShape::Circle,target_mask:1,scale_per_mille:[1000;4],overlap_direction:P{x:1,y:0}};
   let skill=AttackSkill{profile:if id>=103{TargetedAttack{windup_ms:37,damage:n(5),..attack()}}else{attack()},area:(id==104).then_some(shape),resource_cost:9,physical:None};
   if id==103{let flight=ProjectileRule{mode:ProjectileMode::Explosion{radius:n(128)},..ProjectileRule::single(n(16000),32,1)};b.grant_skill(t(id),BattleSkill::Projectile{attack:skill,flight}).unwrap();b.bind_projectile_skill(t(id),skill,flight).unwrap();}
   else{b.grant_skill(t(id),BattleSkill::Attack(skill)).unwrap();b.bind_skill(t(id),skill).unwrap();}
   if id<103{b.bind_hit_status(t(id),7,HitStatus{key:7,damage:n(3),interval_ms:NonZeroU16::new(250).unwrap(),duration_ms:n(500)}).unwrap();b.bind_hit_control(t(id),7,HitControl{spec:ControlSpec{kind:ControlKind::Slow,move_bps:5000,duration_ms:n(10)},interruption:ControlInterruption::Pending}).unwrap();}
  }
  let mut evidence=self.evidence.lock().unwrap();evidence.initialized=true;evidence.target=Some(target);Ok(())
 }
 fn before_commands(&mut self,b:&mut BattleRuntime)->Result<(),String>{
  if !self.online{return Ok(());}let now=b.movement().tick().0;let start=*self.start.get_or_insert(now);let relative=now-start;let target=self.target.unwrap();
  match relative{
   0=>{for key in 0..6{self.blockers.push(b.apply_periodic(PeriodicEffect{source:target,target,key,kind:PeriodicKind::Heal,amount:n(1),first_delay:10_000,interval:NonZeroU16::new(1000).unwrap(),pulses:NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap().id);}for id in 100..105{b.submit(t(id),1,BattleInput::Attack(target)).unwrap();}},
   1=>{assert_eq!(b.movement().world().resource(b.movement().view(100).unwrap().entity).unwrap().current,100);b.submit(t(100),2,BattleInput::CancelAttack).unwrap();},
   2=>for id in self.blockers.drain(..3){b.cancel_effect(id).unwrap();},
   16=>{b.submit(t(100),3,BattleInput::Attack(target)).unwrap();},
   _=>{},
  }Ok(())
 }
 fn observe(&mut self,b:&BattleRuntime)->Result<(),String>{
  let Some(start)=self.start else{return Ok(());};let relative=b.movement().tick().0-start;let mut evidence=self.evidence.lock().unwrap();
  evidence.events.extend_from_slice(b.timeline());
  if relative==1{for id in 100..103{assert_eq!(b.view(id).unwrap().phase,BattlePhase::WaitingCapacity);assert!(b.view(id).unwrap().windup.is_none());assert_eq!(b.movement().world().resource(b.movement().view(id).unwrap().entity).unwrap().current,100);evidence.waiters+=1;}}
  if relative==6{evidence.expired=(101..103).filter(|&id|b.view(id).unwrap().phase==BattlePhase::CapacityExpired).count();assert_eq!(evidence.expired,1);}
  if relative==32{evidence.done=true;evidence.starts=evidence.events.iter().filter(|e|matches!(e.kind,K::WindupStarted{..})).count();evidence.health=b.movement().world().health(self.target.unwrap()).unwrap().current;evidence.energy=(100..105).map(|id|b.movement().world().resource(b.movement().view(id).unwrap().entity).unwrap().current).collect();}
  Ok(())
 }
 fn projections(&self)->&[OwnerProjection]{&[]}
}

#[tokio::test(flavor="current_thread")]
async fn bounded_application_host_mixes_wait_cancel_expiry_control_dot_area_and_explosion(){
 let dir=PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.local/g3-bounded-host-20261113").join(format!("socket-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()));std::fs::create_dir_all(&dir).unwrap();let stop=Stop(dir.join("stop"));let ready=dir.join("ready.json");let metrics=dir.join("metrics.json");
 let evidence=Arc::new(Mutex::new(Evidence::default()));let app=MixedAdmission{evidence:evidence.clone(),online:false,start:None,target:None,blockers:vec![]};
 let mut service=tokio::spawn(battle_service::run_application_world_with_admission(Options{map:MapAsset::decode(&asset()).unwrap(),accounts:vec![Account{id:1,secret:[7;32],position:P{x:2000,y:2000},speed:3200}],origin:"http://127.0.0.1:59991".into(),port:0,instance:9500,ready:ready.clone(),stop:stop.0.clone(),metrics:metrics.clone()},None,attack(),battle_service::AdmissionConfig{effect_work:n(8),maximum_wait_ticks:4,cast_attempts_per_step:288},Box::new(app)));
 let deadline=Instant::now()+Duration::from_secs(8);while !ready.exists(){assert!(Instant::now()<deadline);if service.is_finished(){panic!("startup {:?}",service.await);}sleep(Duration::from_millis(10)).await;}
 let text=std::fs::read_to_string(&ready).unwrap();assert!(text.contains("\"effect_work_limit\":8"));assert!(text.contains("\"cast_wait_ticks\":4"));assert!(evidence.lock().unwrap().initialized);let port=text.split("\"port\":").nth(1).unwrap().split(',').next().unwrap().parse().unwrap();
 let mut ws=connect(port).await;let mut client=BattleClient::new(MapAsset::decode(&asset()).unwrap());let mut pump=Pump{start:Instant::now(),events:vec![],hold:true,duplicate:false,delta:false,rejections:0};
 loop{assert!(Instant::now()<deadline,"mixed host timed out");tokio::select!{biased;result=&mut service=>panic!("host stopped: {result:?}"),result=std::panic::AssertUnwindSafe(pump.one(&mut ws,&mut client)).catch_unwind()=>{if result.is_err(){std::fs::write(&stop.0,b"stop").unwrap();let result=(&mut service).await;panic!("connection failed; host={result:?}; metrics={:?}",std::fs::read_to_string(&metrics));}}}let e=evidence.lock().unwrap();if e.done&&pump.events.len()>=e.events.len(){break;}}
 {let e=evidence.lock().unwrap();assert_eq!(e.waiters,3);assert_eq!(e.starts,4);assert_eq!(e.health,9963);assert_eq!(e.energy[0],91);assert_eq!(e.energy[1]+e.energy[2],191);assert_eq!(&e.energy[3..],&[91,91]);assert_eq!(pump.events,e.events);assert_eq!(client.vital(e.target.unwrap()).unwrap().health.unwrap().current,e.health);assert!(pump.duplicate);assert_eq!(pump.events.iter().filter(|e|matches!(e.kind,K::ControlApplied{..})).count(),2);assert_eq!(pump.events.iter().filter(|e|matches!(e.kind,K::ControlEnded{..})).count(),2);}
 ws.close(None).await.unwrap();std::fs::write(&stop.0,b"stop").unwrap();timeout(Duration::from_secs(3),service).await.unwrap().unwrap().unwrap();let metrics=std::fs::read_to_string(metrics).unwrap();assert!(metrics.contains("\"observe_failures\":0"));
}

struct JoinPressure;
impl BattleApplication for JoinPressure{
 fn manages_population(&self)->bool{true}fn can_spawn(&self,_:usize)->bool{true}fn born(&mut self,_:&[EntityId])->Result<(),String>{Ok(())}fn joined(&mut self,_:u64,_:EntityId)->Result<(),String>{Ok(())}
 fn initialize(&mut self,b:&mut BattleRuntime)->Result<(),String>{
  let target=b.attach(t(110),P{x:2200,y:2000},0,100,n(100),attack()).unwrap();
  for key in 0..2{b.apply_periodic(PeriodicEffect{source:target,target,key,kind:PeriodicKind::Heal,amount:n(1),first_delay:500,interval:NonZeroU16::new(1000).unwrap(),pulses:NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap();}Ok(())
 }
 fn observe(&mut self,_:&BattleRuntime)->Result<(),String>{Ok(())}fn projections(&self)->&[OwnerProjection]{&[]}
}
#[tokio::test(flavor="current_thread")]
async fn full_effect_budget_refuses_fresh_loadout_without_stopping_host_then_recovers(){
 let dir=PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.local/g3-bounded-host-20261113").join(format!("join-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()));std::fs::create_dir_all(&dir).unwrap();let stop=Stop(dir.join("stop"));let ready=dir.join("ready.json");let metrics=dir.join("metrics.json");
 let service=tokio::spawn(battle_service::run_application_world_with_admission(Options{map:MapAsset::decode(&asset()).unwrap(),accounts:vec![Account{id:1,secret:[7;32],position:P{x:2000,y:2000},speed:3200}],origin:"http://127.0.0.1:59991".into(),port:0,instance:9600,ready:ready.clone(),stop:stop.0.clone(),metrics:metrics.clone()},None,attack(),battle_service::AdmissionConfig{effect_work:n(2),..Default::default()},Box::new(JoinPressure)));
 let deadline=Instant::now()+Duration::from_secs(5);while !ready.exists(){assert!(Instant::now()<deadline);if service.is_finished(){panic!("startup {:?}",service.await);}sleep(Duration::from_millis(10)).await;}
 let text=std::fs::read_to_string(&ready).unwrap();let port=text.split("\"port\":").nth(1).unwrap().split(',').next().unwrap().parse().unwrap();let mut denied=connect(port).await;
 let Message::Close(Some(close))=timeout(Duration::from_secs(2),denied.next()).await.unwrap().unwrap().unwrap()else{panic!("refused loadout must receive close before welcome")};assert_eq!(u16::from(close.code),1013);assert!(!service.is_finished());
 sleep(Duration::from_millis(600)).await;let mut ws=connect(port).await;let mut client=BattleClient::new(MapAsset::decode(&asset()).unwrap());let mut pump=Pump{start:Instant::now(),events:vec![],hold:false,duplicate:false,delta:false,rejections:0};while client.movement().authority().is_none()||client.owner().and_then(|id|client.vital(id)).is_none(){assert!(Instant::now()<deadline);pump.one(&mut ws,&mut client).await;}assert_eq!(client.vital(client.owner().unwrap()).unwrap().health.unwrap().current,100);
 ws.close(None).await.unwrap();std::fs::write(&stop.0,b"stop").unwrap();timeout(Duration::from_secs(3),service).await.unwrap().unwrap().unwrap();assert!(std::fs::read_to_string(metrics).unwrap().contains("\"observe_failures\":0"));
}
