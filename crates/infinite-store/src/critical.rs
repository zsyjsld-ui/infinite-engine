//! Conditional multi-record writes with durable, ordered request identities.
//! A journal is exclusively owned. An application must authenticate each stream
//! and finish reconciling one operation before advancing to the next sequence.
use crate::{AutoCheckpointPolicy, Change, Durability, Journal, JournalError, JournalOptions, RecordKey, Records};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, path::Path, sync::Arc, time::Duration};

const HEADER: RecordKey = RecordKey { table: 0, id: 0 };
const FORMAT: &[u8] = b"ICT1";
const MAX_UPDATES: usize = 64;
const MAX_BYTES: usize = 64 * 1024;
const MAX_RESULT: usize = 4096;
/// Even a full group fits the default 4 MiB / 4096-record WAL frame.
pub const MAX_GROUP: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Operation {
    pub stream: u64,
    pub sequence: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Update {
    /// Table zero is reserved for the format and stream receipts.
    pub key: RecordKey,
    pub expected_revision: u64,
    /// None deletes the value but retains a revision to prevent stale recreation.
    pub value: Option<Arc<[u8]>>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VersionedValue {
    /// Zero only for a key which has never been written.
    pub revision: u64,
    pub value: Option<Arc<[u8]>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Receipt {
    pub operation: Operation,
    pub revision: u64,
    pub fingerprint: [u8; 32],
    /// Opaque response to return again after a lost acknowledgement.
    pub result: Arc<[u8]>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Confirmation {
    Committed { receipt: Receipt, durability: Durability },
    Replayed(Receipt),
}

#[derive(Debug, Clone)]
pub enum Error {
    InvalidRequest,
    Oversize,
    WrongHistory,
    InvalidRecords,
    SequenceGap,
    Superseded,
    ReusedOperation,
    VersionConflict { key: RecordKey, actual: u64 },
    /// No further reads or writes until the original journal is reopened.
    Stopped,
    /// Publication may have succeeded. Recover before deciding the outcome.
    Uncertain(Arc<JournalError>),
    Storage(Arc<JournalError>),
}

impl From<JournalError> for Error {
    fn from(error: JournalError) -> Self {
        match error {
            JournalError::Published { .. } => Self::Uncertain(Arc::new(error)),
            JournalError::Stopped => Self::Stopped,
            _ => Self::Storage(Arc::new(error)),
        }
    }
}

/// A bounded, canonical write set. Retain a clone until the outcome is known.
#[derive(Clone, Debug)]
pub struct Transaction {
    op: Operation,
    updates: Arc<[Update]>,
    result: Arc<[u8]>,
}

impl Transaction {
    pub fn new(op: Operation, mut updates: Vec<Update>, result: Arc<[u8]>) -> Result<Self, Error> {
        if op.stream == 0 || op.sequence == 0 || updates.is_empty() {
            return Err(Error::InvalidRequest);
        }
        if updates.len() > MAX_UPDATES || result.len() > MAX_RESULT { return Err(Error::Oversize); }
        updates.sort_unstable_by_key(|u| u.key);
        let mut bytes = result.len();
        for (i, u) in updates.iter().enumerate() {
            if u.key.table == 0 || (i > 0 && updates[i - 1].key == u.key) {
                return Err(Error::InvalidRequest);
            }
            let len = u.value.as_ref().map_or(0, |v| v.len());
            bytes = bytes.saturating_add(len);
            if len > MAX_BYTES - 9 || bytes > MAX_BYTES { return Err(Error::Oversize); }
        }
        Ok(Self { op, updates: updates.into(), result })
    }

    pub fn operation(&self) -> Operation { self.op }

    fn keys(&self) -> impl Iterator<Item = RecordKey> + '_ {
        std::iter::once(stream_key(self.op.stream)).chain(self.updates.iter().map(|u| u.key))
    }

    fn fingerprint(&self, history: [u8;16]) -> [u8;32] {
        let mut hash = Sha256::new();
        hash.update(FORMAT);
        hash.update(history);
        hash.update(self.op.stream.to_le_bytes());
        hash.update(self.op.sequence.to_le_bytes());
        hash.update([self.updates.len() as u8]);
        for u in self.updates.iter() {
            hash.update(u.key.table.to_le_bytes());
            hash.update(u.key.id.to_le_bytes());
            hash.update(u.expected_revision.to_le_bytes());
            match &u.value {
                Some(v) => {
                    hash.update((v.len() as u32).to_le_bytes());
                    hash.update(v);
                }
                None => hash.update(u32::MAX.to_le_bytes()),
            }
        }
        hash.update(&self.result);
        hash.finalize().into()
    }
}

fn stream_key(stream: u64) -> RecordKey { RecordKey { table: 0, id: stream } }

fn number(data: &[u8]) -> Result<u64, Error> {
    Ok(u64::from_le_bytes(data.get(..8).ok_or(Error::InvalidRecords)?.try_into().unwrap()))
}

impl Receipt {
    fn change(&self) -> Change {
        let mut bytes = self.revision.to_le_bytes().to_vec();
        bytes.extend(self.operation.sequence.to_le_bytes());
        bytes.extend(self.fingerprint);
        bytes.extend_from_slice(&self.result);
        Change { key: stream_key(self.operation.stream), value: Some(bytes.into()) }
    }

    fn decode(stream: u64, data: &[u8]) -> Result<Self, Error> {
        if !(48..=48 + MAX_RESULT).contains(&data.len()) { return Err(Error::InvalidRecords); }
        let revision = number(data)?;
        let sequence = number(&data[8..])?;
        if sequence == 0 || sequence > revision { return Err(Error::InvalidRecords); }
        Ok(Self {
            operation: Operation { stream, sequence }, revision,
            fingerprint: data[16..48].try_into().unwrap(), result: data[48..].into(),
        })
    }
}

pub(crate) fn validate(records: &Records, head: u64, domain: &[u8]) -> Result<(), Error> {
    if records.get(&HEADER).and_then(|b| b.strip_prefix(FORMAT)) != Some(domain) { return Err(Error::InvalidRecords); }
    let (mut last_update, mut last_receipt) = (0, 0);
    for (&key, data) in records {
        if key == HEADER { continue; }
        let revision = number(data)?;
        if revision == 0 || revision > head { return Err(Error::InvalidRecords); }
        if key.table == 0 {
            Receipt::decode(key.id, data)?;
            last_receipt = last_receipt.max(revision);
        } else {
            if data.len() > 8 && data[8] != 1 { return Err(Error::InvalidRecords); }
            last_update = last_update.max(revision);
        }
    }
    if last_update != head || last_receipt != head { return Err(Error::InvalidRecords); }
    Ok(())
}

/// Serialized owner. Calls may block on local disk. The server adapter runs
/// them outside simulation and network threads.
pub struct CriticalJournal<B = Journal>(B);

/// Serialized durable backing for critical state. A replicated backend must
/// confirm a current read quorum at each barrier and latch on ambiguous writes.
pub trait Backend: Send + 'static {
    fn records(&self) -> &Records;
    fn mark(&self) -> crate::JournalMark;
    fn stopped(&self) -> bool;
    fn barrier(&mut self) -> Result<(),Error> { Ok(()) }
    fn heartbeat(&self) -> Option<Duration> { None }
    fn publish(&mut self, changes: &[Change]) -> Result<Durability,Error>;
    fn close(self) -> Result<(),Error>;
}

impl CriticalJournal {
    pub fn create(dir: impl AsRef<Path>, history: [u8;16]) -> Result<Self, Error> {
        Self::create_scoped(dir, history, &[])
    }

    /// Bind a dedicated application layout to a new history. An ordinary
    /// (empty domain) client cannot accidentally overwrite its reserved rows.
    pub fn create_scoped(dir: impl AsRef<Path>, history: [u8;16], domain: &[u8]) -> Result<Self, Error> {
        if domain.len() > 64 { return Err(Error::InvalidRequest); }
        let seed = initial_records(domain);
        Ok(Self(Journal::create_with_records(dir, history, seed, JournalOptions::default())?))
    }

    pub fn open(dir: impl AsRef<Path>, history: [u8;16]) -> Result<Self, Error> {
        Self::open_scoped(dir, history, &[])
    }

    pub fn open_scoped(dir: impl AsRef<Path>, history: [u8;16], domain: &[u8]) -> Result<Self, Error> {
        let log = Journal::open_with_lease_recovery(dir, JournalOptions::default(), Duration::from_secs(30))?;
        if log.mark().history != history { return Err(Error::WrongHistory); }
        validate(log.records(), log.mark().sequence, domain)?;
        Ok(Self(log))
    }

}

pub(crate) fn initial_records(domain: &[u8]) -> Records {
    Records::from([(HEADER, Arc::from([FORMAT,domain].concat()))])
}

impl<B: Backend> CriticalJournal<B> {
    pub fn from_backend(backend: B, domain: &[u8]) -> Result<Self,Error> {
        validate(backend.records(), backend.mark().sequence, domain)?;
        Ok(Self(backend))
    }

    pub fn backend(&self) -> &B { &self.0 }
    pub fn heartbeat(&self) -> Option<Duration> { self.0.heartbeat() }
    pub fn barrier(&mut self) -> Result<(),Error> { self.0.barrier() }

    /// Reconcile application stream bindings before admitting new work.
    pub fn streams_from(&self, first: u64) -> impl Iterator<Item = u64> + '_ {
        self.0.records().range(stream_key(first.max(1))..=stream_key(u64::MAX)).map(|(key, _)| key.id)
    }

    fn ready(&self) -> Result<(), Error> {
        if self.0.stopped() { return Err(Error::Stopped); }
        Ok(())
    }

    pub fn read(&self, key: RecordKey) -> Result<VersionedValue, Error> {
        self.ready()?;
        if key.table == 0 { return Err(Error::InvalidRequest); }
        let Some(bytes) = self.0.records().get(&key) else { return Ok(VersionedValue::default()) };
        Ok(VersionedValue { revision: number(bytes)?, value: bytes.get(9..).map(Arc::from) })
    }

    pub fn last_receipt(&self, stream: u64) -> Result<Option<Receipt>, Error> {
        self.ready()?;
        if stream == 0 { return Err(Error::InvalidRequest); }
        self.0.records().get(&stream_key(stream)).map(|v| Receipt::decode(stream, v)).transpose()
    }

    fn plan(&self, tx: &Transaction) -> Result<Plan, Error> {
        let last = self.last_receipt(tx.op.stream)?;
        let previous = last.as_ref().map_or(0, |r| r.operation.sequence);
        if tx.op.sequence < previous { return Err(Error::Superseded); }
        let mark = self.0.mark();
        // Match the original request before comparing revisions. A successful
        // write has already advanced the very revisions it checked.
        if let Some(receipt) = last.filter(|r| r.operation == tx.op) {
            if receipt.fingerprint != tx.fingerprint(mark.history) { return Err(Error::ReusedOperation); }
            return Ok(Plan::Replay(receipt));
        }
        if previous.checked_add(1) != Some(tx.op.sequence) { return Err(Error::SequenceGap); }
        for u in tx.updates.iter() {
            let actual = self.0.records().get(&u.key).map(|v| number(v)).transpose()?.unwrap_or(0);
            if actual != u.expected_revision { return Err(Error::VersionConflict { key: u.key, actual }); }
        }
        Ok(Plan::Write(Receipt {
            operation: tx.op,
            revision: mark.sequence.checked_add(1).ok_or(Error::Stopped)?,
            fingerprint: tx.fingerprint(mark.history), result: tx.result.clone(),
        }))
    }

    pub fn commit(&mut self, tx: &Transaction) -> Result<Confirmation, Error> {
        self.commit_batch(std::slice::from_ref(tx)).pop().unwrap()
    }

    /// One outcome per input, in order. A shared stream or record forces a
    /// publication boundary and a fresh check against the resulting state.
    pub fn commit_batch(&mut self, mut input: &[Transaction]) -> Vec<Result<Confirmation, Error>> {
        let mut output = Vec::with_capacity(input.len());
        while !input.is_empty() {
            let mut seen = BTreeSet::new();
            let count = input.iter().take(MAX_GROUP)
                .take_while(|tx| tx.keys().all(|key| seen.insert(key))).count();
            let group = &input[..count];
            input = &input[count..];
            let plans: Vec<_> = group.iter().map(|tx| self.plan(tx)).collect();
            let mut changes = Vec::new();
            for (tx, plan) in group.iter().zip(&plans) {
                let Ok(Plan::Write(receipt)) = plan else { continue };
                changes.push(receipt.change());
                for u in tx.updates.iter() {
                    let mut bytes = receipt.revision.to_le_bytes().to_vec();
                    if let Some(value) = &u.value {
                        bytes.push(1);
                        bytes.extend_from_slice(value);
                    }
                    changes.push(Change { key: u.key, value: Some(bytes.into()) });
                }
            }
            let outcome = if changes.is_empty() { None } else { Some(self.publish(&mut changes)) };
            // LiveLimit is rejected before any I/O. An unrelated insert
            // that cannot fit must not prevent another stream shrinking its row.
            if group.len() > 1 && matches!(&outcome, Some(Err(Error::Storage(e)))
                if matches!(&**e, JournalError::LiveLimit))
            {
                output.extend(group.iter().map(|tx| self.commit(tx)));
                continue;
            }
            output.extend(plans.into_iter().map(|plan| match plan? {
                Plan::Replay(receipt) => Ok(Confirmation::Replayed(receipt)),
                Plan::Write(receipt) => {
                    let durability = outcome.as_ref().expect("nonempty write group").clone()?;
                    Ok(Confirmation::Committed { receipt, durability })
                }
            }));
        }
        output
    }

    fn publish(&mut self, changes: &mut [Change]) -> Result<Durability, Error> {
        changes.sort_unstable_by_key(|c| c.key);
        self.0.publish(changes)
    }

    pub fn close(self) -> Result<(), Error> {
        self.ready()?;
        self.0.close()
    }
}

impl Backend for Journal {
    fn records(&self) -> &Records { self.records() }
    fn mark(&self) -> crate::JournalMark { self.mark() }
    fn stopped(&self) -> bool { self.stopped() }
    fn close(self) -> Result<(),Error> { Ok(self.close()?) }

    fn publish(&mut self, changes: &[Change]) -> Result<Durability, Error> {
        self.poll_background_checkpoint()?;
        if AutoCheckpointPolicy::default_24x7().should_trigger(
            self.retained_log_files(), self.retained_log_bytes(),
        ) {
            self.start_background_checkpoint()?;
        }
        let mark = self.mark();
        let receipt = match self.commit(mark, changes) {
            // HighWater is checked before publication. Wait for compaction
            // and retry once without changing the expected journal mark.
            Err(JournalError::HighWater) => {
                self.drain_background_checkpoint()?;
                self.checkpoint()?;
                self.commit(mark, changes)?
            }
            result => result?,
        };
        Ok(receipt.durability)
    }

}

enum Plan {
    Replay(Receipt),
    Write(Receipt),
}

#[cfg(test)]
mod tests;
