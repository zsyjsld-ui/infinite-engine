//! Per-transaction wall times. Filesystem calls are a subset of journal time.
//! Handoff and resume include scheduling and any intervening dispatcher work.
use super::*;

#[derive(Debug, Clone, Copy, Default)]
pub struct MapCommitTiming {
    /// Maps submitted to this physical transaction.
    pub maps: usize,
    pub confirmed: bool,
    /// Sum of map preparation times, including candidates later fenced out.
    pub prepare: Duration,
    /// Submission to the journal thread until that thread starts the job.
    pub handoff: Duration,
    /// Entire journal operation, including encoding, sync and publication.
    pub journal: Duration,
    pub io: infinite_store::CommitTiming,
    /// Job completion until the dispatcher receives the result.
    pub resume: Duration,
    /// Oldest submitted map's age when the dispatcher updates its counters.
    pub oldest: Duration,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct MapCommitStats {
    pub attempts: u64,
    pub last: Option<MapCommitTiming>,
    /// Longest map wait, retaining the stages of that same transaction.
    pub slowest: Option<MapCommitTiming>,
    /// Longest round trip for a checkpoint maintenance job on the journal thread.
    pub max_maintenance: Duration,
}

impl MapCommitStats {
    pub(super) fn record(&mut self, sample: MapCommitTiming) {
        self.attempts = self.attempts.saturating_add(1);
        self.last = Some(sample);
        if self.slowest.is_none_or(|s| sample.oldest > s.oldest) {
            self.slowest = Some(sample);
        }
    }
}

impl MapSubmitter {
    /// Snapshot on the monitoring thread. Counts physical map transactions,
    /// including returned errors. Retries without a write have no transaction.
    pub fn commit_stats(&self) -> MapCommitStats {
        self.state.lock().unwrap().commits
    }
}
