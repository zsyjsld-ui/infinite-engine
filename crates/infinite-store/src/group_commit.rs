//! First-class Group Commit batcher over `JournalService` / `Journal`.
//!
//! Coalesces many concurrent non-conflicting logical transactions (`Change` sets) into a single
//! sorted `Journal` commit frame (`1` `.txn` write + `1` `fsync`), splitting sub-batches only when
//! two staged transactions touch the exact same `RecordKey` so strict per-transaction sequential
//! semantics are preserved without silent overwrite.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use crate::service::COMMIT_OVERHEAD_BYTES;
use crate::{
    AutoCheckpointPolicy, Change, CommitReceipt, CompletionKind, Journal, JournalError,
    JournalMark, JournalOptions, JournalService, JournalTelemetrySnapshot, Limits, RecordKey,
    Records, ServiceError, ServiceOptions, SubmitError, TRANSACTION_ENVELOPE_BYTES, Ticket,
    encoded_change_bytes,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LogicalTxId(pub u64);

#[derive(Debug)]
pub struct LogicalCommitOutcome {
    pub tx_id: LogicalTxId,
    pub result: Result<CommitReceipt, JournalError>,
}

struct StagedTx {
    tx_id: LogicalTxId,
    changes: Vec<Change>,
    wire_body_bytes: usize,
    mem_body_bytes: usize,
}

struct InFlightBatch {
    tx_ids: Vec<LogicalTxId>,
}

pub struct GroupCommitCoordinator {
    next_tx_id: u64,
    max_staged_txs: usize,
    max_batch_records: usize,
    max_transaction_bytes: usize,
    staged: VecDeque<StagedTx>,
    in_flight: BTreeMap<u64, InFlightBatch>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageError {
    EmptyChanges,
    DuplicateKeyWithinTransaction,
    QueueFull,
    /// This logical transaction cannot fit even in an empty journal service.
    Oversize,
    Closed,
}

impl Default for GroupCommitCoordinator {
    fn default() -> Self {
        Self::new(4096, 2048)
    }
}

fn clone_batch_error(err: &JournalError) -> JournalError {
    match err {
        JournalError::Published { mark, error } => JournalError::Published {
            mark: *mark,
            error: io::Error::new(error.kind(), error.to_string()),
        },
        JournalError::Codec(e) => JournalError::Codec(*e),
        JournalError::Io(e) => JournalError::Io(io::Error::new(e.kind(), e.to_string())),
        JournalError::InvalidOptions => JournalError::InvalidOptions,
        JournalError::ForeignEntry => JournalError::ForeignEntry,
        JournalError::Locked => JournalError::Locked,
        JournalError::MissingCheckpoint => JournalError::MissingCheckpoint,
        JournalError::HighWater => JournalError::HighWater,
        JournalError::LiveLimit => JournalError::LiveLimit,
        JournalError::Stopped => JournalError::Stopped,
        JournalError::CheckpointBusy => JournalError::CheckpointBusy,
        JournalError::ForeignCheckpoint => JournalError::ForeignCheckpoint,
        JournalError::Cleanup { primary, cleanup } => JournalError::Cleanup {
            primary: io::Error::new(primary.kind(), primary.to_string()),
            cleanup: io::Error::new(cleanup.kind(), cleanup.to_string()),
        },
    }
}

impl GroupCommitCoordinator {
    pub fn new(max_staged_txs: usize, max_batch_records: usize) -> Self {
        Self::with_byte_limit(
            max_staged_txs,
            max_batch_records,
            Limits::default().max_transaction_bytes,
        )
    }

    pub fn with_byte_limit(
        max_staged_txs: usize,
        max_batch_records: usize,
        max_transaction_bytes: usize,
    ) -> Self {
        Self {
            next_tx_id: 1,
            max_staged_txs: max_staged_txs.max(1),
            max_batch_records: max_batch_records.clamp(1, 4096),
            max_transaction_bytes: max_transaction_bytes
                .clamp(TRANSACTION_ENVELOPE_BYTES + 4, Limits::default().max_transaction_bytes),
            staged: VecDeque::new(),
            in_flight: BTreeMap::new(),
        }
    }

    pub fn set_max_transaction_bytes(&mut self, max_transaction_bytes: usize) {
        self.max_transaction_bytes = max_transaction_bytes
            .clamp(TRANSACTION_ENVELOPE_BYTES + 4, Limits::default().max_transaction_bytes);
    }

    pub fn max_transaction_bytes(&self) -> usize {
        self.max_transaction_bytes
    }

    pub fn staged_count(&self) -> usize {
        self.staged.len()
    }

    pub fn in_flight_batch_count(&self) -> usize {
        self.in_flight.len()
    }

    /// Stage a logical transaction for coalesced Group Commit.
    pub fn stage(&mut self, changes: Vec<Change>) -> Result<LogicalTxId, StageError> {
        self.stage_checked(changes, None)
    }

    /// Reject transactions which a particular service can never admit, while
    /// retaining FIFO staging during temporary service backpressure.
    pub fn stage_for_service(
        &mut self,
        changes: Vec<Change>,
        service: &JournalService,
    ) -> Result<LogicalTxId, StageError> {
        if !service.accepting() {
            return Err(StageError::Closed);
        }
        self.stage_checked(changes, Some(service))
    }

    fn stage_checked(
        &mut self,
        mut changes: Vec<Change>,
        service: Option<&JournalService>,
    ) -> Result<LogicalTxId, StageError> {
        if changes.is_empty() {
            return Err(StageError::EmptyChanges);
        }
        if self.staged.len() >= self.max_staged_txs {
            return Err(StageError::QueueFull);
        }
        if service.is_some_and(|s| changes.len() > s.max_transaction_records()) {
            return Err(StageError::Oversize);
        }
        changes.sort_by_key(|c| c.key);
        if changes.windows(2).any(|w| w[0].key == w[1].key) {
            return Err(StageError::DuplicateKeyWithinTransaction);
        }
        let mut wire_body_bytes = 0usize;
        let mut mem_body_bytes = 0usize;
        for c in &changes {
            wire_body_bytes = wire_body_bytes
                .saturating_add(encoded_change_bytes(c).unwrap_or(usize::MAX / 2));
            let val_len = c.value.as_ref().map_or(0, |v| v.len());
            if service.is_some_and(|s| val_len > s.max_record_bytes()) {
                return Err(StageError::Oversize);
            }
            mem_body_bytes = mem_body_bytes
                .saturating_add(std::mem::size_of::<Change>())
                .saturating_add(val_len);
        }
        // merge_sorted_changes reserves exactly the sum of the input lengths.
        // Check permanent limits only. Temporary backpressure is handled at flush.
        if let Some(service) = service {
            if TRANSACTION_ENVELOPE_BYTES.saturating_add(wire_body_bytes) > service.max_transaction_bytes()
                || COMMIT_OVERHEAD_BYTES.saturating_add(mem_body_bytes) > service.max_commit_reservation_bytes()
            {
                return Err(StageError::Oversize);
            }
        }
        let id = LogicalTxId(self.next_tx_id);
        self.next_tx_id += 1;
        self.staged.push_back(StagedTx {
            tx_id: id,
            changes,
            wire_body_bytes,
            mem_body_bytes,
        });
        Ok(id)
    }

    fn take_next_coalesced_batch(
        &mut self,
        max_records: usize,
        max_wire_bytes: usize,
        max_mem_bytes: usize,
    ) -> Option<Vec<StagedTx>> {
        let first = self.staged.pop_front()?;
        let mut seen_keys = BTreeSet::<RecordKey>::new();
        let mut total_records = first.changes.len();
        let mut total_wire_bytes =
            TRANSACTION_ENVELOPE_BYTES.saturating_add(first.wire_body_bytes);
        let mut total_mem_bytes = COMMIT_OVERHEAD_BYTES.saturating_add(first.mem_body_bytes);
        for c in &first.changes {
            seen_keys.insert(c.key);
        }
        let mut group = Vec::with_capacity(32);
        group.push(first);

        while let Some(front) = self.staged.front() {
            if total_records.saturating_add(front.changes.len()) > max_records {
                break;
            }
            if total_wire_bytes.saturating_add(front.wire_body_bytes) > max_wire_bytes {
                break;
            }
            if total_mem_bytes.saturating_add(front.mem_body_bytes) > max_mem_bytes {
                break;
            }
            if front.changes.iter().any(|c| seen_keys.contains(&c.key)) {
                break;
            }
            let next = self.staged.pop_front().unwrap();
            total_records += next.changes.len();
            total_wire_bytes = total_wire_bytes.saturating_add(next.wire_body_bytes);
            total_mem_bytes = total_mem_bytes.saturating_add(next.mem_body_bytes);
            for c in &next.changes {
                seen_keys.insert(c.key);
            }
            group.push(next);
        }
        Some(group)
    }

    fn merge_sorted_changes(group: &[StagedTx]) -> (Vec<LogicalTxId>, Vec<Change>) {
        let total_records: usize = group.iter().map(|t| t.changes.len()).sum();
        let mut tx_ids = Vec::with_capacity(group.len());
        let mut merged = Vec::with_capacity(total_records);
        for tx in group {
            tx_ids.push(tx.tx_id);
            merged.extend(tx.changes.iter().cloned());
        }
        merged.sort_by_key(|c| c.key);
        (tx_ids, merged)
    }

    /// Flush staged logical transactions into asynchronous `JournalService` batches (`1` `fsync` per batch).
    /// Returns `(batches_submitted, logical_txs_submitted)`. If `JournalService` is temporarily full,
    /// every unsubmitted transaction is restored to the front of `self.staged` in exact order!
    pub fn flush_to_service(
        &mut self,
        service: &mut JournalService,
    ) -> Result<(usize, usize), SubmitError> {
        let max_records = self.max_batch_records.min(service.max_transaction_records());
        let max_wire_bytes = self
            .max_transaction_bytes
            .min(service.max_transaction_bytes());
        let max_mem_bytes = service.max_commit_reservation_bytes();
        let mut batches = 0usize;
        let mut total_txs = 0usize;
        while let Some(first) = self.staged.front() {
            // Avoid sorting, cloning and restoring a batch when even its head cannot fit.
            if let Err(reason) = service.admit(COMMIT_OVERHEAD_BYTES.saturating_add(first.mem_body_bytes)) {
                return if batches > 0 { Ok((batches, total_txs)) } else { Err(reason) };
            }
            let group = self.take_next_coalesced_batch(max_records, max_wire_bytes, max_mem_bytes)
                .expect("nonempty staging queue");
            let count = group.len();
            let (tx_ids, merged_changes) = Self::merge_sorted_changes(&group);
            match service.try_commit(None, merged_changes) {
                Ok(ticket) => {
                    let _ = Ticket::id(&ticket);
                    self.in_flight
                        .insert(ticket.id(), InFlightBatch { tx_ids });
                    batches += 1;
                    total_txs += count;
                }
                Err(rejected) => {
                    for tx in group.into_iter().rev() {
                        self.staged.push_front(tx);
                    }
                    return if batches > 0 {
                        Ok((batches, total_txs))
                    } else {
                        Err(rejected.reason)
                    };
                }
            }
        }
        Ok((batches, total_txs))
    }

    /// Synchronous Group Commit directly onto an owned `Journal` (useful in CLI tools & benchmarks).
    pub fn flush_sync(&mut self, journal: &mut Journal) -> Vec<LogicalCommitOutcome> {
        let max_records = self.max_batch_records.min(journal.limits().max_transaction_records);
        let max_wire_bytes = self
            .max_transaction_bytes
            .min(journal.limits().max_transaction_bytes);
        let mut out = Vec::new();
        while let Some(group) =
            self.take_next_coalesced_batch(max_records, max_wire_bytes, usize::MAX)
        {
            let (tx_ids, merged_changes) = Self::merge_sorted_changes(&group);
            match journal.commit(journal.mark(), &merged_changes) {
                Ok(receipt) => {
                    for tx_id in tx_ids {
                        out.push(LogicalCommitOutcome {
                            tx_id,
                            result: Ok(receipt),
                        });
                    }
                }
                Err(err) => {
                    for tx_id in tx_ids {
                        out.push(LogicalCommitOutcome {
                            tx_id,
                            result: Err(clone_batch_error(&err)),
                        });
                    }
                    break;
                }
            }
        }
        out
    }

    /// Poll completed `JournalService` batches and expand each batch receipt to all constituent `LogicalTxId`s.
    pub fn poll_service(
        &mut self,
        service: &mut JournalService,
    ) -> Result<Vec<LogicalCommitOutcome>, ServiceError> {
        let mut outcomes = Vec::new();
        loop {
            let comp = match service.try_poll() {
                Ok(Some(comp)) => comp,
                Ok(None) => break,
                Err(_) if !outcomes.is_empty() => break, // deliver collected receipts before reporting worker loss
                Err(error) => return Err(error),
            };
            if let Some(batch) = self.in_flight.remove(&comp.ticket) {
                match comp.kind {
                    CompletionKind::Commit(Ok(receipt)) => {
                        for tx_id in batch.tx_ids {
                            outcomes.push(LogicalCommitOutcome {
                                tx_id,
                                result: Ok(receipt),
                            });
                        }
                    }
                    CompletionKind::Commit(Err(err)) => {
                        for tx_id in batch.tx_ids {
                            outcomes.push(LogicalCommitOutcome {
                                tx_id,
                                result: Err(clone_batch_error(&err)),
                            });
                        }
                    }
                    CompletionKind::Cancelled => {
                        for tx_id in batch.tx_ids {
                            outcomes.push(LogicalCommitOutcome {
                                tx_id,
                                result: Err(JournalError::Stopped),
                            });
                        }
                    }
                    CompletionKind::Checkpoint(_) => {}
                }
            }
        }
        Ok(outcomes)
    }
}

struct SharedHubInner {
    closing: bool,
    service: JournalService,
    batcher: GroupCommitCoordinator,
    owner_by_tx: BTreeMap<LogicalTxId, u64>,
    // Absent = untouched, None = shared writes since opening, Some = exclusive
    // writer. A detached writer cannot hand the stale opening snapshot to another.
    tables: BTreeMap<u16, Option<u64>>,
    preloaded: bool,
    client_inboxes: BTreeMap<u64, VecDeque<LogicalCommitOutcome>>,
}

/// Multi-subsystem single-node shared `JournalService` + `GroupCommitCoordinator` hub.
/// Allows `RealmBusinessService` (tables `< 200`) and `DurableSovereignLedger` (`NF01` tables `201..=204`)
/// to share ONE `Journal` / ONE `IWLOCK1` lock / ONE `JournalService` worker, coalescing cross-subsystem
/// commits into a single `.txn` `fsync` while demultiplexing `LogicalCommitOutcome` receipts per client
/// without cross-caller receipt stealing!
pub struct SharedJournalHub {
    next_client_id: AtomicU64,
    inner: Mutex<SharedHubInner>,
}

impl SharedJournalHub {
    pub fn from_service(service: JournalService, batcher: GroupCommitCoordinator) -> Arc<Self> {
        Arc::new(Self {
            next_client_id: AtomicU64::new(1),
            inner: Mutex::new(SharedHubInner {
                closing: false,
                // Work supplied by an external coordinator predates our table tracking.
                preloaded: service.outstanding() != 0 || !batcher.in_flight.is_empty()
                    || !batcher.staged.is_empty(),
                service,
                batcher,
                owner_by_tx: BTreeMap::new(),
                tables: BTreeMap::new(),
                client_inboxes: BTreeMap::new(),
            }),
        })
    }

    pub fn open_or_create(
        directory: impl AsRef<std::path::Path>,
        history_id: [u8; 16],
        j_opts: JournalOptions,
        s_opts: ServiceOptions,
        auto_checkpoint: AutoCheckpointPolicy,
    ) -> Result<(Arc<Self>, Records), JournalError> {
        let dir = directory.as_ref();
        let has_checkpoint = dir.exists()
            && std::fs::read_dir(dir)
                .map(|mut it| {
                    it.any(|e| {
                        e.ok()
                            .and_then(|f| f.file_name().into_string().ok())
                            .is_some_and(|n| n.ends_with(".checkpoint"))
                    })
                })
                .unwrap_or(false);
        let journal = if has_checkpoint {
            Journal::open_with_lease_recovery(dir, j_opts, std::time::Duration::from_secs(15))?
        } else {
            if let Some(parent) = dir.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if dir.exists() && std::fs::read_dir(dir)?.next().is_none() {
                std::fs::remove_dir(dir)?;
            }
            Journal::create(dir, history_id, j_opts)?
        };
        if journal.mark().history != history_id {
            return Err(JournalError::Codec(crate::StoreError::WrongHistory));
        }
        let initial_records = journal.records().clone();
        let service = JournalService::start_with_auto_checkpoint(journal, s_opts, auto_checkpoint)
            .map_err(|_| JournalError::Stopped)?;
        Ok((
            Self::from_service(service, GroupCommitCoordinator::default()),
            initial_records,
        ))
    }

    pub fn register_client(self: &Arc<Self>) -> SharedStoreClient {
        let client_id = self.next_client_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut inner) = self.inner.lock() {
            inner.client_inboxes.insert(client_id, VecDeque::new());
        }
        SharedStoreClient {
            registration: Arc::new(ClientRegistration { client_id, hub: Arc::clone(self) }),
        }
    }

    pub fn confirmed_mark(&self) -> JournalMark {
        self.inner
            .lock()
            .expect("shared journal hub lock")
            .service
            .confirmed_mark()
    }

    pub fn telemetry(&self) -> JournalTelemetrySnapshot {
        self.inner
            .lock()
            .expect("shared journal hub lock")
            .service
            .telemetry()
    }

    pub fn request_checkpoint(&self) -> Result<u64, SubmitError> {
        let mut inner = self.inner.lock().expect("shared journal hub lock");
        if inner.closing {
            return Err(SubmitError::Closed);
        }
        inner.service.try_checkpoint().map(|t| t.id())
    }

    fn pump_locked(inner: &mut SharedHubInner) -> Result<(), ServiceError> {
        let outcomes = inner.batcher.poll_service(&mut inner.service)?;
        for outcome in outcomes {
            if let Some(owner) = inner.owner_by_tx.remove(&outcome.tx_id) {
                if let Some(inbox) = inner.client_inboxes.get_mut(&owner) {
                    inbox.push_back(outcome);
                }
            }
        }
        Ok(())
    }

    /// Stop admission and drain accepted writes. Blocking lifecycle operation.
    /// Callers still need to inspect their individual commit outcomes after shutdown.
    pub fn shutdown(&self) -> Result<(), ServiceError> {
        loop {
            let mut guard = self.inner.lock().expect("shared journal hub lock");
            let inner = &mut *guard;
            inner.closing = true;
            let result = Self::pump_locked(inner).and_then(|()| {
                match inner.batcher.flush_to_service(&mut inner.service) {
                    Ok(_) | Err(SubmitError::Full) => Ok(()),
                    Err(reason) => Err(ServiceError::Submission(reason)),
                }
            });
            if result.is_err() || inner.batcher.staged_count() == 0 {
                // The worker uses an unbounded receipt channel. Join before the final
                // poll so all accepted service requests have an observable outcome.
                let worker = inner.service.finish_worker();
                let receipts = Self::pump_locked(inner);
                return result.and(worker).and(receipts);
            }
            drop(guard);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
}

struct ClientRegistration {
    client_id: u64,
    hub: Arc<SharedJournalHub>,
}

impl Drop for ClientRegistration {
    fn drop(&mut self) {
        // A detached client no longer consumes receipts. Accepted writes stay
        // in the hub and are still persisted, including during shutdown.
        if let Ok(mut inner) = self.hub.inner.lock() {
            inner.client_inboxes.remove(&self.client_id);
        }
    }
}

#[derive(Clone)]
pub struct SharedStoreClient {
    registration: Arc<ClientRegistration>,
}

impl SharedStoreClient {
    pub fn hub(&self) -> &Arc<SharedJournalHub> {
        &self.registration.hub
    }

    /// Bind a projection built from the opening snapshot to a dedicated client.
    /// The claim lasts until the hub is reopened, even if the client disconnects.
    /// Never let a second projection replay the same snapshot or steal receipts.
    /// Verify the projection against the recovered journal before granting
    /// ownership. A stale snapshot must not prevent a later correct mount.
    pub fn claim_initial_tables(&mut self, tables: &[u16], rows: &Records) -> Result<(), StageError> {
        let registration = Arc::get_mut(&mut self.registration).ok_or(StageError::Closed)?;
        let id = registration.client_id;
        let available = |inner: &SharedHubInner| {
            !inner.closing && !inner.preloaded && inner.service.accepting()
                && tables.iter().all(|table| !inner.tables.contains_key(table))
                && !inner.owner_by_tx.values().any(|owner| *owner == id)
                && inner.client_inboxes.get(&id).is_some_and(VecDeque::is_empty)
        };
        let reply = {
            let inner = registration.hub.inner.lock().expect("shared journal hub lock");
            if !available(&inner) {
                return Err(StageError::Closed);
            }
            inner.service.inspect_tables(tables).ok_or(StageError::Closed)?
        };
        // Do not block unrelated clients on recovery or a pending disk write.
        let expected = crate::service::table_digest(rows, tables);
        if reply.recv_timeout(std::time::Duration::from_secs(5)).ok() != Some(expected) {
            return Err(StageError::Closed);
        }
        let mut inner = registration.hub.inner.lock().expect("shared journal hub lock");
        if !available(&inner) {
            return Err(StageError::Closed);
        }
        for &table in tables {
            inner.tables.insert(table, Some(id));
        }
        Ok(())
    }

    pub fn stage(&self, changes: Vec<Change>) -> Result<LogicalTxId, StageError> {
        let mut guard = self.hub().inner.lock().expect("shared journal hub lock");
        let inner = &mut *guard;
        let id = self.registration.client_id;
        if inner.closing || changes.iter().any(|c| {
            matches!(inner.tables.get(&c.key.table), Some(Some(owner)) if *owner != id)
        }) {
            return Err(StageError::Closed);
        }
        let tx_id = inner.batcher.stage_for_service(changes, &inner.service)?;
        // Record successful admission under the same lock, before any flush.
        let staged = inner.batcher.staged.back().expect("just staged a transaction");
        for change in &staged.changes {
            inner.tables.entry(change.key.table).or_insert(None);
        }
        inner.owner_by_tx.insert(tx_id, id);
        Ok(tx_id)
    }

    pub fn flush_batches(&self) -> Result<(usize, usize), SubmitError> {
        let mut guard = self.hub().inner.lock().expect("shared journal hub lock");
        let inner = &mut *guard;
        inner.batcher.flush_to_service(&mut inner.service)
    }

    pub fn poll_outcomes(&self) -> Result<Vec<LogicalCommitOutcome>, ServiceError> {
        let mut guard = self.hub().inner.lock().expect("shared journal hub lock");
        let inner = &mut *guard;
        let result = SharedJournalHub::pump_locked(inner);
        let inbox = inner
            .client_inboxes
            .entry(self.registration.client_id)
            .or_default();
        if inbox.is_empty() {
            result?;
        }
        Ok(inbox.drain(..).collect())
    }

    pub fn confirmed_mark(&self) -> JournalMark {
        self.hub().confirmed_mark()
    }

    pub fn telemetry(&self) -> JournalTelemetrySnapshot {
        self.hub().telemetry()
    }

    pub fn request_checkpoint(&self) -> Result<u64, SubmitError> {
        self.hub().request_checkpoint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AutoCheckpointPolicy, JournalOptions, ServiceOptions, inspect_writer_lock, recover};
    use std::{fs, path::PathBuf, time::Duration};

    fn temp_dir(label: &str) -> PathBuf {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.local/server-core/m6/test-data");
        fs::create_dir_all(&root).unwrap();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        root.join(format!("gc-{label}-{}-{stamp}", std::process::id()))
    }

    fn change(size: usize) -> Change {
        Change {
            key: RecordKey { table: 1, id: 1 },
            value: Some(vec![7; size].into()),
        }
    }

    #[test]
    fn shared_hub_rejects_oversize_and_drains_accepted_writes() {
        let path = temp_dir("drain");
        let opts = JournalOptions::default();
        let journal = Journal::create(&path, [0x31; 16], opts).unwrap();
        let service = JournalService::start(
            journal,
            ServiceOptions { outstanding: 1, retained_bytes: 256 },
        ).unwrap();
        let hub = SharedJournalHub::from_service(service, GroupCommitCoordinator::default());
        let client = hub.register_client();
        assert_eq!(client.stage(vec![change(1024)]), Err(StageError::Oversize));
        let ids: Vec<_> = (1..=8).map(|n| client.stage(vec![change(n)]).unwrap()).collect();
        hub.shutdown().unwrap();
        assert_eq!(client.stage(vec![change(1)]), Err(StageError::Closed));
        assert_eq!(client.request_checkpoint(), Err(SubmitError::Closed));
        let outcomes = client.poll_outcomes().unwrap();
        assert_eq!(outcomes.iter().map(|o| o.tx_id).collect::<Vec<_>>(), ids);
        assert!(outcomes.iter().all(|o| o.result.is_ok()));
        assert_eq!(recover(&path, opts).unwrap().mark.sequence, 8);
    }

    #[test]
    fn service_staging_checks_record_count_value_size_and_encoded_size() {
        let path = temp_dir("limits");
        let mut opts = JournalOptions::default();
        opts.limits.max_transaction_records = 2;
        opts.limits.max_record_bytes = 16;
        opts.limits.max_transaction_bytes = TRANSACTION_ENVELOPE_BYTES + 20;
        let journal = Journal::create(&path, [0x34; 16], opts).unwrap();
        let service = JournalService::start(journal, ServiceOptions::default()).unwrap();
        let mut batcher = GroupCommitCoordinator::default();
        let mut second = change(8);
        second.key.id = 2;
        let mut third = change(1);
        third.key.id = 3;
        for rejected in [vec![change(1), second.clone(), third], vec![change(17)], vec![change(8), second]] {
            assert_eq!(batcher.stage_for_service(rejected, &service), Err(StageError::Oversize));
        }
        assert_eq!(batcher.staged_count(), 0);
        assert_eq!(batcher.stage_for_service(vec![change(16)], &service), Ok(LogicalTxId(1)));
    }

    #[test]
    fn last_client_handle_releases_inbox_without_cancelling_writes() {
        let path = temp_dir("detach");
        let opts = JournalOptions::default();
        let journal = Journal::create(&path, [0x33; 16], opts).unwrap();
        let service = JournalService::start(journal, ServiceOptions::default()).unwrap();
        let hub = SharedJournalHub::from_service(service, GroupCommitCoordinator::default());
        let client = hub.register_client();
        let other = client.clone();
        client.stage(vec![change(8)]).unwrap();
        drop(client);
        assert_eq!(hub.inner.lock().unwrap().client_inboxes.len(), 1);
        drop(other);
        assert!(hub.inner.lock().unwrap().client_inboxes.is_empty());
        hub.shutdown().unwrap();
        assert!(hub.inner.lock().unwrap().owner_by_tx.is_empty());
        assert_eq!(recover(&path, opts).unwrap().mark.sequence, 1);
    }

    #[test]
    fn table_claim_checks_the_exact_rows_without_consuming_unrelated_receipts() {
        let path = temp_dir("table-claim");
        let key = RecordKey { table: 2, id: u64::MAX };
        let mut rows = Records::from([(key, Arc::from([3]))]);
        let journal = Journal::create_with_records(
            &path, [0x35; 16], rows.clone(), JournalOptions::default(),
        ).unwrap();
        let service = JournalService::start(journal, ServiceOptions::default()).unwrap();
        let hub = SharedJournalHub::from_service(service, GroupCommitCoordinator::default());
        let writer = hub.register_client();
        let tx = writer.stage(vec![change(8)]).unwrap();
        writer.flush_batches().unwrap();
        let mut reader = hub.register_client();
        rows.insert(key, Arc::from([4]));
        assert_eq!(reader.claim_initial_tables(&[2], &rows), Err(StageError::Closed));
        rows.insert(key, Arc::from([3]));
        reader.claim_initial_tables(&[2], &rows).unwrap();
        assert_eq!(writer.stage(vec![Change { key, value: None }]), Err(StageError::Closed));
        hub.shutdown().unwrap();
        let outcomes = writer.poll_outcomes().unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].tx_id, tx);
        assert!(outcomes[0].result.is_ok());
        assert!(reader.poll_outcomes().unwrap().is_empty());
    }

    #[test]
    fn shutdown_reports_permanently_rejected_preloaded_batch() {
        let path = temp_dir("rejected");
        let journal = Journal::create(&path, [0x32; 16], JournalOptions::default()).unwrap();
        let service = JournalService::start(
            journal,
            ServiceOptions { outstanding: 1, retained_bytes: 256 },
        ).unwrap();
        let mut batcher = GroupCommitCoordinator::default();
        batcher.stage(vec![change(1024)]).unwrap();
        let hub = SharedJournalHub::from_service(service, batcher);
        assert_eq!(hub.register_client().claim_initial_tables(&[1], &Records::new()), Err(StageError::Closed));
        assert!(matches!(hub.shutdown(), Err(ServiceError::Submission(SubmitError::Oversize))));
    }

    #[test]
    fn group_commit_auto_splits_batches_at_max_transaction_bytes_and_retained_bytes() {
        let path = temp_dir("byte-split");
        let opts = JournalOptions::default();
        let journal = Journal::create(&path, [0x21; 16], opts).unwrap();
        // Configure `retained_bytes = 2 MiB` (< `4 MiB` `max_transaction_bytes`) AND stage 100 × 45 KiB (~4.5 MiB)!
        let mut service = JournalService::start_with_auto_checkpoint(
            journal,
            ServiceOptions {
                outstanding: 16,
                retained_bytes: 2 * 1024 * 1024,
            },
            AutoCheckpointPolicy::default_24x7(),
        )
        .unwrap();
        let mut gc = GroupCommitCoordinator::default();
        let payload: std::sync::Arc<[u8]> = vec![0xABu8; 45 * 1024].into();
        for i in 1..=100u64 {
            gc.stage(vec![Change {
                key: RecordKey { table: 7, id: i },
                value: Some(payload.clone()),
            }])
            .unwrap();
        }

        let mut ok_count = 0usize;
        while gc.staged_count() > 0 || gc.in_flight_batch_count() > 0 {
            let _ = gc.flush_to_service(&mut service);
            for out in gc.poll_service(&mut service).unwrap() {
                assert!(out.result.is_ok(), "unexpected batch error: {:?}", out.result);
                ok_count += 1;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(ok_count, 100);
        service.shutdown().worker.unwrap();
        let rec = recover(&path, opts).unwrap();
        assert_eq!(rec.records.len(), 100);
        assert!(rec.mark.sequence >= 3, "4.5 MiB across 2 MiB limit must split into >= 3 commits");
        let _ = fs::remove_dir_all(&path);
    }

    #[test]
    fn an_idle_live_writer_outlives_the_recovery_timeout() {
        let path = temp_dir("idle-lock");
        let opts = JournalOptions::default();
        let mut writer = Journal::create(&path, [0x45; 16], opts).unwrap();
        let lease = inspect_writer_lock(&path).unwrap().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let timeout = Duration::from_millis(1);
        assert!(matches!(
            Journal::open_with_lease_recovery(&path, opts, timeout),
            Err(JournalError::Locked)
        ));
        assert_eq!(inspect_writer_lock(&path).unwrap().unwrap().lease_nonce, lease.lease_nonce);
        let mark = writer.commit(writer.mark(), &[change(8)]).unwrap().mark;
        writer.close().unwrap();
        let reopened = Journal::open(&path, opts).unwrap();
        assert_eq!(reopened.mark(), mark);
        reopened.close().unwrap();
    }

    #[test]
    fn writer_lock_lease_heartbeat_protects_live_writer_and_recovers_expired_crash_lock() {
        let path = temp_dir("lease-lock");
        let opts = JournalOptions::default();
        let j = Journal::create(&path, [0x44; 16], opts).unwrap();
        let lease = inspect_writer_lock(&path).unwrap().unwrap();
        assert_eq!(lease.pid, std::process::id());
        assert!(lease.lease_nonce != 0);

        // Live lock within timeout MUST NOT be stolen!
        assert!(matches!(
            Journal::open_with_lease_recovery(&path, opts, Duration::from_secs(10)),
            Err(JournalError::Locked)
        ));
        j.close().unwrap();

        // Simulate a crashed process leaving a stale `writer.lock` from 60s ago:
        let stale_ms = lease.heartbeat_unix_ms.saturating_sub(60_000);
        fs::write(
            path.join("writer.lock"),
            format!("IWLOCK1 pid=999999 nonce=77 hb_ms={stale_ms}\n"),
        )
        .unwrap();
        // Default `Journal::open` still enforces strict operator lock check (`Locked`),
        // while `open_with_lease_recovery` verifies staleness and recovers cleanly!
        assert!(matches!(Journal::open(&path, opts), Err(JournalError::Locked)));
        let recovered_j =
            Journal::open_with_lease_recovery(&path, opts, Duration::from_secs(5)).unwrap();
        recovered_j.close().unwrap();
        let _ = fs::remove_dir_all(&path);
    }

    #[test]
    fn shared_journal_hub_coalesces_cross_client_commits_into_one_fsync_without_stealing_receipts() {
        let path = temp_dir("shared-hub");
        let opts = JournalOptions::default();
        let (hub, initial) = SharedJournalHub::open_or_create(
            &path,
            [0x55; 16],
            opts,
            ServiceOptions::default(),
            AutoCheckpointPolicy::default_24x7(),
        )
        .unwrap();
        assert!(initial.is_empty());

        let client_a = hub.register_client();
        let client_b = hub.register_client();

        let tx_a = client_a
            .stage(vec![Change {
                key: RecordKey { table: 1, id: 10 },
                value: Some(b"realm-business".as_slice().into()),
            }])
            .unwrap();
        let tx_b = client_b
            .stage(vec![Change {
                key: RecordKey { table: 201, id: 20 },
                value: Some(b"sovereign-nf01".as_slice().into()),
            }])
            .unwrap();

        let (batches, txs) = client_a.flush_batches().unwrap();
        assert_eq!(batches, 1, "non-conflicting cross-table commits must coalesce into 1 WAL batch");
        assert_eq!(txs, 2);

        let mut got_a = Vec::new();
        let mut got_b = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while (got_a.is_empty() || got_b.is_empty()) && std::time::Instant::now() < deadline {
            // Poll `client_b` FIRST to prove `client_b` does NOT steal `client_a`'s receipt!
            got_b.extend(client_b.poll_outcomes().unwrap());
            got_a.extend(client_a.poll_outcomes().unwrap());
            std::thread::sleep(Duration::from_millis(2));
        }

        assert_eq!(got_a.len(), 1);
        assert_eq!(got_b.len(), 1);
        assert_eq!(got_a[0].tx_id, tx_a);
        assert_eq!(got_b[0].tx_id, tx_b);
        let receipt_a = got_a[0].result.as_ref().unwrap();
        let receipt_b = got_b[0].result.as_ref().unwrap();
        assert_eq!(
            receipt_a.mark, receipt_b.mark,
            "both subsystems must share the exact same single-fsync WAL mark"
        );
        assert_eq!(receipt_a.mark.sequence, 1);

        hub.shutdown().unwrap();
        let rec = recover(&path, opts).unwrap();
        assert_eq!(rec.mark.sequence, 1);
        assert_eq!(rec.records.len(), 2);
        let _ = fs::remove_dir_all(&path);
    }

    #[cfg(feature = "fault-injection")]
    #[test]
    fn published_error_propagates_to_every_constituent_transaction_in_coalesced_batch() {
        let path = temp_dir("published-all");
        let opts = JournalOptions::default();
        let mut j = Journal::create(&path, [0x77; 16], opts).unwrap();
        j.set_fault_hook(Some(std::sync::Arc::new(|p| {
            if p.stage == crate::IoStage::BeforeDirectorySync {
                Err(io::Error::other("dir sync failed after rename"))
            } else {
                Ok(())
            }
        })));
        let mut gc = GroupCommitCoordinator::default();
        let t1 = gc
            .stage(vec![Change {
                key: RecordKey { table: 1, id: 1 },
                value: Some(b"one".as_slice().into()),
            }])
            .unwrap();
        let t2 = gc
            .stage(vec![Change {
                key: RecordKey { table: 1, id: 2 },
                value: Some(b"two".as_slice().into()),
            }])
            .unwrap();
        let t3 = gc
            .stage(vec![Change {
                key: RecordKey { table: 1, id: 3 },
                value: Some(b"three".as_slice().into()),
            }])
            .unwrap();
        let outcomes = gc.flush_sync(&mut j);
        assert_eq!(outcomes.len(), 3);
        assert_eq!(outcomes[0].tx_id, t1);
        assert_eq!(outcomes[1].tx_id, t2);
        assert_eq!(outcomes[2].tx_id, t3);
        for o in &outcomes {
            assert!(
                matches!(o.result, Err(JournalError::Published { mark, .. }) if mark.sequence == 1),
                "every tx in batch must receive Published, got {:?}",
                o.result
            );
        }
        j.close().unwrap();
        let _ = fs::remove_dir_all(&path);
    }
}
