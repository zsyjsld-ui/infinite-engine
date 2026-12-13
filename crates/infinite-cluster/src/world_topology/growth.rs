//! Short-lived occupancy history. Never persist a rate across a restart.
const MIN_INTERVAL_MS: u64 = 250;
const MAX_INTERVAL_MS: u64 = 2_000;

#[derive(Clone, Default)]
pub(crate) struct Growth {
    epoch: u64,
    anchor_ms: u64,
    players: u16,
    last_ms: u64,
    last_players: u16,
    previous_rate: u16,
    sustained_rate: u16,
}

impl Growth {
    pub(super) fn observe(&mut self, epoch: u64, players: u16, now: u64) {
        let elapsed = now.saturating_sub(self.anchor_ms);
        if self.epoch != epoch || now <= self.last_ms || elapsed > MAX_INTERVAL_MS
            || players < self.last_players
        {
            *self = Self {
                epoch, anchor_ms: now, players, last_ms: now, last_players: players,
                ..Self::default()
            };
            return;
        }
        self.last_ms = now;
        self.last_players = players;
        // Coalesce high-frequency observations instead of extrapolating a single tick.
        if elapsed >= MIN_INTERVAL_MS {
            let rate = u64::from(players.saturating_sub(self.players)) * 1_000 / elapsed;
            let rate = rate.min(u64::from(u16::MAX)) as u16;
            self.sustained_rate = rate.min(self.previous_rate);
            self.previous_rate = rate;
            self.anchor_ms = now;
            self.players = players;
        }
    }

    pub(super) fn open_at(&self, epoch: u64, soft: u16, now: u64) -> u16 {
        if self.epoch != epoch || now < self.last_ms || now - self.anchor_ms > MAX_INTERVAL_MS
            || self.sustained_rate < soft.div_ceil(10)
        {
            return soft;
        }
        // Look ahead one second at the slower of two consecutive growth rates.
        soft - self.sustained_rate.min(soft / 4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_intervals_ignore_spikes_and_reset_on_stale_or_replaced_owner() {
        let mut g = Growth::default();
        g.observe(1, 0, 0);
        g.observe(1, 50, 500);
        assert_eq!(g.open_at(1, 80, 500), 80);
        g.observe(1, 54, 600);
        assert_eq!(g.open_at(1, 80, 600), 80);
        g.observe(1, 62, 1_500);
        assert_eq!(g.open_at(1, 80, 1_500), 68);
        assert_eq!(g.open_at(1, 80, 1_499), 80);
        assert_eq!(g.open_at(2, 80, 1_500), 80);
        assert_eq!(g.open_at(1, 80, 3_501), 80);
        for (at, count) in [(1_501, 61), (1_500, 74), (1_500, 62), (4_000, 75), (2_000, 62)] {
            let mut copy = g.clone();
            copy.observe(1, count, at);
            assert_eq!(copy.open_at(1, 80, at), 80);
        }
        g.observe(2, 70, 2_000);
        assert_eq!(g.open_at(2, 80, 2_000), 80);
    }
}
