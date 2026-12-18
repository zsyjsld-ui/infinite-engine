use infinite_core::*;
use infinite_runtime::*;
use std::num::{NonZeroU16, NonZeroU32};

fn n(value: u32) -> NonZeroU32 { NonZeroU32::new(value).unwrap() }
fn s(value: u16) -> NonZeroU16 { NonZeroU16::new(value).unwrap() }
fn token(id: u64) -> ControlToken { ControlToken { id, epoch: 1 } }
fn position(x: i32) -> GridPosition { GridPosition { x, y: 1000 } }
fn profile() -> TargetedAttack {
    TargetedAttack { skill: 7, timing_ms: CadenceTiming { cooldown: 10_000, recovery: None }, windup_ms: 87, range: 3000, damage: n(5), require_sight: false }
}
fn runtime(capacity: usize, limit: u32) -> BattleRuntime {
    let movement = MovementRuntime::new(CollisionMap::new(GridPosition::default(), n(64), n(64), n(256)).unwrap(), Config::default()).unwrap();
    let mut battle = BattleRuntime::with_hit_capacity(movement, capacity, CadenceGrace { maximum: 0, divisor: n(10) }, ChasePolicy { route_updates_per_step: capacity.min(8), ..ChasePolicy::default() }, 256).unwrap();
    battle.configure_effect_work_limit(n(limit)).unwrap();
    battle
}
fn add(battle: &mut BattleRuntime, id: u64, x: i32) -> EntityId {
    let entity = battle.attach(token(id), position(x), 0, 100, n(10_000), profile()).unwrap();
    battle.configure_resource(token(id), 100, 100).unwrap();
    entity
}
fn periodic(entity: EntityId, key: u16) -> PeriodicEffect {
    PeriodicEffect { source: entity, target: entity, key, kind: PeriodicKind::Heal, amount: n(1), first_delay: 10_000, interval: s(1000), pulses: s(2), refresh: PeriodicRefresh::Replace }
}
fn setup(limit: u32, flight: Option<ProjectileRule>, area: bool) -> (BattleRuntime, EntityId, EntityId) {
    let mut battle = runtime(8, limit);
    let source = add(&mut battle, 1, 1000);
    let target = add(&mut battle, 2, 1500);
    battle.set_area_target(target, 1, 1).unwrap();
    let shape = area.then_some(AreaRule { shape: AreaShape::ForwardHalf, target_mask: 1, scale_per_mille: [1000;4], overlap_direction: GridPosition { x: 1, y: 0 } });
    let attack = AttackSkill { profile: profile(), area: shape, resource_cost: 9, physical: None };
    battle.grant_skill(token(1), flight.map_or(BattleSkill::Attack(attack), |flight| BattleSkill::Projectile { attack, flight })).unwrap();
    battle.bind_hit_status(token(1), 7, HitStatus { key: 7, damage: n(3), interval_ms: s(250), duration_ms: n(1000) }).unwrap();
    battle.submit(token(1), 1, BattleInput::Skill(7)).unwrap();
    (battle, source, target)
}
fn step(battle: &mut BattleRuntime) {
    battle.clear_feedback();
    battle.step().unwrap();
    assert!(battle.hit_status_feedback().iter().all(|notice| notice.result.is_ok()));
    assert!(battle.hit_control_feedback().iter().all(|notice| notice.result.is_ok()));
}
fn held(battle: &BattleRuntime) -> usize { battle.movement().world().effect_work_reservation().unwrap().held }

#[test]
fn target_batch_failure_leaves_every_candidate_and_lease_unchanged(){
    let (mut b,_,target)=setup(256,None,true);
    b.submit(token(1),2,BattleInput::Attack(target)).unwrap();step(&mut b);
    let a=add(&mut b,3,1600);let blocked=add(&mut b,4,1700);let mut ids=Vec::new();
    for key in 0..64{ids.push(b.apply_periodic(periodic(blocked,key)).unwrap().id);}
    let before=b.movement().world().effect_slot_reservation_counts();
    assert!(matches!(b.set_area_targets(&[(a,1,3),(blocked,1,4)]),Err(BattleError::Action(AttackActionError::Effect(EffectError::PerEntityLimit)))));
    assert_eq!(b.movement().world().effect_slot_reservation_counts(),before);
    assert!(matches!(b.submit(token(1),3,BattleInput::Attack(a)),Err(BattleError::Impact(ImpactError::TargetUnavailable))));
    assert_eq!(b.view(1).unwrap().windup.unwrap().due_ms,87);
    b.cancel_effect(ids[0]).unwrap();b.set_area_targets(&[(a,1,3),(blocked,1,4)]).unwrap();
    step(&mut b);assert_eq!(b.impacts().len(),3);assert_eq!(b.hit_status_feedback().len(),3);
    assert!(b.hit_status_feedback().iter().all(|notice|notice.result.is_ok()));
}

#[test]
fn capacity_wait_expires_without_charge_and_replay_cannot_restart_it() {
    let (mut battle, source, target) = setup(2, None, false);
    battle.configure_cast_wait_policy(CastWaitPolicy { maximum_wait_ticks: 2, attempts_per_step: 1 }).unwrap();
    let blocker = battle.apply_periodic(periodic(source, 0)).unwrap().id;
    battle.submit(token(1), 2, BattleInput::Attack(target)).unwrap();
    step(&mut battle);
    assert!(matches!(battle.configure_cast_wait_policy(CastWaitPolicy { maximum_wait_ticks: 100, attempts_per_step: 1 }), Err(BattleError::Configuration)));
    step(&mut battle);
    assert_eq!(battle.view(1).unwrap().phase, BattlePhase::WaitingCapacity);
    step(&mut battle);
    let view = battle.view(1).unwrap();
    assert_eq!(view.phase, BattlePhase::CapacityExpired);
    assert_eq!(view.target, None);
    assert_eq!(view.retired_sequence, 2);
    assert!(battle.timeline().is_empty()); // No accepted cast to cancel.
    assert_eq!(battle.movement().world().resource(source).unwrap().current, 100);
    battle.cancel_effect(blocker).unwrap();
    assert!(battle.submit(token(1), 2, BattleInput::Attack(target)).unwrap().duplicate);
    step(&mut battle);
    step(&mut battle);
    assert_eq!(battle.view(1).unwrap().phase, BattlePhase::CapacityExpired);
    battle.submit(token(1), 3, BattleInput::Attack(target)).unwrap();
    step(&mut battle);
    assert_eq!(battle.view(1).unwrap().windup.unwrap().accepted_ms, 250);
    assert_eq!(battle.movement().world().resource(source).unwrap().current, 91);
}

#[test]
fn bounded_attempts_visit_every_waiter_and_recover_without_starvation() {
    let mut battle = runtime(8, 2);
    battle.configure_cast_wait_policy(CastWaitPolicy { maximum_wait_ticks: 20, attempts_per_step: 1 }).unwrap();
    let target = add(&mut battle, 8, 1500);
    for id in 1..=3 {
        add(&mut battle, id, 1000);
        battle.grant_skill(token(id), BattleSkill::Attack(AttackSkill { profile: profile(), area: None, resource_cost: 9, physical: None })).unwrap();
        battle.bind_hit_status(token(id), 7, HitStatus { key: 7, damage: n(3), interval_ms: s(250), duration_ms: n(1000) }).unwrap();
        battle.submit(token(id), 1, BattleInput::Skill(7)).unwrap();
        battle.submit(token(id), 2, BattleInput::Attack(target)).unwrap();
    }
    // Capacity remains unavailable for two ticks. Retry rotation must carry
    // across frames, rather than restarting with the lowest controller ID.
    let blocker = battle.apply_periodic(periodic(target, 0)).unwrap().id;
    step(&mut battle);
    battle.cancel_effect(blocker).unwrap();
    step(&mut battle);
    let mut accepted = Vec::new();
    for _ in 0..12 {
        step(&mut battle);
        for id in 1..=3 {
            if battle.view(id).unwrap().windup.is_some() && !accepted.contains(&id) {
                accepted.push(id);
                // Cancel before impact so the next waiter can acquire the
                // sole lease; cooldown of this accepted owner is retained.
                battle.submit(token(id), 3, BattleInput::CancelAttack).unwrap();
            }
        }
        if accepted.len() == 3 { break; }
    }
    assert_eq!(accepted, [3, 1, 2]);
    for id in 1..=3 {
        let entity = battle.movement().view(id).unwrap().entity;
        assert_eq!(battle.movement().world().resource(entity).unwrap().current, 91);
    }
    step(&mut battle);
    assert_eq!(held(&battle), 0);
}

#[test]
fn full_runtime_rejects_4097th_effect_and_completes_all_8192_pulses() {
    let mut battle = runtime(65, 4096);
    let entities: Vec<_> = (1..=65).map(|id| add(&mut battle, id, 1000)).collect();
    let mut accepted = 0;
    let mut rejected = 0;
    for index in 0..4097 {
        let effect = PeriodicEffect { first_delay: 1000, ..periodic(entities[index / 64], (index % 64) as u16) };
        match battle.apply_periodic(effect) {
            Ok(_) => accepted += 1,
            Err(BattleError::Effect(EffectError::WorkCapacity)) => rejected += 1,
            other => panic!("unexpected admission: {other:?}"),
        }
    }
    let mut outputs = 0;
    for tick in 1..=41 {
        step(&mut battle);
        assert_eq!(battle.movement().tick().0, tick);
        outputs += battle.effect_events().len();
        if tick == 20 || tick == 40 {
            assert_eq!(battle.effect_events().len(), 4096);
            assert!(battle.effect_events().iter().all(|event| event.scheduled_at.0 == tick * 50));
            let keys: Vec<_> = battle.effect_events().iter().map(|event| (event.target, event.key)).collect();
            let expected: Vec<_> = (0..4096).map(|index| (entities[index/64], (index%64) as u16)).collect();
            assert_eq!(keys, expected);
        }
    }
    assert_eq!((accepted, rejected, outputs), (4096, 1, 8192));
    for &entity in &entities[..64] { assert_eq!(battle.movement().world().health(entity).unwrap().current, 228); }
    assert_eq!(battle.movement().world().health(entities[64]).unwrap().current, 100);
    assert_eq!(battle.movement().world().active_effects(), 0);
    battle.apply_periodic(periodic(entities[64], 0)).unwrap();
    step(&mut battle);
}

#[test]
fn windup_holds_target_slot_and_cancellation_returns_unused_work() {
    let (mut battle, source, target) = setup(128, None, false);
    battle.submit(token(1), 2, BattleInput::Attack(target)).unwrap();
    step(&mut battle);
    assert_eq!(held(&battle), 2);
    for key in 0..63 { battle.apply_periodic(periodic(target, key)).unwrap(); }
    assert!(matches!(battle.apply_periodic(periodic(target, 63)), Err(BattleError::Effect(EffectError::PerEntityLimit))));
    step(&mut battle);
    assert_eq!(held(&battle), 0);
    assert_eq!(battle.movement().world().health(target).unwrap().current, 95);
    assert_eq!(battle.movement().world().resource(source).unwrap().current, 91);
    assert_eq!(battle.movement().world().active_effects(), 64);

    let (mut cancelled, _, target) = setup(2, None, false);
    cancelled.submit(token(1), 2, BattleInput::Attack(target)).unwrap();
    step(&mut cancelled);
    cancelled.submit(token(1), 3, BattleInput::CancelAttack).unwrap();
    step(&mut cancelled);
    assert_eq!(held(&cancelled), 0);
    assert_eq!(cancelled.movement().world().effect_slot_reservation_counts(), (0, 0));
    assert_eq!(cancelled.movement().world().health(target).unwrap().current, 100);
}

#[test]
fn capacity_wait_advances_time_is_cancellable_and_recovers_without_early_charge() {
    let (mut battle, source, target) = setup(2, None, false);
    let blocker = battle.apply_periodic(periodic(source, 0)).unwrap().id;
    battle.submit(token(1), 2, BattleInput::Attack(target)).unwrap();
    step(&mut battle);
    assert_eq!(battle.view(1).unwrap().phase, BattlePhase::WaitingCapacity);
    assert!(battle.view(1).unwrap().windup.is_none());
    assert_eq!(battle.movement().world().resource(source).unwrap().current, 100);
    battle.submit(token(1), 3, BattleInput::CancelAttack).unwrap();
    assert_eq!(battle.view(1).unwrap().phase, BattlePhase::Cancelled);
    battle.cancel_effect(blocker).unwrap();
    battle.submit(token(1), 4, BattleInput::Attack(target)).unwrap();
    step(&mut battle);
    assert_eq!(battle.movement().tick().0, 2);
    assert_eq!(battle.movement().world().resource(source).unwrap().current, 100);
    step(&mut battle);
    assert_eq!(battle.view(1).unwrap().windup.unwrap().accepted_ms, 100);
    assert_eq!(battle.movement().world().resource(source).unwrap().current, 91);
}

#[test]
fn multi_pellet_group_keeps_lease_until_ended_outcomes_transfer() {
    let flight = ProjectileRule { volley: ProjectileVolley::burst(3, 100, 3).unwrap(), ..ProjectileRule::single(n(10_000), 10, 1) };
    let (mut battle, _, target) = setup(16, Some(flight), false);
    battle.submit(token(1), 2, BattleInput::Attack(target)).unwrap();
    let mut hits = 0;
    for tick in 1..=7 {
        step(&mut battle);
        hits += battle.impacts().len();
        if tick == 1 { assert_eq!(held(&battle), 6); }
        if tick == 3 { assert_eq!(held(&battle), 4); }
    }
    assert_eq!(hits, 3);
    assert_eq!(held(&battle), 0);
    assert_eq!(battle.active_projectiles(), 0);
    assert_eq!(battle.movement().world().effect_slot_reservation_counts(), (0, 0));
    assert_eq!(battle.movement().world().health(target).unwrap().current, 85);
}

#[test]
fn new_area_target_registration_is_atomic_and_existing_cast_still_delivers() {
    let (mut battle, _, target) = setup(256, None, true);
    battle.submit(token(1), 2, BattleInput::Attack(target)).unwrap();
    step(&mut battle);
    assert_eq!(held(&battle), 16);
    let late = add(&mut battle, 3, 1700);
    let mut effects = Vec::new();
    for key in 0..64 { effects.push(battle.apply_periodic(periodic(late, key)).unwrap().id); }
    assert!(matches!(battle.set_area_target(late, 1, 2), Err(BattleError::Action(AttackActionError::Effect(EffectError::PerEntityLimit)))));
    assert_eq!(battle.movement().world().effect_slot_reservation_counts(), (1, 1));
    battle.cancel_effect(effects[0]).unwrap();
    battle.set_area_target(late, 1, 2).unwrap();
    assert_eq!(battle.movement().world().effect_slot_reservation_counts(), (2, 2));
    step(&mut battle);
    assert_eq!(battle.impacts().len(), 2);
    for entity in [target, late] { assert_eq!(battle.movement().world().health(entity).unwrap().current, 95); }
    assert_eq!(held(&battle), 0);
    assert_eq!(battle.movement().world().effect_slot_reservation_counts(), (0, 0));
}

#[test]
fn session_revoke_releases_unfinished_volley_and_its_target_claims() {
    let flight = ProjectileRule { volley: ProjectileVolley::burst(3, 100, 3).unwrap(), ..ProjectileRule::single(n(10_000), 10, 1) };
    let (mut battle, _, target) = setup(16, Some(flight), false);
    battle.submit(token(1), 2, BattleInput::Attack(target)).unwrap();
    for _ in 0..3 { step(&mut battle); }
    assert_eq!(held(&battle), 4);
    battle.clear_feedback();
    battle.revoke(token(1)).unwrap();
    for _ in 0..5 { step(&mut battle); }
    assert_eq!(held(&battle), 0);
    assert_eq!(battle.movement().world().effect_slot_reservation_counts(), (0, 0));
    assert_eq!(battle.active_projectiles(), 0);
    assert_eq!(battle.movement().world().health(target).unwrap().current, 95);
}

#[test]
fn hostile_control_does_not_retire_other_groups_already_settled_outcomes() {
    let flight = ProjectileRule::single(n(10_000), 10, 1);
    let (mut battle, source, target) = setup(16, Some(flight), false);
    battle.set_area_target(source, 1, 0).unwrap();
    let attack = AttackSkill { profile: profile(), area: None, resource_cost: 9, physical: None };
    battle.grant_skill(token(2), BattleSkill::Projectile { attack, flight }).unwrap();
    battle.bind_hit_status(token(2), 7, HitStatus { key: 7, damage: n(3), interval_ms: s(250), duration_ms: n(1000) }).unwrap();
    let control = HitControl { spec: ControlSpec { kind: ControlKind::Stun, duration_ms: n(200), move_bps: 0 }, interruption: ControlInterruption::OwnedAttacks };
    for owner in [1, 2] { battle.bind_hit_control(token(owner), 7, control).unwrap(); }
    battle.submit(token(2), 1, BattleInput::Skill(7)).unwrap();
    battle.submit(token(1), 2, BattleInput::Attack(target)).unwrap();
    battle.submit(token(2), 2, BattleInput::Attack(source)).unwrap();
    for _ in 0..3 { step(&mut battle); }
    assert_eq!(battle.impacts().len(), 2);
    assert_eq!(battle.hit_status_feedback().len(), 2);
    assert_eq!(battle.hit_control_feedback().len(), 2);
    assert_eq!(held(&battle), 0);
    assert_eq!(battle.active_projectiles(), 0);
    assert_eq!(battle.movement().world().effect_slot_reservation_counts(), (0, 0));
    for entity in [source, target] { assert_eq!(battle.movement().world().health(entity).unwrap().current, 95); }
}

#[test]
fn lethal_and_fully_absorbed_hits_release_untransferred_effect_promises() {
    for shielded in [false, true] {
        let (mut battle, _, target) = setup(2, None, false);
        if shielded {
            battle.grant_shield(token(2), ShieldProfile::Absorb { capacity: n(100) }, None).unwrap();
        } else {
            battle.bind_skill(token(1), AttackSkill { profile: TargetedAttack { damage: n(100), ..profile() }, area: None, resource_cost: 9, physical: None }).unwrap();
        }
        battle.submit(token(1), 2, BattleInput::Attack(target)).unwrap();
        step(&mut battle);
        assert_eq!(held(&battle), 2);
        step(&mut battle);
        assert_eq!(held(&battle), 0);
        assert_eq!(battle.movement().world().effect_slot_reservation_counts(), (0, 0));
        assert_eq!(battle.movement().world().active_effects(), 0);
        assert_eq!(battle.movement().world().health(target).unwrap().current, if shielded { 100 } else { 0 });
    }
}

#[test]
fn woven_skill_can_reuse_a_full_effect_budget_without_losing_the_old_hit_on_rejection() {
    struct Policy { reject: bool }
    impl InteractionPolicy for Policy {
        fn permits(&self, _: &World, _: Interaction) -> bool { true }
        fn snapshot_cast(&self, _: &World, _: ApplicationCastRequest)
            -> Result<Option<ApplicationCastSnapshot>, DamageRuleRejected> {
            if self.reject { Err(DamageRuleRejected) } else { Ok(None) }
        }
    }
    for reject in [false, true] {
        let (mut b, source, first) = setup(2, None, false);
        let second = add(&mut b, 3, 1600);
        b.grant_skill(token(1), BattleSkill::Attack(AttackSkill {
            profile: TargetedAttack { skill: 8, ..profile() }, area: None,
            resource_cost: 7, physical: None,
        })).unwrap();
        b.bind_hit_status(token(1), 8, HitStatus {
            key: 8, damage: n(2), interval_ms: s(250), duration_ms: n(1000),
        }).unwrap();
        b.submit(token(1), 2, BattleInput::Attack(first)).unwrap();
        step(&mut b);
        let original = b.view(1).unwrap().windup.unwrap();
        assert_eq!(held(&b), 2);
        let result = b.submit_cast_with_policy(token(1), 3,
            CastCommand::CastEntity { skill_id: 8, target: second, flags: 0 }, &mut Policy { reject });
        if reject {
            assert!(matches!(result, Err(BattleError::Action(AttackActionError::Impact(ImpactError::DamageRejected)))));
            assert_eq!(b.view(1).unwrap().windup, Some(original));
        } else {
            assert_eq!(result.unwrap().cancelled_cast, Some(original));
        }
        assert_eq!(held(&b), 2);
        step(&mut b);
        if !reject { step(&mut b); }
        let world = b.movement().world();
        assert_eq!(world.resource(source).unwrap().current, if reject { 91 } else { 84 });
        assert_eq!(world.health(first).unwrap().current, if reject { 95 } else { 100 });
        assert_eq!(world.health(second).unwrap().current, if reject { 100 } else { 95 });
        assert_eq!(world.active_effects(), 1);
        assert_eq!(held(&b), 0);
        assert_eq!(world.effect_slot_reservation_counts(), (0, 0));
    }
}
