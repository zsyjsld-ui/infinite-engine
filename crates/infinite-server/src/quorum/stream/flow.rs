//! Per-group outbound pacing. Only bulk frames take a turn on this clock.
//! Carry only timer jitter. A stall or partition cannot build up credit.
use super::*;
use std::sync::atomic::AtomicU32;
use tokio::time::{Instant, sleep_until};

const MAX_KBPS: u32 = 512_000;
const INITIAL_KBPS: u32 = 8_000;

pub(in crate::quorum) struct Flow {
    ceiling: AtomicU32,
    estimate: AtomicU32,
    last: AtomicU32,
    sample: Mutex<Option<(Instant, u32)>>,
    next: Mutex<Instant>,
}

impl Default for Flow {
    fn default() -> Self {
        Self {
            ceiling: AtomicU32::new(MAX_KBPS),
            estimate: AtomicU32::new(INITIAL_KBPS),
            last: AtomicU32::new(u32::MAX),
            sample: Mutex::new(None),
            next: Mutex::new(Instant::now()),
        }
    }
}

impl Flow {
    pub(in crate::quorum) fn configure(&self, safe_kbps: u32) {
        self.ceiling.store(safe_kbps.min(MAX_KBPS), Ordering::Relaxed);
    }

    pub(in crate::quorum) fn observe(&self, link: crate::EgressHealth, busy: bool) {
        let available = link.target_kbps.saturating_sub(link.payload_kbps);
        let share = if link.saturated { 0 } else if busy || link.coordinate_stride >= crate::egress::BURST_STRIDE {
            available / 8
        } else {
            available / 2
        };
        *self.sample.lock().unwrap() = Some((Instant::now(), share));
    }

    pub(in crate::quorum) fn last_kbps(&self) -> Option<u32> {
        let rate = self.last.load(Ordering::Relaxed);
        (rate != u32::MAX).then_some(rate)
    }

    fn budget(&self, repair: bool) -> u32 {
        let cap = self.ceiling.load(Ordering::Relaxed);
        let mut rate = cap.min(self.estimate.load(Ordering::Relaxed));
        if repair { rate = rate.min(cap / 2); }
        if let Some((at, share)) = *self.sample.lock().unwrap() {
            if at.elapsed() < Duration::from_secs(2) { rate = rate.min(share); }
        }
        rate
    }

    // Charge framing as well as data. At low rates reduce packet size to
    // keep individual writes short. Empty frames keep a paused reader alive.
    pub(super) async fn grant(&self, remaining: usize, repair: bool) -> (usize, u32) {
        let rate = self.budget(repair);
        self.last.store(rate, Ordering::Relaxed);
        if rate == 0 {
            sleep(Duration::from_millis(500)).await;
            return (0, 0);
        }
        let bytes = remaining.min(FRAME).min((rate as usize * 3).max(32));
        let micros = ((bytes as u64 + 32) * 8_000).div_ceil(rate as u64);
        let when = {
            let mut next = self.next.lock().unwrap();
            let now = Instant::now();
            // Coarse timers can wake a whole tick late on Windows. Preserve
            // the cadence across that tick, never across a long stall.
            if now.saturating_duration_since(*next) > Duration::from_millis(20) {
                *next = now;
            }
            *next += Duration::from_micros(micros);
            *next
        };
        if when > Instant::now() { sleep_until(when).await; }
        (bytes, rate)
    }

    // Use authenticated delivery feedback, not local TCP buffer capacity.
    // Do not learn a slow link from a deliberate pause or a short tail.
    pub(super) fn feedback(&self, bytes: usize, rate: u32, wire_wait: Duration) {
        if bytes < WINDOW || rate == 0 { return; }
        let ideal = Duration::from_micros(bytes as u64 * 8_000 / u64::from(rate));
        // Exclude deliberate sleeps, timer overshoot and other streams'
        // reservations. Count backpressure from writes and the window ACK.
        let elapsed = ideal + wire_wait;
        let slow = wire_wait > ideal / 3 + Duration::from_millis(25);
        let sample = ((bytes as u64 * 8_000) / (elapsed.as_micros() as u64).max(1)) as u32;
        let _ = self.estimate.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
            if slow {
                Some(old.min((sample * 9 / 10).max(32)))
            } else if rate >= old {
                Some((old + old / 4).min(MAX_KBPS))
            } else { None }
        });
    }

    pub(super) fn interrupted(&self) {
        let _ = self.estimate.fetch_update(Ordering::Relaxed, Ordering::Relaxed,
            |old| Some((old / 2).max(32)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_share_headroom_and_recover_gradually() {
        let flow = Flow::default();
        flow.configure(5_000);
        assert_eq!((flow.budget(false), flow.budget(true)), (5_000, 2_500));
        let mut link = crate::EgressHealth { target_kbps: 4_000, payload_kbps: 3_000, saturated: false, coordinate_stride: 1 };
        flow.observe(link, false);
        assert_eq!(flow.budget(true), 500);
        flow.observe(link, true);
        assert_eq!(flow.budget(true), 125);
        link.saturated = true;
        flow.observe(link, false);
        assert_eq!(flow.budget(true), 0);
        link.saturated = false;
        link.payload_kbps = 0;
        flow.observe(link, false);
        flow.feedback(WINDOW, 2_000, Duration::from_millis(1_500));
        let reduced = flow.budget(true);
        assert!((400..500).contains(&reduced));
        flow.feedback(WINDOW, reduced, Duration::from_millis(15));
        assert!(flow.budget(true) > reduced);
        flow.interrupted();
        assert!(flow.budget(true) < reduced);
    }
}
