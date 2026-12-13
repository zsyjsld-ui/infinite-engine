//! Dedicated, bounded critical-state writer. Own one store per independent
//! history and share its clients across the relevant maps. Admission never
//! waits for disk. Only a confirmation permits publication to the application.
pub use infinite_store::{Durability, RecordKey, critical::{
    Confirmation, Error as TransactionError, Operation, Receipt, Transaction, Update, VersionedValue,
}};
use infinite_store::{JournalError, critical::{CriticalJournal, MAX_GROUP}};
use std::{
    path::Path,
    sync::{Arc, Mutex, mpsc::{self, Receiver, SyncSender, TrySendError}},
    time::Duration,
};
use tokio::sync::oneshot;

const QUEUE: usize = 256;
type Reply<T> = oneshot::Sender<Result<T, TransactionError>>;

#[derive(Debug)]
pub enum Error {
    /// This call did not enqueue anything.
    Full,
    Closed,
    Startup(std::io::Error),
    Timeout,
    Transaction(TransactionError),
    /// A submitted request may have committed. Reopen and reconcile.
    WorkerLost,
}

impl From<TransactionError> for Error {
    fn from(error: TransactionError) -> Self { Self::Transaction(error) }
}

enum Command {
    Write(Transaction, Reply<Confirmation>),
    Read(RecordKey, Reply<VersionedValue>),
    Last(u64, Reply<Option<Receipt>>),
}

/// Dropping a ticket (including a caller timeout) does not cancel a write.
#[must_use = "submission alone does not confirm persistence"]
pub struct Pending<T>(oneshot::Receiver<Result<T, TransactionError>>);

impl<T> Pending<T> {
    /// For tick loops. Consume the result once and discard the ticket.
    pub fn try_result(&mut self) -> Option<Result<T, Error>> {
        match self.0.try_recv() {
            Ok(result) => Some(result.map_err(Error::from)),
            Err(oneshot::error::TryRecvError::Empty) => None,
            Err(oneshot::error::TryRecvError::Closed) => Some(Err(Error::WorkerLost)),
        }
    }

    pub(crate) fn blocking_wait(self) -> Result<T,Error> {
        self.0.blocking_recv().map_err(|_|Error::WorkerLost)?.map_err(Error::from)
    }

    pub async fn wait(self) -> Result<T, Error> {
        self.0.await.map_err(|_| Error::WorkerLost)?.map_err(Error::from)
    }
}

#[derive(Clone)]
pub struct CriticalClient(Arc<Mutex<Option<SyncSender<Command>>>>);

impl CriticalClient {
    fn send<T>(&self, make: impl FnOnce(Reply<T>) -> Command) -> Result<Pending<T>, Error> {
        let (tx, rx) = oneshot::channel();
        // Only protects admission against shutdown. The disk worker never
        // takes this mutex, even during fsync or checkpoint publication.
        let gate = self.0.lock().map_err(|_| Error::Closed)?;
        gate.as_ref().ok_or(Error::Closed)?.try_send(make(tx)).map_err(|e| match e {
            TrySendError::Full(_) => Error::Full,
            TrySendError::Disconnected(_) => Error::Closed,
        })?;
        Ok(Pending(rx))
    }

    pub fn try_commit(&self, tx: Transaction) -> Result<Pending<Confirmation>, Error> {
        self.send(|reply| Command::Write(tx, reply))
    }

    pub async fn commit(&self, tx: Transaction) -> Result<Confirmation, Error> {
        self.try_commit(tx)?.wait().await
    }

    /// Reads are sequenced with writes, including earlier pending requests.
    pub fn try_read(&self, key: RecordKey) -> Result<Pending<VersionedValue>, Error> {
        self.send(|reply| Command::Read(key, reply))
    }

    pub async fn read(&self, key: RecordKey) -> Result<VersionedValue, Error> {
        self.try_read(key)?.wait().await
    }

    pub async fn last_receipt(&self, stream: u64) -> Result<Option<Receipt>, Error> {
        self.send(|reply| Command::Last(stream, reply))?.wait().await
    }
}

/// Owns the admission gate. Keep this alive until shutdown finishes.
pub struct CriticalStore {
    client: CriticalClient,
    finished: Option<oneshot::Receiver<Result<(), TransactionError>>>,
}

impl CriticalStore {
    /// Synchronous initialization. Requires a new directory under an existing parent.
    pub fn create(path: impl AsRef<Path>, history: [u8;16]) -> Result<Self, Error> {
        Self::start(CriticalJournal::create(path, history)?)
    }

    /// Synchronous single attempt. Never replaces missing or mismatched data.
    pub fn open(path: impl AsRef<Path>, history: [u8;16]) -> Result<Self, Error> {
        Self::start(CriticalJournal::open(path, history)?)
    }

    /// Wait only on the original writer lease, outside the async executor.
    pub async fn open_after_restart(path: impl AsRef<Path>, history: [u8;16], limit: Duration)
        -> Result<Self, Error>
    {
        Self::start(Self::recover(path.as_ref(), history, limit, &[]).await?)
    }

    pub(crate) async fn recover(path: &Path, history: [u8;16], limit: Duration, domain: &'static [u8])
        -> Result<CriticalJournal, Error>
    {
        let path = path.to_owned();
        let work = async {
            let mut backoff = Duration::from_millis(100);
            loop {
                let dir = path.clone();
                let result = tokio::task::spawn_blocking(move || CriticalJournal::open_scoped(dir, history, domain))
                    .await.map_err(|_| Error::WorkerLost)?;
                match result {
                    Err(TransactionError::Storage(e)) if matches!(&*e, JournalError::Locked) => {
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(Duration::from_secs(2));
                    }
                    other => return other.map_err(Error::from),
                }
            }
        };
        tokio::time::timeout(limit, work).await.map_err(|_| Error::Timeout)?
    }

    pub(crate) fn start<B: infinite_store::critical::Backend>(log: CriticalJournal<B>) -> Result<Self, Error> {
        let (sender, receiver) = mpsc::sync_channel(QUEUE);
        let (done, finished) = oneshot::channel();
        std::thread::Builder::new().name("critical-store".into()).spawn(move || {
            let _ = done.send(run(log, receiver));
        }).map_err(Error::Startup)?;
        Ok(Self { client: CriticalClient(Arc::new(Mutex::new(Some(sender)))), finished: Some(finished) })
    }

    pub fn client(&self) -> CriticalClient { self.client.clone() }

    fn stop_admission(&self) {
        self.client.0.lock().unwrap_or_else(|p| p.into_inner()).take();
    }

    /// Stop all clients and drain accepted commands. Each request still needs
    /// its own confirmation. A timeout on this borrowed future allows re-waiting.
    pub async fn shutdown(&mut self) -> Result<(), Error> {
        self.stop_admission();
        let result = self.finished.as_mut().ok_or(Error::Closed)?.await;
        self.finished = None;
        result.map_err(|_| Error::WorkerLost)?.map_err(Error::from)
    }
}

impl Drop for CriticalStore {
    fn drop(&mut self) { self.stop_admission(); }
}

fn run<B: infinite_store::critical::Backend>(mut log: CriticalJournal<B>, queue: Receiver<Command>) -> Result<(), TransactionError> {
    let mut writes = Vec::with_capacity(MAX_GROUP);
    let mut replies = Vec::with_capacity(MAX_GROUP);
    let mut commands = Vec::with_capacity(MAX_GROUP);
    loop {
        let first = match log.heartbeat() {
            None => match queue.recv() { Ok(cmd) => cmd, Err(_) => break },
            Some(interval) => match queue.recv_timeout(interval) {
                Ok(cmd) => cmd,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => { log.barrier()?; continue; }
            }
        };
        // Never introduce a batching timer. Drain only already-available
        // work, preserving FIFO at every read and every overlapping key.
        commands.extend(std::iter::once(first).chain(queue.try_iter()).take(MAX_GROUP));
        // Capture the batch before the quorum read barrier. A request
        // arriving after a change of owner must cross its own barrier.
        log.barrier()?;
        for command in commands.drain(..) {
            match command {
                Command::Write(tx, reply) => {
                    writes.push(tx);
                    replies.push(reply);
                }
                Command::Read(key, reply) => {
                    flush(&mut log, &mut writes, &mut replies);
                    let _ = reply.send(log.read(key));
                }
                Command::Last(stream, reply) => {
                    flush(&mut log, &mut writes, &mut replies);
                    let _ = reply.send(log.last_receipt(stream));
                }
            }
        }
        flush(&mut log, &mut writes, &mut replies);
    }
    log.close()
}

fn flush<B: infinite_store::critical::Backend>(log: &mut CriticalJournal<B>, writes: &mut Vec<Transaction>, replies: &mut Vec<Reply<Confirmation>>) {
    if writes.is_empty() { return; }
    let results = log.commit_batch(writes);
    writes.clear();
    for (reply, result) in replies.drain(..).zip(results) { let _ = reply.send(result); }
}

#[cfg(test)]
mod tests;
