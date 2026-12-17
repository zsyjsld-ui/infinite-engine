//! Node-wide feedback for replaceable motion. Reliable traffic and already
//! issued frames never compete for a hard token quota with coordinate samples.

mod notice;
mod quality;
pub use quality::MotionQuality;
pub use notice::{BandwidthNotice, BandwidthState};
use infinite_cluster::EgressShare;

const WINDOW_MS: u64 = 500;
const BURST_QUEUE_MS: u64 = 85;
pub(crate) const BURST_STRIDE: u8 = 12;
pub(crate) const SHARE_TTL_MS: u64 = 3000;
const MAX_STRIDE: u8 = 6;
const SHARED_DELAY_STRIDE: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EgressHealth {
    /// Application payload at the public edge, including session envelopes.
    pub payload_kbps: u32,
    pub target_kbps: u32,
    pub coordinate_stride: u8,
    /// The lowest optional rate was insufficient or many players have sustained ACK delays.
    pub saturated: bool,
}

/// One sampling instant. A proactive join hold affects outgoing motion only.
/// Feeding that hold into admission would renew it on every subsequent batch.
#[derive(Clone, Copy)]
pub(crate) struct EgressSnapshot {
    pub measured: EgressHealth,
    pub effective: EgressHealth,
    pub quality: MotionQuality,
}

/// Run the same rate controller as a host against recorded or synthetic
/// outgoing application bytes. This does not change a live host.
pub struct EgressReplay(EgressController);

// Estimate one TLS + WebSocket record per game write, then IPv4, TCP with
// timestamps and Ethernet per segment. Charge only overhead beyond the
// payload allowance already covered by the normal bandwidth reserve.
pub(crate) fn ws_overhead(bytes: u64) -> u64 {
    26 + bytes.max(1).div_ceil(1400) * 66
}

pub(crate) fn ws_excess(bytes: u64) -> u64 {
    ws_overhead(bytes).saturating_sub(bytes / 12)
}

impl EgressReplay {
    pub fn new(target_kbps: u32) -> Self { Self(EgressController::new(target_kbps)) }

    pub fn motion_quality(&self) -> MotionQuality { self.0.motion_quality() }

    /// Estimated WSS wire size including the sealed application message.
    pub fn websocket_bytes(sealed: usize) -> u64 {
        (sealed as u64).saturating_add(ws_overhead(sealed as u64))
    }

    /// Estimated additional transport cost above the payload allowance.
    pub fn websocket_excess(sealed: usize) -> u64 { ws_excess(sealed as u64) }

    /// Cumulative overhead is separate so telemetry stays in payload units.
    pub fn set_excess(&mut self, bytes: u64) { self.0.excess = bytes; }

    /// Both inputs are cumulative since the start of this replay.
    pub fn sample(&mut self, elapsed_ms: u64, total_bytes: u64) -> EgressHealth {
        self.0.sample(elapsed_ms, total_bytes);
        self.0.effective_health()
    }

    /// Apply the previous turn's population and ACK observations to a
    /// replay, returning the normal cadence and optional opponent budget.
    pub fn sample_motion(&mut self, elapsed_ms: u64, total_bytes: u64,
        players: usize, delayed: usize) -> (EgressHealth, bool)
    {
        self.0.record_motion(players, delayed);
        let health = self.sample(elapsed_ms, total_bytes);
        (health, self.0.motion_headroom())
    }
}

pub(crate) struct EgressController {
    pub health: EgressHealth,
    last_ms: u64,
    last_bytes: u64,
    pub(super) excess: u64,
    last_excess: u64,
    overhead_kbps: u64,
    hot: u8,
    cool: u8,
    delay: SharedDelay,
    active_players: usize,
    ceiling: u32,
    share: Option<EgressShare>,
    queue: QueueEstimate,
    join_burst: bool,
    quality: quality::Quality,
    host_pressure: crate::machine::system::Protection,
    alerts: notice::Alerts,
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
            excess: 0,
            last_excess: 0,
            overhead_kbps: 0,
            hot: 0,
            cool: 0,
            delay: SharedDelay::default(),
            active_players: 0,
            ceiling: target_kbps,
            share: None,
            queue: QueueEstimate::default(),
            join_burst: false,
            quality: quality::Quality::default(),
            host_pressure: Default::default(),
            alerts: notice::Alerts::default(),
        }
    }

    /// One observation per simulation turn. Keep the byte-rate controller
    /// independent so it can still raise or lower its own cadence.
    pub fn record_motion(&mut self, active: usize, delayed: usize) {
        self.active_players = active;
        self.delay.record(active, delayed);
    }

    // Proactive thinning is not evidence of a full link. Keep the rate
    // controller, capacity reservations and warning inputs measurement-based.
    pub fn set_join_burst(&mut self, active: bool) {
        self.join_burst = active;
    }

    pub(crate) fn protect_combat(&mut self, pressure: crate::machine::system::Protection) {
        self.host_pressure = pressure;
    }

    pub fn snapshot(&self) -> EgressSnapshot {
        let mut h = self.health;
        if self.delay.busy && h.target_kbps > 0 {
            h.saturated = true;
            h.coordinate_stride = SHARED_DELAY_STRIDE;
        }
        if self.queue.active() {
            h.coordinate_stride = BURST_STRIDE;
        }
        let measured = h;
        if self.join_burst && h.target_kbps > 0 {
            h.coordinate_stride = BURST_STRIDE;
        }
        // Keep measurements and admission independent of protective throttling.
        // Host TCP counters include other processes. Without supporting game
        // traffic or delayed players, a retry burst only slows background work.
        let mut quality = self.motion_quality();
        let p = self.host_pressure;
        let link = p.burst || (p.retransmit && (self.delay.busy || self.queue.active()
            || (h.target_kbps > 0 && h.payload_kbps >= h.target_kbps.div_ceil(2))));
        if self.active_players > 0 && (p.steal || link) {
            // Steal alone is not a full link. Keep the fresh owner
            // attack fast path available while cutting crowd detail.
            if link { h.coordinate_stride = h.coordinate_stride.max(3); }
            quality = MotionQuality::Economy;
        }
        EgressSnapshot { measured, effective: h, quality }
    }

    pub fn effective_health(&self) -> EgressHealth {
        self.snapshot().effective
    }

    pub fn current_share(&self) -> Option<EgressShare> {
        self.share
    }

    // No control traffic is required for a standalone host. After a
    // controller outage, borrowed headroom expires on the edge clock.
    pub fn set_share(&mut self, share: Option<EgressShare>, now_ms: u64) {
        self.share = share.filter(|s| now_ms.saturating_sub(s.report_ms) <= SHARE_TTL_MS);
        let limit = match (self.share, share) {
            (Some(current), _) => current.target_kbps,
            (None, Some(old)) => old.fair_kbps,
            (None, None) => self.ceiling,
        };
        self.health.target_kbps = self.ceiling.min(limit.max(1));
    }

    /// A cumulative counter makes this independent of heartbeat sampling.
    pub fn sample(&mut self, now_ms: u64, total_bytes: u64) -> Option<BandwidthState> {
        self.queue.observe(now_ms, total_bytes.wrapping_add(self.excess), self.health.target_kbps);
        let elapsed = now_ms.saturating_sub(self.last_ms);
        if elapsed < WINDOW_MS {
            self.adapt(now_ms, false);
            return None;
        }
        let bytes = total_bytes.wrapping_sub(self.last_bytes);
        self.last_ms = now_ms;
        self.delay.finish_window();
        self.last_bytes = total_bytes;
        let excess = self.excess.wrapping_sub(self.last_excess);
        self.last_excess = self.excess;
        self.overhead_kbps = excess.saturating_mul(8) / elapsed;
        let rate = (bytes.saturating_add(excess).saturating_mul(8) / elapsed).min(u64::from(u32::MAX));
        let h = &mut self.health;
        h.payload_kbps = (bytes.saturating_mul(8)/elapsed).min(u64::from(u32::MAX)) as u32;
        let target = u64::from(h.target_kbps);
        if target == 0 {
            self.adapt(now_ms, false);
            return None;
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
        self.adapt(now_ms, true);
        self.alerts.observe(
            self.effective_health(), self.share, self.delay.busy, self.queue.high,
        )
    }
}

// Virtual service time based on bytes submitted, not a measurement of the
// kernel queue. Limit the debt so a single download cannot stall recovery.
#[derive(Default)]
struct QueueEstimate {
    last_ms: u64,
    last_bytes: u64,
    bits: u64,
    hold_until: u64,
    extended: bool,
    high: bool,
}

impl QueueEstimate {
    fn observe(&mut self, now: u64, total: u64, target: u32) {
        let interrupted = self.active();
        let elapsed = now.saturating_sub(self.last_ms);
        let bytes = total.wrapping_sub(self.last_bytes);
        self.last_ms = now;
        self.last_bytes = total;
        // A full sampling interval without a turn provides no information
        // about when its bytes were sent. Leave it to the rate controller.
        if elapsed >= WINDOW_MS || target == 0 {
            self.bits = 0;
            self.high = false;
            return;
        }
        // A scheduler pause can drain the queue without showing that
        // normal traffic fits. Extend the hold once per burst, even when
        // several consecutive turns are delayed.
        if elapsed > BURST_QUEUE_MS && interrupted && !self.extended {
            self.hold_until = self.hold_until.saturating_add(WINDOW_MS);
            self.extended = true;
        }
        let rate = u64::from(target);
        self.bits = self.bits.saturating_sub(elapsed.saturating_mul(rate))
            .saturating_add(bytes.saturating_mul(8)).min(rate * 1000);
        self.high = self.bits > rate.saturating_mul(elapsed.max(BURST_QUEUE_MS));
        if self.high {
            self.hold_until = now.saturating_add(850);
            self.extended = false;
        }
    }

    fn active(&self) -> bool {
        self.last_ms < self.hold_until
    }
}

// Count player observations rather than shards. One slow session, one
// late wake, and a short join burst must not take a whole node out of rotation.
#[derive(Default)]
struct SharedDelay {
    turns: u64,
    active: u64,
    delayed: u64,
    hot: u8,
    cool: u8,
    busy: bool,
}

impl SharedDelay {
    fn record(&mut self, active: usize, delayed: usize) {
        self.turns = self.turns.saturating_add(1);
        self.active = self.active.saturating_add(active as u64);
        self.delayed = self.delayed.saturating_add(delayed.min(active) as u64);
    }

    fn finish_window(&mut self) {
        let enough = self.turns >= 2 && self.active >= self.turns.saturating_mul(8);
        if enough && self.delayed.saturating_mul(2) >= self.active {
            self.cool = 0;
            self.hot = self.hot.saturating_add(1);
            if self.hot >= 2 {
                self.busy = true;
            }
        } else {
            self.hot = 0;
            if self.active == 0 || self.active < self.turns.saturating_mul(8)
                || self.delayed.saturating_mul(4) < self.active
            {
                self.cool = self.cool.saturating_add(1);
                if self.cool >= 6 {
                    self.busy = false;
                }
            } else {
                self.cool = 0;
            }
        }
        self.turns = 0;
        self.active = 0;
        self.delayed = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_feedback_only_slows_optional_traffic_and_never_relaxes_a_stricter_limit() {
        use crate::machine::system::Protection;
        let mut e = EgressController::new(4400);
        e.record_motion(100, 0);
        let original = e.snapshot();
        let retries = Protection { retransmit: true, ..Default::default() };
        e.protect_combat(retries);
        assert_eq!(e.snapshot().effective, original.effective);
        e.health.payload_kbps = 2200;
        assert_eq!(e.snapshot().effective.coordinate_stride, 3);
        assert_eq!(e.snapshot().measured.coordinate_stride, 1);
        assert!(!e.snapshot().effective.saturated);
        e.protect_combat(Protection { steal: true, ..Default::default() });
        assert_eq!(e.snapshot().effective.coordinate_stride, 1);
        assert_eq!(e.snapshot().quality, MotionQuality::Economy);
        e.protect_combat(Protection { burst: true, ..Default::default() });
        assert_eq!(e.snapshot().effective.coordinate_stride, 3);
        e.set_join_burst(true);
        assert_eq!(e.snapshot().effective.coordinate_stride, BURST_STRIDE);
        e.set_join_burst(false);
        e.health.coordinate_stride = 6;
        assert_eq!(e.snapshot().effective.coordinate_stride, 6);
        e.health.coordinate_stride = 1;
        e.quality.mode = MotionQuality::Detail;
        e.protect_combat(Protection { recovering: true, ..Default::default() });
        assert_eq!(e.snapshot().quality, MotionQuality::Detail);
        e.protect_combat(Protection::default());
        assert_eq!(e.snapshot().quality, MotionQuality::Detail);
        assert_eq!(e.snapshot().effective, e.snapshot().measured);
    }

    #[test]
    fn long_turns_do_not_release_a_burst_early_or_latch_it_forever() {
        for (step, deadline) in [(50, 900), (200, 1400)] {
            let mut queue = QueueEstimate::default();
            queue.observe(50, 12_500, 1000);
            assert!(queue.active());
            for now in (50 + step..deadline).step_by(step as usize) {
                queue.observe(now, 12_500, 1000);
                assert!(queue.active());
            }
            queue.observe(deadline, 12_500, 1000);
            assert!(!queue.active());
            queue.observe(deadline + 200, 12_500, 1000);
            assert!(!queue.active());
        }
    }

    #[test]
    fn opponent_slots_follow_shared_capacity_queue_pressure_and_join_protection() {
        let mut c = EgressController::new(4400);
        c.record_motion(100, 0);
        assert!(c.motion_headroom());
        c.set_join_burst(true);
        assert!(!c.motion_headroom());
        c.set_join_burst(false);
        c.health.saturated = true;
        assert!(!c.motion_headroom());
        c.health.saturated = false;
        c.queue.observe(50, 90_000, 4400);
        assert!(!c.motion_headroom());
        c.queue.observe(300, 90_000, 4400);
        assert!(c.motion_headroom());

        c.health.target_kbps = 3000;
        c.health.payload_kbps = 3200;
        assert!(!c.motion_headroom());
        c.health.payload_kbps = 2400;
        assert!(c.motion_headroom());
        c.queue.observe(350, 130_000, 3000);
        assert!(!c.motion_headroom());
        c.queue.observe(550, 130_000, 3000);
        c.health.target_kbps = 1800;
        c.health.payload_kbps = 1000;
        assert!(!c.motion_headroom());
        c.record_motion(50, 0);
        assert!(c.motion_headroom());
        c.delay.busy = true;
        assert!(!c.motion_headroom());
    }

    #[test]
    fn shared_delay_detects_hidden_queues_without_penalizing_one_peer_or_one_wake() {
        let mut c = EgressController::new(4400);
        let mut now = 0;
        let mut window = |active, delayed, turns| {
            for _ in 0..turns {
                c.record_motion(active, delayed);
            }
            now += WINDOW_MS;
            c.sample(now, now * 200); // 1.6 Mbps, well below the advertised ceiling
            c.effective_health()
        };
        for _ in 0..3 {
            assert!(!window(6, 6, 10).saturated);
        }
        for _ in 0..3 {
            assert!(!window(80, 1, 10).saturated);
        }
        assert!(!window(80, 80, 1).saturated);
        assert!(!window(80, 80, 10).saturated);
        assert!(!window(80, 0, 10).saturated);
        assert!(!window(80, 40, 10).saturated);
        let h = window(80, 40, 10);
        assert!(h.saturated);
        assert_eq!((h.payload_kbps, h.coordinate_stride), (1600, 8));
        for _ in 0..8 {
            assert!(window(80, 20, 10).saturated);
        }
        for _ in 0..5 {
            assert!(window(80, 19, 10).saturated);
        }
        let h = window(80, 0, 10);
        assert!(!h.saturated);
        assert_eq!(h.coordinate_stride, 1);
    }

    #[test]
    fn join_bursts_preserve_disabled_feedback_and_do_not_claim_saturation() {
        for target in [0, 880] {
            let mut c = EgressController::new(target);
            c.set_join_burst(true);
            assert_eq!(c.sample(WINDOW_MS, 0), None);
            let h = c.effective_health();
            assert_eq!(h.coordinate_stride, if target == 0 { 1 } else { BURST_STRIDE });
            assert!(!h.saturated);
            c.set_join_burst(false);
            assert_eq!(c.effective_health(), c.health);
        }
    }

    #[test]
    fn shared_delay_uses_player_weight_and_preserves_rate_control() {
        for target in [0, 4400] {
            let mut c = EgressController::new(target);
            for window in 1..=4 {
                for _ in 0..5 {
                    c.record_motion(64, 64);
                    c.record_motion(8, 0);
                }
                c.sample(window * WINDOW_MS, window * 320_000);
            }
            assert_eq!(c.effective_health().saturated, target > 0);
            let rate_stride = c.health.coordinate_stride;
            for window in 5..=10 {
                c.record_motion(0, 0);
                c.sample(window * WINDOW_MS, 4 * 320_000 + (window - 4) * 240_000);
            }
            assert_eq!(c.effective_health(), c.health);
            assert_eq!(c.health.coordinate_stride, rate_stride);
        }
    }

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

#[cfg(all(test, feature = "webtransport"))]
mod mixed;

#[test]
fn many_small_writes_apply_pressure_without_inflating_payload_telemetry() {
    assert_eq!(ws_overhead(1400),92);
    assert_eq!(ws_overhead(1401),158);
    assert_eq!(ws_excess(1200),0);
    assert!(ws_excess(100)>50);
    let mut lan=EgressReplay::new(4400);
    let mut wss=EgressReplay::new(4400);
    // 100 players each receiving twenty sealed 260-byte messages/second.
    for t in 0..=30 {
        let bytes=t*100*260;
        wss.set_excess(t*100*ws_excess(260));
        let control=lan.sample(t*50,bytes);
        let actual=wss.sample(t*50,bytes);
        assert_eq!(control.payload_kbps,actual.payload_kbps);
        if t==30 {
            assert_eq!(actual.payload_kbps,4160);
            assert_eq!(control.coordinate_stride,1);
            assert!(actual.coordinate_stride>1);
        }
    }
    for t in 31..=480 {
        let next=wss.sample(t*50,30*100*260);
        if t==480 {assert_eq!(next.coordinate_stride,1);}
    }
}
