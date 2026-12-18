//! One FIFO for public joins across both transports. No credit accumulates during
//! a stall. Existing sessions, disconnects and VPC data frames bypass the FIFO.
use super::{AsyncMutex, AtomicU64, Duration, EdgeDaemonShared, Ordering, WS_HANDSHAKE_TIMEOUT};
use crate::EgressHealth;

const WINDOW_MS: u64 = 50;
const MAX_BATCH: usize = 16;
const MIN_BATCH: usize = 10;
const PROTECT_MS: u64 = 500;
// Budget for a welcome and the first visibility updates. This is a sizing
// heuristic, not a byte limit: actual traffic feeds the normal edge meter.
const START_BYTES: u64 = 1_500;

pub(crate) fn batch_size(health: EgressHealth, cpu_busy: bool) -> usize {
    if cpu_busy || health.saturated || health.coordinate_stride >= crate::egress::BURST_STRIDE {
        return MIN_BATCH;
    }
    if health.target_kbps == 0 {
        return MAX_BATCH;
    }
    let headroom = health.target_kbps.saturating_sub(health.payload_kbps);
    let bytes = u64::from(headroom) * WINDOW_MS / 8;
    (bytes / START_BYTES).clamp(MIN_BATCH as u64, MAX_BATCH as u64) as usize
}

#[derive(Default)]
pub(crate) struct Window {
    // Deadlines of the last MAX_BATCH successful admissions, oldest first
    // starting at next. A smaller budget also accounts for the previous burst.
    deadlines: [u64; MAX_BATCH],
    next: usize,
}

impl Window {
    pub(crate) fn wait_ms(&self, now: u64, limit: usize) -> u64 {
        self.deadlines[(self.next + MAX_BATCH - limit) % MAX_BATCH].saturating_sub(now)
    }

    /// Return the deadline for protecting existing traffic when this success
    /// fills a constrained batch. Do not signal pressure on a quiet fast link.
    pub(crate) fn record(&mut self, now: u64, limit: usize) -> Option<u64> {
        self.deadlines[self.next] = now.saturating_add(WINDOW_MS);
        self.next = (self.next + 1) % MAX_BATCH;
        (limit < MAX_BATCH && self.wait_ms(now, limit) > 0)
            .then(|| now.saturating_add(PROTECT_MS))
    }
}

/// Host-local snapshot. Counters are cumulative since startup and include
/// reconnects. A success is an accepted hello, not delivery of its welcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionStats {
    pub batch_per_50ms: usize,
    pub accepted: u64,
    pub timed_out: u64,
    /// Longest wait before an accepted hello, including simulation contention.
    pub peak_wait_ms: u64,
}

#[derive(Default)]
pub(super) struct Gate {
    queue: AsyncMutex<Window>,
    protect_until: AtomicU64,
    owner_until: AtomicU64,
    pub(super) maintenance: std::sync::atomic::AtomicBool,
    accepted: AtomicU64,
    timed_out: AtomicU64,
    peak_wait_ms: AtomicU64,
}

fn budget(host: &EdgeDaemonShared) -> usize {
    let health = host.egress_health.lock().expect("egress health").measured;
    let busy = host.tick_health.lock().expect("tick health").current.under_pressure;
    host.admission.limit(host.now_ms(), batch_size(health, busy))
}

impl Gate {
    // An explicit, temporary ceiling. It never raises the automatic budget
    // and needs no timer or connected browser for expiry.
    fn limit(&self, now: u64, automatic: usize) -> usize {
        if self.remaining(now) > 0 { automatic.min(4) } else { automatic }
    }

    pub(super) fn remaining(&self, now: u64) -> u64 {
        self.owner_until.load(Ordering::Relaxed).saturating_sub(now)
    }

    pub(super) fn pace(&self, now: u64, enable: bool) -> bool {
        self.owner_until.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |until| {
            ((until > now) != enable).then(|| if enable { now.saturating_add(600_000) } else { 0 })
        }).is_ok()
    }

    pub(super) fn protecting(&self, now: u64) -> bool {
        self.protect_until.load(Ordering::Relaxed) > now
    }

    pub(super) fn stats(&self, host: &EdgeDaemonShared) -> AdmissionStats {
        AdmissionStats {
            batch_per_50ms: budget(host),
            accepted: self.accepted.load(Ordering::Relaxed),
            timed_out: self.timed_out.load(Ordering::Relaxed),
            peak_wait_ms: self.peak_wait_ms.load(Ordering::Relaxed),
        }
    }

    pub(super) async fn run<T>(
        &self, host: &EdgeDaemonShared,
        admit: impl FnOnce(u64) -> Result<T, super::EdgeAdmissionError>,
    ) -> Result<T, super::EdgeAdmissionError> {
        use super::EdgeAdmissionError::UnknownLease;
        let start = host.now_ms();
        let mut stop = host.stopping.subscribe();
        // The connection semaphore bounds queue length. Only its head runs a
        // pacing timer. Never sleep with a simulation or topology lock held.
        let ready = async {
            let window = self.queue.lock().await;
            loop {
                let wait = window.wait_ms(host.now_ms(), budget(host));
                if wait != 0 {
                    tokio::time::sleep(Duration::from_millis(wait)).await;
                    continue;
                }
                let turn = host.simulation_turn.lock().await;
                let limit = budget(host);
                if window.wait_ms(host.now_ms(), limit) == 0 {
                    return (window, turn, limit);
                }
            }
        };
        let timed_out = || {
            self.timed_out.fetch_add(1, Ordering::Relaxed);
            UnknownLease
        };
        let (mut window, _turn, limit) = super::until_shutdown(
            &mut stop, tokio::time::timeout(WS_HANDSHAKE_TIMEOUT, ready),
        ).await.map_err(|_| UnknownLease)?.map_err(|_| timed_out())?;
        let _topology = host.topology.lock().map_err(|_| UnknownLease)?;
        let now = host.now_ms();
        let waited = now.saturating_sub(start);
        if waited >= WS_HANDSHAKE_TIMEOUT.as_millis() as u64 {
            return Err(timed_out());
        }
        // Validate on the admission clock, after all waits. A denied or
        // cancelled hello consumes neither a rolling slot nor future credit.
        if self.maintenance.load(Ordering::Acquire) || !host.can_route_players() {
            return Err(UnknownLease);
        }
        let accepted = admit(now)?;
        if let Some(until) = window.record(host.now_ms(), limit) {
            self.protect_until.store(until, Ordering::Relaxed);
        }
        self.accepted.fetch_add(1, Ordering::Relaxed);
        self.peak_wait_ms.fetch_max(waited, Ordering::Relaxed);
        Ok(accepted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temporary_limit_expires_without_refresh_and_cannot_renew_itself() {
        let gate = Gate::default();
        assert!(gate.pace(42, true));
        assert_eq!(gate.limit(45, 16), 4);
        assert_eq!(gate.limit(45, 2), 2);
        assert!(!gate.pace(100, true));
        assert_eq!(gate.remaining(600_041), 1);
        assert_eq!(gate.limit(600_042, 10), 10);
        assert!(!gate.pace(600_042, false));
        assert!(gate.pace(600_042, true));
        assert!(gate.pace(600_043, false));
        assert_eq!(gate.limit(600_044, 16), 16);
    }

    #[test]
    fn headroom_tracks_shared_limits_and_busy_ticks() {
        let mut health = EgressHealth {
            payload_kbps: 0, target_kbps: 4400, coordinate_stride: 1, saturated: false,
        };
        assert_eq!(batch_size(health, false), MAX_BATCH);
        health.target_kbps = 2880;
        assert_eq!(batch_size(health, false), 12);
        health.payload_kbps = 480;
        assert_eq!(batch_size(health, false), 10);
        assert_eq!(batch_size(health, true), MIN_BATCH);
        health.saturated = true;
        assert_eq!(batch_size(health, false), MIN_BATCH);
        health.saturated = false;
        health.payload_kbps = u32::MAX;
        assert_eq!(batch_size(health, false), MIN_BATCH);
    }

    #[test]
    fn sustained_arrivals_do_not_renew_their_own_protection_after_recovery() {
        let mut window = Window::default();
        let mut meter = crate::egress::EgressController::new(4400);
        let mut until = 0;
        let mut accepted = 0;
        // Every window has enough waiting clients to fill the entire budget.
        // Periodic scheduler stalls trigger short holds even on a cool link.
        for turn in 0..2_000 {
            let now = turn * WINDOW_MS;
            let stalled = turn % 20 == 0;
            meter.set_join_burst(now < until);
            let snap = meter.snapshot();
            assert_eq!(snap.effective.coordinate_stride > 1, (1..10).contains(&(turn % 20)));
            let limit = batch_size(snap.measured, stalled);
            assert_eq!(limit, if stalled { MIN_BATCH } else { MAX_BATCH });
            for _ in 0..limit {
                assert_eq!(window.wait_ms(now, limit), 0);
                if let Some(end) = window.record(now, limit) { until = end; }
                accepted += 1;
            }
            assert_eq!(window.wait_ms(now, limit), WINDOW_MS);
        }
        assert_eq!(accepted, 100 * (MIN_BATCH + 19 * MAX_BATCH));
        // Genuine measured backlog still limits arrivals after the join hold.
        meter.set_join_burst(false);
        meter.sample(50, 100_000);
        assert_eq!(batch_size(meter.snapshot().measured, false), MIN_BATCH);
    }

    #[test]
    fn rolling_limit_survives_a_stall_and_a_smaller_budget() {
        let mut w = Window::default();
        for index in 0..MIN_BATCH {
            let time = if index == 0 { 0 } else { 49 };
            assert_eq!(w.wait_ms(time, MIN_BATCH), 0);
            let protection = w.record(time, MIN_BATCH);
            assert_eq!(protection.is_some(), index == MIN_BATCH - 1);
        }
        assert_eq!(w.wait_ms(49, MIN_BATCH), 1);
        assert_eq!(w.record(50, MIN_BATCH), Some(50 + PROTECT_MS));
        assert_eq!(w.wait_ms(50, MIN_BATCH), 49);
        for _ in 0..MAX_BATCH {
            assert_eq!(w.wait_ms(5000, MAX_BATCH), 0);
            assert_eq!(w.record(5000, MAX_BATCH), None);
        }
        assert_eq!(w.wait_ms(5000, MAX_BATCH), WINDOW_MS);
        assert_eq!(w.wait_ms(5010, MIN_BATCH), 40);
        assert_eq!(w.wait_ms(5050, MIN_BATCH), 0);
    }
}
