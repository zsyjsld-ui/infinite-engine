use infinite_core::*;
use std::num::{NonZeroU16, NonZeroU32};

fn n(value: u32) -> NonZeroU32 { NonZeroU32::new(value).unwrap() }
fn world() -> World {
    let mut world = World::default();
    world.use_millisecond_effects().unwrap();
    world.configure_effect_work_limit(n(50), n(512)).unwrap();
    world
}
fn actor(world: &mut World) -> EntityId {
    let id = world.spawn(GridPosition::default()).unwrap();
    world.configure_health(id, 100, n(1000)).unwrap();
    id
}
fn ordinary(world: &mut World, target: EntityId, key: u16) -> Result<EffectApplication, EffectError> {
    world.apply_periodic_milliseconds(PeriodicEffect {
        source: target, target, key, kind: PeriodicKind::Heal, amount: n(1), first_delay: 1000,
        interval: NonZeroU16::new(1000).unwrap(), pulses: NonZeroU16::new(2).unwrap(), refresh: PeriodicRefresh::Replace,
    }, 0)
}
fn claim(target: EntityId) -> EffectSlotClaim { EffectSlotClaim { target, slot: EffectTargetSlot::Status(7) } }
fn status() -> HitStatus {
    HitStatus { key: 7, damage: n(3), interval_ms: NonZeroU16::new(250).unwrap(), duration_ms: n(1000) }
}

#[test]
fn empty_target_quote_deduplicates_lease_templates_and_commits_exact_claims(){
    let mut w=world();let original=actor(&mut w);
    let lease=w.reserve_effect_work_for_targets(n(1),n(3),&[claim(original)]).unwrap();
    let slots=[EffectTargetSlot::Status(7)];let templates=[(lease,slots.as_slice()),(lease,slots.as_slice())];
    let before=w.effect_slot_reservation_counts();
    assert_eq!(w.check_effect_work_new_targets(3,&templates),Err(EffectError::WorkCapacity));
    w.check_effect_work_new_targets(2,&templates).unwrap();assert_eq!(w.effect_slot_reservation_counts(),before);
    let a=actor(&mut w);let b=actor(&mut w);w.extend_effect_work_targets(lease,&[claim(a),claim(b)]).unwrap();
    assert_eq!(w.effect_slot_reservation_counts(),(3,3));
    assert_eq!(w.check_effect_work_new_targets(1,&templates),Err(EffectError::WorkCapacity));
    w.release_effect_work(lease).unwrap();assert_eq!(w.effect_slot_reservation_counts(),(0,0));
}

#[test]
fn accepted_slot_survives_unrelated_filling_and_is_available_at_hit() {
    let mut world = world();
    let target = actor(&mut world);
    let lease = world.reserve_effect_work_for_targets(n(1), n(1), &[claim(target)]).unwrap();
    for key in 0..63 { ordinary(&mut world, target, key).unwrap(); }
    assert_eq!(ordinary(&mut world, target, 63), Err(EffectError::PerEntityLimit));
    world.apply_reserved_hit_status_milliseconds(lease, target, target, status(), 0).unwrap();
    assert_eq!(world.active_effects(), 64);
    assert_eq!(world.effect_slot_reservation_counts(), (0, 0));
    let (mut events, mut combat) = (Vec::new(), Vec::new());
    world.resolve_effects_milliseconds(250, 4096, &mut events, &mut combat).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(world.health(target).unwrap().current, 97);
}

#[test]
fn overlapping_promises_share_a_slot_and_remain_after_earlier_status_ends() {
    let mut world = world();
    let target = actor(&mut world);
    let first = world.reserve_effect_work_for_targets(n(1), n(1), &[claim(target), claim(target)]).unwrap();
    let second = world.reserve_effect_work_for_targets(n(1), n(1), &[claim(target)]).unwrap();
    assert_eq!(world.effect_slot_reservation_counts(), (2, 1));
    for key in 0..63 { ordinary(&mut world, target, key).unwrap(); }
    let applied = world.apply_reserved_hit_status_milliseconds(first, target, target, status(), 0).unwrap();
    assert_eq!(world.effect_slot_reservation_counts(), (1, 1));
    world.cancel_effect_milliseconds(applied.id, 1).unwrap();
    assert_eq!(ordinary(&mut world, target, 63), Err(EffectError::PerEntityLimit));
    world.apply_reserved_hit_status_milliseconds(second, target, target, status(), 1).unwrap();
    assert_eq!(world.active_effects(), 64);
    assert_eq!(world.effect_slot_reservation_counts(), (0, 0));
}

#[test]
fn failed_multi_target_admission_changes_neither_work_nor_slot_promises() {
    let mut world = world();
    let free = actor(&mut world);
    let full = actor(&mut world);
    for key in 0..64 { ordinary(&mut world, full, key).unwrap(); }
    let before = world.effect_work_reservation().unwrap();
    assert_eq!(world.reserve_effect_work_for_targets(n(2), n(2), &[claim(free), claim(full)]), Err(EffectError::PerEntityLimit));
    assert_eq!(world.effect_work_reservation().unwrap(), before);
    assert_eq!(world.effect_slot_reservation_counts(), (0, 0));
    let lease = world.reserve_effect_work_for_targets(n(1), n(1), &[claim(free)]).unwrap();
    assert_eq!(world.apply_reserved_hit_status_milliseconds(lease, free, full, status(), 0), Err(EffectError::InvalidReservation));
    assert_eq!(world.remaining_effect_work(lease).unwrap(), 1);
    world.release_effect_work(lease).unwrap();
    assert_eq!(world.effect_slot_reservation_counts(), (0, 0));
}

#[test]
fn hard_control_kinds_share_the_promised_slot_but_slow_does_not() {
    let mut world = world();
    let target = actor(&mut world);
    let lease = world.reserve_effect_work_for_targets(n(1), n(1), &[EffectSlotClaim { target, slot: EffectTargetSlot::HardControl }]).unwrap();
    for key in 0..63 { ordinary(&mut world, target, key).unwrap(); }
    let control = ControlSpec { kind: ControlKind::Freeze, duration_ms: n(100), move_bps: 0 };
    assert_eq!(world.apply_reserved_control_milliseconds(lease, target, target, ControlSpec {
        kind: ControlKind::Slow, move_bps: 5000, ..control
    }, 0), Err(EffectError::InvalidReservation));
    world.apply_reserved_control_milliseconds(lease, target, target, control, 0).unwrap();
    world.apply_control_milliseconds(target, target, ControlSpec { kind: ControlKind::Stun, ..control }, 1).unwrap();
    assert_eq!(world.active_effects(), 64);
    assert_eq!(world.control_state_milliseconds(target, 1).unwrap().move_bps, 0);
}

#[test]
fn extension_is_atomic_and_entity_reuse_cannot_inherit_old_claims() {
    let mut world = world();
    let old = actor(&mut world);
    let free = actor(&mut world);
    let full = actor(&mut world);
    for key in 0..64 { ordinary(&mut world, full, key).unwrap(); }
    let lease = world.reserve_effect_work_for_targets(n(3), n(3), &[claim(old)]).unwrap();
    assert_eq!(world.extend_effect_work_targets(lease, &[claim(free), claim(full)]), Err(EffectError::PerEntityLimit));
    assert_eq!(world.effect_slot_reservation_counts(), (1, 1));
    assert_eq!(world.apply_reserved_hit_status_milliseconds(lease, free, free, status(), 0), Err(EffectError::InvalidReservation));
    world.despawn(old).unwrap();
    let replacement = actor(&mut world);
    assert_eq!(replacement.index, old.index);
    assert_ne!(replacement.generation, old.generation);
    for key in 0..64 { ordinary(&mut world, replacement, key).unwrap(); }
    assert_eq!(world.extend_effect_work_targets(lease, &[claim(old)]), Err(EffectError::InvalidEntity));
    world.extend_effect_work_targets(lease, &[claim(free)]).unwrap();
    world.extend_effect_work_targets(lease, &[claim(free)]).unwrap();
    assert_eq!(world.effect_slot_reservation_counts(), (2, 2));
    world.release_effect_work(lease).unwrap();
    assert_eq!(world.effect_slot_reservation_counts(), (0, 0));
}

#[test]
fn existing_status_and_its_promise_count_once_and_input_is_bounded() {
    let mut world = world();
    let target = actor(&mut world);
    for key in 0..63 { ordinary(&mut world, target, key).unwrap(); }
    let effect = world.apply_hit_status_milliseconds(target, target, status(), 0).unwrap();
    let lease = world.reserve_effect_work_for_targets(n(1), n(1), &[claim(target)]).unwrap();
    assert_eq!(world.active_effects(), 64);
    world.cancel_effect_milliseconds(effect.id, 1).unwrap();
    assert_eq!(ordinary(&mut world, target, 63), Err(EffectError::PerEntityLimit));
    world.release_effect_work(lease).unwrap();
    ordinary(&mut world, target, 63).unwrap();
    let too_many = vec![claim(target); MAX_ACTIVE_EFFECTS + 1];
    assert_eq!(world.reserve_effect_work_for_targets(n(1), n(1), &too_many), Err(EffectError::WorkCapacity));
    assert_eq!(world.effect_slot_reservation_counts(), (0, 0));
    assert_eq!(world.effect_work_reservation().unwrap().held, 0);
}

#[test]
fn batch_extension_checks_the_union_before_mutating_any_cast() {
    let mut world = world();
    let target = actor(&mut world);
    for key in 0..63 { ordinary(&mut world, target, key).unwrap(); }
    let first = world.reserve_effect_work_for_targets(n(1), n(1), &[]).unwrap();
    let second = world.reserve_effect_work_for_targets(n(1), n(1), &[]).unwrap();
    let one = [claim(target)];
    let other = [EffectSlotClaim { target, slot: EffectTargetSlot::Status(8) }];
    assert_eq!(world.extend_effect_work_targets_batch(&[(first, &one), (second, &other)]), Err(EffectError::PerEntityLimit));
    assert_eq!(world.effect_slot_reservation_counts(), (0, 0));
    assert_eq!(world.apply_reserved_hit_status_milliseconds(first, target, target, status(), 0), Err(EffectError::InvalidReservation));
    assert_eq!(world.remaining_effect_work(first).unwrap(), 1);
    assert_eq!(world.remaining_effect_work(second).unwrap(), 1);
    // Duplicate entries and the same family on another cast use one slot.
    world.extend_effect_work_targets_batch(&[(first, &one), (second, &one), (first, &one)]).unwrap();
    assert_eq!(world.effect_slot_reservation_counts(), (2, 1));
    world.apply_reserved_hit_status_milliseconds(first, target, target, status(), 0).unwrap();
    world.apply_reserved_hit_status_milliseconds(second, target, target, status(), 1).unwrap();
    assert_eq!(world.active_effects(), 64);
    assert_eq!(world.effect_slot_reservation_counts(), (0, 0));
}

#[test]
fn one_hit_can_protect_many_candidates_without_reserving_many_hits() {
    let mut world = world();
    let a = actor(&mut world);
    let b = actor(&mut world);
    let c = actor(&mut world);
    let lease = world.reserve_effect_work_for_targets(n(1), n(3), &[claim(a), claim(b)]).unwrap();
    world.extend_effect_work_targets(lease, &[claim(c)]).unwrap();
    assert_eq!(world.effect_slot_reservation_counts(), (3, 3));
    assert_eq!(world.effect_work_reservation().unwrap().held, 1);
    for target in [a, b, c] {
        for key in 0..63 { ordinary(&mut world, target, key).unwrap(); }
        assert_eq!(ordinary(&mut world, target, 63), Err(EffectError::PerEntityLimit));
    }
    world.apply_reserved_hit_status_milliseconds(lease, a, b, status(), 0).unwrap();
    assert_eq!(world.effect_slot_reservation_counts(), (0, 0));
    ordinary(&mut world, a, 63).unwrap();
    ordinary(&mut world, c, 63).unwrap();
    assert_eq!(ordinary(&mut world, b, 63), Err(EffectError::PerEntityLimit));
}
