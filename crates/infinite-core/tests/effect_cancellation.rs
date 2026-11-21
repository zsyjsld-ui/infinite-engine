use infinite_core::*;
use std::num::{NonZeroU16,NonZeroU32};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn s(v:u16)->NonZeroU16{NonZeroU16::new(v).unwrap()}
fn world(limit:u32)->(World,EntityId,EntityId){
    let mut w=World::default();w.use_millisecond_effects().unwrap();w.configure_effect_work_limit_with_status_cancellation(n(50),n(limit)).unwrap();
    let source=w.spawn(GridPosition::default()).unwrap();let target=w.spawn(GridPosition::default()).unwrap();
    for id in [source,target]{w.configure_health(id,100,n(1000)).unwrap();}
    (w,source,target)
}
fn status(key:u16)->HitStatus{HitStatus{key,damage:n(1),interval_ms:s(250),duration_ms:n(1000)}}
fn state(w:&World)->EffectWorkReservation{w.effect_work_reservation().unwrap()}
fn drain(w:&mut World,time:u64)->Vec<EffectEvent>{
    let mut events=Vec::new();let mut combat=Vec::new();let report=w.resolve_effects_milliseconds(time,4096,&mut events,&mut combat).unwrap();
    assert!(report.blocked.is_none());assert!(report.overdue.is_none());events
}

#[test]
fn pulses_then_all_cancellations_fit_and_credit_cannot_be_stolen(){
    let (mut w,source,target)=world(4);
    let a=w.apply_hit_status_milliseconds(source,target,status(1),0).unwrap().id;
    let b=w.apply_hit_status_milliseconds(source,target,status(2),0).unwrap().id;
    assert_eq!((state(&w).reserved,state(&w).cancellation_reserved),(4,2));
    w.begin_effect_work_interval(250).unwrap();assert_eq!(drain(&mut w,250).len(),2);
    assert_eq!(w.reserve_effect_work(n(1)),Err(EffectError::WorkCapacity));
    for id in [a,b]{assert_eq!(w.cancel_effect_milliseconds(id,250).unwrap().ended,Some(EffectEnd::Manual));}
    assert_eq!((state(&w).reserved,state(&w).cancellation_reserved),(0,0));
    assert_eq!(state(&w).interval.unwrap().emitted,4);
    assert_eq!(w.reserve_effect_work(n(1)),Err(EffectError::WorkCapacity));
    w.begin_effect_work_interval(300).unwrap();let lease=w.reserve_effect_work(n(4)).unwrap();assert_eq!(w.release_effect_work(lease).unwrap(),4);
}

#[test]
fn transfer_refresh_and_failure_preserve_single_cancellation_owner(){
    let (mut w,source,target)=world(4);w.begin_effect_work_interval(0).unwrap();
    let claim=EffectSlotClaim{target,slot:EffectTargetSlot::Status(1)};
    let lease=w.reserve_effect_work_for_targets(n(2),n(1),&[claim]).unwrap();
    assert_eq!(w.hit_status_work_requirement().unwrap().get(),2);
    let first=w.apply_reserved_hit_status_milliseconds(lease,source,target,status(1),0).unwrap();
    assert_eq!(state(&w).held,0);assert_eq!(state(&w).cancellation_reserved,1);
    let lease=w.reserve_effect_work_for_targets(n(2),n(1),&[claim]).unwrap();
    let bad=HitStatus{interval_ms:s(1),..status(1)};let before=w.effect_state(first.id).unwrap();
    assert_eq!(w.apply_reserved_hit_status_milliseconds(lease,source,target,bad,0),Err(EffectError::InvalidEffect));
    assert_eq!(w.effect_state(first.id).unwrap(),before);assert_eq!(state(&w).held,2);
    w.apply_reserved_hit_status_milliseconds(lease,source,target,HitStatus{duration_ms:n(2000),..status(1)},0).unwrap();
    assert_eq!((state(&w).reserved,state(&w).held,state(&w).cancellation_reserved),(2,0,1));
    assert_eq!(w.effect_slot_reservation_counts(),(0,0));
}

#[test]
fn silent_death_cleanup_and_natural_expiry_release_cancellation_reserve(){
    let (mut w,source,target)=world(4);
    w.apply_hit_status_milliseconds(source,target,HitStatus{damage:n(100),..status(1)},0).unwrap();
    w.apply_hit_status_milliseconds(source,target,status(2),0).unwrap();
    w.begin_effect_work_interval(250).unwrap();let events=drain(&mut w,250);
    assert!(events.iter().any(|e|e.ended==Some(EffectEnd::TargetDepleted)));
    w.clear_depleted_hit_statuses(target).unwrap();assert_eq!(state(&w).cancellation_reserved,0);assert_eq!(state(&w).reserved,0);
    let (mut w,source,target)=world(2);w.apply_hit_status_milliseconds(source,target,HitStatus{duration_ms:n(250),..status(1)},0).unwrap();
    w.begin_effect_work_interval(250).unwrap();assert_eq!(drain(&mut w,250).len(),1);
    assert_eq!((state(&w).reserved,state(&w).cancellation_reserved),(0,0));
}

#[test]
fn ordinary_effects_keep_original_capacity_and_mode_changes_are_atomic(){
    let (mut w,source,target)=world(2);
    let ordinary=PeriodicEffect{source,target,key:1,kind:PeriodicKind::Heal,amount:n(1),first_delay:250,interval:s(250),pulses:s(2),refresh:PeriodicRefresh::Replace};
    w.apply_periodic_milliseconds(ordinary,0).unwrap();w.apply_periodic_milliseconds(PeriodicEffect{key:2,..ordinary},0).unwrap();
    assert_eq!((state(&w).reserved,state(&w).cancellation_reserved),(2,0));
    let before=state(&w);assert_eq!(w.configure_effect_work_limit(n(50),n(100)),Err(EffectError::InvalidWorkLimit));assert_eq!(state(&w),before);
    w.despawn(target).unwrap();assert_eq!(state(&w).reserved,0);
}

#[test]
fn full_output_boundary_keeps_future_control_and_2047_status_cancellations(){
    let (mut w,source,first)=world(4096);
    let mut targets=vec![first];
    for _ in 1..32{let id=w.spawn(GridPosition::default()).unwrap();w.configure_health(id,100,n(1000)).unwrap();targets.push(id);}
    // The cast is admitted before the target acquires its large owned cohort.
    let lease=w.reserve_effect_work_for_targets(n(1),n(1),&[EffectSlotClaim{target:source,slot:EffectTargetSlot::HardControl}]).unwrap();
    let mut ids=Vec::new();
    for i in 0..2047{ids.push(w.apply_hit_status_milliseconds(source,targets[i/64],status((i%64)as u16),0).unwrap().id);}
    w.apply_periodic_milliseconds(PeriodicEffect{source,target:source,key:0,kind:PeriodicKind::Heal,amount:n(1),first_delay:250,interval:s(1000),pulses:s(1),refresh:PeriodicRefresh::Replace},0).unwrap();
    assert_eq!(w.apply_hit_status_milliseconds(source,targets[31],status(63),0),Err(EffectError::WorkCapacity));
    w.begin_effect_work_interval(250).unwrap();assert_eq!(drain(&mut w,250).len(),2048);
    w.apply_reserved_control_milliseconds(lease,source,source,ControlSpec{kind:ControlKind::Stun,duration_ms:n(20),move_bps:0},250).unwrap();
    for id in ids{w.cancel_effect_milliseconds(id,250).unwrap();}
    assert_eq!(state(&w).interval.unwrap().emitted,4095);
    assert_eq!(drain(&mut w,270).len(),1);
    assert_eq!(state(&w).interval.unwrap().emitted,4096);
    assert_eq!((state(&w).reserved,state(&w).held,state(&w).cancellation_reserved),(0,0,0));
    assert_eq!(w.effect_slot_reservation_counts(),(0,0));
}
