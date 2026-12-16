//! Same decisions as web/transfer-policy.mjs. No probes, no duplicate downloads.
use infinite_client::asset_pack::FRAME;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct OriginRate {
    kbps: u32,
    until: Option<Instant>,
    failed_until: Option<Instant>,
}
impl OriginRate {
    pub fn sample(&mut self, bytes: usize, elapsed: Duration, now: Instant) {
        if bytes < 32768 || elapsed.is_zero() {
            return;
        }
        let rate = (bytes as u128 * 8000 / elapsed.as_micros().max(1)).clamp(1, 100000) as u32;
        self.kbps = if self.measured(now) > 0 {
            (self.kbps + rate) / 2
        } else {
            rate
        };
        self.until = Some(now + Duration::from_secs(30));
        self.failed_until = None;
    }
    pub fn failed(&mut self, now: Instant) {
        self.until = None;
        self.failed_until = Some(now + Duration::from_secs(10));
    }
    pub fn measured(&self, now: Instant) -> u32 {
        if self.until > Some(now) { self.kbps } else { 0 }
    }
    pub fn reference(&self, floor: u32, now: Instant) -> u32 {
        if self.failed_until > Some(now) {
            return 0;
        }
        let rate = self.measured(now);
        if rate == 0 {
            floor.min(1024)
        } else if floor == 0 {
            rate
        } else {
            rate.min(floor)
        }
    }
}

pub(crate) fn slower(bytes: usize, peer: u32, origin: u32) -> bool {
    if origin == 0 || bytes < FRAME {
        return false;
    }
    let fallback = (bytes * 8) as f64 / f64::from(origin);
    peer == 0 || (bytes * 8) as f64 / f64::from(peer) > fallback * 1.25 + 150.0
}

pub(crate) struct Progress {
    requested: Instant,
    start: Instant,
    base: usize,
    strikes: u8,
}
impl Progress {
    pub fn new(now: Instant) -> Self {
        Self {
            requested: now,
            start: now,
            base: 0,
            strikes: 0,
        }
    }
    pub fn check(
        &mut self,
        now: Instant,
        last: Instant,
        used: usize,
        size: usize,
        origin: u32,
    ) -> bool {
        if origin > 0
            && now.saturating_duration_since(last) >= Duration::from_millis(400)
            && size - used >= FRAME
        {
            return true;
        }
        if used == 0 {
            return false;
        }
        if self.base == 0 {
            self.start = now;
            self.base = used;
        }
        let delta = now.duration_since(self.start);
        if delta < Duration::from_millis(200) {
            return false;
        }
        let rate = ((used - self.base) as u128 * 8000 / delta.as_micros()) as u32;
        self.base = used;
        self.start = now;
        // A paced browser sender can wake on a coarser timer during startup.
        // Still catch severely constrained transit before the ramp completes.
        let benchmark =
            if used < 65536 && now.duration_since(self.requested) < Duration::from_secs(1) {
                origin.min(640)
            } else {
                origin
            };
        self.strikes = if slower(size - used, rate, benchmark) {
            self.strikes.saturating_add(1)
        } else {
            0
        };
        self.strikes >= 2
    }
}
