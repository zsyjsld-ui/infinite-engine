use super::*;

fn lane(r: &mut Recorder, second: u64, wait: u64) {
    r.record(
        1,
        second + 1,
        1700000000000 + second * 1000,
        second * 1000,
        "lane",
        &[("oldestMs", wait), ("lane", 1), ("players", 64)],
    );
}

#[test]
fn pre_trigger_and_follow_up_survive_eviction_and_a_sustained_fault() {
    let mut r = Recorder::default();
    for t in (0..=35).step_by(5) {
        lane(&mut r, t, 0)
    }
    lane(&mut r, 40, 3000);
    assert!(!r.cases[0].complete);
    for t in (45..=65).step_by(5) {
        lane(&mut r, t, 5000)
    }
    assert_eq!(r.cases.len(), 1);
    assert_eq!(r.suppressed, 2);
    for t in 70..420 {
        lane(&mut r, t, 0)
    }
    let c = &r.cases[0];
    assert!(c.complete && !c.before_cut && !c.after_cut);
    assert_eq!(c.rows[0].up, 10000);
    assert_eq!(c.trigger.up, 40000);
    assert_eq!(c.rows.last().unwrap().up, 55000);
    assert_eq!(c.repeats, 3);
    assert!(c.json().contains("save_wait"));
    for t in [500, 600, 700] {
        lane(&mut r, t, 4000)
    }
    assert_eq!(r.cases.len(), 3);
    assert_eq!(r.cases[2].trigger.up, 500000);
}

#[test]
fn classification_requires_valid_recent_measurements() {
    let mut r = Recorder::default();
    r.record(
        1,
        1,
        1,
        0,
        "lane",
        &[
            ("unsafeMaps", 2),
            ("queueAgeMs", 5001),
            ("queueSamples", 100),
            ("queueP95Us", 800000),
        ],
    );
    r.record(
        1,
        2,
        2,
        1,
        "lane",
        &[("queueSamples", 0), ("queueP95Us", 500000)],
    );
    r.record(
        1,
        3,
        3,
        2,
        "window",
        &[("foreground", 0), ("worstGapMs", 1000), ("rttMs", 900)],
    );
    assert!(r.cases.is_empty());
    r.record(
        1,
        4,
        4,
        3,
        "lane",
        &[
            ("queueAgeMs", 100),
            ("queueSamples", 10),
            ("queueP95Us", 100000),
        ],
    );
    r.record(1, 5, 5, 4, "drain_retry", &[("elapsedMs", 5000)]);
    let json = r.cases[0].json();
    assert!(json.contains("combat_queue") && json.contains("drain_retry"));
    assert!(!json.contains("checkpoint_failure"));
}

#[test]
fn bounded_during_dense_lanes_and_flood() {
    let log = RunLog::new(Component::Server, None);
    {
        let mut h = log.0.history.lock().unwrap();
        let r = &mut h.incident;
        let fields = KEYS[..32]
            .iter()
            .map(|key| (*key, u64::MAX))
            .collect::<Vec<_>>();
        for t in 1..=1000 {
            r.record(1, t, t, t * 200, "lane", &fields)
        }
        // A continuous storm must not evict its own onset.
        assert_eq!(r.cases.len(), 1);
        assert_eq!(r.cases[0].trigger.seq, 1);
        assert!(r.suppressed > 800);
        for t in [300_000, 400_000] {
            for j in 0..20 {
                r.record(1, t + j, t + j, t + j, "lane", &fields);
            }
        }
        assert_eq!(r.cases.len(), KEEP);
        assert!(r.cases.iter().all(|c| c.before_cut && c.after_cut));
    }
    let raw = log.incident_bundle();
    assert!(raw.len() < 31_000 && raw.contains("slow_write"));
}

#[test]
fn restart_recovers_only_fixed_numeric_records_even_if_exit_interrupted_capture() {
    let dir = super::super::tests::directory();
    {
        let log = RunLog::new(Component::Server, Some(dir.clone()));
        assert!(log.wait_for_writer(Duration::from_secs(2)));
        log.record("custom", &[("private", 999)]);
        // record() deliberately skips a busy history lock. Finish the
        // previous writer's snapshot before injecting the only trigger.
        assert!(log.wait_for_writer(Duration::from_secs(2)));
        log.record("drain_retry", &[("elapsedMs", 5200), ("private", 123)]);
        assert!(log.wait_for_writer(Duration::from_secs(2)));
        assert!(dir.join("incidents.v1").is_file());
    }
    for _ in 0..3 {
        let log = RunLog::new(Component::Server, Some(dir.clone()));
        assert!(log.wait_for_writer(Duration::from_secs(2)));
        let export = log.incident_bundle();
        assert!(export.contains(r#""restored":true"#) && export.contains(r#""complete":false"#));
        assert!(
            export.contains("5200") && !export.contains("private") && !export.contains("custom")
        );
    }
    fs::write(
        dir.join("incidents.v1"),
        "secret untrusted diagnostic content",
    )
    .unwrap();
    let log = RunLog::new(Component::Server, Some(dir.clone()));
    assert!(log.wait_for_writer(Duration::from_secs(2)));
    let export = log.incident_bundle();
    assert!(export.contains(r#""incidentErrors":1"#) && !export.contains("secret"));
    drop(log);
    for name in ["current.jsonl", "previous.jsonl", "incidents.v1"] {
        fs::remove_file(dir.join(name)).unwrap()
    }
    fs::remove_dir(dir).unwrap();
}

#[test]
fn full_machine_transport_and_lane_samples_span_the_window() {
    let mut r = Recorder::default();
    let mut seq = 0;
    for t in (0..=55).step_by(5) {
        for (event, keys) in [
            ("lane", &KEYS[15..41]),
            ("machine", &KEYS[..8]),
            ("transport", &KEYS[8..15]),
        ] {
            let fields = keys
                .iter()
                .map(|&k| {
                    let v = match k {
                        "lane" => 1,
                        "players" => 100,
                        "queueSamples" | "queueAgeMs" => 300,
                        "oldestMs" if t == 40 => 3400,
                        "workUs" | "queueMaxUs" | "queueP95Us" => 30000,
                        "tcpOut" => 1500000,
                        _ => 0,
                    };
                    (k, v)
                })
                .collect::<Vec<_>>();
            seq += 1;
            r.record(42, seq, 1700000000000 + t * 1000, t * 1000, event, &fields);
            let row = r.recent.back().unwrap();
            assert_eq!(row.bytes(), row.json().len() + 1);
        }
    }
    let c = &r.cases[0];
    assert!(c.complete && !c.before_cut && !c.after_cut);
    assert_eq!(c.rows[0].up, 10000);
    assert_eq!(c.rows.last().unwrap().up, 55000);
    assert!(c.json().len() <= CASE_BYTES);
    assert!(c.json().contains(r#""beforeTruncated":false"#));
}
