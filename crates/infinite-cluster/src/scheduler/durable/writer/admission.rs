//! The lock still decides admission and FIFO order. Relaxed hints only
//! choose how much work to do before taking it. A stale hint is harmless.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

#[derive(Clone, Copy, Debug, Default)]
pub struct AdmissionStats {
    /// Accepted multi-map groups prepared after checking queue credits.
    pub direct: u64,
    /// Accepted multi-map groups prepared outside the shared lock.
    pub prepacked: u64,
    /// Non-idle intervals in which a multi-map submission saw Busy.
    pub contended: u64,
    /// Recommended path for the next multi-map group.
    pub prepack: bool,
}

#[derive(Default)]
pub(super) struct Hints {
    prepack: AtomicBool,
    busy: AtomicBool,
}

impl Hints {
    pub fn busy(&self) {
        self.busy.store(true, Relaxed);
    }

    pub fn prepack(&self) -> bool {
        // Retry cheaply after a collision. A successful group clears the flag.
        self.prepack.load(Relaxed) && !self.busy.load(Relaxed)
    }
}

#[derive(Default)]
pub(super) struct Admission {
    last: Option<Instant>,
    streak: u8,
    stats: AdmissionStats,
}

impl Admission {
    pub fn accepted(&mut self, now: Instant, packed: bool, hints: &Hints) {
        let busy = hints.busy.swap(false, Relaxed);
        let interval = self.last.replace(now).map(|last| now.duration_since(last));
        let s = &mut self.stats;
        let counter = if packed {
            &mut s.prepacked
        } else {
            &mut s.direct
        };
        *counter = counter.saturating_add(1);
        let Some(gap) = interval.filter(|gap| *gap < Duration::from_secs(1)) else {
            self.streak = 0;
            s.prepack = false;
            hints.prepack.store(false, Relaxed);
            return;
        };
        if busy {
            s.contended = s.contended.saturating_add(1);
        }
        // Enter quickly under repeated pressure. Require a longer, quieter
        // interval to leave, so a single pause cannot cause oscillation.
        let change = if s.prepack {
            !busy && gap >= Duration::from_millis(8)
        } else {
            busy || gap <= Duration::from_millis(4)
        };
        self.streak = if change { self.streak + 1 } else { 0 };
        let threshold = if s.prepack { 8 } else { 3 };
        if self.streak == threshold {
            self.streak = 0;
            s.prepack = !s.prepack;
            hints.prepack.store(s.prepack, Relaxed);
        }
    }
}

// Small queues keep their storage across frames. Retain logarithmic lookup
// for deployments with thousands of in-flight map channels.
pub(super) enum Active {
    Small(Vec<ChannelKey>),
    Large(BTreeSet<ChannelKey>),
}

impl Active {
    pub fn new(limit: usize) -> Self {
        if limit <= 64 {
            Self::Small(Vec::with_capacity(limit))
        } else {
            Self::Large(BTreeSet::new())
        }
    }

    pub fn contains(&self, key: &ChannelKey) -> bool {
        match self {
            Self::Small(keys) => keys.contains(key),
            Self::Large(keys) => keys.contains(key),
        }
    }

    pub fn insert_all(&mut self, writes: &[MapWrite]) {
        let added = writes.iter().map(|w| w.owner.key);
        match self {
            Self::Small(keys) => keys.extend(added),
            Self::Large(keys) => keys.extend(added),
        }
    }

    pub fn remove(&mut self, key: &ChannelKey) {
        match self {
            Self::Small(keys) => {
                let i = keys.iter().position(|k| k == key).expect("in-flight map");
                keys.swap_remove(i);
            }
            Self::Large(keys) => {
                let removed = keys.remove(key);
                debug_assert!(removed);
            }
        }
    }
}

impl MapSubmitter {
    /// Cumulative counts for groups with at least two maps.
    pub fn admission_stats(&self) -> AdmissionStats {
        self.state.lock().unwrap().admission.stats
    }
}
