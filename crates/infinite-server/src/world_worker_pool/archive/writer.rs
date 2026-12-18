//! A single bounded FIFO dispatches batches to a small number of I/O workers.
//! An archive lends the worker its exclusive journal until it takes the receipt.
use super::{Batch, Receipt};
use std::sync::{Arc, Mutex, OnceLock, atomic::{AtomicUsize, Ordering}, mpsc};
use std::time::Instant;

const READY_BATCHES: usize = 64;

#[derive(Clone)]
pub(super) struct Writers {
    tx: mpsc::SyncSender<Batch>,
    queued: Arc<AtomicUsize>,
    capacity: usize,
    pub threads: usize,
}

impl Writers {
    pub fn shared() -> Result<Self, String> {
        static POOL: OnceLock<Result<Writers, String>> = OnceLock::new();
        POOL.get_or_init(|| {
            let cpus = std::thread::available_parallelism().map_or(1, usize::from);
            Self::start(cpus.div_ceil(2).clamp(2, 4), READY_BATCHES, Batch::save)
        }).clone()
    }

    pub fn start(threads: usize, capacity: usize, save: impl Fn(Batch) + Send + Sync + 'static)
        -> Result<Self, String> {
        let (tx, rx) = mpsc::sync_channel(capacity);
        let rx = Arc::new(Mutex::new(rx));
        let queued = Arc::new(AtomicUsize::new(0));
        let save = Arc::new(save);
        for i in 0..threads {
            let rx = Arc::clone(&rx);
            let save = Arc::clone(&save);
            let queued = Arc::clone(&queued);
            std::thread::Builder::new().name(format!("offline-archive-{i}")).spawn(move || {
                loop {
                    // Release the receiver lock *before* saving. A blocked sync
                    // or checkpoint cannot hold the queue or another disk.
                    let next = rx.lock().expect("archive receiver").recv();
                    let Ok(batch) = next else { break };
                    queued.fetch_sub(1, Ordering::Relaxed);
                    save(batch);
                }
            }).map_err(|e| e.to_string())?;
        }
        Ok(Self { tx, threads, queued, capacity })
    }

    // Advisory only. Avoid extracting and reinserting a batch every tick
    // during prolonged saturation. The channel still enforces the hard cap.
    pub fn full(&self) -> bool {
        self.queued.load(Ordering::Relaxed) >= self.capacity
    }

    pub fn submit(&self, batch: Batch, wait: bool) -> Result<(), mpsc::TrySendError<Batch>> {
        self.queued.fetch_add(1, Ordering::Relaxed);
        let sent = if wait {
            self.tx.send(batch).map_err(|e| mpsc::TrySendError::Disconnected(e.0))
        } else {
            self.tx.try_send(batch)
        };
        if sent.is_err() { self.queued.fetch_sub(1, Ordering::Relaxed); }
        sent
    }
}

impl Batch {
    pub(super) fn save(self) {
        // Limit extensions to 128 KiB so a map with large images does
        // not monopolize the shared workers while the disk is congested.
        self.save_with_limit(128 * 1024);
    }

    pub(super) fn save_with_limit(self, limit: usize) {
        let Batch { mut disk, jobs, reply } = self;
        let started = Instant::now();
        let wait = started.saturating_duration_since(jobs[0].queued_at);
        let result = disk.save_prefix(&jobs, limit);
        let elapsed = started.elapsed();
        let _ = reply.send(Receipt { disk, jobs, result, wait, elapsed });
    }
}
