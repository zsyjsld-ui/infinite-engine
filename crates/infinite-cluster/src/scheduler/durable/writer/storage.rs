//! A single, reusable I/O thread borrows ownership of the journal for one
//! operation. The dispatcher keeps the actual, mutable routing state. Only
//! priority requests run while the journal is away.
use super::*;
use std::panic::{self, AssertUnwindSafe};

enum Operation {
    Commit(Vec<Change>),
    Maintain,
}

type Outcome = std::result::Result<bool, JournalError>;

struct Job {
    journal: Journal,
    op: Operation,
    submitted: Instant,
}

struct Done {
    journal: Journal,
    outcome: Outcome,
    timing: MapCommitTiming,
    finished: Instant,
}

impl Job {
    fn run(self) -> Done {
        let mut journal = self.journal;
        let start = Instant::now();
        let mut timing = MapCommitTiming {
            handoff: start.duration_since(self.submitted),
            ..Default::default()
        };
        let outcome = match self.op {
            Operation::Commit(changes) => {
                let (result, io) = journal.commit_timed(journal.mark(), &changes);
                timing.io = io;
                result.map(|_| false)
            }
            Operation::Maintain => journal.poll_background_checkpoint().and_then(|finished| {
                if checkpoint_due(&journal) && !journal.background_checkpoint_pending() {
                    journal.start_background_checkpoint()?;
                }
                Ok(finished)
            }),
        };
        let finished = Instant::now();
        timing.journal = finished.duration_since(start);
        Done {
            journal,
            outcome,
            timing,
            finished,
        }
    }
}

pub(super) struct Storage {
    jobs: Option<mpsc::SyncSender<Job>>,
    results: mpsc::Receiver<thread::Result<Done>>,
    wake: mpsc::Receiver<()>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Storage {
    pub fn start() -> std::io::Result<(Self, mpsc::SyncSender<()>)> {
        let (jobs, requests) = mpsc::sync_channel::<Job>(1);
        let (send, results) = mpsc::sync_channel(1);
        // One coalesced notification suffices. Both sources publish their
        // data before waking the dispatcher, which rechecks both queues.
        let (signal, wake) = mpsc::sync_channel(1);
        let notify = signal.clone();
        let worker = thread::Builder::new()
            .name("map-journal".into())
            .spawn(move || {
                while let Ok(job) = requests.recv() {
                    let result = panic::catch_unwind(AssertUnwindSafe(|| job.run()));
                    if send.send(result).is_err() {
                        break;
                    }
                    let _ = notify.try_send(());
                }
            })?;
        Ok((
            Self {
                jobs: Some(jobs),
                results,
                wake,
                worker: Some(worker),
            },
            signal,
        ))
    }

    fn execute(
        &self,
        mut c: DurableCluster,
        op: Operation,
        dispatch: &mut Dispatch,
        client: &MapSubmitter,
    ) -> (DurableCluster, Outcome, MapCommitTiming) {
        let status = c.journal.status();
        self.jobs
            .as_ref()
            .unwrap()
            .send(Job {
                journal: c.journal,
                op,
                submitted: Instant::now(),
            })
            .expect("journal worker exited");
        loop {
            match self.results.try_recv() {
                Ok(result) => {
                    let mut done = result.unwrap_or_else(|cause| panic::resume_unwind(cause));
                    c.journal = done.journal;
                    done.timing.resume = done.finished.elapsed();
                    return (c, done.outcome, done.timing);
                }
                Err(mpsc::TryRecvError::Disconnected) => panic!("journal worker exited"),
                Err(mpsc::TryRecvError::Empty) => {}
            }
            // Check completion after every command, even under a flood.
            if !dispatch.during_io(
                client,
                &mut c.layout,
                &c.pending_maps,
                &c.pending_leases,
                &status,
            ) {
                self.wake.recv().expect("dispatcher wake channel closed");
            }
        }
    }

    pub fn maintain(
        &self,
        c: DurableCluster,
        dispatch: &mut Dispatch,
        client: &MapSubmitter,
    ) -> DurableCluster {
        if c.journal.stopped() {
            client.close();
            return c;
        }
        if !c.journal.background_checkpoint_ready()
            && (c.journal.background_checkpoint_pending() || !c.checkpoint_due())
        {
            return c;
        }
        let (c, outcome, timing) = self.execute(c, Operation::Maintain, dispatch, client);
        {
            let mut state = client.state.lock().unwrap();
            let duration = timing.handoff + timing.journal + timing.resume;
            state.commits.max_maintenance = state.commits.max_maintenance.max(duration);
        }
        client.checkpoint_result(outcome);
        if c.journal.stopped() {
            client.close();
        }
        c
    }

    pub fn commit(
        &self,
        c: DurableCluster,
        changes: Vec<Change>,
        dispatch: &mut Dispatch,
        client: &MapSubmitter,
    ) -> (DurableCluster, Result<()>, MapCommitTiming) {
        let (c, outcome, timing) = self.execute(c, Operation::Commit(changes), dispatch, client);
        (c, outcome.map(|_| ()).map_err(ControlError::from), timing)
    }
}

impl Drop for Storage {
    fn drop(&mut self) {
        self.jobs.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
