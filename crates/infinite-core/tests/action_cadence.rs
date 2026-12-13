use infinite_core::*;
use std::num::NonZeroU32;
fn ledger()->ActionCadence{ActionCadence::new(CadenceGrace{maximum:80,divisor:NonZeroU32::new(10).unwrap()})}
#[test]
fn grace_anchors_old_deadline_but_authorized_cancel_resets_from_now(){
    let mut c=ledger();let t=CadenceTiming{cooldown:1000,recovery:Some((1,400))};
    c.accept_authorized(0,t,Tick(1000)).unwrap();
    assert!(!c.readiness(0,t,Tick(1919)).cooldown);assert!(c.readiness(0,t,Tick(1920)).cooldown);
    c.accept_authorized(0,t,Tick(1920)).unwrap();assert_eq!(c.cooldowns()[0].ready,Tick(3000));
    // Explicit game policy may authorize reduced-damage recovery cancellation.
    c.accept_authorized(0,t,Tick(2400)).unwrap();assert_eq!(c.cooldowns()[0].ready,Tick(3400));
}
#[test]
fn failed_accept_does_not_publish_partial_cooldown_or_last_action(){
    let mut c=ledger();c.accept_authorized(1,CadenceTiming{cooldown:1,recovery:None},Tick(3)).unwrap();
    assert_eq!(c.accept_authorized(2,CadenceTiming{cooldown:0,recovery:Some((1,5))},Tick(u64::MAX-1)),Err(CadenceError::TimeOverflow));
    assert_eq!(c.last_skill(),Some(1));assert_eq!(c.cooldowns().len(),1);assert!(c.recoveries().is_empty());
    for i in 2..=32{c.accept_authorized(i,CadenceTiming{cooldown:1,recovery:None},Tick(4)).unwrap();}
    assert_eq!(c.accept_authorized(33,CadenceTiming{cooldown:1,recovery:None},Tick(4)),Err(CadenceError::SkillCapacity));
    assert_eq!(c.last_skill(),Some(32));
}

#[test]
fn restored_cadence_keeps_only_remaining_deadlines_on_a_new_clock() {
    let mut c = ledger();
    let timing = CadenceTiming { cooldown: 1000, recovery: Some((1, 400)) };
    c.accept_authorized(7, timing, Tick(8000)).unwrap();
    let restore = |slots| ActionCadence::from_snapshot(c.grace(), c.last_skill(), c.last_accepted(),
        slots, c.recoveries().to_vec(), Tick(8250));
    let r = restore(c.cooldowns().to_vec()).unwrap();
    assert_eq!(r.cooldowns()[0].ready, Tick(750));
    assert_eq!(r.recoveries()[0].ready, Tick(150));
    assert_eq!(r.last_accepted(), Tick(0));
    assert_eq!(r.readiness(7, timing, Tick(105)), c.readiness(7, timing, Tick(8355)));
    assert!(restore(vec![c.cooldowns()[0]; 2]).is_none());
    assert!(restore(vec![]).is_none());
}
