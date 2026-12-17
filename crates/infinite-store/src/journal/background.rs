//! Single-flight checkpoint maintenance for an application-owned journal loop.
//! Only publication runs on the journal owner. Capture is a snapshot of Arc
//! references. Neither worker can advance the journal or prune later commits.
use super::{Journal, JournalError, PreparedCheckpoint};
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};

type Task<T> = JoinHandle<Result<T, JournalError>>;

enum Phase {
    Prepare(Task<PreparedCheckpoint>),
    // Disconnect the pacing channel before joining. A close, transfer or
    // forced rollover must wait for the IO, never for the idle timers.
    Prune(Task<()>, Option<Sender<()>>),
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
            Some(Phase::Prune(job, pace)) => {
                drop(pace);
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
    /// Publish the current checkpoint synchronously, then spread deletion of
    /// its obsolete files across future IO slots. The next checkpoint, replica
    /// install and close all join the previous job before reusing the prefix.
    /// Commits still perform their normal file and directory synchronization.
    pub fn checkpoint_with_paced_prune(&mut self) -> Result<(), JournalError> {
        self.drain_background_checkpoint()?;
        let Some(job) = self.begin_checkpoint()? else {
            return Ok(());
        };
        let prune = self.finish_checkpoint_publish(job.prepare()?)?;
        let (pace, wake) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("journal-prune".into())
            .spawn(move || prune.run_paced(wake))
            .map_err(|error| {
                self.fail_stop();
                JournalError::Io(error)
            })?;
        self.background.0 = Some(Phase::Prune(worker, Some(pace)));
        Ok(())
    }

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
            Some(Phase::Prune(job, _)) => job.is_finished(),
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
                    self.background.0 = Some(Phase::Prune(worker, None));
                    Ok(false)
                }),
            Phase::Prune(job, pace) => {
                drop(pace);
                join(job).map(|()| true)
            }
        };
        if result.is_err() {
            self.fail_stop();
        }
        result
    }
}
