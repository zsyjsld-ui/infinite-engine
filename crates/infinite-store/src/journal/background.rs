//! Single-flight checkpoint maintenance for an application-owned journal loop.
//! Only publication runs on the journal owner. Capture is a snapshot of Arc
//! references. Neither worker can advance the journal or prune later commits.
use super::{Journal, JournalError, PreparedCheckpoint};
use std::thread::{self, JoinHandle};

type Task<T> = JoinHandle<Result<T, JournalError>>;

enum Phase {
    Prepare(Task<PreparedCheckpoint>),
    Prune(Task<()>),
}

#[derive(Default)]
pub(super) struct Pending(Option<Phase>);

impl Drop for Pending {
    fn drop(&mut self) {
        // Don't leave the directory lock with a detached worker. Unpublished
        // prepared checkpoints remove their temporary file when dropped.
        match self.0.take() {
            Some(Phase::Prepare(job)) => {
                let _ = job.join();
            }
            Some(Phase::Prune(job)) => {
                let _ = job.join();
            }
            None => {}
        }
    }
}

fn join<T>(job: Task<T>) -> Result<T, JournalError> {
    job.join().map_err(|_| JournalError::Stopped)?
}

impl Journal {
    /// Start encoding a checkpoint of the current committed prefix. Returns
    /// false if one is already running or there is nothing to checkpoint.
    /// Poll on this owner or drain before transferring to a journal service.
    pub fn start_background_checkpoint(&mut self) -> Result<bool, JournalError> {
        if self.stopped() {
            return Err(JournalError::Stopped);
        }
        if self.background_checkpoint_pending() {
            return Ok(false);
        }
        let Some(job) = self.begin_checkpoint()? else {
            return Ok(false);
        };
        let worker = thread::Builder::new()
            .name("journal-prepare".into())
            .spawn(move || job.prepare())
            .map_err(|error| {
                self.fail_stop();
                JournalError::Io(error)
            })?;
        self.background.0 = Some(Phase::Prepare(worker));
        Ok(true)
    }

    pub fn background_checkpoint_pending(&self) -> bool {
        self.background.0.is_some()
    }

    /// A poll can advance without waiting for a background worker.
    /// Publishing the result may still require a blocking directory sync.
    pub fn background_checkpoint_ready(&self) -> bool {
        match &self.background.0 {
            Some(Phase::Prepare(job)) => job.is_finished(),
            Some(Phase::Prune(job)) => job.is_finished(),
            None => false,
        }
    }

    /// Never wait on encoding, file sync or pruning. The serialized rename
    /// and directory sync may block. True means the entire task completed.
    /// A failed worker or publication stops this journal for recovery.
    pub fn poll_background_checkpoint(&mut self) -> Result<bool, JournalError> {
        self.advance_background_checkpoint(false)
    }

    /// Wait for maintenance, including any final prefix pruning.
    pub fn drain_background_checkpoint(&mut self) -> Result<(), JournalError> {
        while self.background_checkpoint_pending() {
            self.advance_background_checkpoint(true)?;
        }
        Ok(())
    }

    fn advance_background_checkpoint(&mut self, wait: bool) -> Result<bool, JournalError> {
        if !self.background_checkpoint_pending() || (!wait && !self.background_checkpoint_ready()) {
            return Ok(false);
        }
        let result = match self.background.0.take().unwrap() {
            Phase::Prepare(job) => join(job)
                .and_then(|prepared| self.finish_checkpoint_publish(prepared))
                .and_then(|prune| {
                    let worker = thread::Builder::new()
                        .name("journal-prune".into())
                        .spawn(move || prune.run())?;
                    self.background.0 = Some(Phase::Prune(worker));
                    Ok(false)
                }),
            Phase::Prune(job) => join(job).map(|()| true),
        };
        if result.is_err() {
            self.fail_stop();
        }
        result
    }
}
