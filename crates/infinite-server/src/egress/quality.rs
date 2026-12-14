//! Policy for optional detail. Existing per-turn queue protection and the
//! byte-rate controller remain authoritative even during a quality transition.
use super::{EgressController, WINDOW_MS};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MotionQuality {
    Economy,
    #[default]
    Balanced,
    Detail,
}

#[derive(Default)]
pub(super) struct Quality {
    pub mode: MotionQuality,
    pub cpu_busy: bool,
    stable: u8,
    retry_ms: u64,
    failures: u8,
    upgraded_ms: u64,
}

impl EgressController {
    pub(crate) fn set_cpu_busy(&mut self, busy: bool) {
        self.quality.cpu_busy = busy;
    }

    pub(crate) fn motion_quality(&self) -> MotionQuality { self.quality.mode }

    fn optional_budget(&self) -> (u64, u64) {
        let interval = u64::from(infinite_core::DEFAULT_TICK_MS.get())
            * infinite_core::SyncSender::OPPONENT_STRIDE;
        let full = (self.active_players as u64)
            .saturating_mul(infinite_core::SyncSender::OPPONENT_BYTES as u64 * 8);
        (u64::from(self.health.target_kbps) * interval, full)
    }

    // A large number of small sealed writes can exhaust the uplink
    // before the payload meter alone reaches its target. Only reduce
    // optional detail if the measured excess cost is material and there
    // is little room above the per-player update allowance.
    fn costly_writes(&self, available: u64, full: u64) -> bool {
        self.overhead_kbps >= u64::from(self.health.target_kbps).div_ceil(12)
            && available < full.saturating_add(full / 4)
    }

    /// Protect owner/feedback traffic first. The short queue brake can close
    /// opponent slots without switching an entire shard's detail policy.
    pub(crate) fn motion_headroom(&self) -> bool {
        let target = u64::from(self.health.target_kbps);
        // Keep opponent slots independent of the outer ring. With enough
        // room these can continue even while bystanders recover slowly.
        if self.join_burst || self.delay.busy || self.health.saturated { return false; }
        if target == 0 { return true; }
        let (available, full) = self.optional_budget();
        if available < full.div_ceil(2)
            || (self.motion_quality() == MotionQuality::Economy && self.costly_writes(available, full))
        { return false; }
        if available < full {
            return !self.queue.high && u64::from(self.health.payload_kbps) <= target;
        }
        self.queue.bits <= target * (super::BURST_QUEUE_MS + u64::from(infinite_core::DEFAULT_TICK_MS.get()))
    }

    pub(super) fn adapt(&mut self, now: u64, window: bool) {
        use MotionQuality::*;
        let target = u64::from(self.health.target_kbps);
        let rate = u64::from(self.health.payload_kbps);
        let (available, full) = self.optional_budget();
        let costly = self.costly_writes(available, full);
        let q = &mut self.quality;
        if self.active_players == 0 || target == 0 {
            q.mode = Balanced;
            q.stable = 0;
            return;
        }
        // Hysteresis for the expensive small-write path. Don't toggle back
        // to a full crowd every time the cheaper sample brings the rate down.
        let threshold = if q.mode == Economy { 4 } else { 7 };
        let scarce = self.join_burst || self.delay.busy || self.health.saturated
            || available < full.div_ceil(2) || rate > target
            || (costly && rate * 10 >= target * threshold);
        let busy = q.cpu_busy || self.queue.active() || self.health.coordinate_stride > 1;
        // Separate entry and exit thresholds, both for utilization and for
        // per-player capacity. Losing a borrowed share takes effect this turn.
        let retreat = scarce || busy || rate * 5 >= target * 4
            || available < full.saturating_add(full / 2);
        if q.mode == Detail {
            if !retreat {
                if now.saturating_sub(q.upgraded_ms) >= 30_000 { q.failures = 0; }
                return;
            }
            // A dense fight may be cheap only because it was sampled. If a
            // probe fills the link, space retries by 2, 4, 8, then 16 seconds.
            if !q.cpu_busy && !self.join_burst {
                q.failures = q.failures.saturating_add(1).min(4);
                q.retry_ms = now.saturating_add((2 * WINDOW_MS) << q.failures);
            }
            q.mode = Balanced;
            q.stable = 0;
        }
        if scarce {
            q.mode = Economy;
            q.stable = 0;
            return;
        }
        let ready = match q.mode {
            Economy => !self.queue.high && rate * 10 <= target * 9
                && available >= full.saturating_mul(3).div_ceil(5),
            Balanced => !busy && now >= q.retry_ms && rate * 20 <= target * 11
                && available >= full.saturating_mul(2),
            Detail => unreachable!(),
        };
        if !ready {
            q.stable = 0;
        } else if window {
            q.stable += 1;
            if q.mode == Economy && q.stable >= 2 {
                q.mode = Balanced;
                q.stable = 0;
            } else if q.mode == Balanced && q.stable >= 4 {
                q.mode = Detail;
                q.upgraded_ms = now;
                q.stable = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{EgressController, MotionQuality::*, WINDOW_MS};

    fn window(c: &mut EgressController, players: usize, rate: u64) {
        c.record_motion(players, 0);
        c.sample(c.last_ms + WINDOW_MS, c.last_bytes + rate * WINDOW_MS / 8);
    }

    #[test]
    fn measured_small_write_cost_only_changes_policy_under_shared_pressure() {
        let mut c=EgressController::new(4400);
        window(&mut c,104,3200);
        assert_eq!(c.motion_quality(),Balanced);
        c.excess+=500*WINDOW_MS/8;
        window(&mut c,104,3200);
        assert_eq!(c.motion_quality(),Economy);
        assert!(!c.motion_headroom());
        assert!(!c.effective_health().saturated);
        c.excess+=500*WINDOW_MS/8;
        window(&mut c,104,2500);
        assert_eq!(c.motion_quality(),Economy);
        for _ in 0..2 {window(&mut c,104,1500);}
        assert_eq!(c.motion_quality(),Balanced);
        assert!(c.motion_headroom());
        c.excess+=500*WINDOW_MS/8;
        window(&mut c,30,3200);
        assert_ne!(c.motion_quality(),Economy);
    }

    #[test]
    fn pooled_capacity_hysteresis_and_failure_backoff() {
        let mut c = EgressController::new(5000);
        for _ in 0..10 { window(&mut c, 100, 1000); }
        assert_eq!(c.motion_quality(), Balanced);
        for _ in 0..3 { window(&mut c, 50, 1000); }
        assert_eq!(c.motion_quality(), Balanced);
        window(&mut c, 50, 1000);
        assert_eq!(c.motion_quality(), Detail);
        for rate in [2900, 3200, 3800, 2900] {
            window(&mut c, 50, rate);
            assert_eq!(c.motion_quality(), Detail);
        }
        window(&mut c, 50, 4010);
        assert_eq!(c.motion_quality(), Balanced);
        for _ in 0..6 { window(&mut c, 50, 500); }
        assert_eq!(c.motion_quality(), Balanced);
        window(&mut c, 50, 500);
        assert_eq!(c.motion_quality(), Detail);
        c.health.target_kbps = 900;
        c.sample(c.last_ms + 50, c.last_bytes);
        assert_eq!(c.motion_quality(), Economy);
        assert!(!c.motion_headroom());
        for _ in 0..6 {
            c.health.target_kbps = 1100;
            window(&mut c, 50, 500);
            assert_eq!(c.motion_quality(), Economy);
        }
        c.health.target_kbps = 5000;
        window(&mut c, 50, 500);
        assert_eq!(c.motion_quality(), Economy);
        window(&mut c, 50, 500);
        assert_eq!(c.motion_quality(), Balanced);
    }

    #[test]
    fn unknown_capacity_idle_cpu_or_queue_never_suggest_spare_capacity() {
        let mut c = EgressController::new(0);
        for _ in 0..5 { window(&mut c, 12, 100); }
        assert_eq!(c.motion_quality(), Balanced);
        c.health.target_kbps = 4400;
        for _ in 0..6 { window(&mut c, 0, 0); }
        c.set_cpu_busy(true);
        for _ in 0..6 { window(&mut c, 12, 100); }
        assert_eq!(c.motion_quality(), Balanced);
        c.set_cpu_busy(false);
        for _ in 0..4 { window(&mut c, 12, 100); }
        assert_eq!(c.motion_quality(), Detail);
        c.sample(c.last_ms + 50, c.last_bytes + 70_000);
        assert_eq!(c.motion_quality(), Balanced);
        c.set_join_burst(true);
        c.sample(c.last_ms + 100, c.last_bytes + 70_000);
        assert_eq!(c.motion_quality(), Economy);
        c.set_join_burst(false);
        c.delay.busy = true;
        window(&mut c, 12, 100);
        assert_eq!(c.motion_quality(), Economy);
    }
}
