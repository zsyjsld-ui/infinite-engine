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

/// One budget per client, including simultaneous requests from different peers.
/// Start below the peak and allow time for game receipts to show queue growth.
#[derive(Default)]
pub(crate) struct Pacer {
    next: Option<Instant>,
    start: Option<Instant>,
}

impl Pacer {
    pub fn reserve(&mut self, now: Instant, bytes: usize, limit: u32, sliced: bool) -> Instant {
        if self
            .next
            .is_none_or(|due| now.saturating_duration_since(due) > Duration::from_millis(500))
        {
            self.start = Some(now);
        }
        let elapsed = now.saturating_duration_since(self.start.unwrap_or(now));
        // Leave space for the first 500 ms game receipt before ramping.
        let probe = match elapsed.as_millis() {
            0..=499 => 512,
            500..=799 => 768,
            ms => 1024 + 256 * ((ms - 800) / 250).min(4) as u32,
        };
        // Legacy peers enforce their original whole-block deadline.
        let rate = if sliced { limit.min(probe) } else { limit };
        let interval = Duration::from_micros(bytes as u64 * 8000 / u64::from(rate));
        // Carry a small timer overrun, never catch up by sending a burst.
        let earliest = now + interval.mul_f32(0.65);
        let due = (self.next.unwrap_or(now) + interval).max(earliest);
        self.next = Some(due);
        due
    }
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
    cap: Option<u32>,
    last_sent: Option<Instant>,
    last_cut: Option<Instant>,
    healthy_since: Option<Instant>,
    rising_since: Option<Instant>,
}

impl Guard {
    pub fn sent(&mut self, now: Instant) {
        self.last_sent = Some(now);
    }

    pub fn cap(&self) -> u32 {
        self.cap.unwrap_or(2048)
    }

    fn adapt(&mut self, now: Instant, pressure: bool) {
        let second = Duration::from_secs(1);
        if pressure || self.hold > Some(now) || self.sample.combat {
            self.healthy_since = None;
            if pressure
                && !self.sample.combat
                && self.hold <= Some(now)
                && self.last_sent > self.last_cut
                && self
                    .last_sent
                    .is_some_and(|s| now.saturating_duration_since(s) <= second)
                && self
                    .last_cut
                    .is_none_or(|s| now.saturating_duration_since(s) >= second)
            {
                self.cap = Some((self.cap() / 2).max(512));
                self.last_cut = Some(now);
            }
        } else if self.cap() < 2048 {
            let since = *self.healthy_since.get_or_insert(now);
            if now.duration_since(since) >= Duration::from_secs(15) {
                self.cap = Some((self.cap() + 256).min(2048));
                self.healthy_since = Some(now);
            }
        }
    }

    pub fn update(&mut self, s: Sample, now: Instant) {
        let healthy_link = s.connected && s.foreground && !s.metered && s.rtt_ms > 0;
        if self
            .last
            .is_none_or(|at| now.duration_since(at) > Duration::from_secs(1))
            || !healthy_link
        {
            self.samples = 0;
            self.rising_since = None;
            self.last_sent = None;
            self.healthy_since = None;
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
        // Host callbacks may repeat a receipt every frame. Require a
        // sustained rise while uploading, not a count of callbacks.
        let rising = !s.combat
            && rise >= 18
            && self
                .last_sent
                .is_some_and(|at| now.saturating_duration_since(at) <= Duration::from_secs(1));
        let growing = if rising {
            let since = *self.rising_since.get_or_insert(now);
            now.duration_since(since) >= Duration::from_millis(500)
        } else {
            self.rising_since = None;
            false
        };
        let stop = growing
            || s.stalled
            || s.queued_bytes >= 4096
            || s.rtt_ms >= 180
            || rise >= 45
            || s.jitter_ms >= 35
            || s.frame_ms >= 120
            || self.strikes >= 3;
        let slow = s.queued_bytes >= 1024
            || s.rtt_ms >= 110
            || rise >= 12
            || s.jitter_ms >= 15
            || s.frame_ms >= 50;
        self.adapt(now, slow || (stop && !s.stalled));
        if stop {
            self.pause(now, 5);
        } else if slow {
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
        let late = self.last.is_some_and(|at| {
            self.last_sent >= Some(at) && now.duration_since(at) >= Duration::from_millis(650)
        });
        if late || !self.active(now) || !self.share || self.samples < 3 || self.hold > Some(now) {
            0
        } else if self.slow > Some(now) {
            self.cap().min(1024)
        } else {
            self.cap()
        }
    }
}
