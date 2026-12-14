//! Local scheduling pressure and per-connection datagram health.
//! All policy decisions use monotonic elapsed time, independent of the host OS.

/// Cumulative since the edge started. A missed deadline can be recovered or skipped.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TickHealth {
    pub under_pressure: bool,
    pub missed_deadlines: u64,
    pub recovered_steps: u64,
    pub pressure_events: u64,
    pub last_lateness_ms: u64,
    pub last_work_us: u64,
}

/// Per-node ceiling on optional encoding work, in order of severity.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PackingEffort {
    #[default]
    Full,
    Reduced,
    Paused,
}

/// Count completed worker time plus edge transforms exactly once across
/// simulation groups. Wall time includes preemption and is only a load proxy.
#[derive(Default)]
pub(crate) struct WorkBudget {
    last_ms: u64,
    edge_ns: u64,
    worker_ns: u64,
    effort: PackingEffort,
}

impl WorkBudget {
    pub fn completed(&mut self, ns: u64) {
        self.worker_ns = self.worker_ns.saturating_add(ns);
    }

    pub fn sample(&mut self, now: u64, edge_ns: u64, safe_mcpu: u32) -> PackingEffort {
        use PackingEffort::*;
        let elapsed = now.saturating_sub(self.last_ms);
        if elapsed >= 500 {
            let used = u128::from(self.worker_ns) + u128::from(edge_ns.wrapping_sub(self.edge_ns));
            let budget = u128::from(elapsed) * u128::from(safe_mcpu) * 1000;
            self.last_ms = now;
            self.edge_ns = edge_ns;
            self.worker_ns = 0;
            self.effort = if budget == 0 {
                Full // no aggregate limit configured, still subject to tick deadlines
            } else if used >= budget {
                Paused
            } else if used * 5 >= budget * 4 || (self.effort != Full && used * 5 > budget * 3) {
                Reduced
            } else {
                Full
            };
        }
        self.effort
    }
}

pub(crate) struct TickPacer {
    period: u64,
    pub next_ms: u64,
    pub health: TickHealth,
    score: u8,
    last_stress_ms: u64,
}

pub(crate) struct Wake {
    pub first_ms: u64,
    second_ms: Option<u64>,
}

impl TickPacer {
    pub fn new(period_ms: u64, now_ms: u64) -> Self {
        Self {
            period: period_ms.max(10),
            next_ms: now_ms,
            health: TickHealth::default(),
            score: 0,
            last_stress_ms: now_ms,
        }
    }

    // Keep timestamps on the edge clock (also used by pongs). Each actual
    // simulation step still advances exactly one fixed tick.
    pub fn wake(&mut self, now: u64) -> Wake {
        let late = now.saturating_sub(self.next_ms);
        let missed = late / self.period;
        self.health.last_lateness_ms = late;
        self.health.missed_deadlines += missed;
        let due = self.next_ms + missed * self.period;
        self.next_ms = due + self.period;
        let recover = missed > 0
            && !self.health.under_pressure
            && self.health.last_work_us < self.period * 400
            && late % self.period < self.period / 2;
        Wake {
            first_ms: if recover { due - self.period } else { due },
            second_ms: recover.then_some(due),
        }
    }

    pub fn recover(&mut self, wake: Wake, elapsed_us: u64) -> Option<u64> {
        let second = wake.second_ms?;
        if elapsed_us >= self.period * 400 {
            return None;
        }
        self.health.recovered_steps += 1;
        Some(second)
    }

    /// Prior all-or-nothing policy used as a baseline in load tests.
    #[cfg(test)]
    pub fn defer_packing(&self) -> bool {
        let work_limit = if self.health.under_pressure { 400 } else { 850 };
        let late = self.health.last_lateness_ms >= self.period / 2;
        let spare = self.health.last_work_us > 0 && self.health.last_work_us < self.period * 400;
        (late && (self.score != 0 || self.health.under_pressure || !spare))
            || self.health.last_work_us >= self.period * work_limit
    }

    pub fn packing_effort(&self) -> PackingEffort {
        use PackingEffort::*;
        let work = self.health.last_work_us;
        let late = self.health.last_lateness_ms >= self.period / 2;
        let spare = work > 0 && work < self.period * 400;
        let missed_again = self.health.last_lateness_ms >= self.period && self.score >= 6;
        // A late wake with no recent cheap turn, or repeated missed deadlines,
        // takes precedence even when confirmed ACK delay calls for packing.
        if work >= self.period * 850 || missed_again || (late && !spare) {
            Paused
        } else if self.health.under_pressure || work >= self.period * 600 || (late && self.score != 0) {
            Reduced
        } else {
            Full
        }
    }

    pub fn finish(&mut self, now_ms: u64, work_us: u64) {
        self.health.last_work_us = work_us;
        let stressed = self.health.last_lateness_ms >= self.period / 2
            || work_us >= self.period * 850;
        if stressed {
            self.score = self.score.saturating_add(3).min(12);
            self.last_stress_ms = now_ms;
        } else {
            self.score = self.score.saturating_sub(1);
        }
        if self.score >= 9 && !self.health.under_pressure {
            self.health.under_pressure = true;
            self.health.pressure_events += 1;
        } else if self.score == 0 && now_ms.saturating_sub(self.last_stress_ms) >= 5000 {
            self.health.under_pressure = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_recovery_discards_old_debt_and_keeps_clock_aligned() {
        let mut p = TickPacer::new(50, 0);
        assert_eq!(p.wake(0).first_ms, 0);
        p.finish(1, 1000);
        let wake = p.wake(3055);
        assert_eq!(wake.first_ms, 3000);
        assert_eq!(p.recover(wake, 1000), Some(3050));
        p.finish(3057, 2000);
        assert_eq!(p.next_ms, 3100);
        assert_eq!(p.health.missed_deadlines, 60);
        assert_eq!(p.health.recovered_steps, 1);
        assert!(!p.health.under_pressure);
        let wake = p.wake(3152);
        assert_eq!(p.recover(wake, 25_000), None);
        p.finish(3177, 25_000);
        let wake = p.wake(3251);
        assert_eq!(wake.first_ms, 3250);
        assert_eq!(p.recover(wake, 10), None);
    }

    #[test]
    fn work_budget_charges_each_group_and_edge_once_and_holds_the_middle_band() {
        use PackingEffort::*;
        let mut w = WorkBudget::default();
        // 1.6 safe cores for 500 ms = 800 ms. Two groups consume 540 ms.
        w.completed(300_000_000);
        w.completed(240_000_000);
        assert_eq!(w.sample(499, 100_000_000, 1600), Full);
        assert_eq!(w.sample(500, 100_000_000, 1600), Reduced);
        assert_eq!(w.sample(1000, 900_000_000, 1600), Paused);
        assert_eq!(w.sample(1500, 1_400_000_000, 1600), Reduced);
        assert_eq!(w.sample(2000, 1_880_000_000, 1600), Full);
        assert_eq!(w.sample(2500, 1_880_000_000, 1600), Full);
        w.completed(900_000_000);
        assert_eq!(w.sample(3500, 1_880_000_000, 1600), Full);
        assert_eq!(w.sample(4000, u64::MAX - 20, 0), Full);
        assert_eq!(w.sample(4500, 20, 1600), Full);
    }

    #[test]
    fn moderate_load_limits_search_but_repeated_misses_stop_optional_work() {
        use PackingEffort::*;
        let mut p = TickPacer::new(50, 0);
        for (cost, effort) in [(29_999, Full), (30_000, Reduced), (42_499, Reduced), (42_500, Paused)] {
            p.health.last_work_us = cost;
            assert_eq!(p.packing_effort(), effort);
        }
        p.health.last_work_us = 5_000;
        for effort in [Full, Reduced, Paused] {
            let now = p.next_ms + 150;
            p.wake(now);
            assert_eq!(p.packing_effort(), effort);
            p.finish(now + 5, 5_000);
        }
        p.wake(p.next_ms);
        assert_eq!(p.packing_effort(), Reduced);
    }

    #[test]
    fn previous_cutoff_after_a_second_late_wake() {
        for (cost, defer) in [(0, true), (5_000, false), (20_000, true), (44_000, true)] {
            let mut p = TickPacer::new(50, 0);
            p.wake(0);
            p.finish(cost / 1000, cost);
            p.wake(200);
            assert_eq!(p.defer_packing(), defer);
            p.finish(205, 5_000);
            p.wake(400);
            assert!(p.defer_packing());
        }
    }

    #[test]
    fn previous_cutoff_during_latched_motion_protection() {
        let mut p = TickPacer::new(50, 0);
        assert!(!p.defer_packing());
        p.wake(25);
        assert!(p.defer_packing());
        p.wake(50);
        p.finish(95, 45_000);
        assert!(p.defer_packing());
        p.health.under_pressure = true;
        p.finish(120, 20_000);
        assert!(p.defer_packing());
        p.finish(155, 5_000);
        assert!(!p.defer_packing());
        assert!(p.health.under_pressure);
    }

    #[test]
    fn late_wakes_or_long_work_reduce_load_until_stable() {
        for (lag, cost) in [(52, 1000), (0, 44_000)] {
            let mut p = TickPacer::new(50, 0);
            for _ in 0..3 {
                let now = p.next_ms + lag;
                p.wake(now);
                p.finish(now, cost);
            }
            assert!(p.health.under_pressure);
            let now = p.next_ms + 50;
            let wake = p.wake(now);
            assert!(p.recover(wake, 1000).is_none());
            p.finish(now, 1000);
            for i in 1..=100 {
                p.wake(now + i * 50);
                p.finish(now + i * 50, 1000);
                assert_eq!(p.health.under_pressure, i < 100);
            }
            assert_eq!(p.health.pressure_events, 1);
        }
    }
}
