//! Receiver-side timing only. No additional timestamps or clock probes on the wire.

const TICK_US: u64 = infinite_core::DEFAULT_TICK_MS.get() as u64 * 1000;
pub(crate) const MAX_STRIDE_US: u64 = 12 * TICK_US;
pub(crate) const MAX_EXTRAPOLATION_US: u64 = 120_000;

/// Each actor may have a different LOD on the same connection. Observe only
/// consecutive moving positions, never the rate of unrelated visibility packets.
#[derive(Default)]
pub(crate) struct Playout {
    intervals: [u32; 3],
    delay: u32,
    jitter: u64,
}

impl Playout {
    pub fn observe(&mut self, sim_gap: u64, arrival_gap: u64) {
        // Median of three: one missed update must not double the target delay.
        // Keep the original interval when measuring network jitter, even on loss.
        let gap = sim_gap.clamp(TICK_US, MAX_STRIDE_US) as u32;
        if self.intervals[0] == 0 {
            self.intervals.fill(gap);
        } else {
            self.intervals.rotate_left(1);
            self.intervals[2] = gap;
        }
        let deviation = arrival_gap.abs_diff(sim_gap).min(100_000);
        self.jitter = deviation.max(self.jitter * 7 / 8);

        let mut spans = self.intervals;
        spans.sort_unstable();
        let stride = u64::from(spans[1]);
        // Spend part of the existing 120 ms prediction window on steady motion.
        // Leave headroom for quantized ticks, render frames and delivery jitter.
        let buffered = stride.saturating_sub((stride * 2 / 5).min(110_000));
        self.delay = (buffered.max(TICK_US) + self.jitter).min(MAX_STRIDE_US) as u32;
    }

    /// Steer after accounting for normal frame time. Never rewind on jitter
    /// or keep spending simulated time beyond the last drawable position.
    pub fn advance(&self, cursor: u64, dt: u64, latest: u64, age: u64, moving: bool) -> u64 {
        let limit = if moving { latest.saturating_add(MAX_EXTRAPOLATION_US) } else { latest };
        if dt == 0 || cursor >= limit {
            return cursor;
        }
        let target = if moving {
            latest.saturating_add(age).saturating_sub(u64::from(self.delay).max(TICK_US))
        } else {
            latest
        };
        let normal = cursor.saturating_add(dt);
        // A long gap or suspended tab can leave the cursor in obsolete
        // history. Discard only forward debt. The display still respects
        // collision and its 1.35x travel cap, including on the resumed frame.
        if target.saturating_sub(normal) > 350_000 {
            return target.min(limit);
        }
        let gap = target.abs_diff(normal).saturating_sub(8_000);
        // Time-based slew limit independent of render rate. The display track
        // independently bounds the physical correction and checks each chord.
        let adjust = gap.min(175_000) * dt / 500_000;
        let next = if target > normal {
            normal.saturating_add(adjust)
        } else {
            normal.saturating_sub(adjust.min(dt / 6))
        };
        next.min(limit)
    }
}

/// Until a clock echo is available, only the *excess* over recent delivery
/// time can be inferred. Subtracting the minimum cancels the unknown offset
/// between client and server clocks. Use the server wall timestamp, not ticks.
#[derive(Default)]
pub(crate) struct DeliveryWindow {
    offsets: [i128; 8],
    len: usize,
    next: usize,
}

impl DeliveryWindow {
    pub fn observe(&mut self, received: u64, sampled: u64, continuous: bool) -> u64 {
        if !continuous {
            self.len = 0;
            self.next = 0;
        }
        let offset = i128::from(received) - i128::from(sampled);
        self.offsets[self.next] = offset;
        self.next = (self.next + 1) % self.offsets.len();
        self.len = (self.len + 1).min(self.offsets.len());
        let best = self.offsets[..self.len].iter().min().unwrap();
        (offset - best).min(i128::from(2 * TICK_US)) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loss_is_not_a_new_cadence_and_jitter_margin_expires() {
        let mut timing = Playout::default();
        timing.observe(100_000, 100_000);
        let normal = timing.delay;
        timing.observe(200_000, 200_000);
        assert_eq!(timing.delay, normal);
        timing.observe(100_000, 180_000);
        assert!(timing.delay > normal);
        for _ in 0..100 {
            timing.observe(100_000, 100_000);
        }
        assert_eq!(timing.delay, normal);
        timing.observe(600_000, 600_000);
        timing.observe(600_000, 600_000);
        assert!(timing.delay > 450_000);
        assert_eq!(timing.advance(800_000, 0, 900_000, 0, true), 800_000);
        assert!(timing.advance(800_000, 16_667, 900_000, 0, true) > 800_000);
    }

    #[test]
    fn excess_delivery_is_relative_bounded_and_forgotten() {
        let mut window = DeliveryWindow::default();
        // Server clock is ahead and local clock origin is arbitrary.
        assert_eq!(window.observe(0, 9_000_000, false), 0);
        assert_eq!(window.observe(130_000, 9_100_000, true), 30_000);
        assert_eq!(window.observe(390_000, 9_200_000, true), 100_000);
        assert_eq!(window.observe(400_000, 9_300_000, false), 0);
        for i in 1..8 {
            assert_eq!(window.observe(420_000 + i * 100_000, 9_300_000 + i * 100_000, true), 20_000);
        }
        assert_eq!(window.observe(1_220_000, 10_100_000, true), 0);
        assert_eq!(window.observe(u64::MAX, 0, false), 0);
        assert_eq!(window.observe(0, u64::MAX, true), 0);
    }
}
