//! Bounded, single-writer handoff from simulation threads to a durable cluster.
//! Map producers never acquire a journal lock or wait for the storage worker.
//! Accepted work is volatile until its ticket reports a successful commit.
use super::*;
use infinite_store::{Limits, TRANSACTION_ENVELOPE_BYTES, encoded_transaction_bytes};
use std::{
    sync::{Mutex, TryLockError, mpsc},
    thread,
    time::Instant,
};

mod adaptive;
mod images;
mod priority;
mod storage;
pub use adaptive::{BatchStats, Latency, WriterLatency};
use adaptive::{Tuning, Windows};
use images::Images;
pub use priority::ControlStats;
use priority::{Dispatch, FAST_LIMIT, Fast};
use storage::Storage;
#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug)]
pub struct MapWriterOptions {
    /// Maximum number of distinct channels queued or being persisted.
    pub max_pending: usize,
    /// Combined size of snapshot bytes and encoded events, including active writes.
    pub max_pending_bytes: usize,
    /// Maximum requests collected without waiting for another request.
    pub max_batch: usize,
}

impl Default for MapWriterOptions {
    fn default() -> Self {
        Self {
            max_pending: 64,
            max_pending_bytes: 8 * 1024 * 1024,
            max_batch: 16,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MapWriterStats {
    pub pending: usize,
    pub pending_bytes: usize,
    pub peak_pending: usize,
    pub peak_bytes: usize,
    pub full: u64,
    pub committed: u64,
    pub retries: u64,
    pub failed: u64,
    pub transactions: u64,
    pub max_queue_delay: Duration,
    pub max_commit_time: Duration,
}

/// Immutable request. Keep the original until the ticket is resolved.
#[derive(Clone)]
pub struct MapWrite {
    owner: Authority,
    kind: Kind,
    bytes: Arc<[u8]>,
}

#[derive(Clone)]
enum Kind {
    Snapshot(u64, Option<ImageStamp>),
    Event(ImageStamp),
}

impl MapWrite {
    /// The first snapshot can only initialize a channel or repeat the same image.
    pub fn initial(owner: Authority, revision: u64, bytes: Arc<[u8]>) -> Result<Self> {
        if revision == 0 || !(1..=codec::MAX_IMAGE).contains(&bytes.len()) {
            return Err(ControlError::InvalidImage);
        }
        Ok(Self {
            owner,
            kind: Kind::Snapshot(revision, None),
            bytes,
        })
    }

    /// Subsequent snapshots always carry their predecessor, even without a tail.
    pub fn replace(previous: ImageStamp, revision: u64, bytes: Arc<[u8]>) -> Result<Self> {
        let mut request = Self::initial(previous.authority, revision, bytes)?;
        if revision <= previous.revision {
            return Err(ControlError::InvalidImage);
        }
        request.kind = Kind::Snapshot(revision, Some(previous));
        Ok(request)
    }

    /// Copies only the bounded edits. Image reconstruction and hashing run on the worker.
    pub fn event(previous: ImageStamp, edits: &[MapEdit<'_>]) -> Result<Self> {
        Ok(Self {
            owner: previous.authority,
            kind: Kind::Event(previous),
            bytes: events::encode_event(previous, edits)?,
        })
    }

    fn prepare(
        self,
        cluster: &mut DurableCluster,
        now: u64,
        worker: &mut Worker,
    ) -> Result<events::Prepared> {
        cluster.verify_live_owner(self.owner, now)?;
        match self.kind {
            Kind::Event(previous) => cluster.prepare_event(previous, self.bytes, || {
                let image = worker.ready.take(previous)?;
                let hits = &mut worker.tuning.stats.cache_hits;
                *hits = hits.saturating_add(1);
                Some(image)
            }),
            Kind::Snapshot(revision, previous) => {
                if previous.is_none()
                    && events::latest(cluster.journal.records(), self.owner)?
                        .is_some_and(|s| s.revision != revision)
                {
                    return Err(ControlError::RevisionConflict);
                }
                cluster.prepare_snapshot(self.owner, previous, revision, &self.bytes)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapSubmitError {
    /// A producer or the worker is updating admission counters. Retry on a later tick.
    Busy,
    /// A request for this channel is still pending.
    InFlight,
    Full,
    Oversize,
    Closed,
}

/// Poll with try_recv on a simulation tick. Disconnection without a result
/// means the outcome is unknown. Reopen and reconcile before retrying.
pub type MapTicket = mpsc::Receiver<std::result::Result<ImageStamp, Arc<ControlError>>>;
type Reply = mpsc::Sender<std::result::Result<ImageStamp, Arc<ControlError>>>;
type Control = Box<dyn FnOnce(&mut DurableCluster, u64) + Send>;

struct Job {
    write: MapWrite,
    reply: Reply,
    queued: Instant,
}

enum Command {
    Write(Job),
    Fast(Instant, Fast),
    Control(Instant, Control),
}

struct State {
    sender: Option<mpsc::SyncSender<Command>>,
    active: BTreeSet<ChannelKey>,
    stats: MapWriterStats,
    control: ControlStats,
    batch: BatchStats,
    latencies: Windows,
    checkpoint_error: Option<Arc<JournalError>>,
}

#[derive(Clone)]
pub struct MapSubmitter {
    state: Arc<Mutex<State>>,
    options: MapWriterOptions,
    clock: Clock,
    wake: mpsc::SyncSender<()>,
}

impl MapSubmitter {
    /// Nonblocking admission. On rejection nothing is queued and the caller
    /// retains the original request. Dropping a ticket does not cancel a write.
    pub fn try_submit(&self, write: &MapWrite) -> std::result::Result<MapTicket, MapSubmitError> {
        use MapSubmitError::*;
        let mut state = match self.state.try_lock() {
            Ok(s) => s,
            Err(TryLockError::WouldBlock) => return Err(Busy),
            Err(TryLockError::Poisoned(_)) => return Err(Closed),
        };
        if state.sender.is_none() {
            return Err(Closed);
        }
        let len = write.bytes.len();
        if len > self.options.max_pending_bytes {
            return Err(Oversize);
        }
        if state.active.contains(&write.owner.key) {
            return Err(InFlight);
        }
        if state.stats.pending >= self.options.max_pending
            || len > self.options.max_pending_bytes - state.stats.pending_bytes
        {
            state.stats.full = state.stats.full.saturating_add(1);
            return Err(Full);
        }
        let (reply, ticket) = mpsc::channel();
        let command = Command::Write(Job {
            write: write.clone(),
            reply,
            queued: Instant::now(),
        });
        state
            .sender
            .as_ref()
            .unwrap()
            .try_send(command)
            .map_err(|e| match e {
                mpsc::TrySendError::Disconnected(_) => Closed,
                mpsc::TrySendError::Full(_) => Full,
            })?;
        state.active.insert(write.owner.key);
        let stats = &mut state.stats;
        stats.pending += 1;
        stats.pending_bytes += len;
        stats.peak_pending = stats.peak_pending.max(stats.pending);
        stats.peak_bytes = stats.peak_bytes.max(stats.pending_bytes);
        Ok(ticket)
    }

    /// Timestamp inbound heartbeats here, before any control queue delay.
    pub fn now_ms(&self) -> u64 {
        self.clock.now()
    }

    pub fn stats(&self) -> MapWriterStats {
        self.state.lock().unwrap().stats
    }

    fn close(&self) {
        self.state.lock().unwrap().sender.take();
    }
}

/// Owns the single journal worker. Run control calls and shutdown outside
/// simulation threads. The clock advances from the supplied monotonic origin.
pub struct MapWriter {
    submitter: MapSubmitter,
    worker: Option<thread::JoinHandle<DurableCluster>>,
}

impl MapWriter {
    pub fn start(
        cluster: DurableCluster,
        now_ms: u64,
        options: MapWriterOptions,
    ) -> std::io::Result<Self> {
        Self::launch(cluster, now_ms, options, true)
    }

    /// Disable automatic group sizing. Queue and journal limits still apply.
    pub fn start_fixed(
        cluster: DurableCluster,
        now_ms: u64,
        options: MapWriterOptions,
    ) -> std::io::Result<Self> {
        Self::launch(cluster, now_ms, options, false)
    }

    fn launch(
        cluster: DurableCluster,
        now_ms: u64,
        options: MapWriterOptions,
        adaptive: bool,
    ) -> std::io::Result<Self> {
        if !(1..=4096).contains(&options.max_pending)
            || options.max_pending_bytes == 0
            || !(1..=32).contains(&options.max_batch)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "map writer limits",
            ));
        }
        let tuning = Tuning::new(options.max_batch.min(options.max_pending), adaptive);
        let clock = Clock {
            start: Instant::now(),
            base: now_ms,
        };
        // One reserved slot for the single synchronous control caller.
        let (sender, receiver) = mpsc::sync_channel(options.max_pending + FAST_LIMIT + 1);
        let (storage, wake) = Storage::start()?;
        let submitter = MapSubmitter {
            wake,
            state: Arc::new(Mutex::new(State {
                sender: Some(sender),
                active: BTreeSet::new(),
                stats: MapWriterStats::default(),
                control: ControlStats::default(),
                batch: tuning.stats,
                latencies: Default::default(),
                checkpoint_error: None,
            })),
            options,
            clock,
        };
        let client = submitter.clone();
        let worker = thread::Builder::new()
            .name("map-writer".into())
            .spawn(move || run(cluster, client, receiver, tuning, storage))?;
        Ok(Self {
            submitter,
            worker: Some(worker),
        })
    }

    pub fn submitter(&self) -> MapSubmitter {
        self.submitter.clone()
    }

    /// FIFO barrier for administrative operations, e.g. heartbeats, routing
    /// and handover. Do not wait for map tickets inside this callback.
    pub fn control<T: Send + 'static>(
        &mut self,
        op: impl FnOnce(&mut DurableCluster, u64) -> T + Send + 'static,
    ) -> std::result::Result<T, MapSubmitError> {
        let (send, recv) = mpsc::channel();
        let cmd = Command::Control(
            Instant::now(),
            Box::new(move |c, now| {
                let _ = send.send(op(c, now));
            }),
        );
        self.submitter
            .state
            .lock()
            .unwrap()
            .sender
            .as_ref()
            .ok_or(MapSubmitError::Closed)?
            .try_send(cmd)
            .map_err(|_| MapSubmitError::Closed)?;
        recv.recv().map_err(|_| MapSubmitError::Closed)
    }

    /// Close all producers, drain every accepted request and return the sole
    /// journal owner. Collect individual outcomes from the original tickets.
    pub fn shutdown(mut self) -> thread::Result<DurableCluster> {
        self.submitter.close();
        self.worker.take().unwrap().join()
    }
}

impl Drop for MapWriter {
    fn drop(&mut self) {
        self.submitter.close();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[derive(Clone, Copy)]
struct Clock {
    start: Instant,
    base: u64,
}
impl Clock {
    fn now(&self) -> u64 {
        self.base
            .saturating_add(self.start.elapsed().as_millis() as u64)
    }
}

fn run(
    mut cluster: DurableCluster,
    client: MapSubmitter,
    rx: mpsc::Receiver<Command>,
    tuning: Tuning,
    storage: Storage,
) -> DurableCluster {
    // A panicking control callback must also close existing producer clones.
    struct CloseOnExit<'a>(&'a MapSubmitter);
    impl Drop for CloseOnExit<'_> {
        fn drop(&mut self) {
            self.0.close();
        }
    }
    let _guard = CloseOnExit(&client);
    let mut dispatch = Dispatch::new(rx);
    let mut worker = Worker {
        tuning,
        ready: Images::default(),
        batch: Batch::default(),
    };
    loop {
        cluster = storage.maintain(cluster, &mut dispatch, &client);
        if !dispatch.begin(&mut cluster, &client) {
            break;
        }
        let target = worker.tuning.begin(Instant::now());
        for _ in 0..target {
            let Some(job) = dispatch.next_write(&mut cluster, &client) else {
                break;
            };
            let ack = Ack {
                key: job.write.owner.key,
                bytes: job.write.bytes.len(),
                queued: job.queued,
                delay: job.queued.elapsed(),
                reply: job.reply,
            };
            let started = Instant::now();
            match job
                .write
                .prepare(&mut cluster, client.now_ms(), &mut worker)
            {
                Err(e) => client.finish(ack, Err(Arc::new(e)), false),
                Ok(p) if p.changes.is_empty() => client.finish(ack, Ok(p.stamp), true),
                Ok(p) => {
                    let encoded = encoded_transaction_bytes(&p.changes).unwrap();
                    let elapsed = started.elapsed();
                    if !worker.batch.fits(p.changes.len(), encoded) {
                        cluster = worker.flush(cluster, &client, &storage, &mut dispatch, true);
                    }
                    worker.batch.add(ack, p, encoded, elapsed);
                    worker.ready.allow_for(&worker.batch.cache);
                }
            }
        }
        dispatch.service(&mut cluster, &client);
        let backlog = dispatch.has_backlog();
        cluster = worker.flush(cluster, &client, &storage, &mut dispatch, backlog);
        dispatch.barrier(&mut cluster, &client);
        if cluster.journal.stopped() {
            client.close();
        }
    }
    client.drain_checkpoint(&mut cluster);
    cluster
}

struct Ack {
    key: ChannelKey,
    bytes: usize,
    queued: Instant,
    delay: Duration,
    reply: Reply,
}

impl MapSubmitter {
    fn finish(
        &self,
        ack: Ack,
        result: std::result::Result<ImageStamp, Arc<ControlError>>,
        retry: bool,
    ) {
        let mut state = self.state.lock().unwrap();
        state.active.remove(&ack.key);
        state.latencies.queue.push(ack.delay);
        state.latencies.completion.push(ack.queued.elapsed());
        let stats = &mut state.stats;
        stats.pending -= 1;
        stats.pending_bytes -= ack.bytes;
        stats.max_queue_delay = stats.max_queue_delay.max(ack.delay);
        let counter = if result.is_err() {
            &mut stats.failed
        } else if retry {
            &mut stats.retries
        } else {
            &mut stats.committed
        };
        *counter = counter.saturating_add(1);
        drop(state);
        let _ = ack.reply.send(result);
    }
}

#[derive(Default)]
struct Batch {
    writes: Vec<(Ack, ImageStamp, Vec<Change>)>,
    cache: Images,
    prep: Duration,
    bytes: usize,
    records: usize,
}

impl Batch {
    fn fits(&self, records: usize, encoded: usize) -> bool {
        let limits = Limits::default();
        self.records + records <= limits.max_transaction_records
            && self.bytes + encoded <= limits.max_transaction_bytes
    }

    fn add(&mut self, ack: Ack, p: events::Prepared, encoded: usize, elapsed: Duration) {
        self.bytes += encoded - TRANSACTION_ENVELOPE_BYTES;
        self.prep += elapsed;
        self.records += p.changes.len();
        if let Some(image) = p.image {
            self.cache.insert(image);
        }
        self.writes.push((ack, p.stamp, p.changes));
    }
}

struct Worker {
    tuning: Tuning,
    ready: Images,
    batch: Batch,
}

impl Worker {
    fn flush(
        &mut self,
        c: DurableCluster,
        client: &MapSubmitter,
        storage: &Storage,
        dispatch: &mut Dispatch,
        backlog: bool,
    ) -> DurableCluster {
        if self.batch.writes.is_empty() {
            return c;
        }
        let batch = std::mem::take(&mut self.batch);
        let prepared = batch.writes.len();
        // Check each owner again after preparation, before building the transaction.
        let c = storage.maintain(c, dispatch, client);
        if let Err(e) = c.ready() {
            if c.journal.stopped() {
                client.close();
            }
            let error = Arc::new(e);
            for (ack, _, _) in batch.writes {
                client.finish(ack, Err(error.clone()), false);
            }
            return c;
        }
        let mut changes = Vec::with_capacity(batch.records);
        let mut acknowledgements = Vec::with_capacity(batch.writes.len());
        for (ack, stamp, rows) in batch.writes {
            match c.verify_live_owner(stamp.authority, client.now_ms()) {
                Err(e) => client.finish(ack, Err(Arc::new(e)), false),
                Ok(()) => {
                    changes.extend(rows);
                    acknowledgements.push((ack, stamp));
                }
            }
        }
        if changes.is_empty() {
            return c;
        }
        changes.sort_unstable_by_key(|change| change.key);
        let (c, outcome, elapsed) = storage.commit(c, changes, dispatch, client);
        let outcome = outcome.map_err(Arc::new);
        if c.journal.stopped() {
            client.close();
        }
        if outcome.is_ok() {
            batch.cache.publish(&mut self.ready, &acknowledgements);
            if prepared == acknowledgements.len() {
                self.tuning.record(
                    prepared,
                    batch.prep,
                    elapsed,
                    backlog || dispatch.has_backlog(),
                    Instant::now(),
                );
            }
        }
        {
            let mut state = client.state.lock().unwrap();
            state.batch = self.tuning.stats;
            let stats = &mut state.stats;
            if outcome.is_ok() {
                stats.transactions = stats.transactions.saturating_add(1);
            }
            stats.max_commit_time = stats.max_commit_time.max(elapsed);
        }
        for (ack, stamp) in acknowledgements {
            client.finish(ack, outcome.clone().map(|()| stamp), false);
        }
        c
    }
}
