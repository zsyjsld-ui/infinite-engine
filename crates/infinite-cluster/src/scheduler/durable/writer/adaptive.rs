//! Local wall time includes descheduling. No host counters or remote load
//! reports are needed. Only complete, successful transactions train the policy.
use super::*;

#[derive(Debug, Clone, Copy)]
pub struct BatchStats {
    pub adaptive: bool,
    /// Limit for the next dispatch, before transaction size checks.
    pub target: usize,
    pub last_committed: usize,
    /// Smoothed preparation time per image and sync time per transaction.
    pub prepare_per_map: Duration,
    pub commit_per_transaction: Duration,
    pub reductions: u64,
    pub increases: u64,
    pub cache_hits: u64,
}

pub(super) struct Tuning {
    pub stats: BatchStats,
    limit: usize,
    last: Option<Instant>,
    slow: u8,
    fast: u8,
}

impl Tuning {
    pub fn new(limit: usize, adaptive: bool) -> Self {
        Self {
            limit,
            last: None,
            slow: 0,
            fast: 0,
            stats: BatchStats {
                adaptive,
                target: limit,
                last_committed: 0,
                prepare_per_map: Duration::ZERO,
                commit_per_transaction: Duration::ZERO,
                reductions: 0,
                increases: 0,
                cache_hits: 0,
            },
        }
    }

    pub fn begin(&mut self, now: Instant) -> usize {
        if self
            .last
            .is_some_and(|last| now.duration_since(last) >= Duration::from_secs(1))
        {
            self.last = None;
            self.slow = 0;
            self.fast = 0;
            self.stats.target = self.limit;
        }
        self.stats.target
    }

    pub fn record(
        &mut self,
        count: usize,
        prep: Duration,
        commit: Duration,
        backlog: bool,
        now: Instant,
    ) {
        let fresh = self.last.replace(now).is_none();
        let smooth = |prev: Duration, sample: Duration| {
            if fresh {
                sample
            } else {
                prev - prev / 4 + sample / 4
            }
        };
        let cost = prep / count as u32;
        let s = &mut self.stats;
        s.last_committed = count;
        s.prepare_per_map = smooth(s.prepare_per_map, cost);
        s.commit_per_transaction = smooth(s.commit_per_transaction, commit);
        if !s.adaptive || self.limit == 1 {
            return;
        }

        // Halving adds a sync for the same amount of work. Require at
        // least four syncs' worth of preparation before paying that cost.
        // A short transaction (idle or frame split) is not a full group.
        let budget = |sync: Duration| sync.saturating_mul(4).max(Duration::from_millis(4));
        let threshold = budget(s.commit_per_transaction);
        let next = (2 * s.target).min(self.limit);
        let slow = count == s.target
            && prep > threshold
            && s.prepare_per_map.saturating_mul(s.target as u32) > threshold;
        let fast = backlog
            && count == s.target
            && next > s.target
            && cost.max(s.prepare_per_map).saturating_mul(next as u32)
                <= (threshold.min(budget(commit)) / 4) * 3;
        self.slow = if slow && s.target > 1 {
            self.slow + 1
        } else {
            0
        };
        if fast {
            self.fast += 1;
        } else if backlog || slow {
            self.fast = 0;
        }
        if self.slow >= 2 {
            s.target = s.target.div_ceil(2);
            s.reductions = s.reductions.saturating_add(1);
            self.slow = 0;
        } else if self.fast >= 2 {
            s.target = next;
            s.increases = s.increases.saturating_add(1);
            self.fast = 0;
        }
    }
}

const WINDOW: usize = 256;

#[derive(Clone, Copy, Debug, Default)]
pub struct Latency {
    pub samples: usize,
    pub p50: Duration,
    pub p95: Duration,
    pub p99: Duration,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct WriterLatency {
    /// Admission until preparation begins.
    pub queue: Latency,
    /// Admission until the worker resolves a write, including errors and retries.
    pub completion: Latency,
    /// Admission until priority dispatch, heartbeats and routes combined.
    pub priority: Latency,
}

#[derive(Clone)]
pub(super) struct Recent {
    values: [u64; WINDOW],
    len: usize,
    next: usize,
}

impl Default for Recent {
    fn default() -> Self {
        Self {
            values: [0; WINDOW],
            len: 0,
            next: 0,
        }
    }
}

impl Recent {
    pub fn push(&mut self, elapsed: Duration) {
        self.values[self.next] = elapsed.as_micros().min(u64::MAX as u128) as u64;
        self.next = (self.next + 1) % WINDOW;
        self.len = (self.len + 1).min(WINDOW);
    }

    pub(super) fn percentiles(mut self) -> Latency {
        if self.len == 0 {
            return Latency::default();
        }
        let values = &mut self.values[..self.len];
        values.sort_unstable();
        let at = |p: usize| Duration::from_micros(values[(self.len * p).div_ceil(100) - 1]);
        Latency {
            samples: self.len,
            p50: at(50),
            p95: at(95),
            p99: at(99),
        }
    }
}

#[derive(Default, Clone)]
pub(super) struct Windows {
    pub queue: Recent,
    pub completion: Recent,
    pub priority: Recent,
}

impl MapSubmitter {
    /// Snapshot at the last transaction. Idle reset is visible after the next commit.
    pub fn batch_stats(&self) -> BatchStats {
        self.state.lock().unwrap().batch
    }

    /// Last 256 observations per stream, in whole microseconds. Sort outside
    /// the admission lock. Sample from a monitoring thread, not every tick.
    pub fn latency(&self) -> WriterLatency {
        let state = self.state.lock().unwrap();
        let Windows {
            queue,
            completion,
            priority,
        } = state.latencies.clone();
        drop(state);
        WriterLatency {
            queue: queue.percentiles(),
            completion: completion.percentiles(),
            priority: priority.percentiles(),
        }
    }
}
