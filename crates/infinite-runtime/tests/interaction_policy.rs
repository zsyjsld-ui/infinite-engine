use infinite_core::*;
use infinite_runtime::*;
use std::num::{NonZeroU16,NonZeroU32};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn t(v:u64)->ControlToken{ControlToken{id:v,epoch:1}}
fn p(x:i32)->GridPosition{GridPosition{x,y:1000}}
fn profile()->TargetedAttack{TargetedAttack{skill:7,timing_ms:CadenceTiming{cooldown:4000,recovery:None},windup_ms:87,range:3000,damage:n(100),require_sight:true}}
fn setup()->(BattleRuntime,Vec<EntityId>){
    let r=MovementRuntime::new(CollisionMap::new(p(0),n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();
    let mut b=BattleRuntime::with_hit_capacity(r,4,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:4,..ChasePolicy::default()},64).unwrap();
    let mut ids=vec![];
    for (i,x) in [1000,1500,2000,2100].into_iter().enumerate(){
        let token=t(i as u64+1);let entity=b.attach(token,p(x),0,200,n(200),profile()).unwrap();
        b.configure_resource(token,100,100).unwrap();b.enable_components(token,ComponentScope::Nearby).unwrap();
        if i>0{b.set_area_target(entity,1,i as u64).unwrap();}ids.push(entity);
    }(b,ids)
}
#[derive(Default)]
struct Gate{blocked:Vec<EntityId>,close_after:Option<usize>,reject_dead_source:bool,commits:Vec<(Interaction,InteractionOutcome)>}
impl InteractionPolicy for Gate{
    fn permits(&self,w:&World,i:Interaction)->bool{
        !self.blocked.contains(&i.target)&&self.close_after.is_none_or(|n|self.commits.len()<n)
            &&(!self.reject_dead_source||w.health(i.source).is_ok_and(|h|!h.is_depleted()))
    }
    fn committed(&mut self,w:&World,i:Interaction,o:InteractionOutcome){
        match o{InteractionOutcome::Damage(d)=>assert_eq!(w.health(i.target).unwrap(),d.health.after),
            InteractionOutcome::Health(h)=>assert_eq!(w.health(i.target).unwrap(),h.after),_=>{}}
        self.commits.push((i,o));
    }
}
fn run(b:&mut BattleRuntime,g:&mut Gate,steps:usize)->Vec<TimedImpact>{
    let mut hits=vec![];for _ in 0..steps{b.clear_feedback();b.step_with_policy(g).unwrap();hits.extend_from_slice(b.impacts());}hits
}
fn hp(b:&BattleRuntime,e:EntityId)->u32{b.movement().world().health(e).unwrap().current}
fn periodic(source:EntityId,target:EntityId,kind:PeriodicKind,amount:u32,delay:u16)->PeriodicEffect{
    PeriodicEffect{source,target,key:10,kind,amount:n(amount),first_delay:delay,interval:NonZeroU16::new(50).unwrap(),pulses:NonZeroU16::new(3).unwrap(),refresh:PeriodicRefresh::Replace}
}
#[test]
fn permission_changed_during_windup_denies_without_consuming_shield_or_emitting_hit(){
    let(mut b,e)=setup();let mut g=Gate::default();b.grant_shield(t(2),ShieldProfile::Absorb{capacity:n(200)},None).unwrap();
    b.submit_with_policy(t(1),1,BattleInput::Attack(e[1]),&mut g).unwrap();run(&mut b,&mut g,1);
    g.blocked.push(e[1]);assert!(run(&mut b,&mut g,1).is_empty());assert_eq!(hp(&b,e[1]),200);assert!(g.commits.is_empty());
    assert!(matches!(b.movement().world().shield(e[1]).unwrap().unwrap().profile,ShieldProfile::Absorb{capacity} if capacity.get()==200));
    assert!(b.timeline().iter().any(|f|matches!(f.kind,CombatFeedbackKind::WindupCancelled{..})));
}
#[test]
fn area_permission_precedes_count_scaling_and_each_commit_is_checked(){
    for close in [None,Some(1)]{
        let(mut b,e)=setup();let mut g=Gate{blocked:vec![e[3]],close_after:close,..Gate::default()};
        b.bind_skill(t(1),AttackSkill{profile:profile(),area:Some(AreaRule{shape:AreaShape::Circle,target_mask:1,scale_per_mille:[1000,750,500,250],overlap_direction:GridPosition{x:1,y:0}}),resource_cost:0,physical:None}).unwrap();
        b.submit_with_policy(t(1),1,BattleInput::Attack(e[1]),&mut g).unwrap();let hits=run(&mut b,&mut g,2);
        assert_eq!(hits.len(),close.unwrap_or(2));assert!(hits.iter().all(|h|h.outcome.health.after.current==125));
        assert_eq!(hp(&b,e[3]),200);if close.is_some(){assert_eq!(hp(&b,e[2]),200);}
    }
}
#[test]
fn fully_absorbed_damage_still_commits_once_with_skill_and_exact_time(){
    let(mut b,e)=setup();let mut g=Gate::default();b.grant_shield(t(2),ShieldProfile::Absorb{capacity:n(200)},None).unwrap();
    b.submit_with_policy(t(1),1,BattleInput::Attack(e[1]),&mut g).unwrap();assert_eq!(run(&mut b,&mut g,2).len(),1);
    assert_eq!(g.commits.len(),1);assert_eq!(g.commits[0].0,Interaction{source:e[0],target:e[1],time:InteractionTime::Milliseconds(87),kind:InteractionKind::Direct{skill:7}});
    assert!(matches!(g.commits[0].1,InteractionOutcome::Damage(d) if d.absorbed==100&&d.health.after.current==200));
}
#[test]
fn protected_front_entity_does_not_intercept_first_piercing_or_burst_projectiles(){
    for(mode,volley,expected)in [(ProjectileMode::First,ProjectileVolley::default(),1),(ProjectileMode::Pierce,ProjectileVolley::default(),1),(ProjectileMode::First,ProjectileVolley::burst(3,100,2).unwrap(),2)]{
        let(mut b,e)=setup();let mut g=Gate{blocked:vec![e[1]],..Gate::default()};
        let attack=AttackSkill{profile:TargetedAttack{damage:n(10),..profile()},area:None,resource_cost:0,physical:None};
        b.bind_projectile_skill(t(1),attack,ProjectileRule{mode,volley,..ProjectileRule::single(n(1000),10,1)}).unwrap();
        b.submit_with_policy(t(1),1,BattleInput::Attack(e[2]),&mut g).unwrap();let hits=run(&mut b,&mut g,28);
        assert_eq!(hits.len(),expected);assert!(hits.iter().all(|h|h.target==e[2]));assert_eq!(hp(&b,e[1]),200);
        assert!(g.commits.iter().all(|(i,_)|i.kind==InteractionKind::Projectile{skill:7}));
    }
}
#[test]
fn explosion_rechecks_policy_between_members_and_preserves_visual_lifetime(){
    let(mut b,e)=setup();let mut g=Gate{close_after:Some(1),..Gate::default()};
    b.bind_projectile_skill(t(1),AttackSkill{profile:profile(),area:None,resource_cost:0,physical:None},ProjectileRule{mode:ProjectileMode::Explosion{radius:n(160)},..ProjectileRule::single(n(1000),10,1)}).unwrap();
    b.submit_with_policy(t(1),1,BattleInput::Attack(e[2]),&mut g).unwrap();let hits=run(&mut b,&mut g,22);
    assert_eq!(hits.len(),1);assert_eq!(hits[0].target,e[2]);assert_eq!(hp(&b,e[3]),200);assert_eq!(b.active_projectiles(),1);
    run(&mut b,&mut g,6);assert_eq!(b.active_projectiles(),0);
}
#[test]
fn periodic_denial_ends_effect_and_removes_projection_without_fake_health_event(){
    let(mut b,e)=setup();let mut g=Gate{blocked:vec![e[1]],..Gate::default()};
    let effect=b.apply_periodic(periodic(e[0],e[1],PeriodicKind::Damage,10,20)).unwrap();b.publish_components().unwrap();
    assert!(b.movement().world().components(e[1]).unwrap().iter().any(|r|r.key.kind==ComponentKind::Effect));
    run(&mut b,&mut g,1);assert_eq!(hp(&b,e[1]),200);assert!(g.commits.is_empty());assert!(b.movement().world().effect_state(effect.id).is_err());
    assert!(b.timeline().iter().all(|e|!matches!(e.kind,CombatFeedbackKind::Hit{..})));b.publish_components().unwrap();
    assert!(!b.movement().world().components(e[1]).unwrap().iter().any(|r|r.key.kind==ComponentKind::Effect));
    g.blocked.clear();run(&mut b,&mut g,3);assert!(g.commits.is_empty());assert_eq!(hp(&b,e[1]),200);
}
#[test]
fn instant_shield_command_uses_policy_for_boundary_effects_before_cost(){
    let(mut b,e)=setup();let mut g=Gate{blocked:vec![e[0]],..Gate::default()};
    b.apply_periodic(periodic(e[1],e[0],PeriodicKind::DrainResource,100,0)).unwrap();
    b.grant_skill(t(1),BattleSkill::Shield(ShieldSkill{id:8,timing_ms:CadenceTiming{cooldown:1000,recovery:None},resource_cost:30,duration_ms:None,profile:ShieldProfile::Absorb{capacity:n(70)}})).unwrap();
    b.submit_with_policy(t(1),1,BattleInput::Skill(8),&mut g).unwrap();
    assert_eq!(b.movement().world().resource(e[0]).unwrap().current,70);assert!(b.movement().world().shield(e[0]).unwrap().is_some());assert!(g.commits.is_empty());
}
#[test]
fn source_death_is_read_at_projectile_settlement_and_status_precedes_attack(){
    let(mut b,e)=setup();let mut g=Gate{reject_dead_source:true,..Gate::default()};
    b.bind_projectile_skill(t(1),AttackSkill{profile:profile(),area:None,resource_cost:0,physical:None},ProjectileRule::single(n(1000),10,1)).unwrap();
    b.submit_with_policy(t(1),1,BattleInput::Attack(e[2]),&mut g).unwrap();run(&mut b,&mut g,2);
    b.apply_periodic(periodic(e[3],e[0],PeriodicKind::Damage,200,1)).unwrap();assert!(run(&mut b,&mut g,24).is_empty());assert_eq!(hp(&b,e[1]),200);assert_eq!(hp(&b,e[0]),0);
    let(mut b,e)=setup();let mut g=Gate::default();b.apply_periodic(periodic(e[3],e[1],PeriodicKind::Damage,200,87)).unwrap();
    b.submit_with_policy(t(1),1,BattleInput::Attack(e[1]),&mut g).unwrap();assert!(run(&mut b,&mut g,2).is_empty());
    assert_eq!(g.commits.len(),1);assert_eq!(g.commits[0].0.time,InteractionTime::Milliseconds(87));assert!(matches!(g.commits[0].0.kind,InteractionKind::Periodic{..}));
}
#[test]
fn rejected_attack_is_retired_and_cannot_replay_after_permission_returns(){
    let(mut b,e)=setup();let mut g=Gate{blocked:vec![e[1]],..Gate::default()};
    b.bind_skill(t(1),AttackSkill{profile:profile(),area:None,resource_cost:30,physical:None}).unwrap();
    assert!(matches!(b.submit_with_policy(t(1),1,BattleInput::Attack(e[1]),&mut g),Err(BattleError::PolicyDenied)));
    assert_eq!(b.view(1).unwrap().received_sequence,1);assert_eq!(b.view(1).unwrap().retired_sequence,1);assert!(b.view(1).unwrap().target.is_none());
    g.blocked.clear();assert!(matches!(b.submit_with_policy(t(1),1,BattleInput::Attack(e[1]),&mut g),Err(BattleError::PolicyDenied)));
    assert!(run(&mut b,&mut g,3).is_empty());assert_eq!(b.movement().world().resource(e[0]).unwrap().current,100);
    b.submit_with_policy(t(1),2,BattleInput::Attack(e[1]),&mut g).unwrap();assert_eq!(run(&mut b,&mut g,2).len(),1);assert_eq!(b.movement().world().resource(e[0]).unwrap().current,70);
}
#[test]
fn policy_revocation_stops_chasing_and_windup_without_retrying_or_recharging(){
    for range in [20,3000]{
        let(mut b,e)=setup();let mut g=Gate::default();b.bind_skill(t(1),AttackSkill{profile:TargetedAttack{range,..profile()},area:None,resource_cost:30,physical:None}).unwrap();
        b.submit_with_policy(t(1),1,BattleInput::Attack(e[1]),&mut g).unwrap();run(&mut b,&mut g,1);
        let charged=b.movement().world().resource(e[0]).unwrap().current;g.blocked.push(e[1]);assert!(run(&mut b,&mut g,1).is_empty());
        assert_eq!(b.view(1).unwrap().phase,BattlePhase::Cancelled);assert!(b.view(1).unwrap().target.is_none());assert!(b.view(1).unwrap().windup.is_none());
        g.blocked.clear();assert!(run(&mut b,&mut g,90).is_empty());assert_eq!(b.movement().world().resource(e[0]).unwrap().current,charged);
    }
}
