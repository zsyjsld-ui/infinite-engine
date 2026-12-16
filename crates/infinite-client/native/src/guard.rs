use std::time::{Duration, Instant};

/// Supply foreground game telemetry at least twice a second. RTT refers to
/// game receipts, not to the asset transport. Unknown links fail closed.
#[derive(Default, Clone, Copy)]
pub struct Sample {
    pub foreground: bool,
    pub metered: bool,
    pub connected: bool,
    pub combat: bool,
    pub stalled: bool,
    pub rtt_ms: u32,
    pub jitter_ms: u32,
    pub frame_ms: u32,
    pub queued_bytes: u32,
}

#[derive(Default)]
pub(crate) struct Guard {
    pub join: bool,
    pub share: bool,
    last: Option<Instant>,
    sample: Sample,
    base: u32,
    samples: u8,
    hold: Option<Instant>,
    slow: Option<Instant>,
    strikes: u8,
    start: Option<Instant>,
}

impl Guard {
    pub fn update(&mut self, s: Sample, now: Instant) {
        let healthy_link = s.connected && s.foreground && !s.metered && s.rtt_ms > 0;
        if self
            .last
            .is_none_or(|at| now.duration_since(at) > Duration::from_secs(1))
            || !healthy_link
        {
            self.samples = 0;
        }
        self.last = Some(now);
        self.sample = s;
        if s.combat {
            self.pause(now, 8);
        }
        if !healthy_link {
            return;
        }
        self.base = if self.samples == 0 {
            s.rtt_ms
        } else {
            self.base.min(s.rtt_ms)
        };
        self.samples = self.samples.saturating_add(1);
        if self
            .start
            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(1))
        {
            self.start = Some(now);
            self.strikes = 0;
        }
        if s.frame_ms >= 50 {
            self.strikes = self.strikes.saturating_add(1);
        }
        let rise = s.rtt_ms - self.base;
        if s.stalled
            || s.queued_bytes >= 4096
            || s.rtt_ms >= 180
            || rise >= 45
            || s.jitter_ms >= 35
            || s.frame_ms >= 120
            || self.strikes >= 3
        {
            self.pause(now, 5);
        } else if s.queued_bytes >= 1024
            || s.rtt_ms >= 110
            || rise >= 18
            || s.jitter_ms >= 15
            || s.frame_ms >= 50
        {
            self.slow = self.slow.max(Some(now + Duration::from_secs(4)));
        }
    }
    fn pause(&mut self, now: Instant, secs: u64) {
        let end = now + Duration::from_secs(secs);
        self.hold = self.hold.max(Some(end));
        self.slow = self.slow.max(Some(end + Duration::from_secs(4)));
    }
    pub fn active(&self, now: Instant) -> bool {
        self.join
            && self.sample.connected
            && self.sample.foreground
            && !self.sample.metered
            && self
                .last
                .is_some_and(|t| now.duration_since(t) <= Duration::from_secs(1))
    }
    pub fn rate(&self, now: Instant) -> u32 {
        if !self.active(now) || !self.share || self.samples < 3 || self.hold > Some(now) {
            0
        } else if self.slow > Some(now) {
            1024
        } else {
            2048
        }
    }
}
