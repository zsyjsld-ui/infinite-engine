//! Node-wide feedback for replaceable motion. Reliable traffic and already
//! issued frames never compete for a hard token quota with coordinate samples.

const WINDOW_MS: u64 = 500;
const MAX_STRIDE: u8 = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EgressHealth {
    /// Application payload at the public edge, including session envelopes.
    pub payload_kbps: u32,
    pub target_kbps: u32,
    pub coordinate_stride: u8,
    /// True if even the lowest optional update rate failed to clear pressure.
    pub saturated: bool,
}

pub(crate) struct EgressController {
    pub health: EgressHealth,
    last_ms: u64,
    last_bytes: u64,
    hot: u8,
    cool: u8,
}

impl EgressController {
    pub fn new(target_kbps: u32) -> Self {
        Self {
            health: EgressHealth {
                payload_kbps: 0,
                target_kbps,
                coordinate_stride: 1,
                saturated: false,
            },
            last_ms: 0,
            last_bytes: 0,
            hot: 0,
            cool: 0,
        }
    }

    /// A cumulative counter makes this independent of heartbeat sampling.
    pub fn sample(&mut self, now_ms: u64, total_bytes: u64) {
        let elapsed = now_ms.saturating_sub(self.last_ms);
        if elapsed < WINDOW_MS {
            return;
        }
        let bytes = total_bytes.wrapping_sub(self.last_bytes);
        self.last_ms = now_ms;
        self.last_bytes = total_bytes;
        let rate = (bytes.saturating_mul(8) / elapsed).min(u64::from(u32::MAX));
        let h = &mut self.health;
        h.payload_kbps = rate as u32;
        let target = u64::from(h.target_kbps);
        if target == 0 {
            return;
        }
        let stride = u64::from(h.coordinate_stride);
        // Once pressure is confirmed, leave room for non-replaceable traffic.
        // It does not shrink in proportion to the coordinate sampling interval.
        let high = if stride == 1 || h.coordinate_stride == MAX_STRIDE {
            target
        } else {
            target * 9 / 10
        };
        if rate > high {
            self.cool = 0;
            self.hot = self.hot.saturating_add(1);
            if self.hot >= 2 || rate > target * 3 / 2 || (stride > 1 && rate > target) {
                if h.coordinate_stride == MAX_STRIDE {
                    h.saturated = true;
                } else {
                    h.coordinate_stride = (stride * rate * 5)
                        .div_ceil(target * 4)
                        .min(u64::from(MAX_STRIDE)) as u8;
                }
                self.hot = 0;
            }
        } else {
            self.hot = 0;
            // Require headroom for the *next* cadence before restoring it.
            if stride > 1 && rate * stride * 10 <= target * (stride - 1) * 8 {
                self.cool += if rate * 4 < target { 3 } else { 1 };
                if self.cool >= 6 {
                    self.cool = 0;
                    h.coordinate_stride -= 1;
                }
            } else {
                self.cool = 0;
            }
            if rate * 10 <= target * 9 {
                h.saturated = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bursts_sustained_load_and_recovery_do_not_toggle_every_window() {
        let mut c = EgressController::new(4400);
        let mut bytes = 0;
        let mut now = 0;
        let mut window = |kbps: u64| {
            now += 500;
            bytes += kbps * 500 / 8;
            c.sample(now, bytes);
            c.health
        };
        assert_eq!(window(5000).coordinate_stride, 1);
        assert_eq!(window(3000).coordinate_stride, 1);
        assert_eq!(window(9000).coordinate_stride, 3);
        for _ in 0..12 {
            assert_eq!(window(3400).coordinate_stride, 3);
        }
        assert_eq!(window(5000).coordinate_stride, 5);
        assert_eq!(window(12000).coordinate_stride, 6);
        assert!(window(12000).saturated);
        assert!(!window(3000).saturated);
        for _ in 0..9 {
            assert!(window(0).coordinate_stride > 1);
        }
        assert_eq!(window(0).coordinate_stride, 1);
    }

    #[test]
    fn late_sampling_and_counter_wrap_use_elapsed_time() {
        let mut c = EgressController::new(5000);
        c.last_bytes = u64::MAX - 999;
        c.sample(200, 0);
        c.sample(2000, 999_000);
        assert_eq!(c.health.payload_kbps, 4000);
        assert_eq!(c.health.coordinate_stride, 1);
    }
}

#[cfg(test)]
mod limited_link;
