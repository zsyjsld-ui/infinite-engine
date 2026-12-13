//! Bootstrap only. The mirror retains the current immutable values. Share those
//! bytes until admission, or build the usual disposable packs within each batch.
use super::*;
use crate::quorum::{ArchiveSpec, players::{Backup, Pin, Recovery}};
use crate::capacity::storage::memory::FRAME_BYTES;
use sha2::{Digest, Sha256};

const BAD: &str = "invalid replicated role";
const PREFIX: usize = 9; // revision and presence flag
const HEADER: usize = PREFIX + 29; // epoch, account, realm flag + id, old clock

struct Verified {
    token: ControlToken,
    identity: ShardAccount,
    origin_ms: u64,
    state: OfflinePlayer,
}

impl Verified {
    fn decode(id: u64, bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() <= HEADER || bytes[8] != 1 || bytes[..8] == [0; 8] {
            return Err(BAD.into());
        }
        let data = &bytes[PREFIX..];
        let word = |i: usize| u64::from_le_bytes(data[i..i + 8].try_into().unwrap());
        let realm = u32::from_le_bytes(data[17..21].try_into().unwrap());
        let home = match (data[16], realm) {
            (0, 0) => None,
            (1, r) => Some(r),
            _ => return Err("invalid replicated role origin".into()),
        };
        let origin_ms = word(21);
        let state = OfflinePlayer::decode_snapshot(&bytes[HEADER..], origin_ms).ok_or(BAD)?;
        Ok(Self {
            token: ControlToken { id, epoch: word(0) },
            identity: ShardAccount::from_parts(word(8), home),
            origin_ms,
            state,
        })
    }
}

pub(super) struct Shared {
    pub(super) token: ControlToken,
    pub(super) identity: ShardAccount,
    pub(super) digest: [u8; 32],
    origin_ms: u64,
    pin: Pin,
}

impl Shared {
    fn digest(id: u64, bytes: &[u8]) -> [u8; 32] {
        Sha256::new().chain_update(b"replica-role-v1").chain_update(id.to_le_bytes())
            .chain_update(bytes).finalize().into()
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.pin.bytes().len() + std::mem::size_of::<Self>() + 2 * std::mem::size_of::<usize>()
    }

    pub(super) fn read(&self) -> Result<OfflinePlayer, String> {
        let bytes = self.pin.bytes();
        if Self::digest(self.token.id, bytes) != self.digest { return Err(BAD.into()); }
        // Always rebase from the original clock, never from an earlier decode.
        let state = OfflinePlayer::decode_snapshot(&bytes[HEADER..], self.origin_ms).ok_or(BAD)?;
        self.pin.read_complete();
        Ok(state)
    }
}

impl OfflineArchive {
    pub(crate) fn from_replica(
        dir: &Path, history: [u8; 16], spec: ArchiveSpec, rows: Vec<(u64, Arc<[u8]>)>,
        backup: Backup, recovery: &Recovery,
    ) -> Result<Self, String> {
        let mut archive = Self::create(dir, history, spec.map, spec.channel, spec.hash)?;
        archive.bootstrap(&rows, recovery, || backup.check())?;
        archive.authority = Some(backup.alive.clone());
        archive.disk.as_mut().unwrap().backup = Some(backup);
        Ok(archive)
    }

    pub(super) fn bootstrap(
        &mut self, rows: &[(u64, Arc<[u8]>)], recovery: &Recovery, check: impl Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        let disk = self.disk.as_mut().unwrap();
        check()?;
        disk.mark_replica_cache()?;
        for chunk in rows.chunks(BATCH) {
            check()?;
            let mut jobs = Vec::new();
            for (id, bytes) in chunk {
                let row = Verified::decode(*id, bytes)?;
                let payload = bytes.len() - HEADER;
                // Near the storage limit use the original encoder and its exact
                // frame-size checks (tag and three varints need at most 31 bytes).
                if payload <= FRAME_BYTES - infinite_store::TRANSACTION_ENVELOPE_BYTES - 31 {
                    if let Some(pin) = recovery.pin(bytes, payload) {
                        let shared = Shared {
                            token: row.token, identity: row.identity, origin_ms: row.origin_ms,
                            digest: Shared::digest(*id, bytes), pin,
                        };
                        self.shared_index_bytes += shared.retained_bytes();
                        self.cold.insert(*id, Cold::Replica(Arc::new(shared)));
                        continue;
                    }
                }
                jobs.push(Write {
                    checkpoint: false, id: *id, identity: row.identity, token: row.token,
                    clock_ms: 0, queued_at: Instant::now(), state: Arc::new(row.state), pending: None,
                });
            }
            if !jobs.is_empty() {
                let written = disk.save(&jobs)?;
                recovery.disk(written.len());
                for (id, entry) in written { self.cold.insert(id, Cold::Disk(entry)); }
            }
        }
        check()?;
        self.metadata_bytes = disk.metadata_bytes();
        Ok(())
    }
}
