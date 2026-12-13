//! Optional offline player archive. One bounded background writer is shared
//! across maps. A shard keeps its image until the matching commit completes.
mod disk;
use super::{BattleWorldShard, ShardAccount};
use disk::Disk;
use infinite_cluster::{ChannelId, MapId};
use infinite_runtime::{ControlToken, OfflinePlayer};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
    sync::{Arc, OnceLock, mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError}},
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
    dir: PathBuf,
    shard_id: u64,
    entry: Entry,
}

impl ArchiveRead {
    pub(crate) fn read(self) -> ArchiveImage {
        ArchiveImage {
            shard_id: self.shard_id, identity: self.entry.identity,
            token: self.entry.token, digest: Some(self.entry.digest),
            state: self.entry.read(&self.dir).map(Arc::new),
        }
    }
}

type Images = BTreeMap<u64, (ControlToken, Arc<OfflinePlayer>)>;
const BATCH: usize = 32;

#[derive(Clone, Copy)]
struct Entry {
    identity: ShardAccount,
    token: ControlToken,
    digest: [u8; 32],
    origin_ms: u64,
    file: u64,
    offset: u32,
    len: u32,
}

struct Write {
    id: u64,
    identity: ShardAccount,
    token: ControlToken,
    clock_ms: u64,
    state: Arc<OfflinePlayer>,
}

struct Batch {
    disk: Disk,
    jobs: Vec<Write>,
    reply: mpsc::Sender<Receipt>,
}

struct Receipt {
    disk: Disk,
    jobs: Vec<Write>,
    result: Result<Vec<(u64, Entry)>, String>,
}

fn writer() -> Result<&'static SyncSender<Batch>, String> {
    static WRITER: OnceLock<Result<SyncSender<Batch>, String>> = OnceLock::new();
    WRITER.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<Batch>(64);
        std::thread::Builder::new().name("offline-archive".into()).spawn(move || {
            while let Ok(Batch { mut disk, jobs, reply }) = rx.recv() {
                let result = disk.save(&jobs);
                let _ = reply.send(Receipt { disk, jobs, result });
            }
        }).map_err(|e| e.to_string())?;
        Ok(tx)
    }).as_ref().map_err(Clone::clone)
}

/// Per-shard snapshot. Pending writes can include an older generation of a
/// player already back online. Only resident images contribute to warm bytes.
#[derive(Clone, Debug)]
pub struct OfflineArchiveStats {
    pub resident: usize,
    pub archived: usize,
    pub pending: usize,
    pub confirmed: u64,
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
    cold: BTreeMap<u64, Entry>,
    disk: Option<Disk>,
    metadata_bytes: usize,
    queued: BTreeMap<u64, Write>,
    flight: Option<(Receiver<Receipt>, usize)>,
    confirmed: u64,
    restored: u64,
    read_errors: u64,
    error: Option<String>,
    retry_at: Option<Instant>,
    failures: u32,
    writer: &'static SyncSender<Batch>,
}

impl OfflineArchive {
    /// Create a new archive. Supply a unique, stable, nonzero history ID.
    pub fn create(path: impl AsRef<Path>, history: [u8; 16], map: MapId, channel: ChannelId,
        map_hash: [u8; 32]) -> Result<Self, String> {
        Self::prepare(path.as_ref(), history, map, channel, map_hash, true)
    }

    pub fn open(path: impl AsRef<Path>, history: [u8; 16], map: MapId, channel: ChannelId,
        map_hash: [u8; 32]) -> Result<Self, String> {
        Self::prepare(path.as_ref(), history, map, channel, map_hash, false)
    }

    fn prepare(path: &Path, history: [u8; 16], map: MapId, channel: ChannelId,
        hash: [u8; 32], create: bool) -> Result<Self, String> {
        let writer = writer()?;
        let (disk, cold) = Disk::open(path, history, map, channel, hash, create)?;
        Ok(Self {
            map, channel, hash, dir: disk.dir.clone(), cold, metadata_bytes: disk.metadata_bytes(), disk: Some(disk),
            queued: BTreeMap::new(), flight: None, confirmed: 0, restored: 0, read_errors: 0, error: None, retry_at: None, failures: 0, writer,
        })
    }

    /// Minimum session epoch for a newly opened shard. The unified host
    /// applies this floor automatically before issuing admission tokens.
    pub fn next_epoch(&self) -> Result<u64, String> {
        self.cold.values().map(|e| e.token.epoch).max().unwrap_or(0)
            .checked_add(1).ok_or_else(|| "offline epoch exhausted".into())
    }

    pub(super) fn queue(&mut self, id: u64, identity: ShardAccount, token: ControlToken,
        clock_ms: u64, state: Arc<OfflinePlayer>) {
        self.cold.remove(&id);
        self.queued.insert(id, Write { id, identity, token, clock_ms, state });
    }

    pub(super) fn load(&mut self, shard_id: u64, token: ControlToken, source: Source)
        -> Result<Option<Arc<OfflinePlayer>>, String> {
        let id = token.id;
        let Some(entry) = self.cold.get(&id) else { return Ok(None) };
        if entry.token.id != id || entry.token.epoch >= token.epoch {
            return Err("stale or mismatched archived session".into());
        }
        let result = match source {
            Source::Direct => entry.read(&self.dir).map(Arc::new),
            Source::Host(Some(image)) if image.shard_id == shard_id && image.token == entry.token
                && image.identity == entry.identity && image.digest.is_none_or(|d| d == entry.digest) => image.state,
            Source::Host(_) => return Err("archived generation changed during admission".into()),
        };
        if result.is_err() { self.read_errors = self.read_errors.saturating_add(1); }
        result.map(Some)
    }

    pub(super) fn admitted(&mut self, id: u64) {
        if self.cold.remove(&id).is_some() {
            self.restored = self.restored.saturating_add(1);
        }
    }

    pub(super) fn retained_bytes(&self) -> usize {
        use std::mem::size_of;
        size_of::<Self>() + self.metadata_bytes + self.cold.len() * size_of::<(u64, Entry)>()
            + self.queued.len() * size_of::<(u64, Write)>()
            + self.flight.as_ref().map_or(0, |(_, n)| n * size_of::<Write>())
    }

    pub(super) fn poll_delay_ms(&self) -> Option<u64> {
        if self.needs_poll() { return Some(0); }
        self.retry_at.map(|when| when.saturating_duration_since(Instant::now()).as_millis() as u64)
    }

    fn needs_poll(&self) -> bool {
        self.flight.is_some() || (self.error.is_none() && !self.queued.is_empty())
    }

    fn put_back(&mut self, jobs: Vec<Write>) {
        for job in jobs { self.queued.entry(job.id).or_insert(job); }
    }

    fn complete(&mut self, receipt: Receipt, images: &mut Images) {
        self.metadata_bytes = receipt.disk.metadata_bytes();
        let retryable = receipt.disk.retryable;
        self.disk = Some(receipt.disk);
        match receipt.result {
            Ok(entries) => {
                self.failures = 0;
                for (id, entry) in entries {
                    self.confirmed = self.confirmed.saturating_add(1);
                    if images.get(&id).is_some_and(|(token, _)| *token == entry.token) {
                        images.remove(&id);
                        self.cold.insert(id, entry);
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
        if let Some((rx, count)) = self.flight.take() {
            let result = if wait { rx.recv().map_err(|_| TryRecvError::Disconnected) } else { rx.try_recv() };
            match result {
                Ok(receipt) => self.complete(receipt, images),
                Err(TryRecvError::Empty) => { self.flight = Some((rx, count)); return; }
                Err(TryRecvError::Disconnected) => {
                    self.error = Some("offline writer unavailable".into());
                    return;
                }
            }
        }
        if self.error.is_some() || self.queued.is_empty() { return; }
        let Some(disk) = self.disk.take() else {
            self.error = Some("offline writer unavailable".into());
            return;
        };
        let jobs: Vec<_> = (0..BATCH).filter_map(|_| self.queued.pop_first().map(|(_, job)| job)).collect();
        let count = jobs.len();
        let (reply, rx) = mpsc::channel();
        let batch = Batch { disk, jobs, reply };
        let sent = if wait {
            self.writer.send(batch).map_err(|e| TrySendError::Disconnected(e.0))
        } else { self.writer.try_send(batch) };
        match sent {
            Ok(()) => self.flight = Some((rx, count)),
            Err(error) => {
                let batch = match error {
                    TrySendError::Full(b) => b,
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
        self.advance(images, false);
    }

    fn flush(&mut self, images: &mut Images) -> Result<(), String> {
        if self.disk.is_none() && self.flight.is_none() {
            return Err("offline writer unavailable".into());
        }
        self.error = None;
        self.retry_at = None;
        while self.needs_poll() { self.advance(images, true); }
        self.error.clone().map_or(Ok(()), Err)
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
    // only metadata and may safely leave the shard lock.
    pub(crate) fn archive_read(&self, identity: ShardAccount) -> Option<ArchiveLookup> {
        let a = self.archive.as_ref()?;
        let id = self.accounts.ids.get(&identity)?;
        if let Some(entry) = a.cold.get(id) {
            return Some(ArchiveLookup::Cold(ArchiveRead { dir: a.dir.clone(), shard_id: self.shard_id, entry: *entry }));
        }
        let (token, state) = self.offline.get(id)?;
        Some(ArchiveLookup::Warm(ArchiveImage { shard_id: self.shard_id, identity, token: *token, digest: None,
            state: Ok(Arc::clone(state)) }))
    }

    /// Install on a fresh shard before any player admission.
    pub fn enable_offline_archive(&mut self, archive: OfflineArchive) -> Result<(), String> {
        if self.archive.is_some() || !self.accounts.ids.is_empty() || !self.retained_players.is_empty()
            || !self.offline.is_empty() || archive.hash != self.map_hash {
            return Err("archive requires a fresh shard with matching map hash".into());
        }
        let mut identities = BTreeSet::new();
        for entry in archive.cold.values() {
            let id = entry.token.id;
            if !identities.insert(entry.identity)
                || !self.runtime.can_reserve_player_controller_id(id) {
                return Err("offline controller or identity conflict".into());
            }
        }
        for entry in archive.cold.values() {
            let id = entry.token.id;
            if !self.runtime.reserve_player_controller_id(id) {
                return Err("offline controller reserved by the application".into());
            }
            self.accounts.ids.insert(entry.identity, id);
            self.accounts.reverse.insert(id, entry.identity);
        }
        self.archive = Some(Box::new(archive));
        Ok(())
    }

    pub fn offline_archive_stats(&self) -> Option<OfflineArchiveStats> {
        let a = self.archive.as_ref()?;
        Some(OfflineArchiveStats {
            resident: self.offline.len(), archived: a.cold.len(),
            pending: a.queued.len() + a.flight.as_ref().map_or(0, |(_, n)| *n),
            confirmed: a.confirmed, restored: a.restored, read_errors: a.read_errors, last_error: a.error.clone(),
        })
    }

    /// Blocking management barrier for already retired players. Also retries
    /// a failed batch. Check the result before planned shutdown or handoff.
    pub fn flush_offline_archive(&mut self) -> Result<(), String> {
        self.archive.as_mut().ok_or("offline archive not enabled")?.flush(&mut self.offline)
    }
}
