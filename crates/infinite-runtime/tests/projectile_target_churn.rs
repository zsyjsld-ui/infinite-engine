use infinite_core::*;
use infinite_runtime::*;
use std::num::{NonZeroU16, NonZeroU32};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn t(id:u64)->ControlToken{ControlToken{id,epoch:1}}
fn p(x:i32)->GridPosition{GridPosition{x,y:1000}}
fn attack()->TargetedAttack{TargetedAttack{skill:1,timing_ms:CadenceTiming{cooldown:60_000,recovery:None},windup_ms:0,range:6000,damage:n(1),require_sight:false}}
fn npc()->TemporaryNpcProfile{TemporaryNpcProfile{maximum_health:n(100),corpse_ticks:1,speed:0,senses:AiSenses{aggro_radius:1,leash_radius:3,bonus_radius:1,attack_range:1,attack_break_range:1},attack:TargetedAttack{range:1,..attack()}}}
fn step(b:&mut BattleRuntime){b.clear_feedback();b.step().unwrap();}
fn birth(b:&mut BattleRuntime,id:u64,x:i32)->EntityId{
    let ticket=b.reserve_npc_appearance_with_target(t(id),p(x),1,npc(),1,id).unwrap();
    let entity=b.realize_npc_appearance(ticket).unwrap();
    assert_eq!(b.activate_npc_appearance(t(id)).unwrap(),entity);entity
}
fn hit_and_remove(b:&mut BattleRuntime,source:EntityId,target:EntityId){
    let mut hit=false;
    for _ in 0..40{step(b);if b.impacts().iter().any(|h|h.target==target){hit=true;break;}}
    assert!(hit,"projectile must hit each admitted generation");
    assert!(b.hit_status_feedback().iter().all(|e|e.result.is_ok()),"{:?}",b.hit_status_feedback());
    b.apply_periodic(PeriodicEffect{source,target,key:99,kind:PeriodicKind::Damage,amount:n(1000),first_delay:1,interval:NonZeroU16::new(1).unwrap(),pulses:NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap();
    for _ in 0..3{step(b);}
    assert!(b.npc_birth_room()>0);
}
fn setup(capacity:usize,status:bool,mode:ProjectileMode)->(BattleRuntime,EntityId,EntityId){
    let movement=MovementRuntime::new(CollisionMap::new(GridPosition::default(),n(64),n(64),n(256)).unwrap(),Config{max_controllers:capacity,commands_per_tick:capacity,..Config::default()}).unwrap();
    let mut b=BattleRuntime::with_hit_capacity(movement,capacity,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:capacity,..ChasePolicy::default()},128).unwrap();
    b.enable_autonomy(AutonomyConfig::default()).unwrap();b.enable_npc_lifecycle(8).unwrap();b.configure_effect_work_limit(n(32)).unwrap();
    let source=b.attach(t(1),p(1000),0,100,n(100),attack()).unwrap();
    let first=birth(&mut b,2,1500);
    b.grant_skill(t(1),BattleSkill::Projectile{attack:AttackSkill{profile:attack(),area:None,resource_cost:0,physical:None},flight:ProjectileRule{mode,extend_to_range:mode==ProjectileMode::Pierce,..ProjectileRule::single(n(1000),1,1)}}).unwrap();
    if status{b.bind_hit_status(t(1),1,HitStatus{key:1,damage:n(1),interval_ms:NonZeroU16::new(250).unwrap(),duration_ms:n(1000)}).unwrap();}
    b.submit(t(1),1,BattleInput::Skill(1)).unwrap();b.submit(t(1),2,BattleInput::Attack(first)).unwrap();
    (b,source,first)
}
#[test]
fn exhausted_pierce_cannot_accept_a_new_target_generation(){
    for status in [true,false]{
    let (mut b,source,first)=setup(2,status,ProjectileMode::Pierce);
    hit_and_remove(&mut b,source,first);
    let second=birth(&mut b,3,2500);assert_ne!(first,second);
    hit_and_remove(&mut b,source,second);
    assert_eq!(b.active_projectiles(),1);assert_eq!(b.movement().world().effect_slot_reservation_counts(),(0,0));
    assert!(matches!(b.reserve_npc_appearance_with_target(t(4),p(3500),1,npc(),1,4),Err(BattleError::Action(AttackActionError::Effect(EffectError::WorkCapacity)))));
    assert_eq!(b.pending_npc_appearances(),0);assert_eq!(b.npc_birth_room(),1);
    // All accepted work completes; eligibility resumes when the cast finishes.
    while b.active_projectiles()>0{step(&mut b);assert!(b.movement().tick().0<130);}
    let third=birth(&mut b,4,3500);assert_ne!(second,third);
    assert_eq!(b.movement().world().health(third).unwrap().current,100);
    }
}
#[test]
fn paid_future_generation_keeps_its_place_during_churn(){
    let (mut b,source,first)=setup(3,true,ProjectileMode::Pierce);
    hit_and_remove(&mut b,source,first);
    let second=birth(&mut b,3,2500);hit_and_remove(&mut b,source,second);
    let paid=b.reserve_npc_appearance_with_target(t(4),p(3500),1,npc(),1,4).unwrap();
    assert!(matches!(b.reserve_npc_appearance_with_target(t(5),p(4000),1,npc(),1,5),Err(BattleError::Action(AttackActionError::Effect(EffectError::WorkCapacity)))));
    assert_eq!(b.pending_npc_appearances(),1);
    for _ in 0..4{step(&mut b);}
    let third=b.realize_npc_appearance(paid).unwrap();b.activate_npc_appearance(t(4)).unwrap();
    hit_and_remove(&mut b,source,third);assert_eq!(b.pending_npc_appearances(),0);
    assert_eq!(b.movement().world().effect_slot_reservation_counts(),(0,0));
}
#[test]
fn completed_explosion_presentation_does_not_retain_target_admission(){
    let (mut b,source,first)=setup(2,true,ProjectileMode::Explosion{radius:n(10)});
    hit_and_remove(&mut b,source,first);
    assert_eq!(b.active_projectiles(),1,"blast presentation remains visible");
    let second=birth(&mut b,3,2500);
    // Cancelling an already exploded visual must not release damaging ownership twice.
    b.revoke(t(1)).unwrap();assert_eq!(b.active_projectiles(),0);
    assert_eq!(b.movement().world().health(second).unwrap().current,100);
    assert_eq!(b.movement().world().effect_slot_reservation_counts(),(0,0));
}
