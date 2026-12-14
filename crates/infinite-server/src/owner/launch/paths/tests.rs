use super::*;

fn tick(p: &mut PathState, ms: u64) {
    p.update(Instant::now(), Some(Duration::from_millis(ms)), None, None);
}

#[test]
fn quarantine_recovers_only_after_three_good_responses() {
    let mut p = PathState::default();
    tick(&mut p, 54);
    assert_eq!(p.reason(), "warming");
    tick(&mut p, 225);
    assert_eq!(p.reason(), "ready");
    tick(&mut p, 225);
    assert_eq!(p.reason(), "slow");
    tick(&mut p, 54);
    assert_eq!(p.reason(), "recovering");
    tick(&mut p, 165);
    tick(&mut p, 54);
    tick(&mut p, 54);
    assert_eq!(p.reason(), "recovering");
    tick(&mut p, 54);
    assert_eq!(p.reason(), "ready");
    p.update(Instant::now(), None, None, None);
    assert_eq!(p.reason(), "missing");
    tick(&mut p, 54);
    assert_eq!(p.reason(), "recovering");
    for _ in 0..12 {tick(&mut p, 54);}
    assert_eq!((p.reason(), p.samples, p.misses), ("ready", 12, 0));
}

#[test]
fn worst_path_and_stale_or_unrelated_history_are_never_reused() {
    let mut history = History {
        group: "a".into(),
        hops: vec![PathState::default(), PathState::default()],
    };
    for _ in 0..2 {
        tick(&mut history.hops[0], 10);
        tick(&mut history.hops[1], 90);
    }
    assert_eq!(history.placement("b"), None);
    assert_eq!(history.json("b"), "[]");
    assert_eq!(history.placement("a"), Some(270));
    history.hops[1].at = Some(Instant::now()-Duration::from_secs(16));
    assert_eq!(history.placement("a"), None);
    tick(&mut history.hops[1], 10);
    assert_eq!(history.placement("a"), None);
    tick(&mut history.hops[1], 10);
    assert_eq!(history.placement("a"), Some(30));
}

#[test]
fn optional_evidence_is_bounded_and_expires() {
    let mut p = PathState::default();
    for _ in 0..12 {
        p.update(Instant::now(),Some(Duration::from_millis(40)),Some(false),None);
    }
    assert_eq!(p.penalty(), 120); // Optional port closed or unsupported.
    for _ in 0..9 {
        p.update(Instant::now(),Some(Duration::from_millis(40)),Some(true),None);
    }
    assert_eq!(p.penalty(), 220);
    p.route=Some((Instant::now(),"derp"));
    p.rate=Some((Instant::now(),300,1));
    assert_eq!(p.penalty(),380);
    p.update(Instant::now(),Some(Duration::from_millis(40)),None,Some(200));
    assert_eq!(p.penalty(),680);
    assert_eq!(p.reason(),"ready");
    let old=Instant::now()-Duration::from_secs(160);
    p.rate=Some((old,200,3));
    p.route=Some((old,"peer"));
    assert_eq!(p.penalty(),220);
    assert_eq!(p.speed(),None);
    assert_eq!(p.route(),"unknown");
    let plain=Duration::from_millis(45);
    assert_eq!(upload_kbps(plain,plain,4000),4000);
    assert_eq!(upload_kbps(plain+Duration::from_millis(120),plain,4000),819);
}
