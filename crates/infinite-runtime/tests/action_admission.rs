use infinite_core::*;
use infinite_runtime::*;
use std::{collections::BTreeMap,num::NonZeroU32};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn t(id:u64)->ControlToken{ControlToken{id,epoch:1}}
fn profile()->TargetedAttack{TargetedAttack{skill:7,timing_ms:CadenceTiming{cooldown:10_000,recovery:None},windup_ms:87,range:3000,damage:n(5),require_sight:false}}
fn shape()->AreaRule{AreaRule{shape:AreaShape::Circle,target_mask:1,scale_per_mille:[1000;4],overlap_direction:GridPosition{x:1,y:0}}}
fn runtime(capacity:usize,hits:usize,bounded:bool)->BattleRuntime{
    let movement=MovementRuntime::new(CollisionMap::new(GridPosition::default(),n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();
    let mut b=BattleRuntime::with_hit_capacity(movement,capacity,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:8.min(capacity),..ChasePolicy::default()},hits).unwrap();
    if bounded{b.configure_effect_work_limit(n(4096)).unwrap();}
    b
}
fn actor(b:&mut BattleRuntime,id:u64,target:bool)->EntityId{
    let entity=b.attach(t(id),GridPosition{x:if target{1500+(id as i32)}else{1000},y:1000},0,1000,n(1000),profile()).unwrap();
    b.configure_resource(t(id),100,100).unwrap();
    if target{b.set_area_target(entity,1,id).unwrap();}
    entity
}
fn skill(b:&mut BattleRuntime,id:u64,flight:Option<ProjectileRule>){
    let attack=AttackSkill{profile:profile(),area:flight.is_none().then_some(shape()),resource_cost:9,physical:None};
    b.grant_skill(t(id),flight.map_or(BattleSkill::Attack(attack),|flight|BattleSkill::Projectile{attack,flight})).unwrap();
    b.submit(t(id),1,BattleInput::Skill(7)).unwrap();
}
fn step(b:&mut BattleRuntime)->infinite_runtime::StepReport{b.clear_feedback();b.step().unwrap()}
fn energy(b:&BattleRuntime,id:u64)->u32{b.movement().world().resource(b.movement().view(id).unwrap().entity).unwrap().current}

#[test]
fn concentrated_area_intents_wait_then_complete_same_hits_as_unbounded_reference(){
    let run=|bounded|{
        let mut b=runtime(8,if bounded{8}else{256},bounded);
        for id in 1..=3{actor(&mut b,id,false);skill(&mut b,id,None);}
        let targets:Vec<_>=(4..=8).map(|id|actor(&mut b,id,true)).collect();
        for id in 1..=3{b.submit(t(id),2,BattleInput::Attack(targets[0])).unwrap();}
        let mut hits=BTreeMap::new();let mut starts=Vec::new();
        for tick in 1..=8{
            step(&mut b);assert_eq!(b.movement().tick().0,tick);
            for e in b.timeline(){if matches!(e.kind,CombatFeedbackKind::WindupStarted{..}){starts.push((e.attacker,e.tick.0));}}
            for hit in b.impacts(){*hits.entry((hit.attacker.index,hit.target.index)).or_insert(0)+=1;}
            if bounded&&tick==1{
                assert_eq!(energy(&b,1),91);assert_eq!(energy(&b,2),100);assert_eq!(energy(&b,3),100);
                for id in [2,3]{assert_eq!(b.view(id).unwrap().phase,BattlePhase::WaitingCapacity);assert!(b.view(id).unwrap().windup.is_none());}
            }
        }
        assert_eq!(starts.len(),3);assert_eq!(hits.values().sum::<u32>(),15);
        for id in 1..=3{assert_eq!(energy(&b,id),91);}
        for target in targets{assert_eq!(b.movement().world().health(target).unwrap().current,985);}
        if bounded{assert_eq!(starts.iter().map(|(_,at)|*at).collect::<Vec<_>>(),[0,100,200]);}
        hits
    };
    assert_eq!(run(true),run(false));
}

#[test]
fn late_targets_cannot_enlarge_an_admitted_area_beyond_its_reserved_work(){
    let mut b=runtime(8,8,true);actor(&mut b,1,false);skill(&mut b,1,None);
    let first=actor(&mut b,2,true);b.submit(t(1),2,BattleInput::Attack(first)).unwrap();
    step(&mut b);assert!(b.view(1).unwrap().windup.is_some());
    let mut targets=vec![first];for id in 3..=8{targets.push(actor(&mut b,id,true));}
    let report=step(&mut b);assert!(report.interval_queries<=MAX_FRAME_QUERIES);
    assert_eq!(b.impacts().len(),7);
    for target in targets{assert_eq!(b.movement().world().health(target).unwrap().current,995);}
}

#[test]
fn query_budget_reserves_future_effect_overlap_and_full_target_growth(){
    let mut b=runtime(128,8192,true);
    for id in 1..=12{actor(&mut b,id,false);skill(&mut b,id,None);}
    let targets:Vec<_>=(13..=128).map(|id|actor(&mut b,id,true)).collect();
    for id in 1..=12{b.submit(t(id),2,BattleInput::Attack(targets[0])).unwrap();}
    step(&mut b);
    let admitted=(1..=12).filter(|id|b.view(*id).unwrap().windup.is_some()).count();
    assert_eq!(admitted,11); // Hit storage fits; active-target materialization/query budget binds at 11.
    assert_eq!(b.view(12).unwrap().phase,BattlePhase::WaitingCapacity);assert_eq!(energy(&b,12),100);
    for i in 0..4096{
        b.apply_periodic(PeriodicEffect{source:targets[i/64],target:targets[i/64],key:(i%64)as u16,kind:PeriodicKind::Heal,amount:n(1),first_delay:25,interval:std::num::NonZeroU16::new(1000).unwrap(),pulses:std::num::NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap();
    }
    let mut hits=0;let mut effects=0;
    for tick in 2..=6{
        let report=step(&mut b);assert_eq!(b.movement().tick().0,tick);assert!(report.interval_queries<=MAX_FRAME_QUERIES);assert!(report.interval_cuts<=MAX_FRAME_CUTS);
        hits+=b.impacts().len();effects+=b.effect_events().len();
    }
    assert_eq!(effects,4096);assert_eq!(hits,12*116);
    for target in targets{assert_eq!(b.movement().world().health(target).unwrap().current,940);}
    for id in 1..=12{assert_eq!(energy(&b,id),91);}
}

#[test]
fn volley_and_area_compete_for_one_admission_budget_without_stalling(){
    let mut b=runtime(8,8,true);
    for id in 1..=3{actor(&mut b,id,false);}
    let flight=ProjectileRule{volley:ProjectileVolley::burst(3,100,3).unwrap(),..ProjectileRule::single(n(10_000),10,1)};
    skill(&mut b,1,Some(flight));skill(&mut b,2,None);skill(&mut b,3,None);
    let targets:Vec<_>=(4..=7).map(|id|actor(&mut b,id,true)).collect();
    for id in 1..=3{b.submit(t(id),2,BattleInput::Attack(targets[0])).unwrap();}
    let mut hits=BTreeMap::new();
    for tick in 1..=12{
        step(&mut b);
        if tick==1{assert_eq!(energy(&b,1),91);assert_eq!(energy(&b,2),91);assert_eq!(energy(&b,3),100);assert_eq!(b.view(3).unwrap().phase,BattlePhase::WaitingCapacity);}
        for hit in b.impacts(){*hits.entry(hit.attacker.index).or_insert(0)+=1;}
    }
    assert_eq!(hits.values().copied().collect::<Vec<u32>>(),[3,4,4]);
    assert_eq!(b.movement().world().health(targets[0]).unwrap().current,975);
    assert_eq!(b.active_projectiles(),0);
    for id in 1..=3{assert_eq!(energy(&b,id),91);}
}

#[test]
fn large_map_capacity_1024_admits_sparse_pierce_explosion_and_area_without_deadlock(){
    let mut b=runtime(1024,1024,true);
    for id in 1..=3{actor(&mut b,id,false);}
    let pierce=ProjectileRule{mode:ProjectileMode::Pierce,volley:ProjectileVolley::burst(3,100,3).unwrap(),..ProjectileRule::single(n(10_000),10,1)};
    let explosion=ProjectileRule{mode:ProjectileMode::Explosion{radius:n(600)},volley:ProjectileVolley::burst(3,100,3).unwrap(),..ProjectileRule::single(n(10_000),10,1)};
    skill(&mut b,1,Some(pierce));
    skill(&mut b,2,Some(explosion));
    skill(&mut b,3,None);
    let targets:Vec<_>=(4..=7).map(|id|actor(&mut b,id,true)).collect();
    for id in 1..=3{b.submit(t(id),2,BattleInput::Attack(targets[0])).unwrap();}
    step(&mut b);
    for id in 1..=3{
        assert!(b.view(id).unwrap().windup.is_some(),"controller {id} must admit on 1024-capacity map with 4 active targets");
        assert_eq!(energy(&b,id),91);
    }
    let mut total_hits=0;
    for _ in 2..=8{step(&mut b);total_hits+=b.impacts().len();}
    assert!(total_hits>=4,"all sparse multi-pellet and area skills must land hits");
}

// Retains the periodic-before-control ordering from the recorded panic. The
// cancellation-aware bound must either admit the complete work or wait first.
#[test]
fn admitted_owned_control_completes_after_same_frame_periodic_outputs(){
    owned_control_with_budget(10);
}
#[test]
fn owned_control_waits_without_charge_when_cancellation_capacity_is_full(){
    owned_control_with_budget(8);
}
fn owned_control_with_budget(limit:u32){
    let mut b=runtime(4,256,false);b.configure_effect_work_limit(n(limit)).unwrap();
    let source=actor(&mut b,1,false);actor(&mut b,2,false);
    let target=actor(&mut b,3,true);actor(&mut b,4,true);
    skill(&mut b,1,None);
    b.bind_hit_status(t(1),7,HitStatus{key:7,damage:n(1),interval_ms:std::num::NonZeroU16::new(250).unwrap(),duration_ms:n(1000)}).unwrap();
    let attack=AttackSkill{profile:profile(),area:None,resource_cost:9,physical:None};
    b.grant_skill(t(2),BattleSkill::Attack(attack)).unwrap();
    b.bind_hit_control(t(2),7,HitControl{spec:ControlSpec{kind:ControlKind::Stun,duration_ms:n(500),move_bps:0},interruption:ControlInterruption::OwnedAttacks}).unwrap();
    b.submit(t(2),1,BattleInput::Skill(7)).unwrap();
    b.submit(t(1),2,BattleInput::Attack(target)).unwrap();step(&mut b);step(&mut b);
    assert_eq!(b.movement().world().active_effects(),2);
    b.submit(t(1),3,BattleInput::CancelAttack).unwrap();
    let mut admitted=0;
    for key in 0..5{
        match b.apply_periodic(PeriodicEffect{source,target:source,key,kind:PeriodicKind::Heal,amount:n(1),first_delay:237,interval:std::num::NonZeroU16::new(1000).unwrap(),pulses:std::num::NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}){
            Ok(_)=>admitted+=1,
            Err(BattleError::Effect(EffectError::WorkCapacity))=>assert_eq!((limit,key),(8,4)),
            other=>panic!("unexpected effect admission: {other:?}"),
        }
    }
    assert_eq!(admitted,if limit==8{4}else{5});
    for _ in 0..3{step(&mut b);}
    b.submit(t(2),2,BattleInput::Attack(source)).unwrap();step(&mut b);
    if limit==8{
        assert_eq!(b.view(2).unwrap().phase,BattlePhase::WaitingCapacity);assert_eq!(energy(&b,2),100);
    }else{assert_eq!(b.view(2).unwrap().windup.unwrap().due_ms,337);assert_eq!(energy(&b,2),91);}
    step(&mut b);
    assert_eq!(b.movement().tick().0,7);
    assert_eq!(b.effect_events().len(),if limit==8{6}else{9});
    let mut owned=Vec::new();b.movement().world().hit_statuses_from(source,&mut owned);
    if limit==8{
        assert_eq!(owned.len(),2);assert_eq!(energy(&b,2),100);
        step(&mut b);assert_eq!(b.view(2).unwrap().windup.unwrap().due_ms,437);assert_eq!(energy(&b,2),91);
        step(&mut b);b.movement().world().hit_statuses_from(source,&mut owned);
    }
    assert_eq!(b.hit_control_feedback().len(),1);
    assert!(b.hit_control_feedback().iter().all(|e|e.result.is_ok()));
    assert!(owned.is_empty());
    assert_eq!(b.effect_events().iter().filter(|e|e.ended==Some(EffectEnd::Manual)).count(),2);
    assert_eq!(b.movement().world().effect_work_reservation().unwrap().cancellation_reserved,0);
}
