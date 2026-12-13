//! Ordered, authenticated delivery between independent critical journals.
//! Commit the local changes and the outbound body together. The remote
//! application proposes conditional writes, never arbitrary sender-selected keys.
//! Each direction has one pending operation per link. Lost replies are harmless.
use crate::critical_store::{CriticalClient, CriticalStore, Error as StoreError};
pub use crate::critical_store::{Confirmation, Operation, Receipt, RecordKey, Transaction, Update, VersionedValue};
use infinite_store::critical::CriticalJournal;
use std::{
    collections::BTreeMap, net::SocketAddr, path::Path, sync::{Arc, atomic::{AtomicU64, Ordering}},
    time::Duration,
};
use tokio::sync::{Mutex, Notify, Semaphore};

mod network;
mod wire;

pub type History = [u8; 16];
pub(crate) const DOMAIN: &[u8] = b"transfer-v1";
const OUT: u64 = 1 << 62;
const IN: u64 = 2 << 62;
const ACK: u64 = 3 << 62;
const MASK: u64 = OUT - 1;
const PRIVATE: u16 = u16::MAX;
pub const MAX_BODY: usize = 4096 - 16;

/// The same nonzero link ID must be configured on both peers. Multiple
/// independent links may use the same endpoint. Do not reuse a link key.
#[derive(Clone)]
pub struct Link {
    pub id: u64,
    pub remote: History,
    pub address: SocketAddr,
    pub key: [u8;32],
}

#[derive(Debug)]
pub enum Error {
    Storage(StoreError),
    InvalidLink,
    InvalidRequest,
    Pending,
    InconsistentHistory,
    Authentication,
    Unavailable,
    Timeout,
    Rejected,
    AlreadyRunning,
}
impl From<StoreError> for Error {
    fn from(error: StoreError) -> Self { Self::Storage(error) }
}
impl From<infinite_store::critical::Error> for Error {
    fn from(error: infinite_store::critical::Error) -> Self { Self::Storage(StoreError::Transaction(error)) }
}

/// Local admission only. Inspect status before reporting remote completion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Staged {
    pub operation: Operation,
    pub local_revision: u64,
    pub replayed: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Idle,
    Pending { sequence: u64, local_revision: u64 },
    Delivered { sequence: u64, local_revision: u64, remote_revision: u64 },
}

#[derive(Clone, Debug)]
pub struct Delivery {
    pub source: History,
    pub operation: Operation,
    pub body: Arc<[u8]>,
}

struct Channel {
    link: Link,
    sending: Mutex<()>,
    receiving: Mutex<()>,
    wake: Notify,
    failures: AtomicU64,
}

type Links = BTreeMap<u64, Channel>;

#[derive(Clone)]
pub struct Reader(CriticalClient);
impl Reader {
    pub async fn read(&self, key: RecordKey) -> Result<VersionedValue,Error> {
        if key.table == PRIVATE { return Err(Error::InvalidRequest); }
        Ok(self.0.read(key).await?)
    }
}

#[derive(Clone)]
pub struct TransferClient {
    local: History,
    db: CriticalClient,
    links: Arc<Links>,
    admission: Arc<Semaphore>,
}

pub struct TransferStore {
    store: CriticalStore,
    client: TransferClient,
    tasks: Option<tokio::task::JoinSet<()>>,
}

fn channels(local: History, links: Vec<Link>) -> Result<Links,Error> {
    if local == [0;16] || links.is_empty() || links.len() > 256 { return Err(Error::InvalidLink); }
    let mut map = Links::new();
    for link in links {
        if link.id == 0 || link.id > MASK || link.remote == local || link.remote == [0;16]
            || link.key == [0;32] || map.contains_key(&link.id)
            || map.values().any(|c| c.link.key == link.key)
        {
            return Err(Error::InvalidLink);
        }
        map.insert(link.id, Channel {
            link, sending: Mutex::new(()), receiving: Mutex::new(()),
            wake: Notify::new(), failures: AtomicU64::new(0),
        });
    }
    Ok(map)
}

impl TransferStore {
    pub fn create(dir: impl AsRef<Path>, local: History, links: Vec<Link>) -> Result<Self,Error> {
        let links = channels(local, links)?;
        Self::start(CriticalJournal::create_scoped(dir,local,DOMAIN)?, local, links)
    }

    pub async fn open_after_restart(dir: impl AsRef<Path>, local: History, links: Vec<Link>,
        limit: Duration) -> Result<Self,Error>
    {
        let links = channels(local,links)?;
        let log = CriticalStore::recover(dir.as_ref(),local,limit,DOMAIN).await?;
        Self::start(log,local,links)
    }

    pub(crate) fn start_replica<B: infinite_store::critical::Backend>(log: CriticalJournal<B>, local: History, links: Vec<Link>) -> Result<Self,Error> {
        Self::start(log,local,channels(local,links)?)
    }

    fn start<B: infinite_store::critical::Backend>(log: CriticalJournal<B>, local: History, links: Links) -> Result<Self,Error> {
        // Never silently abandon a pending link on a config change. Preserve
        // both directions' source identities even if an IP or key changes.
        for stream in log.streams_from(OUT) {
            let ch = links.get(&(stream & MASK)).ok_or(Error::InvalidLink)?;
            let row = log.last_receipt(stream)?.ok_or(Error::InconsistentHistory)?;
            if !row.result.starts_with(&ch.link.remote) { return Err(Error::InvalidLink); }
            match stream & !MASK {
                IN if row.result.len() != 48 => return Err(Error::InconsistentHistory),
                OUT if row.result.len() <= 16 => return Err(Error::InconsistentHistory),
                ACK if row.result.len() != 56 => return Err(Error::InconsistentHistory),
                _ => {}
            }
        }
        for (&id,ch) in &links {
            state(local, &ch.link, log.last_receipt(OUT|id)?, log.last_receipt(ACK|id)?)?;
        }
        let store = CriticalStore::start(log)?;
        let client = TransferClient {
            local, db:store.client(), links:Arc::new(links), admission:Arc::new(Semaphore::new(256)),
        };
        Ok(Self { store, client, tasks:None })
    }

    pub fn client(&self) -> TransferClient { self.client.clone() }

    /// Stop transport, then drain local writes. Unacknowledged operations
    /// remain recoverable even when a remote node cannot be reached.
    pub async fn shutdown(&mut self) -> Result<(),Error> {
        if let Some(tasks) = &mut self.tasks { tasks.shutdown().await; }
        self.store.shutdown().await?;
        Ok(())
    }
}

struct State {
    status: Status,
    pending: Option<wire::Message>,
    ack_revision: u64,
}

fn state(local: History, link: &Link, out: Option<Receipt>, ack: Option<Receipt>) -> Result<State,Error> {
    let ack_revision = ack.as_ref().map_or(0, |a| a.revision);
    let Some(sent) = out else {
        if ack.is_some() { return Err(Error::InconsistentHistory); }
        return Ok(State { status: Status::Idle, pending:None, ack_revision });
    };
    let sequence = sent.operation.sequence;
    let local_revision = sent.revision;
    let message = wire::Message::new(local, link, &sent)?;
    if let Some(a) = &ack {
        if a.result.len() != 56 || !a.result.starts_with(&link.remote) {
            return Err(Error::InconsistentHistory);
        }
        if a.operation.sequence == sequence {
            let remote_revision = u64::from_le_bytes(a.result[48..].try_into().unwrap());
            if a.result[16..48] != message.digest || remote_revision == 0 || ack_revision <= local_revision {
                return Err(Error::InconsistentHistory);
            }
            return Ok(State { status:Status::Delivered { sequence,local_revision,remote_revision },
                pending:None, ack_revision });
        }
    }
    if ack.as_ref().map_or(0, |a| a.operation.sequence) != sequence-1 || ack_revision >= local_revision {
        return Err(Error::InconsistentHistory);
    }
    Ok(State { status:Status::Pending { sequence,local_revision }, pending:Some(message), ack_revision })
}

fn check_updates(updates: &[Update]) -> Result<(),Error> {
    if updates.iter().any(|u| u.key.table == PRIVATE) { return Err(Error::InvalidRequest); }
    Ok(())
}

impl TransferClient {
    pub fn reader(&self) -> Reader { Reader(self.db.clone()) }

    fn channel(&self, id: u64) -> Result<&Channel,Error> {
        self.links.get(&id).ok_or(Error::InvalidLink)
    }

    /// Non-transfer writes share the same local revision checks.
    pub async fn commit_local(&self, op: Operation, updates: Vec<Update>, result: Arc<[u8]>)
        -> Result<Confirmation,Error>
    {
        if op.stream > MASK { return Err(Error::InvalidRequest); }
        check_updates(&updates)?;
        Ok(self.db.commit(Transaction::new(op,updates,result)?).await?)
    }

    /// Use the link ID as the stream. Sequence starts at one in each direction.
    /// Persist exactly the original operation and bytes when retrying a lost reply.
    pub async fn stage(&self, op: Operation, updates: Vec<Update>, body: Arc<[u8]>) -> Result<Staged,Error> {
        let ch = self.channel(op.stream)?;
        if op.sequence == 0 || body.is_empty() || body.len() > MAX_BODY { return Err(Error::InvalidRequest); }
        check_updates(&updates)?;
        // Bound callers waiting on the same link before the writer's own
        // queue limit is reached. No admission permit is held across TCP.
        let _permit = self.admission.try_acquire().map_err(|_| StoreError::Full)?;
        let result = [ch.link.remote.as_slice(), &body].concat().into();
        let tx = Transaction::new(Operation { stream:OUT|op.stream, ..op },updates,result)?;
        let _guard = ch.sending.lock().await;
        let confirmed = self.db.last_receipt(ACK|op.stream).await?.map_or(0,|a|a.operation.sequence);
        if op.sequence - 1 > confirmed { return Err(Error::Pending); }
        let ticket = self.db.try_commit(tx)?;
        // Enqueue and notify without an await in between. Even cancellation
        // of this caller leaves the reader behind this write in the same FIFO.
        ch.wake.notify_one();
        let (receipt,replayed) = match ticket.wait().await? {
            Confirmation::Committed { receipt, .. } => (receipt,false),
            Confirmation::Replayed(receipt) => (receipt,true),
        };
        Ok(Staged { operation:op, local_revision:receipt.revision, replayed })
    }

    async fn snapshot(&self, ch: &Channel) -> Result<State,Error> {
        let _guard = ch.sending.lock().await;
        let id = ch.link.id;
        state(self.local, &ch.link, self.db.last_receipt(OUT|id).await?, self.db.last_receipt(ACK|id).await?)
    }

    pub async fn status(&self, link: u64) -> Result<Status,Error> {
        Ok(self.snapshot(self.channel(link)?).await?.status)
    }

    /// Consecutive failures of the current outbound delivery.
    pub fn failures(&self, link: u64) -> Result<u64,Error> {
        Ok(self.channel(link)?.failures.load(Ordering::Relaxed))
    }
}

#[cfg(test)]
mod tests;
