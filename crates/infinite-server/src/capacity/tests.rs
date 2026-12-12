use super::*;

fn monitor() -> Monitor {
    Monitor::new(NodeId(1), 50, NodeCapacity::default(), 512)
}

fn normal() -> Window {
    Window { players: 60, compute: 5000, kbps: 2400, target: 4400, ..Default::default() }
}

fn fill(m: &mut Monitor, w: Window) -> CapacityAssessment {
    (1..=5).map(|s| m.assess(s * 1000, w)).last().unwrap().unwrap()
}

#[test]
fn five_windows_reject_spikes_and_bound_headroom_after_population_changes() {
    let mut m = monitor();
    let good = normal();
    for i in 1..5 {
        assert!(m.assess(i * 1000, good).is_none());
    }
    let spike = Window { compute: 20_000, kbps: 9000, late: 10_000, ..good };
    let a = m.assess(5000, spike).unwrap();
    assert_eq!(a.pressure, None);
    assert_eq!(a.recommended_players, Some(88));
    assert_eq!(a.additional_players(), Some(28));
    let reduced = Window { thinned: true, ..good };
    let held = m.assess(5500, reduced).unwrap();
    assert!(held.motion_thinned);
    assert_eq!(held.additional_players(), Some(0));
    assert_eq!(m.assess(6000, Window { players: 15, ..good }).unwrap().recommended_players, None);
    assert_eq!(fill(&mut m, Window { players: 7, ..good }).recommended_players, None);
    assert_eq!(fill(&mut m, Window { kbps: 0, ..good }).recommended_players, None);
    assert_eq!(fill(&mut m, Window { compute: 10, kbps: 10, ..good }).recommended_players, Some(90));
}

#[test]
fn sustained_load_distinguishes_scheduling_and_shared_egress_and_recovers_slowly() {
    let mut m = monitor();
    let good = normal();
    for (load, reason, limit) in [
        (Window { compute: 12_000, ..good }, CapacityPressure::Cpu, 40),
        (Window { late: 3000, ..good }, CapacityPressure::Scheduling, 60),
        (Window { kbps: 4800, ..good }, CapacityPressure::Egress, 44),
        (Window { shared: 8900, ..good }, CapacityPressure::SharedEgress, 60),
        (Window { delayed: 6000, ..good }, CapacityPressure::Network, 60),
        (Window { players: 500, ..good }, CapacityPressure::Connections, 409),
    ] {
        let a = fill(&mut m, load);
        assert_eq!(a.pressure, Some(reason));
        assert_eq!(a.recommended_players, Some(limit));
        assert_eq!(a.additional_players(), Some(0));
        assert_eq!(m.assess(6000, good).unwrap().pressure, Some(reason));
        assert_eq!(fill(&mut m, good).pressure, None);
    }
    let borderline = Window { compute: 7500, ..good };
    assert_eq!(fill(&mut m, borderline).pressure, None);
    fill(&mut m, Window { compute: 8100, ..good });
    assert_eq!(fill(&mut m, borderline).pressure, Some(CapacityPressure::Cpu));
    assert_eq!(fill(&mut m, Window { thinned: true, ..good }).additional_players(), Some(0));
}

#[test]
fn quic_deltas_require_broad_impairment_and_discard_resets_or_idle_gaps() {
    let mut p = paths::PathSampler::default();
    assert!(p.sample(0, 40, 5, 10).is_none());
    assert!(p.sample(500, 45, 6, 20).is_none());
    let loss = p.sample(1000, 60, 7, 30).unwrap();
    let rtt = p.sample(2000, 80, 7, 310).unwrap();
    assert!(p.sample(3000, 70, 7, 10).is_none());
    assert!(p.sample(6000, 110, 8, 10).is_none());
    let mut m = monitor();
    let mut w = Window { players: 16, paths: loss, ..normal() };
    assert_eq!(fill(&mut m, w).pressure, None);
    let healthy = p.sample(7000, 130, 8, 30).unwrap();
    for _ in 0..8 { w.paths.merge(healthy); }
    assert_eq!(fill(&mut m, w).pressure, None);
    for _ in 0..7 { w.paths.merge(rtt); }
    let report = fill(&mut m, w);
    assert_eq!(report.pressure, Some(CapacityPressure::Network));
    assert_eq!(report.additional_players(), Some(0));
    assert_eq!(report.quic.unwrap(), QuicSummary {
        samples: 80, impaired: 40, loss_bps: 62, mean_rtt_ms: 152,
    });
}

#[test]
fn worker_time_counts_even_when_coordinator_is_fast_and_long_pauses_reset_the_estimate() {
    let mut m = monitor();
    let state = Telemetry::default();
    state.set_logging(false);
    let turn = |now| Turn {
        now,
        tick: TickHealth { last_work_us: 1000, ..Default::default() },
        worker_us: 76_500,
        players: 45,
        delayed: 0,
        bytes: now * 200,
        egress: crate::egress::EgressController::new(4400).health,
        share: None,
    };
    for i in 1..=100 {
        m.observe(turn(i * 50), &state);
    }
    let report = state.latest(5000).unwrap();
    assert_eq!(report.compute_bps, 9000);
    assert_eq!(report.payload_kbps, 1600);
    assert_eq!(report.recommended_players, Some(40));
    assert_eq!(report.pressure, Some(CapacityPressure::Cpu));
    assert!(state.latest(8000).is_none());
    m.observe(turn(8000), &state);
    m.observe(turn(9000), &state);
    assert!(state.latest(9000).is_none());
}

#[test]
fn simultaneous_estimates_do_not_multiply_the_groups_remaining_headroom() {
    let mut link = EgressShare {
        node_id: NodeId(1), group_id: 7, group_safe_kbps: 4400, group_measured_kbps: 3400,
        target_kbps: 2200, fair_kbps: 2200, report_ms: 5000,
    };
    // 80% of 4400 is 3520, so at most 60 kbps per member.
    let mut projected = 0;
    for (n, rate, target) in [(60, 1000, 1600), (80, 2400, 2800)] {
        let w = Window {
            players: n, kbps: rate, target,
            group_growth_kbps: Some(Window::group_growth(link)),
            ..normal()
        };
        let a = fill(&mut monitor(), w);
        if n == 60 {
            assert_eq!(a.additional_players(), Some(3));
        }
        projected += a.additional_players().unwrap() * rate / n;
    }
    assert!(projected <= 120);
    link.group_measured_kbps = u64::MAX;
    assert_eq!(Window::group_growth(link), 0);
    link.group_safe_kbps = u32::MAX;
    link.fair_kbps = u32::MAX;
    link.group_measured_kbps = 0;
    assert_eq!(Window::group_growth(link), 3_435_973_836);
}
