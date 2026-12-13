//! Fixed-size, read-only samples. The game thread never walks AOI lists again.
use super::MIN_PLAYERS;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShardSample {
    pub shard_id: u64,
    pub players: usize,
    /// Wall time for this step, including any waits in application callbacks.
    pub work_us: u64,
    /// Completion-to-completion time. Zero after sleep, failure or an empty step.
    pub gap_us: u64,
    /// Sum across recipients, including the recipient when present in its view.
    pub visible_entities: usize,
    /// Newly queued deliveries, not the number of distinct events.
    pub combat_deliveries: usize,
}

impl ShardSample {
    fn dense(self, players: u32) -> bool {
        let n = self.players;
        n >= MIN_PLAYERS as usize && n >= players.div_ceil(2) as usize
            && self.visible_entities / n >= n.div_ceil(2)
            && self.combat_deliveries >= n
    }
}

/// Peaks can refer to different shards and different steps. A large gap
/// can be caused by *another* shard holding up the whole pool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShardPeaks {
    pub slowest: Option<ShardSample>,
    pub longest_gap: Option<ShardSample>,
    pub busiest_combat: Option<ShardSample>,
}

impl ShardPeaks {
    pub(crate) fn record(&mut self, s: ShardSample) {
        if self.slowest.is_none_or(|p| s.work_us >= p.work_us) {
            self.slowest = Some(s);
        }
        if s.gap_us > 0 && self.longest_gap.is_none_or(|p| s.gap_us >= p.gap_us) {
            self.longest_gap = Some(s);
        }
        if s.combat_deliveries > 0 && self.busiest_combat.is_none_or(|p|
            (s.combat_deliveries, s.visible_entities) >= (p.combat_deliveries, p.visible_entities))
        {
            self.busiest_combat = Some(s);
        }
    }

    pub(crate) fn merge(&mut self, other: Self) {
        for s in [other.slowest, other.longest_gap, other.busiest_combat].into_iter().flatten() {
            self.record(s);
        }
    }

    pub(super) fn dense(self, players: u32) -> bool {
        self.busiest_combat.is_some_and(|s| s.dense(players))
    }
}

/// Per-turn deltas are accumulated over the same five windows as capacity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CapacityDiagnostics {
    /// The latest storage window, including the host's current admission phase.
    pub storage: super::StorageHealth,
    pub missed_deadlines: u64,
    pub recovered_steps: u64,
    pub max_turn_gap_ms: u64,
    /// Peak for a single stalled scheduling group. Uses the smaller population
    /// either side of a gap, or the last active count while still blocked.
    pub affected_players: usize,
    pub stalled_windows: u8,
    pub dense_combat_windows: u8,
    pub shards: ShardPeaks,
}

impl CapacityDiagnostics {
    pub fn recurring_stalls(self) -> bool { self.stalled_windows >= 2 }

    pub fn dense_combat(self) -> bool { self.dense_combat_windows > super::WINDOWS as u8 / 2 }

    pub(super) fn merge(&mut self, w: Self) {
        self.missed_deadlines = self.missed_deadlines.saturating_add(w.missed_deadlines);
        self.recovered_steps = self.recovered_steps.saturating_add(w.recovered_steps);
        self.max_turn_gap_ms = self.max_turn_gap_ms.max(w.max_turn_gap_ms);
        self.affected_players = self.affected_players.max(w.affected_players);
        self.stalled_windows += w.stalled_windows;
        self.dense_combat_windows += w.dense_combat_windows;
        self.shards.merge(w.shards);
    }
}
