//! Immutable batches with independently verifiable player records. The journal
//! publishes only ranges and identities. Previous ranges stay readable until
//! the replacement index commit succeeds and their final reference goes away.
use super::{BATCH, Entry, Write};
use crate::capacity::storage::memory::FRAME_BYTES as MAX_BODY;
use infinite_cluster::{ChannelId, MapId};
use infinite_runtime::{ControlToken, OfflinePlayer};
use sha2::{Digest, Sha256};
use infinite_store::{
    Change, FrameKind, Journal, JournalOptions, Limits, RecordKey, Records, decode_frame,
    encode_transaction,
};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write as _},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

const HEADER: RecordKey = RecordKey { table: 0, id: 0 };
const ROW_SIZE: usize = 77;
const CHECKPOINT_EVERY: u64 = 512;
const BAD: &str = "invalid offline archive record";

pub(super) struct Disk {
    index: Journal,
    pub dir: PathBuf,
    refs: BTreeMap<u64, usize>,
    // Only this exclusive writer can advance the same live epoch. Opening a
    // journal always starts with an empty set, fencing all pre-crash sessions.
    live: BTreeMap<u64, (u64, [u8; 32])>,
    next: u64,
    pub(super) backup: Option<crate::quorum::players::Backup>,
    pub retryable: bool,
}

fn key(id: u64) -> RecordKey { RecordKey { table: 1, id } }
fn batch_path(dir: &Path, number: u64) -> PathBuf { dir.join(format!("{number:016x}.pack")) }
fn io(e: std::io::Error) -> String { format!("offline archive I/O: {e}") }
fn journal(e: infinite_store::JournalError) -> String { format!("offline index: {e:?}") }

impl Entry {
    fn metadata(&self) -> Arc<[u8]> {
        let mut buf = Vec::with_capacity(ROW_SIZE);
        buf.extend(self.token.epoch.to_le_bytes());
        buf.extend(self.identity.account_id().to_le_bytes());
        let realm = self.identity.home_realm();
        buf.push(u8::from(realm.is_some()));
        buf.extend(realm.unwrap_or_default().to_le_bytes());
        buf.extend(self.origin_ms.to_le_bytes());
        buf.extend(self.file.to_le_bytes());
        buf.extend(self.offset.to_le_bytes());
        buf.extend(self.len.to_le_bytes());
        buf.extend(self.digest);
        buf.into()
    }

    fn parse(id: u64, buf: &[u8]) -> Result<Self, String> {
        if buf.len() != ROW_SIZE { return Err(BAD.into()); }
        let word = |start: usize| u64::from_le_bytes(buf[start..start+8].try_into().unwrap());
        let short = |start: usize| u32::from_le_bytes(buf[start..start+4].try_into().unwrap());
        let home = match (buf[16], short(17)) {
            (0, 0) => None,
            (1, realm) => Some(realm),
            _ => return Err(BAD.into()),
        };
        let entry = Self {
            checkpoint: false,
            token: ControlToken { id, epoch: word(0) },
            identity: super::ShardAccount::from_parts(word(8), home),
            origin_ms: word(21),
            file: word(29),
            offset: short(37),
            len: short(41),
            digest: buf[45..].try_into().unwrap(),
        };
        if entry.len == 0 || entry.len as usize > MAX_BODY
            || u64::from(entry.offset) + u64::from(entry.len) > (BATCH * MAX_BODY) as u64 {
            return Err(BAD.into());
        }
        Ok(entry)
    }

    fn decode(&self, bytes: &[u8]) -> Result<OfflinePlayer, String> {
        let frame = decode_frame(bytes, Limits::default()).map_err(|_| BAD)?;
        if frame.kind != FrameKind::Transaction || frame.checksum != self.digest
            || frame.changes.len() != 1 || frame.changes[0].key != key(self.token.id)
        { return Err(BAD.into()); }
        let data = frame.changes[0].value.as_deref().ok_or(BAD)?;
        OfflinePlayer::decode_snapshot(data, self.origin_ms).ok_or_else(|| BAD.into())
    }

    pub(super) fn read(&self, dir: &Path) -> Result<OfflinePlayer, String> {
        let path = batch_path(dir, self.file);
        if !fs::symlink_metadata(&path).map_err(io)?.is_file() { return Err(BAD.into()); }
        let mut file = File::open(path).map_err(io)?;
        file.seek(SeekFrom::Start(u64::from(self.offset))).map_err(io)?;
        let mut bytes = vec![0; self.len as usize];
        file.read_exact(&mut bytes).map_err(io)?;
        self.decode(&bytes)
    }
}

impl Disk {
    pub fn open(
        path: &Path, history: [u8; 16], map: MapId, channel: ChannelId, hash: [u8; 32], create: bool,
    ) -> Result<Option<(Self, BTreeMap<u64, super::Cold>)>, String> {
        if history == [0; 16] { return Err("empty archive history".into()); }
        let mut header = b"IOA1".to_vec();
        header.extend(map.0.to_le_bytes());
        header.extend(channel.0.to_le_bytes());
        header.extend(hash);
        if create { fs::create_dir(path).map_err(io)?; }
        let root = fs::canonicalize(path).map_err(io)?;
        let dir = root.join("players");
        let manifest = root.join("index");
        let options = JournalOptions::default();
        let index = if create {
            fs::create_dir(&dir).map_err(io)?;
            let mut initial = Records::new();
            initial.insert(HEADER, header.clone().into());
            let index = Journal::create_with_records(manifest, history, initial, options).map_err(journal)?;
            #[cfg(unix)]
            File::open(root.parent().ok_or(BAD)?).and_then(|dir| dir.sync_all()).map_err(io)?;
            index
        } else {
            match Journal::open_with_lease_recovery(manifest, options, Duration::from_secs(30)) {
                Ok(index) => index,
                Err(infinite_store::JournalError::Locked) => return Ok(None),
                Err(e) => return Err(journal(e)),
            }
        };
        if !fs::symlink_metadata(&dir).map_err(io)?.is_dir() || index.mark().history != history
            || index.records().get(&HEADER).map(AsRef::as_ref) != Some(header.as_slice())
        { return Err("offline archive history, map, channel or format mismatch".into()); }
        let mut entries = BTreeMap::new();
        let mut refs = BTreeMap::new();
        for (&k, bytes) in index.records() {
            if k == HEADER { continue; }
            if k != key(k.id) { return Err(BAD.into()); }
            let entry = Entry::parse(k.id, bytes)?;
            *refs.entry(entry.file).or_default() += 1;
            entries.insert(k.id, super::Cold::Disk(entry));
        }
        let next = refs.keys().next_back().copied().unwrap_or(0).max(index.mark().sequence);
        Ok(Some((Self { dir, index, refs, backup:None, live: BTreeMap::new(), next, retryable: false }, entries)))
    }

    pub(super) fn mark_replica_cache(&mut self) -> Result<(),String> {
        let mut header=self.index.records()[&HEADER].to_vec();
        header[..4].copy_from_slice(b"IQC1");
        self.index.commit(self.index.mark(),&[Change { key:HEADER,value:Some(header.into()) }])
            .map_err(journal)?;
        Ok(())
    }

    pub fn metadata_bytes(&self) -> usize {
        use std::mem::size_of;
        self.index.records().len() * (size_of::<(RecordKey, Arc<[u8]>)>() + ROW_SIZE)
            + self.refs.len() * size_of::<(u64, usize)>()
            + self.live.len() * size_of::<(u64, (u64, [u8; 32]))>()
    }

    fn new_file(&mut self) -> Result<(PathBuf, File), String> {
        loop {
            self.next = self.next.checked_add(1).ok_or(BAD)?;
            let path = batch_path(&self.dir, self.next);
            match OpenOptions::new().create_new(true).write(true).read(true).open(&path) {
                Ok(file) => return Ok((path, file)),
                // An interrupted publication may have left an orphan.
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io(e)),
            }
        }
    }

    pub fn save(&mut self, jobs: &[Write]) -> Result<Vec<(u64, Entry)>, String> {
        // Restore always feeds fixed-size chunks and needs all of them.
        if jobs.len() > BATCH { return Err(BAD.into()); }
        Ok(self.save_prefix(jobs, 0)?.entries)
    }

    pub(super) fn save_prefix(&mut self, jobs: &[Write], extra_limit: usize) -> Result<super::Saved, String> {
        self.retryable = false;
        // A batch can sit in the shared writer queue past a takeover.
        if let Some(backup) = &self.backup { backup.check()?; }
        if self.index.stopped() { return Err("offline index stopped, reopen required".into()); }
        let base = self.index.mark();
        let mut fingerprints = Vec::with_capacity(jobs.len());
        let mut committed = Vec::with_capacity(jobs.len());
        let mut obsolete = Vec::new();
        let mut bytes = Vec::new();
        let mut processed = jobs.len();
        for (index, job) in jobs.iter().enumerate() {
            let k = key(job.id);
            let previous = self.index.records().get(&k).map(|raw| Entry::parse(job.id, raw)).transpose()?;
            let live = self.live.get(&job.id).filter(|(epoch, _)| *epoch == job.token.epoch);
            if let Some(prev) = previous {
                if prev.identity != job.identity || prev.token.epoch > job.token.epoch
                    || (prev.token.epoch == job.token.epoch && live.is_none())
                {
                    return Err("stale offline archive write".into());
                }
            }
            let payload = job.state.encode_snapshot();
            let fingerprint = if job.checkpoint {
                // Changing only the remaining cooldown still changes the state
                // recovered on a new clock. Do not persist idle clock drift.
                let origin = job.state.recovery_clock_ms(job.clock_ms);
                let hash: [u8; 32] = Sha256::new().chain_update(origin.to_le_bytes())
                    .chain_update(&payload).finalize().into();
                if live.is_some_and(|(_, digest)| *digest == hash) { continue; }
                Some(hash)
            } else { None };
            let data = Change { key: k, value: Some(payload.into()) };
            let (body, mark) = encode_transaction(base, &[data], Limits::default()).map_err(|_| BAD)?;
            if body.len() > MAX_BODY { return Err(BAD.into()); }
            // Only extend a normal pack with small images. Decode still
            // enforces the original BATCH * MAX_BODY file boundary.
            if index >= BATCH && bytes.len() + body.len() > extra_limit.min(BATCH * MAX_BODY) {
                processed = index;
                break;
            }
            fingerprints.push(fingerprint);
            if let Some(prev) = previous { obsolete.push(prev.file); }
            committed.push((job.id, Entry {
                checkpoint: job.checkpoint,
                token: job.token, identity: job.identity, origin_ms: job.clock_ms, digest: mark.digest,
                file: 0, offset: bytes.len() as u32, len: body.len() as u32,
            }));
            bytes.extend(body);
        }
        if committed.is_empty() {
            if let Some(backup) = &self.backup { backup.check()?; }
            return Ok(super::Saved { processed, entries: committed });
        }
        if base.sequence != 0 && base.sequence % CHECKPOINT_EVERY == 0 {
            self.index.checkpoint_with_paced_prune().map_err(journal)?;
        }
        self.retryable = true;
        let (path, mut file) = self.new_file()?;
        let prepare = (|| {
            file.write_all(&bytes).and_then(|_| file.sync_all()).map_err(io)?;
            file.rewind().and_then(|_| file.read_exact(&mut bytes)).map_err(io)?;
            let mut changes = Vec::with_capacity(committed.len());
            for (id, entry) in &mut committed {
                entry.file = self.next;
                changes.push(Change { key: key(*id), value: Some(entry.metadata()) });
                // Same process, same clock. The persisted row stores retirement
                // time for loading on a new clock after restart.
                entry.origin_ms = 0;
                let start = entry.offset as usize;
                entry.decode(&bytes[start..start + entry.len as usize])?;
            }
            #[cfg(unix)]
            File::open(&self.dir).and_then(|dir| dir.sync_all()).map_err(io)?;
            // Service order is FIFO, but journal transactions require canonical key order.
            changes.sort_unstable_by_key(|c| c.key);
            Ok::<_, String>(changes)
        })();
        drop(file);
        let changes = prepare.map_err(|e| { let _ = fs::remove_file(&path); e })?;
        // A failed publication can leave a visible commit. Keep that file,
        // stop retrying and require recovery of the journal before proceeding.
        self.retryable = false;
        if let Some(backup) = &mut self.backup {
            // Replicate the actual images before acknowledging the cache.
            // No local retry after an ambiguous quorum or index publication.
            let mut rows = Vec::with_capacity(committed.len());
            for (id,entry) in &committed {
                let job = jobs.iter().find(|j| j.id==*id).expect("archive job");
                let mut data = entry.metadata()[..21].to_vec();
                data.extend(job.clock_ms.to_le_bytes());
                data.extend(job.state.encode_snapshot());
                rows.push((*id,data));
            }
            backup.save(rows)?;
            backup.check()?;
        }
        if let Err(error) = self.index.commit(base, &changes) {
            if !matches!(error, infinite_store::JournalError::Published { .. }) {
                let _ = fs::remove_file(&path);
            }
            return Err(journal(error));
        }
        for ((id, entry), hash) in committed.iter().zip(fingerprints) {
            if let Some(hash) = hash {
                self.live.insert(*id, (entry.token.epoch, hash));
            } else {
                self.live.remove(id);
            }
        }
        self.refs.insert(self.next, committed.len());
        for number in obsolete {
            if let Some(count) = self.refs.get_mut(&number) {
                *count -= 1;
                if *count == 0 {
                    self.refs.remove(&number);
                    let _ = fs::remove_file(batch_path(&self.dir, number));
                }
            }
        }
        Ok(super::Saved { processed, entries: committed })
    }
}
