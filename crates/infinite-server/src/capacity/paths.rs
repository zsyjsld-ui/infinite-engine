//! Passive per-session QUIC sampling. Read transport counters at most once
//! per second, on existing authenticated traffic. No timer or probe per peer.

#[derive(Default, Clone, Copy)]
pub(super) struct Paths {
    pub count: u32,
    pub impaired: u32,
    sent: u64,
    lost: u64,
    rtt_ms: u64,
}

impl Paths {
    pub fn summary(&self) -> Option<super::QuicSummary> {
        if self.count == 0 {
            return None;
        }
        Some(super::QuicSummary {
            samples: self.count,
            impaired: self.impaired,
            loss_bps: super::ratio(self.lost, self.sent).min(10_000),
            mean_rtt_ms: (self.rtt_ms / u64::from(self.count)) as u32,
        })
    }

    pub fn merge(&mut self, other: Self) {
        self.count = self.count.saturating_add(other.count);
        self.impaired = self.impaired.saturating_add(other.impaired);
        self.sent = self.sent.saturating_add(other.sent);
        self.lost = self.lost.saturating_add(other.lost);
        self.rtt_ms = self.rtt_ms.saturating_add(other.rtt_ms);
    }
}

#[cfg(any(feature = "webtransport", test))]
#[derive(Default)]
pub(crate) struct PathSampler {
    previous: Option<(u64, u64, u64)>,
}

#[cfg(any(feature = "webtransport", test))]
impl PathSampler {
    pub fn due(&self, now: u64) -> bool {
        self.previous.is_none_or(|(last, _, _)| now.saturating_sub(last) >= 1000)
    }

    pub(super) fn sample(&mut self, now: u64, sent: u64, lost: u64, rtt_ms: u32) -> Option<Paths> {
        if !self.due(now) {
            return None;
        }
        let (last, old_sent, old_lost) = self.previous.replace((now, sent, lost))?;
        let sent = sent.checked_sub(old_sent)?;
        // Loss is declared asynchronously and can belong to the prior window.
        let lost = lost.checked_sub(old_lost)?.min(sent);
        if now - last > 2500 || sent < 4 {
            return None;
        }
        let impaired = rtt_ms >= 250 || (sent >= 10 && lost >= 2 && lost.saturating_mul(20) >= sent);
        Some(Paths { count: 1, impaired: u32::from(impaired), sent, lost, rtt_ms: rtt_ms.into() })
    }
}
