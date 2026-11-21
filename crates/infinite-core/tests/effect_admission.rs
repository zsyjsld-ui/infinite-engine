use infinite_core::*;
use std::num::{NonZeroU16, NonZeroU32};

fn n(value: u32) -> NonZeroU32 { NonZeroU32::new(value).unwrap() }
fn s(value: u16) -> NonZeroU16 { NonZeroU16::new(value).unwrap() }
fn world(limit: u32) -> World {
    let mut world = World::default();
    world.use_millisecond_effects().unwrap();
    world.configure_effect_work_limit(n(50), n(limit)).unwrap();
    world
}
fn actor(world: &mut World) -> EntityId {
    let id = world.spawn(GridPosition::default()).unwrap();
    world.configure_health(id, 100, n(10_000)).unwrap();
    id
}
fn periodic(id: EntityId, key: u16, interval: u16, pulses: u16) -> PeriodicEffect {
    PeriodicEffect {
        source: id, target: id, key, kind: PeriodicKind::Heal, amount: n(1),
        first_delay: 1000, interval: s(interval), pulses: s(pulses),
        refresh: PeriodicRefresh::Replace,
    }
}
fn reserved(world: &World) -> usize { world.effect_work_reservation().unwrap().reserved }

#[test]
fn same_deadline_admission_rejects_4097th_and_delivers_all_accepted_pulses() {
    let mut world = world(4096);
    let entities: Vec<_> = (0..65).map(|_| actor(&mut world)).collect();
    let mut accepted = Vec::new();
    for index in 0..4096 {
        accepted.push(world.apply_periodic_milliseconds(
            periodic(entities[index / 64], (index % 64) as u16, 1000, 2), 0,
        ).unwrap().id);
    }
    assert_eq!(world.apply_periodic_milliseconds(periodic(entities[64], 0, 1000, 2), 0), Err(EffectError::WorkCapacity));
    assert_eq!(world.active_effects(), 4096);
    let (mut events, mut combat) = (Vec::new(), Vec::new());
    for now in [1000, 2000] {
        let report = world.resolve_effects_milliseconds(now, 4096, &mut events, &mut combat).unwrap();
        assert_eq!(report.processed, 4096);
        assert_eq!(report.overdue, None);
        assert_eq!(report.blocked, None);
        assert_eq!(events.iter().map(|event| event.id).collect::<Vec<_>>(), accepted);
        assert!(events.iter().all(|event| event.scheduled_at == Tick(now)));
    }
    for &entity in &entities[..64] { assert_eq!(world.health(entity).unwrap().current, 228); }
    assert_eq!(world.health(entities[64]).unwrap().current, 100);
    assert_eq!(reserved(&world), 0);
    assert_eq!(world.active_effects(), 0);
    world.apply_periodic_milliseconds(periodic(entities[64], 0, 1000, 2), 2000).unwrap();
}

#[test]
fn fast_periods_and_future_phase_crossings_stay_within_reserved_window() {
    let mut world = world(105);
    let entity = actor(&mut world);
    for (key, interval) in [1, 2, 3, 5].into_iter().enumerate() {
        let mut effect = periodic(entity, key as u16, interval, 200);
        effect.first_delay = key as u16;
        world.apply_periodic_milliseconds(effect, 0).unwrap();
    }
    assert_eq!(reserved(&world), 51 + 26 + 17 + 11);
    assert_eq!(world.apply_periodic_milliseconds(periodic(entity, 4, 1000, 1), 0), Err(EffectError::WorkCapacity));
    let (mut events, mut combat, mut times) = (Vec::new(), Vec::new(), Vec::new());
    for now in 0..=1000 {
        let report = world.resolve_effects_milliseconds(now, 4096, &mut events, &mut combat).unwrap();
        assert_eq!(report.overdue, None);
        times.extend(events.iter().map(|event| event.scheduled_at.0));
    }
    assert_eq!(times.len(), 800);
    for start in 0..=1000 {
        assert!(times.iter().filter(|&&time| time >= start && time <= start + 50).count() <= 105);
    }
    assert_eq!(world.health(entity).unwrap().current, 900);
    assert_eq!(reserved(&world), 0);
}

#[test]
fn rejected_replacement_and_weak_extension_leave_old_effect_unchanged() {
    let mut world = world(2);
    let entity = actor(&mut world);
    let mut initial = periodic(entity, 0, 1, 1);
    initial.amount = n(10);
    let original = world.apply_periodic_milliseconds(initial, 0).unwrap().id;
    world.apply_periodic_milliseconds(periodic(entity, 1, 1000, 2), 0).unwrap();
    let before = world.effect_state(original).unwrap();
    let mut replacement = periodic(entity, 0, 1, 3);
    for refresh in [PeriodicRefresh::Replace, PeriodicRefresh::StrongerOrExtend] {
        replacement.refresh = refresh;
        assert_eq!(world.apply_periodic_milliseconds(replacement, 10), Err(EffectError::WorkCapacity));
        assert_eq!(world.effect_state(original).unwrap(), before);
        assert_eq!(reserved(&world), 2);
        assert_eq!(world.health(entity).unwrap().current, 100);
    }
    world.cancel_effect_milliseconds(original, 10).unwrap();
    assert_eq!(reserved(&world), 1);
    assert_eq!(world.cancel_effect_milliseconds(original, 10), Err(EffectError::InvalidEffect));
    assert_eq!(reserved(&world), 1);
}

#[test]
fn buff_and_control_share_capacity_and_despawn_releases_it() {
    let mut world = world(2);
    let entity = actor(&mut world);
    world.configure_attributes(entity, CombatAttributes {
        attack: 100, break_power: 10, defense: 10, maximum_health: n(10_000),
        maximum_resource: 50, level: s(1),
    }).unwrap();
    let effect = world.apply_periodic_milliseconds(periodic(entity, 0, 1000, 2), 0).unwrap().id;
    let buff = AttributeBuff { source: entity, target: entity, key: 1, duration: s(100), modifiers: BuffModifiers::default() };
    world.apply_buff_milliseconds(buff, 0).unwrap();
    let control = ControlSpec { kind: ControlKind::Slow, duration_ms: n(100), move_bps: 5000 };
    assert_eq!(world.apply_control_milliseconds(entity, entity, control, 0), Err(EffectError::WorkCapacity));
    assert_eq!(world.control_state_milliseconds(entity, 0).unwrap().move_bps, 10_000);
    assert_eq!(world.check_buff_milliseconds(AttributeBuff { key: 2, ..buff }, 0, n(100)), Err(EffectError::WorkCapacity));
    assert_eq!(world.apply_buff_milliseconds(AttributeBuff { key: 2, ..buff }, 0), Err(EffectError::WorkCapacity));
    assert_eq!(world.active_effects(), 2);
    world.cancel_effect_milliseconds(effect, 0).unwrap();
    world.apply_control_milliseconds(entity, entity, control, 0).unwrap();
    world.apply_control_milliseconds(entity, entity, ControlSpec { move_bps: 3000, ..control }, 10).unwrap();
    world.apply_buff_milliseconds(buff, 10).unwrap();
    assert_eq!(reserved(&world), 2);
    world.despawn(entity).unwrap();
    assert_eq!(reserved(&world), 0);
}

#[test]
fn configuration_cannot_change_clock_or_rebudget_an_active_queue() {
    let mut world = World::default();
    assert_eq!(world.configure_effect_work_limit(n(50), n(10)), Err(EffectError::Timebase));
    world.use_millisecond_effects().unwrap();
    assert_eq!(world.configure_effect_work_limit(n(50), n(4097)), Err(EffectError::InvalidWorkLimit));
    let entity = actor(&mut world);
    world.apply_periodic_milliseconds(periodic(entity, 0, 1, 100), 0).unwrap();
    assert_eq!(world.configure_effect_work_limit(n(50), n(10)), Err(EffectError::InvalidWorkLimit));
    assert_eq!(world.effect_work_reservation(), None);
}

#[test]
fn lethal_status_and_death_cleanup_release_exactly_once() {
    let mut world = world(3);
    let source = actor(&mut world);
    let target = actor(&mut world);
    let status = HitStatus { key: 1, damage: n(100), interval_ms: s(250), duration_ms: n(1000) };
    world.apply_hit_status_milliseconds(source, target, status, 0).unwrap();
    world.apply_hit_status_milliseconds(source, target, HitStatus { key: 2, ..status }, 0).unwrap();
    world.apply_control_milliseconds(source, target, ControlSpec {
        kind: ControlKind::Stun, duration_ms: n(1000), move_bps: 0,
    }, 0).unwrap();
    assert_eq!(reserved(&world), 3);
    let (mut events, mut combat) = (Vec::new(), Vec::new());
    let report = world.resolve_effects_milliseconds(250, 1, &mut events, &mut combat).unwrap();
    assert_eq!(report.processed, 1);
    assert_eq!(world.health(target).unwrap().current, 0);
    assert_eq!(events[0].ended, Some(EffectEnd::TargetDepleted));
    assert_eq!(reserved(&world), 2);
    assert_eq!(world.clear_depleted_hit_statuses(target).unwrap(), 2);
    assert_eq!(world.clear_depleted_hit_statuses(target).unwrap(), 0);
    assert_eq!(reserved(&world), 0);
    world.despawn(target).unwrap();
    assert_eq!(reserved(&world), 0);
}

#[test]
fn held_cast_work_blocks_unreserved_effects_and_transfers_on_hit() {
    let mut world = world(2);
    let source = actor(&mut world);
    let target = actor(&mut world);
    let lease = world.reserve_effect_work(n(2)).unwrap();
    assert_eq!(world.effect_work_reservation().unwrap().held, 2);
    assert_eq!(world.apply_periodic_milliseconds(periodic(target, 0, 1000, 2), 0), Err(EffectError::WorkCapacity));
    let status = HitStatus { key: 1, damage: n(3), interval_ms: s(250), duration_ms: n(1000) };
    world.apply_reserved_hit_status_milliseconds(lease, source, target, status, 0).unwrap();
    assert_eq!(world.remaining_effect_work(lease).unwrap(), 1);
    assert_eq!(reserved(&world), 1);
    world.apply_reserved_control_milliseconds(lease, source, target, ControlSpec {
        kind: ControlKind::Slow, duration_ms: n(1000), move_bps: 5000,
    }, 0).unwrap();
    assert_eq!(reserved(&world), 2);
    assert_eq!(world.effect_work_reservation().unwrap().held, 0);
    assert_eq!(world.release_effect_work(lease), Err(EffectError::InvalidReservation));
    assert_eq!(world.remaining_effect_work(lease), Err(EffectError::InvalidReservation));
}

#[test]
fn failed_target_slot_transfer_preserves_lease_for_caller_recovery() {
    let mut world = world(128);
    let source = actor(&mut world);
    let target = actor(&mut world);
    for key in 0..64 {
        world.apply_periodic_milliseconds(periodic(target, key, 1000, 2), 0).unwrap();
    }
    let lease = world.reserve_effect_work(n(1)).unwrap();
    let status = HitStatus { key: 1, damage: n(3), interval_ms: s(250), duration_ms: n(1000) };
    assert_eq!(world.apply_reserved_hit_status_milliseconds(lease, source, target, status, 0), Err(EffectError::PerEntityLimit));
    assert_eq!(world.remaining_effect_work(lease).unwrap(), 1);
    assert_eq!(world.effect_work_reservation().unwrap().held, 1);
    assert_eq!(reserved(&world), 64);
    assert_eq!(world.active_effects(), 64);
    // A runtime must preflight target slots before damage; this lease alone
    // intentionally makes no claim that global work capacity covers them.
    world.apply_reserved_hit_status_milliseconds(lease, source, source, status, 0).unwrap();
    assert_eq!(reserved(&world), 65);
    assert_eq!(world.effect_work_reservation().unwrap().held, 0);
}

#[test]
fn cancelled_and_reconfigured_leases_cannot_release_reused_capacity() {
    let mut world = world(2);
    let old = world.reserve_effect_work(n(2)).unwrap();
    assert_eq!(world.configure_effect_work_limit(n(50), n(1)), Err(EffectError::InvalidWorkLimit));
    assert_eq!(world.reserve_effect_work(n(1)), Err(EffectError::WorkCapacity));
    assert_eq!(world.release_effect_work(old).unwrap(), 2);
    world.configure_effect_work_limit(n(50), n(2)).unwrap();
    let current = world.reserve_effect_work(n(2)).unwrap();
    assert_ne!(old, current);
    assert_eq!(world.release_effect_work(old), Err(EffectError::InvalidReservation));
    assert_eq!(world.remaining_effect_work(current).unwrap(), 2);
    assert_eq!(world.effect_work_reservation().unwrap().held, 2);
    world.release_effect_work(current).unwrap();
    assert_eq!(world.effect_work_reservation().unwrap().held, 0);
}

#[test]
fn status_quote_covers_stronger_existing_short_interval_on_weak_refresh() {
    let mut world = world(6);
    world.configure_effect_work_limit(n(1000), n(6)).unwrap();
    let entity = actor(&mut world);
    let old = HitStatus { key: 1, damage: n(10), interval_ms: s(250), duration_ms: n(250) };
    world.apply_hit_status_milliseconds(entity, entity, old, 0).unwrap();
    assert_eq!(reserved(&world), 1);
    assert_eq!(world.hit_status_work_requirement().unwrap().get(), 5);
    let lease = world.reserve_effect_work(world.hit_status_work_requirement().unwrap()).unwrap();
    world.apply_reserved_hit_status_milliseconds(lease, entity, entity, HitStatus {
        damage: n(1), interval_ms: s(1000), duration_ms: n(10_000), ..old
    }, 1).unwrap();
    assert_eq!(reserved(&world), 5);
    assert_eq!(world.effect_work_reservation().unwrap().held, 0);
    let (mut events, mut combat) = (Vec::new(), Vec::new());
    world.resolve_effects_milliseconds(1000, 4096, &mut events, &mut combat).unwrap();
    assert_eq!(events.iter().map(|event| event.scheduled_at.0).collect::<Vec<_>>(), [250,500,750,1000]);
    assert_eq!(world.health(entity).unwrap().current, 60);
}

#[test]
fn completed_effects_cannot_reuse_emitted_output_until_next_interval() {
    let mut world = world(2);
    let entity = actor(&mut world);
    world.begin_effect_work_interval(0).unwrap();
    let immediate = PeriodicEffect { first_delay: 0, ..periodic(entity, 0, 1000, 1) };
    for key in 0..2 { world.apply_periodic_milliseconds(PeriodicEffect { key, ..immediate }, 0).unwrap(); }
    let (mut events, mut combat) = (Vec::new(), Vec::new());
    world.resolve_effects_milliseconds(0, 1, &mut events, &mut combat).unwrap();
    assert_eq!(world.begin_effect_work_interval(50), Err(EffectError::WorkCapacity));
    world.resolve_effects_milliseconds(0, 1, &mut events, &mut combat).unwrap();
    assert_eq!(reserved(&world), 0);
    assert_eq!(world.effect_work_reservation().unwrap().interval.unwrap().emitted, 2);
    assert_eq!(world.apply_periodic_milliseconds(immediate, 1), Err(EffectError::WorkCapacity));
    assert_eq!(world.reserve_effect_work(n(1)), Err(EffectError::WorkCapacity));
    assert_eq!(world.begin_effect_work_interval(0), Err(EffectError::Timebase));
    assert_eq!(world.configure_effect_work_limit(n(50), n(2)), Err(EffectError::InvalidWorkLimit));
    // Work strictly beyond this interval may be admitted without reusing output.
    world.apply_periodic_milliseconds(periodic(entity, 2, 1000, 1), 0).unwrap();
    world.begin_effect_work_interval(50).unwrap();
    world.apply_periodic_milliseconds(immediate, 50).unwrap();
    world.resolve_effects_milliseconds(50, 2, &mut events, &mut combat).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(world.health(entity).unwrap().current, 103);
}

#[test]
fn fast_periodic_cohort_has_separate_future_and_emitted_budgets() {
    let mut world = world(51);
    let entity = actor(&mut world);
    world.begin_effect_work_interval(0).unwrap();
    let effect = PeriodicEffect { first_delay: 0, ..periodic(entity, 0, 1, 200) };
    let id = world.apply_periodic_milliseconds(effect, 0).unwrap().id;
    let (mut events, mut combat) = (Vec::new(), Vec::new());
    world.resolve_effects_milliseconds(50, 4096, &mut events, &mut combat).unwrap();
    assert_eq!(events.len(), 51);
    assert_eq!(reserved(&world), 51);
    assert_eq!(world.effect_work_reservation().unwrap().interval.unwrap().emitted, 51);
    let before = world.effect_state(id).unwrap();
    assert_eq!(world.apply_periodic_milliseconds(PeriodicEffect { pulses: s(1), ..effect }, 50), Err(EffectError::WorkCapacity));
    assert_eq!(world.effect_state(id).unwrap(), before);
    for start in [50, 100, 150] {
        world.begin_effect_work_interval(start).unwrap();
        world.resolve_effects_milliseconds(start + 50, 4096, &mut events, &mut combat).unwrap();
        assert!(events.len() <= 51);
    }
    assert_eq!(world.health(entity).unwrap().current, 300);
    assert_eq!(reserved(&world), 0);
}

#[test]
fn transferred_control_preserves_reserved_current_interval_output() {
    let mut world = world(2);
    let entity = actor(&mut world);
    world.begin_effect_work_interval(0).unwrap();
    let lease = world.reserve_effect_work(n(1)).unwrap();
    world.apply_periodic_milliseconds(PeriodicEffect { first_delay: 0, ..periodic(entity, 0, 1000, 1) }, 0).unwrap();
    let (mut events, mut combat) = (Vec::new(), Vec::new());
    world.resolve_effects_milliseconds(0, 2, &mut events, &mut combat).unwrap();
    world.apply_reserved_control_milliseconds(lease, entity, entity, ControlSpec {
        kind: ControlKind::Stun, duration_ms: n(40), move_bps: 0,
    }, 0).unwrap();
    world.resolve_effects_milliseconds(40, 2, &mut events, &mut combat).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].ended, Some(EffectEnd::Expired));
    assert_eq!(world.effect_work_reservation().unwrap().interval.unwrap().emitted, 2);
    assert_eq!(world.effect_work_reservation().unwrap().held, 0);
}

#[test]
fn cancellation_cannot_steal_already_reserved_due_output() {
    let mut world = world(2);
    let entity = actor(&mut world);
    world.begin_effect_work_interval(0).unwrap();
    let future = world.apply_periodic_milliseconds(periodic(entity, 0, 1000, 1), 0).unwrap().id;
    let immediate = PeriodicEffect { first_delay: 0, ..periodic(entity, 1, 1000, 1) };
    world.apply_periodic_milliseconds(immediate, 0).unwrap();
    let (mut events, mut combat) = (Vec::new(), Vec::new());
    world.resolve_effects_milliseconds(0, 2, &mut events, &mut combat).unwrap();
    let ready = world.apply_periodic_milliseconds(immediate, 1).unwrap().id;
    let before = world.effect_state(future).unwrap();
    assert_eq!(world.cancel_effect_milliseconds(future, 1), Err(EffectError::WorkCapacity));
    assert_eq!(world.effect_state(future).unwrap(), before);
    world.cancel_effect_milliseconds(ready, 1).unwrap();
    assert_eq!(world.effect_work_reservation().unwrap().interval.unwrap().emitted, 2);
    assert_eq!(world.resolve_effects_milliseconds(51, 2, &mut events, &mut combat).err(), Some(EffectError::Timebase));
    world.begin_effect_work_interval(50).unwrap();
    world.cancel_effect_milliseconds(future, 50).unwrap();
    assert_eq!(reserved(&world), 0);
}
