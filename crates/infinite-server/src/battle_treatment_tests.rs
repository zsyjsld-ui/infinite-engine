use super::*;
use crate::battle_application::BattleApplication;
use infinite_core::{ApplicationTreatment,ApplicationTreatmentRequest,DamageRuleRejected,Interaction,InteractionPolicy,ResourceState,World};
use infinite_runtime::TreatmentSkill;

struct TreatmentApp { skills:Vec<TreatmentSkill>, resource:Option<ResourceState> }
impl BattleApplication for TreatmentApp {
    fn treatment_skills(&self,account:u64)->&[TreatmentSkill]{if account==42{&self.skills}else{&[]}}
    fn initial_resource(&self,account:u64)->Option<ResourceState>{if account==42{self.resource}else{None}}
    fn can_spawn(&self,_:usize)->bool{true}
    fn born(&mut self,_:&[EntityId])->Result<(),String>{Ok(())}
    fn joined(&mut self,_:u64,_:EntityId)->Result<(),String>{Ok(())}
    fn observe(&mut self,_:&BattleRuntime)->Result<(),String>{Ok(())}
    fn projections(&self)->&[crate::battle_application::OwnerProjection]{&[]}
}
impl InteractionPolicy for TreatmentApp {
    fn permits(&self,_:&World,_:Interaction)->bool{true}
    fn treatment(&mut self,_:&World,r:ApplicationTreatmentRequest)->Result<ApplicationTreatment,DamageRuleRejected>{
        Ok(ApplicationTreatment{target:r.source,amount:20,shield:None})
    }
}
fn skill(id:u16)->TreatmentSkill{TreatmentSkill{id,resource_cost:11,timing_ms:infinite_core::CadenceTiming{cooldown:1000,recovery:Some((1,700))}}}
fn app()->TreatmentApp{TreatmentApp{skills:vec![skill(16)],resource:Some(ResourceState{current:200,maximum:300})}}
fn runtime()->(BattleRuntime,ControlToken,EntityId){
    let n=|v|NonZeroU32::new(v).unwrap();
    let movement=MovementRuntime::new(infinite_core::CollisionMap::new(GridPosition::default(),n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();
    let mut b=BattleRuntime::with_hit_capacity(movement,2,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:2,..ChasePolicy::default()},64).unwrap();
    b.configure_effect_work_limit(n(32)).unwrap();
    // Account 42 deliberately differs from controller 1 and entity slot 0.
    let token=ControlToken{id:1,epoch:1};
    let entity=b.attach(token,GridPosition{x:1000,y:1000},0,60,n(100),profile()).unwrap();
    (b,token,entity)
}
#[test]
fn trusted_treatment_configuration_rejects_collisions_capacity_and_invalid_timing(){
    assert!(validate_training_player_loadout(&app(),42,8).is_ok());
    assert!(validate_training_player_loadout(&app(),7,0).is_ok());
    assert!(validate_training_player_loadout(&app(),42,0).is_err());
    for id in 0..=15{let mut a=app();a.skills[0].id=id;assert!(validate_training_player_loadout(&a,42,8).is_err());}
    let mut a=app();a.skills.push(skill(16));assert!(validate_training_player_loadout(&a,42,8).is_err());
    a.skills=(16..33).map(skill).collect();assert!(validate_training_player_loadout(&a,42,8).is_ok());
    a.skills.push(skill(33));assert!(validate_training_player_loadout(&a,42,8).is_err());
    a=app();a.skills[0].timing_ms.cooldown=0;assert!(validate_training_player_loadout(&a,42,8).is_err());
    a=app();a.skills[0].timing_ms.recovery=Some((1,0));assert!(validate_training_player_loadout(&a,42,8).is_err());
    a=app();a.resource=Some(ResourceState{current:301,maximum:300});assert!(validate_training_player_loadout(&a,42,8).is_err());
}
#[test]
fn invalid_treatment_loadout_does_not_partially_mutate_world(){
    let(mut b,t,e)=runtime();let mut a=app();a.skills[0].id=13;
    let before=b.movement().world().resource(e);
    assert!(training_owner(&mut b,t,42,None,profile(),8,&a).is_err());
    assert_eq!(b.movement().world().resource(e),before);
    assert_eq!(b.movement().world().health(e).unwrap().current,60);
    assert!(b.submit_with_policy(t,1,BattleInput::Skill(16),&mut a).is_err());
}
#[test]
fn actual_training_grant_uses_account_and_preserves_resource_maximum_through_buff_and_renew(){
    let(mut b,t,e)=runtime();let mut a=app();
    training_owner(&mut b,t,42,None,profile(),8,&a).unwrap();
    assert_eq!(b.movement().world().resource(e).unwrap(),ResourceState{current:200,maximum:300});
    b.submit_with_policy(t,1,BattleInput::Skill(16),&mut a).unwrap();
    assert!(b.submit_with_policy(t,1,BattleInput::Skill(16),&mut a).unwrap().duplicate);
    assert_eq!(b.movement().world().resource(e).unwrap().current,189);
    assert_eq!(b.movement().world().health(e).unwrap().current,80);
    assert_eq!(b.treatment_feedback().len(),1);
    b.submit_with_policy(t,2,BattleInput::Skill(3),&mut a).unwrap();b.resolve_attributes();
    assert_eq!(b.movement().world().resource(e).unwrap(),ResourceState{current:174,maximum:300});
    let renewed=ControlToken{epoch:2,..t};b.renew(renewed).unwrap();
    assert_eq!(b.movement().world().resource(e).unwrap(),ResourceState{current:174,maximum:300});
    assert!(matches!(b.submit_with_policy(renewed,1,BattleInput::Skill(16),&mut a),Err(infinite_runtime::BattleError::Action(infinite_runtime::AttackActionError::Cooldown))));
}
