//! Single-writer, per-edge journal for federated settlements. Creation is
//! explicit so a missing volume on restart cannot reset the receipt sequence.
use std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration};

use infinite_cluster::{LeaseId, NodeId};
use infinite_protocol::federation::{FederatedAttestationWire as Wire, RealmId};
use infinite_store::{Change, Journal, JournalError, JournalOptions, RecordKey, Records};

use crate::cluster_edge::{FrozenSettlement, HybridEdgeNode};

const META: RecordKey = RecordKey { table: 1, id: 0 };
const CLOSED: u16 = 2;
const ROOM: u16 = 3;
const CHUNK: usize = 512;
const ENTRY: usize = Wire::ENCODED_BYTES + 1;
// Leave headroom for the transaction envelope and keys in the 4 MiB WAL frame.
pub(crate) const MAX_GUESTS: usize = 32_768;

#[derive(Debug)]
pub enum OutboxError {
    Storage(JournalError),
    IdentityMismatch,
    InvalidRecords,
    SequenceExhausted,
    RoomTooLarge,
    LockPoisoned,
}

impl From<JournalError> for OutboxError {
    fn from(error: JournalError) -> Self {
        Self::Storage(error)
    }
}

fn key(table: u16, id: LeaseId) -> RecordKey {
    RecordKey { table, id: id.0 }
}

fn metadata(node: NodeId, host: RealmId, next: u64, floor: Option<LeaseId>) -> Arc<[u8]> {
    let mut bytes = Vec::from(*b"FBO1");
    bytes.extend(node.0.to_le_bytes());
    bytes.extend(host.0.to_le_bytes());
    bytes.extend(next.to_le_bytes());
    if let Some(last) = floor {
        bytes.extend(last.0.to_le_bytes());
    }
    bytes.into()
}

fn number(bytes: &[u8]) -> Result<u64, OutboxError> {
    Ok(u64::from_le_bytes(
        bytes.try_into().map_err(|_| OutboxError::InvalidRecords)?,
    ))
}

fn rows(id: LeaseId, room: &FrozenSettlement) -> Vec<Change> {
    let mut header = room.epoch.to_le_bytes().to_vec();
    header.extend((room.receipts.len() as u32).to_le_bytes());
    let mut rows = vec![Change {
        key: key(ROOM, id),
        value: Some(header.into()),
    }];
    for (i, chunk) in room.receipts.chunks(CHUNK).enumerate() {
        let mut bytes = Vec::with_capacity(chunk.len() * ENTRY);
        for (wire, signed) in chunk {
            bytes.push(u8::from(*signed));
            bytes.extend(wire.encode());
        }
        rows.push(Change {
            key: key(ROOM + 1 + i as u16, id),
            value: Some(bytes.into()),
        });
    }
    rows
}

/// Keep the directory on a persistent local volume with a single owner.
/// Methods perform blocking file I/O. Use a dedicated control worker.
pub struct FederatedOutbox {
    journal: Journal,
    node: NodeId,
    pub(crate) host: RealmId,
    next: u64,
    floor: Option<LeaseId>,
}

impl FederatedOutbox {
    pub fn create(
        directory: impl AsRef<Path>,
        history: [u8; 16],
        node: NodeId,
        host: RealmId,
    ) -> Result<Self, OutboxError> {
        let next = (u64::from(node.0) << 32) | 1;
        let initial = Records::from([(META, metadata(node, host, next, None))]);
        let journal =
            Journal::create_with_records(directory, history, initial, JournalOptions::default())?;
        Ok(Self {
            journal,
            node,
            host,
            next,
            floor: None,
        })
    }

    pub fn open(
        directory: impl AsRef<Path>,
        history: [u8; 16],
        node: NodeId,
        host: RealmId,
        stale_timeout: Duration,
    ) -> Result<Self, OutboxError> {
        let journal =
            Journal::open_with_lease_recovery(directory, JournalOptions::default(), stale_timeout)?;
        let meta = journal
            .records()
            .get(&META)
            .ok_or(OutboxError::InvalidRecords)?;
        if journal.mark().history != history
            || !matches!(meta.len(), 20 | 28)
            || meta[..12] != metadata(node, host, 0, None)[..12]
        {
            return Err(OutboxError::IdentityMismatch);
        }
        let next = number(&meta[12..20])?;
        let floor = if meta.len() == 28 {
            Some(LeaseId(number(&meta[20..])?))
        } else {
            None
        };
        if next >> 32 != u64::from(node.0) || next as u32 == 0 {
            return Err(OutboxError::InvalidRecords);
        }
        Ok(Self {
            journal,
            node,
            host,
            next,
            floor,
        })
    }

    pub(crate) fn restore(
        &self,
        node: NodeId,
        edge: &mut HybridEdgeNode,
    ) -> Result<u64, OutboxError> {
        if self.node != node {
            return Err(OutboxError::IdentityMismatch);
        }
        let records = self.journal.records();
        let mut used = 1;
        let mut ranges = BTreeMap::new();
        edge.retired_through = self.floor;
        for (k, bytes) in records {
            if *k == META || k.table > ROOM {
                continue;
            }
            let id = LeaseId(k.id);
            if self.floor.is_some_and(|last| id <= last) {
                return Err(OutboxError::InvalidRecords);
            }
            used += 1;
            if k.table == CLOSED {
                edge.retired_matches.insert(id, number(bytes)?);
                continue;
            }
            if k.table != ROOM || bytes.len() != 12 || edge.retired_matches.contains_key(&id) {
                return Err(OutboxError::InvalidRecords);
            }
            let epoch = number(&bytes[..8])?;
            let count = u32::from_le_bytes(bytes[8..].try_into().unwrap()) as usize;
            if count > MAX_GUESTS {
                return Err(OutboxError::RoomTooLarge);
            }
            let mut receipts = Vec::with_capacity(count);
            let mut first = None;
            for i in 0..count.div_ceil(CHUNK) {
                let block = records
                    .get(&key(ROOM + 1 + i as u16, id))
                    .ok_or(OutboxError::InvalidRecords)?;
                if block.len() != (count - i * CHUNK).min(CHUNK) * ENTRY {
                    return Err(OutboxError::InvalidRecords);
                }
                used += 1;
                for entry in block.chunks_exact(ENTRY) {
                    let wire =
                        Wire::decode(&entry[1..]).map_err(|_| OutboxError::InvalidRecords)?;
                    let base = *first.get_or_insert(wire.attestation_id);
                    if entry[0] > 1
                        || (entry[0] == 0 && wire.host_to_home_mac != [0; 32])
                        || wire.target_lease_id != id.0
                        || wire.host_realm != self.host
                        || wire.attestation_id >> 32 != u64::from(node.0)
                        || wire.attestation_id as u32 == 0
                        || wire.attestation_id >= self.next
                        || base.checked_add(receipts.len() as u64) != Some(wire.attestation_id)
                    {
                        return Err(OutboxError::InvalidRecords);
                    }
                    receipts.push((wire, entry[0] == 1));
                }
            }
            if let Some(first) = first {
                if ranges.insert(first, first + count as u64).is_some() {
                    return Err(OutboxError::InvalidRecords);
                }
            }
            edge.retired_matches.insert(id, epoch);
            edge.settlements
                .insert(id, FrozenSettlement { epoch, receipts });
        }
        if used != records.len()
            || ranges
                .values()
                .zip(ranges.keys().skip(1))
                .any(|(end, start)| end > start)
        {
            return Err(OutboxError::InvalidRecords);
        }
        Ok(self.next)
    }

    fn commit(&mut self, changes: &[Change]) -> Result<(), OutboxError> {
        if self.journal.stopped() {
            return Err(JournalError::Stopped.into());
        }
        if changes.is_empty() {
            return Ok(());
        }
        if self.journal.retained_log_files() >= 256
            || self.journal.retained_log_bytes() >= 8 * 1024 * 1024
        {
            self.journal.checkpoint()?;
        }
        self.journal.commit(self.journal.mark(), changes)?;
        Ok(())
    }

    pub(crate) fn persist(
        &mut self,
        id: LeaseId,
        room: &FrozenSettlement,
        next: u64,
    ) -> Result<(), OutboxError> {
        if next < self.next || next >> 32 != u64::from(self.node.0) {
            return Err(OutboxError::SequenceExhausted);
        }
        if room.receipts.len() > MAX_GUESTS {
            return Err(OutboxError::RoomTooLarge);
        }
        let mut changes = vec![Change {
            key: META,
            value: Some(metadata(self.node, self.host, next, self.floor)),
        }];
        changes.push(Change {
            key: key(CLOSED, id),
            value: None,
        });
        changes.extend(rows(id, room));
        changes.retain(|c| self.journal.records().get(&c.key) != c.value.as_ref());
        self.commit(&changes)?;
        self.next = next;
        Ok(())
    }

    pub(crate) fn acknowledge(
        &mut self,
        id: LeaseId,
        room: &FrozenSettlement,
    ) -> Result<bool, OutboxError> {
        let mut changes = rows(id, room);
        if room.receipts.iter().any(|(_, signed)| !signed)
            || changes
                .iter()
                .any(|c| self.journal.records().get(&c.key) != c.value.as_ref())
        {
            return Ok(false);
        }
        for change in &mut changes {
            change.value = None;
        }
        changes.insert(
            0,
            Change {
                key: key(CLOSED, id),
                value: Some(Arc::from(room.epoch.to_le_bytes())),
            },
        );
        self.commit(&changes)?;
        Ok(true)
    }

    // Every batch is self-contained if the process dies partway through a large prune.
    pub(crate) fn compact(&mut self, last: LeaseId) -> Result<(), OutboxError> {
        while self.floor.is_none_or(|old| old < last) {
            let mut changes: Vec<_> = self
                .journal
                .records()
                .range(key(CLOSED, LeaseId(0))..=key(CLOSED, last))
                .take(1024)
                .map(|(&key, _)| Change { key, value: None })
                .collect();
            let end = if changes.len() == 1024 {
                LeaseId(changes.last().unwrap().key.id)
            } else {
                last
            };
            changes.insert(
                0,
                Change {
                    key: META,
                    value: Some(metadata(self.node, self.host, self.next, Some(end))),
                },
            );
            self.commit(&changes)?;
            self.floor = Some(end);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use infinite_cluster::{FederationPeerRegistry, NodeCapacity, RealmTrustTier};
    use infinite_protocol::federation::{CrossRealmMode, FederatedPlayerId};
    use std::{fs, path::PathBuf, process::Command};

    const NODE: NodeId = NodeId(7);
    const HOST: RealmId = RealmId(4);
    const HISTORY: [u8; 16] = [8; 16];
    const ID: LeaseId = LeaseId(51);
    const FIRST: u64 = (7 << 32) | 1;

    fn path(tag: &str) -> PathBuf {
        let parent = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.local/settlement-tests");
        fs::create_dir_all(&parent).unwrap();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        parent.join(format!("{tag}-{}-{stamp}", std::process::id()))
    }

    fn edge() -> HybridEdgeNode {
        HybridEdgeNode::new(NODE, NodeCapacity::standard_2c_5m(), [1; 32], 64)
    }

    fn registry() -> FederationPeerRegistry {
        let mut reg = FederationPeerRegistry::new(HOST, [1; 32]);
        reg.upsert_peer(
            RealmId(2),
            "home",
            [2; 32],
            RealmTrustTier::NormalizedMegaEvent,
        );
        reg
    }

    fn partial() -> FrozenSettlement {
        let reg = registry();
        let receipts = (0..=CHUNK as u64)
            .map(|i| {
                let mut receipt = Wire {
                    attestation_id: FIRST + i,
                    outbound_grant_id: i + 1,
                    host_realm: HOST,
                    player: FederatedPlayerId {
                        home_realm: RealmId(2),
                        local_account_id: i + 5,
                    },
                    target_lease_id: ID.0,
                    archetype_code: 1,
                    mode: CrossRealmMode::FairTemplate,
                    placement_rank: 1,
                    waves_or_objectives_cleared: 2,
                    raw_honor_points: 300,
                    mmr_delta: 10,
                    duration_ms: 2000,
                    completed_ms: 4000,
                    host_to_home_mac: [0; 32],
                };
                let signed = i % 2 == 0;
                if signed {
                    reg.sign_outbound_attestation(&mut receipt).unwrap();
                }
                (receipt, signed)
            })
            .collect();
        FrozenSettlement { epoch: 3, receipts }
    }

    fn open(dir: &Path) -> FederatedOutbox {
        FederatedOutbox::open(dir, HISTORY, NODE, HOST, Duration::from_millis(1)).unwrap()
    }

    #[test]
    fn process_exit_before_ack_restores_partial_signatures_and_sequence() {
        const CHILD: &str = "INFINITE_OUTBOX_CHILD_DIR";
        let next = FIRST + CHUNK as u64 + 1;
        if let Some(dir) = std::env::var_os(CHILD) {
            let mut store = FederatedOutbox::create(dir, HISTORY, NODE, HOST).unwrap();
            store.persist(ID, &partial(), next).unwrap();
            // Skip destructors, leaving the writer lease and pending room on disk.
            std::process::exit(73);
        }
        let dir = path("exit");
        let status=Command::new(std::env::current_exe().unwrap())
            .args(["--exact","settlement_outbox::tests::process_exit_before_ack_restores_partial_signatures_and_sequence"])
            .env(CHILD,&dir).status().unwrap();
        assert_eq!(status.code(), Some(73));
        std::thread::sleep(Duration::from_millis(30));
        let mut store = open(&dir);
        let mut live = edge();
        assert_eq!(store.restore(NODE, &mut live).unwrap(), next);
        let room = &live.settlements[&ID];
        assert_eq!(*room, partial());
        assert!(!store.acknowledge(ID, room).unwrap());
        let replay = live
            .complete_federated_match_attestations(&registry(), ID, 3, next, 9999, |_| {
                panic!("rescored")
            })
            .unwrap();
        assert_eq!(replay.len(), CHUNK + 1);
        assert_eq!(replay[CHUNK].attestation_id, next - 1);
        let signed = &live.settlements[&ID];
        assert!(!store.acknowledge(ID, signed).unwrap());
        store.persist(ID, signed, next).unwrap();
        let seq = store.journal.mark();
        store.persist(ID, signed, next).unwrap();
        assert_eq!(seq, store.journal.mark());
        drop(store);
        let mut reopened = open(&dir);
        let mut live = edge();
        assert_eq!(reopened.restore(NODE, &mut live).unwrap(), next);
        assert_eq!(live.settlements[&ID], *signed);
        assert!(reopened.acknowledge(ID, signed).unwrap());
        drop(reopened);
        let reopened = open(&dir);
        let mut live = edge();
        assert_eq!(reopened.restore(NODE, &mut live).unwrap(), next);
        assert!(live.settlements.is_empty());
        assert_eq!(live.retired_matches[&ID], 3);
        drop(reopened);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wrong_identity_full_store_and_missing_chunk_fail_closed() {
        let dir = path("reject");
        drop(FederatedOutbox::create(&dir, HISTORY, NODE, HOST).unwrap());
        let timeout = Duration::from_millis(1);
        for (history, node, realm) in [
            ([1; 16], NODE, HOST),
            (HISTORY, NodeId(8), HOST),
            (HISTORY, NODE, RealmId(9)),
        ] {
            assert!(matches!(
                FederatedOutbox::open(&dir, history, node, realm, timeout),
                Err(OutboxError::IdentityMismatch)
            ));
        }
        let room = partial();
        let next = FIRST + room.receipts.len() as u64;
        let journal = Journal::open(
            &dir,
            JournalOptions {
                max_live_bytes: 256,
                ..Default::default()
            },
        )
        .unwrap();
        let mut full = FederatedOutbox {
            journal,
            node: NODE,
            host: HOST,
            next: FIRST,
            floor: None,
        };
        assert!(matches!(
            full.persist(ID, &room, next),
            Err(OutboxError::Storage(JournalError::LiveLimit))
        ));
        assert_eq!(full.journal.records().len(), 1);
        assert_eq!(full.next, FIRST);
        drop(full);
        let mut store = open(&dir);
        store.persist(ID, &room, next).unwrap();
        store
            .commit(&[Change {
                key: key(ROOM + 2, ID),
                value: None,
            }])
            .unwrap();
        drop(store);
        assert!(matches!(
            open(&dir).restore(NODE, &mut edge()),
            Err(OutboxError::InvalidRecords)
        ));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn prefix_prune_checkpoints_and_reopens_without_reusing_lease_ids() {
        let dir = path("prune");
        let mut store = FederatedOutbox::create(&dir, HISTORY, NODE, HOST).unwrap();
        let changes: Vec<_> = (1..=2050)
            .map(|id| Change {
                key: key(CLOSED, LeaseId(id)),
                value: Some(Arc::from(3u64.to_le_bytes())),
            })
            .collect();
        store.commit(&changes).unwrap();
        store.compact(LeaseId(2049)).unwrap();
        assert_eq!(store.journal.records().len(), 2);
        for id in 2051..=2180 {
            let room = FrozenSettlement {
                epoch: 1,
                receipts: vec![],
            };
            store.persist(LeaseId(id), &room, FIRST).unwrap();
            assert!(store.acknowledge(LeaseId(id), &room).unwrap());
        }
        assert!(store.journal.retained_log_files() < 256);
        drop(store);
        let mut live = edge();
        open(&dir).restore(NODE, &mut live).unwrap();
        assert_eq!(live.retired_through, Some(LeaseId(2049)));
        assert_eq!(live.retired_matches.len(), 131);
        fs::remove_dir_all(dir).unwrap();
    }
}
