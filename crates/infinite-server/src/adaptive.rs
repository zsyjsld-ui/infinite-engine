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

    /// One late wake after a light turn need not inflate every packet during
    /// a reconnect burst. Repeated delays or costly work still pause packing.
    pub fn defer_packing(&self) -> bool {
        let work_limit = if self.health.under_pressure { 400 } else { 850 };
        let late = self.health.last_lateness_ms >= self.period / 2;
        let spare = self.health.last_work_us > 0 && self.health.last_work_us < self.period * 400;
        (late && (self.score != 0 || self.health.under_pressure || !spare))
            || self.health.last_work_us >= self.period * work_limit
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
    fn one_late_wake_with_headroom_keeps_packing_but_a_second_one_pauses_it() {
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
    fn packing_reacts_to_current_work_even_while_motion_protection_is_latched() {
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
