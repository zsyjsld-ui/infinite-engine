use super::*;
use infinite_core::{Interaction,InteractionOutcome,InteractionPolicy,World};
struct Gate{allow:Arc<AtomicBool>,commits:Arc<AtomicU64>}
impl InteractionPolicy for Gate{
    fn permits(&self,_:&World,_:Interaction)->bool{self.allow.load(Ordering::Acquire)}
    fn committed(&mut self,_:&World,_:Interaction,_:InteractionOutcome){self.commits.fetch_add(1,Ordering::Relaxed);}
}
struct App{gate:Gate,deny_step:Arc<AtomicBool>,closed:Arc<AtomicU64>}
impl crate::battle_application::BattleApplication for App{
    fn interaction_policy(&mut self)->Option<&mut dyn InteractionPolicy>{Some(&mut self.gate)}
    fn can_spawn(&self,_:usize)->bool{true}
    fn born(&mut self,_:&[EntityId])->Result<(),String>{Ok(())}
    fn joined(&mut self,_:u64,_:EntityId)->Result<(),String>{Ok(())}
    fn session_closed(&mut self,token:ControlToken,_:EntityId)->Result<(),String>{assert_eq!(token,ControlToken{id:1,epoch:2});self.closed.fetch_add(1,Ordering::Release);Ok(())}
    fn before_step(&mut self,b:&mut BattleRuntime,_:&[EntityId])->Result<(),String>{
        if b.view(1).is_ok_and(|v|v.received_sequence==2)&&self.deny_step.swap(false,Ordering::AcqRel){self.gate.allow.store(false,Ordering::Release);}Ok(())
    }
    fn observe(&mut self,_:&BattleRuntime)->Result<(),String>{Ok(())}
    fn projections(&self)->&[crate::battle_application::OwnerProjection]{&[]}
}
struct Stop(Arc<AtomicBool>);impl Drop for Stop{fn drop(&mut self){self.0.store(true,Ordering::Release);}}

struct FormulaApp(u16);
impl InteractionPolicy for FormulaApp{
 fn permits(&self,_:&World,_:Interaction)->bool{true}
 fn snapshot_cast(&self,_:&World,cast:infinite_core::ApplicationCastRequest)->Result<Option<infinite_core::ApplicationCastSnapshot>,infinite_core::DamageRuleRejected>{
  Ok((cast.skill==self.0).then_some(infinite_core::ApplicationCastSnapshot{words:[0;24]}))
 }
 fn cast_damage(&self,_:&World,_:Interaction,_:infinite_core::CastImpact<'_>)->Result<NonZeroU32,infinite_core::DamageRuleRejected>{Ok(NonZeroU32::new(60).unwrap())}
 fn cast_damage_quote(&self,_:&World,_:Interaction,_:infinite_core::CastImpact<'_>)->Result<infinite_core::CastDamageQuote,infinite_core::DamageRuleRejected>{
  Ok(infinite_core::CastDamageQuote{damage:NonZeroU32::new(60).unwrap(),hit_status_damage:(self.0==12).then(||NonZeroU32::new(7).unwrap())})
 }
}
impl crate::battle_application::BattleApplication for FormulaApp{
 fn uses_application_damage(&self,skill:u16)->bool{skill==self.0}
 fn application_hit_status(&self,skill:u16)->Option<infinite_core::HitStatus>{
  (self.0==12&&skill==12).then(||infinite_core::HitStatus{key:77,damage:NonZeroU32::new(1).unwrap(),interval_ms:std::num::NonZeroU16::new(1000).unwrap(),duration_ms:NonZeroU32::new(5000).unwrap()})
 }
 fn can_spawn(&self,_:usize)->bool{true}fn born(&mut self,_:&[EntityId])->Result<(),String>{Ok(())}
 fn joined(&mut self,_:u64,_:EntityId)->Result<(),String>{Ok(())}fn observe(&mut self,_:&BattleRuntime)->Result<(),String>{Ok(())}
 fn projections(&self)->&[crate::battle_application::OwnerProjection]{&[]}
}
#[test]fn training_catalog_selects_one_formula_per_direct_or_projectile_skill(){
 for skill in [1,2,5,7,8,9,10]{
  let n=|v|NonZeroU32::new(v).unwrap();let movement=MovementRuntime::new(infinite_core::CollisionMap::new(GridPosition::default(),n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();
  let mut b=BattleRuntime::with_hit_capacity(movement,2,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:2,..ChasePolicy::default()},64).unwrap();
  let source=ControlToken{id:1,epoch:1};let target_token=ControlToken{id:2,epoch:1};let attack=TargetedAttack{windup_ms:0,..profile()};
  b.attach(source,GridPosition{x:1000,y:1000},0,100,n(100),attack).unwrap();let target=b.attach(target_token,GridPosition{x:1100,y:1000},0,100,n(100),attack).unwrap();b.set_area_target(target,1,2).unwrap();
  let mut app=FormulaApp(skill);training_owner(&mut b,source,source.id,None,attack,3,&app).unwrap();
  b.submit_with_policy(source,1,BattleInput::Skill(skill),&mut app).unwrap();b.submit_with_policy(source,2,BattleInput::Attack(target),&mut app).unwrap();
  for _ in 0..10{b.clear_feedback();b.step_with_policy(&mut app).unwrap();if !b.impacts().is_empty(){break;}}
  assert!(!b.impacts().is_empty(),"skill {skill} must use the application formula without a second built-in snapshot");
  let hit=b.impacts()[0].outcome.health;assert_eq!(hit.before.current-hit.after.current,60,"skill {skill}");
 }
}

#[test]
fn training_catalog_installs_application_status_template_and_impact_quote(){
 let n=|v|NonZeroU32::new(v).unwrap();
 let movement=MovementRuntime::new(infinite_core::CollisionMap::new(GridPosition::default(),n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();
 let mut b=BattleRuntime::with_hit_capacity(movement,2,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:2,..ChasePolicy::default()},64).unwrap();
 b.configure_effect_work_limit(n(64)).unwrap();
 let source=ControlToken{id:1,epoch:1};let attack=TargetedAttack{windup_ms:0,..profile()};
 b.attach(source,GridPosition{x:1000,y:1000},0,1000,n(1000),attack).unwrap();
 let target=b.attach(ControlToken{id:2,epoch:1},GridPosition{x:1100,y:1000},0,1000,n(1000),attack).unwrap();b.set_area_target(target,1,2).unwrap();
 let mut app=FormulaApp(12);training_owner(&mut b,source,source.id,None,attack,4,&app).unwrap();
 b.submit_with_policy(source,1,BattleInput::Skill(12),&mut app).unwrap();b.submit_with_policy(source,2,BattleInput::Attack(target),&mut app).unwrap();
 for _ in 0..10{b.clear_feedback();b.step_with_policy(&mut app).unwrap();if !b.impacts().is_empty(){break;}}
 assert_eq!(b.impacts().len(),1);let hit=b.impacts()[0];assert_eq!(hit.outcome.health.after.current,940);assert_eq!(hit.hit_status_damage,Some(n(7)));
 let world=b.movement().world();let mut effects=vec![];world.entity_effects(target,&mut effects).unwrap();assert_eq!(effects.len(),1);
 let state=world.effect_state(effects[0]).unwrap();
 assert_eq!(state.key,77);assert_eq!(state.expires_at.0,state.next_due.0+4000);
 assert!(matches!(state.kind,infinite_core::EffectStateKind::Periodic{amount,..}if amount==n(7)));
}

#[tokio::test]
async fn host_uses_same_policy_for_command_retirement_step_and_allowed_non_dummy_target(){
    let n=|v|NonZeroU32::new(v).unwrap();let position=GridPosition{x:1000,y:1000};
    let r=MovementRuntime::new(infinite_core::CollisionMap::new(GridPosition::default(),n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();
    let mut b=BattleRuntime::new(r,2,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:2,..ChasePolicy::default()}).unwrap();
    let attack=TargetedAttack{windup_ms:0,damage:n(10),range:1000,..profile()};
    b.attach(ControlToken{id:1,epoch:1},position,3200,100,n(100),attack).unwrap();
    let target=b.attach(ControlToken{id:2,epoch:1},GridPosition{x:1100,y:1000},0,100,n(100),attack).unwrap();
    b.configure_resource(ControlToken{id:1,epoch:1},100,100).unwrap();b.bind_skill(ControlToken{id:1,epoch:1},infinite_runtime::AttackSkill{profile:attack,area:None,resource_cost:30,physical:None}).unwrap();
    let (join_tx,join_rx)=mpsc::channel(2);let(input_tx,input_rx)=mpsc::channel(16);let(state_tx,mut state_rx)=watch::channel(None);let(packet_tx,mut packet_rx)=mpsc::channel(128);let(reply_tx,reply_rx)=oneshot::channel();
    join_tx.try_send(Join{account:Account{id:1,secret:[0;32],position,speed:3200},token:ControlToken{id:1,epoch:2},inputs:input_rx,states:state_tx,packets:packet_tx,reply:reply_tx}).unwrap();
    let allow=Arc::new(AtomicBool::new(false));let commits=Arc::new(AtomicU64::new(0));let deny_step=Arc::new(AtomicBool::new(false));
    let closed=Arc::new(AtomicU64::new(0));let app=App{gate:Gate{allow:allow.clone(),commits:commits.clone()},deny_step:deny_step.clone(),closed:closed.clone()};
    let stop=Arc::new(AtomicBool::new(false));let guard=Stop(stop.clone());
    let worker=std::thread::spawn(move||simulate_observed(b,join_rx,stop,Instant::now(),29,vec![],vec![],None,attack,0,Box::new(app)));
    timeout(Duration::from_secs(3),reply_rx).await.unwrap().unwrap().unwrap();timeout(Duration::from_secs(3),state_rx.changed()).await.unwrap().unwrap();
    let revision=state_rx.borrow().as_ref().unwrap().view.motion_revision;
    let send=|sequence|input_tx.try_send(Inbound::Command(Command{epoch:2,sequence,revision,input:BattleInput::Attack(target)}));
    async fn rejected(rx:&mut mpsc::Receiver<Vec<u8>>){timeout(Duration::from_secs(3),async{loop{let p=rx.recv().await.expect("policy denial must not close peer");if p.starts_with(b"NB01")&&p[4]==130{assert_eq!(p[24],1);break;}}}).await.unwrap();}
    send(1).unwrap();rejected(&mut packet_rx).await;
    allow.store(true,Ordering::Release);send(1).unwrap();rejected(&mut packet_rx).await;
    assert_eq!(commits.load(Ordering::Relaxed),0);
    // Revocation occurs between input admission and step. Only the policy-aware
    // simulation path can suppress this otherwise valid, zero-windup hit.
    deny_step.store(true,Ordering::Release);send(2).unwrap();
    timeout(Duration::from_secs(3),async{loop{if state_rx.borrow().as_ref().is_some_and(|s|s.owner.retired==2&&s.owner.phase==infinite_runtime::BattlePhase::Cancelled){break;}state_rx.changed().await.unwrap();}}).await.unwrap();
    assert_eq!(commits.load(Ordering::Relaxed),0);allow.store(true,Ordering::Release);send(3).unwrap();
    timeout(Duration::from_secs(3),async{while commits.load(Ordering::Relaxed)==0{state_rx.changed().await.unwrap();}}).await.unwrap();
    drop(input_tx);timeout(Duration::from_secs(3),async{while closed.load(Ordering::Acquire)==0{if state_rx.changed().await.is_err(){break;}}}).await.unwrap();assert_eq!(closed.load(Ordering::Acquire),1);
    drop(guard);let metrics=worker.join().unwrap().unwrap();assert_eq!(metrics.rejected,2);assert_eq!(metrics.commands,4);assert_eq!(metrics.input_retire_counts[9],1);assert!(metrics.input_retire_counts.iter().enumerate().all(|(i,&n)|i==9||n==0));assert_eq!(commits.load(Ordering::Relaxed),1);
}
