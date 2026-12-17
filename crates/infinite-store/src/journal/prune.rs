//! After publication the mutable journal and the cleanup worker own disjoint
//! ranges. The worker keeps the directory lease until the final sync.
use super::*;
use std::sync::mpsc::Receiver;
use std::time::Instant;

pub(crate) struct CheckpointPruneJob {
    pub(super) directory: PathBuf,
    pub(super) lock: Arc<WriterLock>,
    pub(super) checkpoint_sequence: u64,
    pub(super) previous: u64,
    pub(super) covered: Vec<u64>,
}

// One budget for all voters and role indexes in the process. At normal
// turnover a group of four 512-file prefixes takes about 66 seconds.
// Only background workers reserve slots. A forced drain bypasses the timer.
const INTERVAL: Duration = Duration::from_millis(32);
static NEXT: Mutex<Option<Instant>> = Mutex::new(None);

fn reserve(next: &mut Option<Instant>, now: Instant) -> Duration {
    let slot = next.unwrap_or(now).max(now);
    *next = Some(slot + INTERVAL);
    slot.duration_since(now)
}

fn next_slot() -> Duration {
    let mut next = NEXT.lock().unwrap_or_else(|err| err.into_inner());
    reserve(&mut next, Instant::now())
}

impl CheckpointPruneJob {
    pub(crate) fn run(self) -> Result<(), JournalError> {
        self.remove_prefix(|| {})
    }

    pub(super) fn run_paced(self, wake: Receiver<()>) -> Result<(), JournalError> {
        let mut draining = false;
        self.remove_prefix(|| {
            if !draining {
                draining = matches!(
                    wake.recv_timeout(next_slot()),
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
                );
            }
        })
    }

    fn remove_prefix(self, mut before_file: impl FnMut()) -> Result<(), JournalError> {
        let seq = self.checkpoint_sequence;
        let result = (|| {
            point(&self.lock, FileKind::Checkpoint, seq, IoStage::BeforePrune)?;
            let previous = std::iter::once((self.previous, FileKind::Checkpoint));
            let logs = self.covered.iter().map(|&id| (id, FileKind::Transaction));
            for (id, kind) in previous.chain(logs) {
                before_file();
                fs::remove_file(self.directory.join(file_name(id, kind)))?;
                point(&self.lock, FileKind::Checkpoint, seq, IoStage::AfterPrune)?;
            }
            sync_directory(&self.directory)?;
            Ok(())
        })();
        if result.is_err() {
            self.lock.stopped.store(true, Ordering::Release);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simultaneous_prefixes_share_slots_and_idle_time_cannot_bank_a_burst() {
        let now = Instant::now();
        let mut next = None;
        for n in 0..4 {
            assert_eq!(reserve(&mut next, now), INTERVAL * n);
        }
        let later = now + Duration::from_secs(10);
        assert_eq!(reserve(&mut next, later), Duration::ZERO);
        assert_eq!(reserve(&mut next, later), INTERVAL);
    }
}
