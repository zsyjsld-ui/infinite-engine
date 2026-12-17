//! Time from reserving a session inbox slot to visiting that command on
//! the authority. No application, authentication or transport decisions.
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Instant,
};

pub(crate) struct Inbox {
    pub(crate) tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    pub(crate) probe: Arc<Probe>,
}

const WINDOW: usize = 512;

/// Recent command waits, sampled once per busy player inbox. Includes
/// time waiting for a world turn. Excludes simulation and the return path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CombatQueueStats {
    pub samples: usize,
    pub p50_us: u64,
    pub p95_us: u64,
    pub max_us: u64,
    pub last_sample_age_ms: Option<u64>,
}

#[derive(Default)]
pub(crate) struct Window {
    samples: Mutex<VecDeque<(Instant, u64)>>,
}

impl Window {
    fn record(&self, start: Instant) {
        let end = Instant::now();
        let mut samples = self.samples.lock().expect("combat queue samples");
        if samples.len() == WINDOW {
            samples.pop_front();
        }
        samples.push_back((end, end.duration_since(start).as_micros() as u64));
    }

    pub(super) fn snapshot(&self) -> CombatQueueStats {
        let mut samples = self.samples.lock().expect("combat queue samples");
        let now = Instant::now();
        samples.retain(|&(t, _)| now.duration_since(t).as_secs() < 30);
        let Some(&(latest, _)) = samples.back() else {
            return CombatQueueStats::default();
        };
        let mut values: Vec<_> = samples.iter().map(|&(_, us)| us).collect();
        drop(samples);
        values.sort_unstable();
        let n = values.len();
        CombatQueueStats {
            samples: n,
            p50_us: values[n.div_ceil(2) - 1],
            p95_us: values[(95 * n).div_ceil(100) - 1],
            max_us: values[n - 1],
            last_sample_age_ms: Some(latest.elapsed().as_millis() as u64),
        }
    }
}

#[derive(Default)]
struct Pending {
    highest: u64,
    first: Option<(u64, Instant)>,
}

// At most one mark per connection. Replayed packets and a burst from
// one sender must not replace the original timestamp or fill the window.
pub(crate) struct Probe {
    window: Arc<Window>,
    pending: Mutex<Pending>,
}

impl Probe {
    pub(crate) fn new(window: &Arc<Window>) -> Self {
        Self {
            window: Arc::clone(window),
            pending: Mutex::default(),
        }
    }

    pub(super) fn mark(&self, seq: u64) -> bool {
        let mut pending = self.pending.lock().expect("combat queue mark");
        if seq > pending.highest {
            pending.highest = seq;
            if pending.first.is_none() {
                pending.first = Some((seq, Instant::now()));
                return true;
            }
        }
        false
    }

    pub(crate) fn visited(&self, seq: u64) {
        let mut pending = self.pending.lock().expect("combat queue mark");
        if let Some((wanted, start)) = pending.first {
            if seq == wanted {
                pending.first = None;
                drop(pending);
                self.window.record(start);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_commands_and_replaced_sessions_do_not_steal_a_sample() {
        let w = Arc::new(Window::default());
        let first = Probe::new(&w);
        let second = Probe::new(&w);
        first.mark(4);
        first.mark(5);
        second.visited(4);
        first.visited(3);
        assert_eq!(w.snapshot(), CombatQueueStats::default());
        first.visited(4);
        first.visited(5);
        first.mark(4);
        first.visited(4);
        assert_eq!(w.snapshot().samples, 1);
        second.mark(4);
        second.visited(4);
        first.mark(6);
        first.visited(6);
        assert_eq!(w.snapshot().samples, 3);
    }

    #[test]
    fn bounded_nearest_rank_window_expires_old_spikes() {
        let w = Window::default();
        let now = Instant::now();
        for x in 1..=WINDOW {
            w.samples.lock().unwrap().push_back((now, x as u64));
        }
        let stats = w.snapshot();
        assert_eq!(
            (stats.samples, stats.p50_us, stats.p95_us, stats.max_us),
            (512, 256, 487, 512)
        );
        w.record(Instant::now());
        let samples = w.samples.lock().unwrap();
        assert_eq!(samples.len(), WINDOW);
        assert_eq!(samples.front().unwrap().1, 2);
        drop(samples);
        if let Some(old) = now.checked_sub(std::time::Duration::from_secs(31)) {
            for sample in w.samples.lock().unwrap().iter_mut() {
                *sample = (old, 100_000);
            }
            assert_eq!(w.snapshot(), CombatQueueStats::default());
        }
    }
}
