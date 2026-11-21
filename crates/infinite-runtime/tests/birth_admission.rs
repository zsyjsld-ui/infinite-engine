use infinite_core::*;
use infinite_runtime::*;
use std::num::{NonZeroU16,NonZeroU32};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn t(id:u64)->ControlToken{ControlToken{id,epoch:1}}
fn p(x:i32)->GridPosition{GridPosition{x,y:1000}}
fn profile()->TargetedAttack{TargetedAttack{skill:1,timing_ms:CadenceTiming{cooldown:10_000,recovery:None},windup_ms:1000,range:3000,damage:n(1),require_sight:false}}

#[test]
fn group_with_65_promised_status_kinds_waits_atomically_then_recovers(){
    let movement=MovementRuntime::new(CollisionMap::new(GridPosition::default(),n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();
    let mut b=BattleRuntime::with_hit_capacity(movement,70,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy::default(),256).unwrap();
    b.configure_effect_work_limit(n(512)).unwrap();b.enable_autonomy(AutonomyConfig::default()).unwrap();b.enable_npc_lifecycle(16).unwrap();b.resize_npc_population(2).unwrap();
    let target=b.attach(t(66),p(1500),0,100,n(100),profile()).unwrap();
    for id in 1..=65{
        b.attach(t(id),p(1000),0,100,n(100),profile()).unwrap();
        let attack=AttackSkill{profile:profile(),area:None,resource_cost:0,physical:None};
        b.grant_skill(t(id),BattleSkill::Projectile{attack,flight:ProjectileRule::single(n(1000),10,1)}).unwrap();
        b.bind_hit_status(t(id),1,HitStatus{key:id as u16,damage:n(1),interval_ms:NonZeroU16::new(250).unwrap(),duration_ms:n(1000)}).unwrap();
        b.submit(t(id),1,BattleInput::Skill(1)).unwrap();b.submit(t(id),2,BattleInput::Attack(target)).unwrap();
    }
    b.step().unwrap();assert!((1..=65).all(|id|b.view(id).unwrap().windup.is_some()));
    let before=b.movement().world().len();let population=b.npc_population();let claims=b.movement().world().effect_slot_reservation_counts();
    let mut budget=SpawnBudget::new(2,1).unwrap();let mut out=vec![target];
    let group_profile=NpcGroupProfile{life:SpawnTemplate{maximum_health:n(100),corpse_ticks:3,respawn_ticks:50,ai:None},senses:AiSenses{aggro_radius:1,leash_radius:3,bonus_radius:1,attack_range:1,attack_break_range:1},attack:TargetedAttack{range:1,..profile()},speed:0};
    assert!(matches!(b.spawn_npc_group_with_targets(1,None,group_profile,&[t(67),t(68)],&[p(1600),p(1700)],&mut budget,&mut out,1,100),Err(BattleError::Action(AttackActionError::Effect(EffectError::PerEntityLimit)))));
    assert_eq!(b.movement().world().len(),before);assert_eq!(b.npc_population(),population);assert_eq!(out,[target]);assert_eq!(budget.remaining_members(),2);assert_eq!(budget.remaining_groups(),1);assert!(b.view(67).is_err());assert_eq!(b.movement().world().effect_slot_reservation_counts(),claims);
    b.clear_feedback();b.submit(t(65),3,BattleInput::CancelAttack).unwrap();
    b.spawn_npc_group_with_targets(1,None,group_profile,&[t(67),t(68)],&[p(1600),p(1700)],&mut budget,&mut out,1,100).unwrap();
    assert_eq!(out.len(),2);assert_eq!(budget.remaining_members(),0);assert_eq!(b.movement().world().len(),before+2);
    assert_eq!(b.movement().world().effect_slot_reservation_counts(),(128,128));
    // A new ordinary effect cannot steal any of the 64 promised slots.
    assert!(matches!(b.apply_periodic(PeriodicEffect{source:target,target:out[0],key:0,kind:PeriodicKind::Heal,amount:n(1),first_delay:1000,interval:NonZeroU16::new(1000).unwrap(),pulses:NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}),Err(BattleError::Effect(EffectError::PerEntityLimit))));
    for id in 1..=64{b.submit(t(id),3,BattleInput::CancelAttack).unwrap();}
    b.clear_feedback();b.step().unwrap();assert_eq!(b.movement().world().effect_slot_reservation_counts(),(0,0));assert_eq!(b.movement().world().effect_work_reservation().unwrap().held,0);
}
