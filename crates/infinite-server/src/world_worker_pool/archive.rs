//! Offline archives share a bounded worker pool. Each map owns its journal
//! and keeps the resident image until the matching commit completes.
mod checkpoints;
mod disk;
mod replica;
mod writer;
use writer::Writers;
use crate::capacity::storage::{Gauge, READS_PER_MAP, memory::{Budget, Pending, Reservation}};
use super::{BattleWorldShard, ShardAccount};
use disk::Disk;
use infinite_cluster::{ChannelId, MapId};
use infinite_runtime::{ControlToken, OfflinePlayer};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Path, PathBuf},
    time::{Duration, Instant},
    sync::{Arc, mpsc::{self, Receiver, TryRecvError, TrySendError}},
};

pub(super) enum Source {
    Direct,
    Host(Option<ArchiveImage>),
}

pub(crate) struct ArchiveImage {
    shard_id: u64,
    identity: ShardAccount,
    token: ControlToken,
    digest: Option<[u8; 32]>,
    state: Result<Arc<OfflinePlayer>, String>,
}

pub(crate) enum ArchiveLookup {
    Warm(ArchiveImage),
    Cold(ArchiveRead),
}

pub(crate) struct ArchiveRead {
    pub(crate) limit: Arc<tokio::sync::Semaphore>,
    gauge: Option<Arc<Gauge>>,
    dir: PathBuf,
    shard_id: u64,
    entry: Cold,
}

impl ArchiveRead {
    pub(crate) fn read(self) -> ArchiveImage {
        let _timer = self.gauge.as_ref().and_then(|g| g.reading());
        ArchiveImage {
            shard_id: self.shard_id, identity: self.entry.identity(),
            token: self.entry.token(), digest: Some(self.entry.digest()),
            state: self.entry.read(&self.dir).map(Arc::new),
        }
    }
}

type Images = BTreeMap<u64, (ControlToken, Arc<OfflinePlayer>)>;
const BATCH: usize = 32;
const BURST: usize = 4 * BATCH;
// Critical transactions accept at most 64 updates. Do not make quorum
// confirmation depend on a larger local packing limit.
const REPLICATED_BURST: usize = 64;

#[derive(Clone)]
enum Cold {
    Disk(Entry),
    Replica(Arc<replica::Shared>),
}

impl Cold {
    fn identity(&self) -> ShardAccount {
        match self { Self::Disk(e) => e.identity, Self::Replica(e) => e.identity }
    }

    fn token(&self) -> ControlToken {
        match self { Self::Disk(e) => e.token, Self::Replica(e) => e.token }
    }

    fn digest(&self) -> [u8; 32] {
        match self { Self::Disk(e) => e.digest, Self::Replica(e) => e.digest }
    }

    fn read(&self, dir: &Path) -> Result<OfflinePlayer, String> {
        match self { Self::Disk(e) => e.read(dir), Self::Replica(e) => e.read() }
    }
}

#[derive(Clone, Copy)]
struct Entry {
    // Receipt-only tag. Both kinds use the same on-disk recovery format.
    checkpoint: bool,
    identity: ShardAccount,
    token: ControlToken,
    digest: [u8; 32],
    origin_ms: u64,
    file: u64,
    offset: u32,
    len: u32,
}

struct Write {
    checkpoint: bool,
    id: u64,
    identity: ShardAccount,
    token: ControlToken,
    clock_ms: u64,
    queued_at: Instant,
    state: Arc<OfflinePlayer>,
    pending: Option<Pending>,
}

struct Batch {
    disk: Disk,
    jobs: Vec<Write>,
    reply: mpsc::Sender<Receipt>,
}

struct Saved {
    processed: usize,
    entries: Vec<(u64, Entry)>,
}

struct Receipt {
    disk: Disk,
    jobs: Vec<Write>,
    result: Result<Saved, String>,
    wait: Duration,
    elapsed: Duration,
}

struct Flight {
    rx: Receiver<Receipt>,
    count: usize,
    oldest: Instant,
}

fn millis(d: Duration) -> u64 { d.as_millis().min(u128::from(u64::MAX)) as u64 }

/// Per-shard snapshot. Pending writes can include an older generation of a
/// player already back online. Only resident images contribute to warm bytes.
#[derive(Clone, Debug)]
pub struct OfflineArchiveStats {
    pub resident: usize,
    pub archived: usize,
    pub pending: usize,
    /// Includes time waiting in the shard, in the shared queue and in I/O.
    pub oldest_pending_ms: u64,
    pub writer_threads: usize,
    /// Number of polls deferred because the shared queue was saturated.
    pub queue_full: u64,
    pub last_queue_ms: u64,
    pub last_write_ms: u64,
    /// Final retirements only. Live checkpoints never evict an image.
    pub confirmed: u64,
    pub checkpoints_written: u64,
    pub checkpoints_unchanged: u64,
    pub checkpoint_capture_errors: u64,
    /// Live/grace players awaiting first coverage of this session.
    pub awaiting_checkpoint: usize,
    /// Oldest coverage age, or time since admission if not yet covered.
    pub oldest_checkpoint_ms: u64,
    pub restored: u64,
    pub read_errors: u64,
    pub last_error: Option<String>,
}

/// Open one directory for exactly one map and channel. Prepare the archive
/// before mounting a shard. Opening an existing archive never creates it.
pub struct OfflineArchive {
    pub(crate) map: MapId,
    pub(crate) channel: ChannelId,
    hash: [u8; 32],
    dir: PathBuf,
    cold: BTreeMap<u64, Cold>,
    shared_index_bytes: usize,
    pub(crate) authority: Option<Arc<crate::quorum::Fence>>,
    checkpoints: checkpoints::Checkpoints,
    disk: Option<Disk>,
    metadata_bytes: usize,
    queued: BTreeMap<u64, Write>,
    order: VecDeque<u64>,
    flight: Option<Flight>,
    queue_full: u64,
    last_queue_ms: u64,
    last_write_ms: u64,
    confirmed: u64,
    restored: u64,
    read_errors: u64,
    error: Option<String>,
    retry_at: Option<Instant>,
    failures: u32,
    writer: Writers,
    // Only the awaiting unload future owns the strong reference. Dropping
    // or cancelling it immediately restores admission without taking a lock.
    drain: std::sync::Weak<()>,
    gauge: Option<Arc<Gauge>>,
    budget: Option<Arc<Budget>>,
    reservations: BTreeMap<u64, Reservation>,
    reads: Arc<tokio::sync::Semaphore>,
}

impl OfflineArchive {
    /// Create a new archive. Supply a unique, stable, nonzero history ID.
    pub fn create(path: impl AsRef<Path>, history: [u8; 16], map: MapId, channel: ChannelId,
        map_hash: [u8; 32]) -> Result<Self, String> {
        Self::prepare(path.as_ref(), history, map, channel, map_hash, true)?
            .ok_or_else(|| "offline index: Locked".into())
    }

    pub fn open(path: impl AsRef<Path>, history: [u8; 16], map: MapId, channel: ChannelId,
        map_hash: [u8; 32]) -> Result<Self, String> {
        Self::prepare(path.as_ref(), history, map, channel, map_hash, false)?
            .ok_or_else(|| "offline index: Locked".into())
    }

    /// Reopen an existing archive after a process restart. Wait only for
    /// writer exclusion, including the existing stale-lease safety interval.
    /// Never initialize missing data or retry an invalid journal as a lock.
    pub async fn open_after_restart(path: impl AsRef<Path>, history: [u8; 16], map: MapId,
        channel: ChannelId, map_hash: [u8; 32], limit: Duration) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        let work = async {
            let mut delay = Duration::from_millis(100);
            loop {
                let dir = path.clone();
                let result = tokio::task::spawn_blocking(move ||
                    Self::prepare(&dir, history, map, channel, map_hash, false)
                ).await.map_err(|e| format!("archive recovery task: {e}"))??;
                if let Some(archive) = result { return Ok(archive); }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(2));
            }
        };
        tokio::time::timeout(limit, work).await.map_err(|_| "archive recovery timed out")?
    }

    fn prepare(path: &Path, history: [u8; 16], map: MapId, channel: ChannelId,
        hash: [u8; 32], create: bool) -> Result<Option<Self>, String> {
        let writer = Writers::shared()?;
        let Some((disk, cold)) = Disk::open(path, history, map, channel, hash, create)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            authority:None,
            checkpoints: checkpoints::Checkpoints::default(),
            drain: std::sync::Weak::new(),
            budget: None, reservations: BTreeMap::new(),
            gauge: None, reads: Arc::new(tokio::sync::Semaphore::new(READS_PER_MAP)),
            map, channel, hash, dir: disk.dir.clone(), cold, shared_index_bytes: 0, metadata_bytes: disk.metadata_bytes(), disk: Some(disk),
            queued: BTreeMap::new(), order: VecDeque::new(), flight: None,
            queue_full: 0, last_queue_ms: 0, last_write_ms: 0,
            confirmed: 0, restored: 0, read_errors: 0, error: None, retry_at: None, failures: 0, writer,
        }))
    }

    /// Minimum session epoch for a newly opened shard. The unified host
    /// applies this floor automatically before issuing admission tokens.
    pub fn next_epoch(&self) -> Result<u64, String> {
        self.cold.values().map(|e| e.token().epoch).max().unwrap_or(0)
            .checked_add(1).ok_or_else(|| "offline epoch exhausted".into())
    }

    fn remove_cold(&mut self, id: u64) -> bool {
        let Some(entry) = self.cold.remove(&id) else { return false };
        if let Cold::Replica(row) = entry {
            self.shared_index_bytes -= row.retained_bytes();
        }
        true
    }

    pub(super) fn queue(&mut self, id: u64, identity: ShardAccount, token: ControlToken,
        clock_ms: u64, state: Arc<OfflinePlayer>) {
        self.checkpoints.retire(id);
        self.publish_coverage();
        self.remove_cold(id);
        self.enqueue(id, identity, token, clock_ms, state, false);
        self.publish_backlog();
    }

    fn enqueue(&mut self, id: u64, identity: ShardAccount, token: ControlToken,
        clock_ms: u64, state: Arc<OfflinePlayer>, checkpoint: bool) {
        // A hot account replaces its payload without overtaking older work.
        let bytes = || state.retained_bytes() + std::mem::size_of::<Write>()
            + std::mem::size_of::<(u64, ControlToken, Arc<OfflinePlayer>)>();
        if let Some(job) = self.queued.get_mut(&id) {
            if let Some(pending) = &mut job.pending { pending.resize(bytes()); }
            job.checkpoint = checkpoint;
            job.token = token;
            job.identity = identity;
            job.clock_ms = clock_ms;
            job.state = state;
        } else {
            let pending = self.budget.as_ref().map(|b| b.pending(bytes()));
            self.order.push_back(id);
            self.queued.insert(id, Write {
                checkpoint, id, identity, token, clock_ms, queued_at: Instant::now(), state, pending,
            });
        }
    }

    pub(super) fn set_checkpoint_pressure(&mut self, pressured: bool) {
        self.checkpoints.pressured = pressured;
    }

    fn backlog(&self) -> (usize, Option<Instant>) {
        let n = self.queued.len() + self.flight.as_ref().map_or(0, |f| f.count);
        let oldest = self.flight.as_ref().map(|f| f.oldest)
            .or_else(|| self.order.front().map(|id| self.queued[id].queued_at));
        (n, oldest)
    }

    fn publish_coverage(&self) {
        if let Some(gauge) = &self.gauge {
            gauge.coverage(self.checkpoints.unprotected, self.checkpoints.oldest());
        }
    }

    fn publish_backlog(&self) {
        if let Some(gauge) = &self.gauge {
            let (n, oldest) = self.backlog();
            gauge.update(n, oldest, self.error.is_some());
        }
    }

    pub(super) fn load(&mut self, shard_id: u64, token: ControlToken, source: Source,
        warm: Option<ControlToken>) -> Result<Option<Arc<OfflinePlayer>>, String> {
        let id = token.id;
        let Some(entry) = self.cold.get(&id) else {
            if let Source::Host(Some(image)) = source {
                // A newer admission can consume the image while an earlier
                // read is pending. Never let that completion replace it.
                if image.shard_id != shard_id || warm != Some(image.token) {
                    return Err("archived session already superseded".into());
                }
            }
            return Ok(None);
        };
        if entry.token().id != id || entry.token().epoch >= token.epoch {
            return Err("stale or mismatched archived session".into());
        }
        let result = match source {
            Source::Direct => entry.read(&self.dir).map(Arc::new),
            Source::Host(Some(image)) if image.shard_id == shard_id && image.token == entry.token()
                && image.identity == entry.identity() && image.digest.is_none_or(|d| d == entry.digest()) => image.state,
            Source::Host(_) => return Err("archived generation changed during admission".into()),
        };
        if result.is_err() { self.read_errors = self.read_errors.saturating_add(1); }
        result.map(Some)
    }

    // The reservation is local until the entire player admission succeeds.
    // A retained or dirty player already owns one, even during an old write.
    pub(super) fn check_authority(&self) -> Result<(),String> {
        if self.authority.as_ref().is_some_and(|a| !a.valid()) {
            return Err("archive authority lost".into());
        }
        Ok(())
    }

    pub(super) fn reserve(&self, id: u64) -> Result<Option<Reservation>, String> {
        self.check_authority()?;
        if self.drain.strong_count() > 0 { return Err("archive draining".into()); }
        if self.reservations.contains_key(&id) { return Ok(None); }
        self.budget.as_ref().map(|b| b.reserve()).transpose()
    }

    pub(super) fn admitted(&mut self, token: ControlToken, reservation: Option<Reservation>) {
        let id = token.id;
        self.checkpoints.admit(token, self.map, self.channel);
        self.publish_coverage();
        if let Some(r) = reservation { self.reservations.insert(id, r); }
        if self.remove_cold(id) {
            self.restored = self.restored.saturating_add(1);
        }
    }

    pub(super) fn retained_bytes(&self) -> usize {
        use std::mem::size_of;
        size_of::<Self>() + self.checkpoints.retained_bytes() + self.metadata_bytes + self.shared_index_bytes
            + self.cold.len() * size_of::<(u64, Cold)>()
            + self.reservations.len() * size_of::<(u64, Reservation)>()
            + self.queued.len() * size_of::<(u64, Write)>()
            + self.order.capacity() * size_of::<u64>()
            + self.flight.as_ref().map_or(0, |flight| flight.count * size_of::<Write>())
    }

    pub(super) fn poll_delay_ms(&self) -> Option<u64> {
        if self.needs_poll() { return Some(0); }
        let wake = if self.error.is_some() { self.retry_at } else { self.checkpoints.next() };
        wake.map(|when| millis(when.saturating_duration_since(Instant::now())))
    }

    fn needs_poll(&self) -> bool {
        self.flight.is_some() || (self.error.is_none() && !self.queued.is_empty())
    }

    fn put_back(&mut self, jobs: Vec<Write>) {
        for job in jobs.into_iter().rev() {
            // Re-entry during I/O may already have queued a newer generation.
            if let std::collections::btree_map::Entry::Vacant(slot) = self.queued.entry(job.id) {
                self.order.push_front(job.id);
                slot.insert(job);
            }
        }
    }

    fn complete(&mut self, mut receipt: Receipt, images: &mut Images) {
        self.last_queue_ms = millis(receipt.wait);
        self.last_write_ms = millis(receipt.elapsed);
        if let Some(gauge) = &self.gauge {
            gauge.completed(self.last_queue_ms, self.last_write_ms);
        }
        self.metadata_bytes = receipt.disk.metadata_bytes();
        let retryable = receipt.disk.retryable;
        self.disk = Some(receipt.disk);
        match receipt.result {
            Ok(Saved { processed, entries }) => {
                // The writer may have reached its byte budget. Unwritten
                // images are still dirty, even when all written ones matched.
                if processed < receipt.jobs.len() {
                    self.put_back(receipt.jobs.split_off(processed));
                }
                self.failures = 0;
                self.checkpoints.unchanged = self.checkpoints.unchanged
                    .saturating_add((receipt.jobs.len() - entries.len()) as u64);
                for job in &receipt.jobs {
                    if job.checkpoint { self.checkpoints.verified(job); }
                }
                self.publish_coverage();
                if self.order.is_empty() && self.order.capacity() > 4 * BATCH {
                    self.order = VecDeque::new();
                }
                for (id, entry) in entries {
                    // Retirement can be queued under the very same token
                    // while a live image is in flight. Never consume it here.
                    if entry.checkpoint {
                        self.checkpoints.written = self.checkpoints.written.saturating_add(1);
                        continue;
                    }
                    self.confirmed = self.confirmed.saturating_add(1);
                    if images.get(&id).is_some_and(|(token, _)| *token == entry.token) {
                        images.remove(&id);
                        self.reservations.remove(&id);
                        self.cold.insert(id, Cold::Disk(entry));
                    }
                }
            }
            Err(error) => {
                if retryable {
                    let seconds = (1_u64 << self.failures.min(6)).min(60);
                    self.retry_at = Instant::now().checked_add(Duration::from_secs(seconds));
                }
                self.failures = self.failures.saturating_add(1);
                self.put_back(receipt.jobs);
                eprintln!("离线角色归档失败，保留内存镜像。{error}");
                self.error = Some(error);
            }
        }
    }

    fn advance(&mut self, images: &mut Images, wait: bool) {
        if let Some(flight) = self.flight.take() {
            let result = if wait {
                flight.rx.recv().map_err(|_| TryRecvError::Disconnected)
            } else { flight.rx.try_recv() };
            match result {
                Ok(receipt) => self.complete(receipt, images),
                Err(TryRecvError::Empty) => { self.flight = Some(flight); return; }
                Err(TryRecvError::Disconnected) => {
                    self.error = Some("offline writer unavailable".into());
                    return;
                }
            }
        }
        if self.error.is_some() || self.queued.is_empty() { return; }
        // Reap any in-flight receipt, but never dispatch another batch
        // after losing authority, including from a retry or Drop.
        if let Err(error) = self.check_authority() {
            self.error = Some(error);
            self.retry_at = None;
            return;
        }
        if !wait && self.writer.full() {
            self.queue_full = self.queue_full.saturating_add(1);
            return;
        }
        let Some(disk) = self.disk.take() else {
            self.error = Some("offline writer unavailable".into());
            return;
        };
        // No batching timer. Coalesce work already waiting for this disk,
        // never delay a lone save or lend the journal to a second worker.
        let congested = self.order.len() >= 2 * BATCH || self.last_write_ms >= 50
            || self.last_queue_ms >= 50 || self.checkpoints.pressured || wait;
        let limit = if !congested { BATCH } else if disk.backup.is_some() {
            REPLICATED_BURST
        } else { BURST };
        let jobs: Vec<_> = self.order.drain(..self.order.len().min(limit))
            .map(|id| self.queued.remove(&id).expect("queued archive job")).collect();
        let oldest = jobs[0].queued_at;
        let count = jobs.len();
        let (reply, rx) = mpsc::channel();
        let batch = Batch { disk, jobs, reply };
        match self.writer.submit(batch, wait) {
            Ok(()) => self.flight = Some(Flight { rx, count, oldest }),
            Err(error) => {
                let batch = match error {
                    TrySendError::Full(b) => {
                        self.queue_full = self.queue_full.saturating_add(1);
                        b
                    }
                    TrySendError::Disconnected(b) => {
                        self.error = Some("offline writer stopped".into());
                        b
                    }
                };
                self.disk = Some(batch.disk);
                self.put_back(batch.jobs);
            }
        }
    }

    pub(super) fn poll(&mut self, images: &mut Images) {
        if self.retry_at.is_some_and(|when| when <= Instant::now()) {
            self.retry_at = None;
            self.error = None;
        }
        if self.needs_poll() {
            self.advance(images, false);
            self.publish_backlog();
        }
    }

    fn flush(&mut self, images: &mut Images) -> Result<(), String> {
        // An uncertain index publication must not be replayed by a barrier or Drop.
        if let Some(error) = &self.error {
            if self.retry_at.is_none() { return Err(error.clone()); }
        }
        if self.disk.is_none() && self.flight.is_none() {
            return Err("offline writer unavailable".into());
        }
        self.error = None;
        self.retry_at = None;
        while self.needs_poll() {
            self.advance(images, true);
            self.publish_backlog();
        }
        // No queued writes is not itself proof of a successful handoff.
        self.error.clone().map_or_else(|| self.check_authority(), Err)
    }
}

impl Drop for OfflineArchive {
    fn drop(&mut self) {
        if self.needs_poll() || self.error.is_some() {
            if let Err(e) = self.flush(&mut Images::new()) {
                eprintln!("离线归档关闭时存在未确认写入。{e}");
            }
        }
    }
}

impl BattleWorldShard {
    // Pin a warm image across an in-flight write receipt. A read request owns
    // a disk range or a charged replica pin and may leave the shard lock.
    pub(crate) fn archive_read(&self, identity: ShardAccount) -> Option<ArchiveLookup> {
        let a = self.archive.as_ref()?;
        let id = self.accounts.ids.get(&identity)?;
        if let Some(entry) = a.cold.get(id) {
            return Some(ArchiveLookup::Cold(ArchiveRead {
                limit: Arc::clone(&a.reads), gauge: a.gauge.clone(), dir: a.dir.clone(), shard_id: self.shard_id, entry: entry.clone(),
            }));
        }
        let (token, state) = self.offline.get(id)?;
        Some(ArchiveLookup::Warm(ArchiveImage { shard_id: self.shard_id, identity, token: *token, digest: None,
            state: Ok(Arc::clone(state)) }))
    }

    /// Install on a fresh shard before any player admission.
    pub fn enable_offline_archive(&mut self, archive: OfflineArchive) -> Result<(), String> {
        archive.check_authority()?;
        if self.archive.is_some() || !self.accounts.ids.is_empty() || !self.retained_players.is_empty()
            || !self.offline.is_empty() || archive.hash != self.map_hash {
            return Err("archive requires a fresh shard with matching map hash".into());
        }
        let mut identities = BTreeSet::new();
        for entry in archive.cold.values() {
            let id = entry.token().id;
            if !identities.insert(entry.identity())
                || !self.runtime.can_reserve_player_controller_id(id) {
                return Err("offline controller or identity conflict".into());
            }
        }
        for entry in archive.cold.values() {
            let id = entry.token().id;
            if !self.runtime.reserve_player_controller_id(id) {
                return Err("offline controller reserved by the application".into());
            }
            self.accounts.ids.insert(entry.identity(), id);
            self.accounts.reverse.insert(id, entry.identity());
        }
        self.archive = Some(Box::new(archive));
        Ok(())
    }

    pub(crate) fn monitor_archive(&mut self, storage: &crate::capacity::storage::Storage) {
        if let Some(a) = &mut self.archive {
            a.budget = Some(storage.memory.clone());
            a.gauge = Some(storage.register());
            a.publish_backlog();
        }
    }

    pub(crate) fn check_archive_admission(&self, identity: ShardAccount) -> Result<(), String> {
        if let Some(a) = &self.archive {
            a.check_authority()?;
            if a.drain.strong_count() > 0 { return Err("archive draining".into()); }
            if let Some(b) = &a.budget {
                if !self.accounts.ids.get(&identity).is_some_and(|id| a.reservations.contains_key(id)) {
                    return b.check();
                }
            }
        }
        Ok(())
    }

    // Look up without allocating a handle. A failed admission may have
    // reserved an ID but never produced a player or reconnect image.
    pub(crate) fn needs_new_archive_slot(&self, identity: ShardAccount) -> bool {
        let Some(a) = &self.archive else { return false };
        let Some(handle) = self.accounts.ids.get(&identity) else { return true };
        !self.retained_players.contains_key(handle) && !self.offline.contains_key(handle)
            && !a.cold.contains_key(handle)
    }

    pub(crate) fn begin_archive_unload(&mut self) -> Result<Arc<()>, String> {
        let a = self.archive.as_mut().ok_or("offline archive not enabled")?;
        a.check_authority()?;
        if !self.players.is_empty() { return Err("archive still has connected players".into()); }
        if a.drain.strong_count() > 0 { return Err("archive already draining".into()); }
        let lease = Arc::new(());
        a.drain = Arc::downgrade(&lease);
        Ok(lease)
    }

    // Check ownership as well as the queue. A grace player has no queued
    // write yet, and a lost writer may leave images with no in-flight jobs.
    pub(crate) fn ensure_archive_clean(&self) -> Result<(), String> {
        let Some(a) = &self.archive else { return Ok(()) };
        a.check_authority()?;
        if let Some(error) = &a.error { return Err(error.clone()); }
        if !self.players.is_empty() || !self.retained_players.is_empty()
            || !self.offline.is_empty() || !a.reservations.is_empty()
            || a.flight.is_some() || !a.queued.is_empty() || a.disk.is_none()
        {
            return Err("archive has players or unconfirmed writes".into());
        }
        Ok(())
    }

    /// Finish offline retirement in small batches after stopping new entries.
    /// During map unload never disconnect live players. During host shutdown
    /// all network tasks have exited, but direct attachments can still exist.
    pub(crate) fn drain_archive_step(&mut self, stopping: bool) -> Result<Option<String>, String> {
        let Some(archive) = &self.archive else { return Ok(None) };
        archive.check_authority()?;
        if !stopping && !self.players.is_empty() {
            return Err("archive still has connected players".into());
        }
        for _ in 0..BATCH {
            let Some(id) = self.retained_players.keys().next().copied() else { break };
            if self.players.contains_key(&id) { self.detach_player(id)?; }
            self.retire_account(id)?;
        }
        let a = self.archive.as_mut().expect("archive");
        a.poll(&mut self.offline);
        if let Some(error) = &a.error {
            if a.retry_at.is_none() { return Err(error.clone()); }
        }
        if !self.retained_players.is_empty() || a.needs_poll() || a.retry_at.is_some() {
            return Ok(Some(format!("map {} channel {}: {} retained, {} unconfirmed{}",
                a.map.0, a.channel.0, self.retained_players.len(), a.backlog().0,
                a.error.as_ref().map_or_else(String::new, |e| format!(", {e}")))));
        }
        self.ensure_archive_clean()?;
        Ok(None)
    }

    pub fn offline_archive_stats(&self) -> Option<OfflineArchiveStats> {
        let a = self.archive.as_ref()?;
        let (pending, oldest) = a.backlog();
        Some(OfflineArchiveStats {
            resident: self.offline.len(), archived: a.cold.len(),
            pending, oldest_pending_ms: oldest.map_or(0, |t| millis(t.elapsed())),
            writer_threads: a.writer.threads, queue_full: a.queue_full,
            last_queue_ms: a.last_queue_ms, last_write_ms: a.last_write_ms,
            checkpoints_written: a.checkpoints.written, checkpoints_unchanged: a.checkpoints.unchanged,
            checkpoint_capture_errors: a.checkpoints.capture_errors, awaiting_checkpoint: a.checkpoints.unprotected,
            oldest_checkpoint_ms: a.checkpoints.oldest().map_or(0, |t| millis(t.elapsed())),
            confirmed: a.confirmed, restored: a.restored, read_errors: a.read_errors, last_error: a.error.clone(),
        })
    }

    /// Advance the archive without waiting on the writer. A successful true
    /// result covers only the retired players observed by this poll.
    pub fn poll_offline_archive(&mut self) -> Result<bool, String> {
        let archive = self.archive.as_mut().ok_or("offline archive not enabled")?;
        archive.poll(&mut self.offline);
        if let Some(error) = &archive.error { return Err(error.clone()); }
        archive.check_authority()?;
        Ok(!archive.needs_poll())
    }

    /// Blocking management barrier for already retired players. Also retries
    /// a failed batch. Check the result before planned shutdown or handoff.
    pub fn flush_offline_archive(&mut self) -> Result<(), String> {
        self.archive.as_mut().ok_or("offline archive not enabled")?.flush(&mut self.offline)
    }
}

#[cfg(test)]
mod tests;
