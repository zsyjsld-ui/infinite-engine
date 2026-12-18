//! Old signed receipts share one immutable journal value per grant range.
//! The full MAC authenticates the grant, score and attestation ID. Keep the
//! account, date and accepted honor for the independent daily audit.
//! Neither the guest's clock nor a retry implies that the peer got our ACK.
use super::*;
use StoreLedgerError::CorruptRecord as Bad;

const HOT: usize = 2048;
const SPAN: u64 = 128;
const HEADER: &[u8; 4] = b"RC01";
// Offset in grant range, account, completion time, accepted honor, original MAC.
const WIDTH: usize = 1 + 8 + 8 + 4 + 32;

type Full = (DurableRedeemedRecord, Option<[u8; 32]>);

#[derive(Default)]
pub(super) struct History {
    recent: BTreeMap<u64, Full>,
    pages: BTreeMap<u64, Arc<[u8]>>,
    packed: usize,
    cursor: u64,
}

// The row key always denotes the first occupied slot. Gaps can include visas
// that are still in flight. Even a very late redemption must not be shadowed.
fn entries(page: &[u8]) -> impl Iterator<Item = &[u8]> {
    page[HEADER.len()..].chunks_exact(WIDTH)
}

fn offset(id: u64) -> u8 {
    (id % SPAN) as u8
}

fn first(block: u64, page: &[u8]) -> u64 {
    block * SPAN + u64::from(page[HEADER.len()])
}

fn time(row: &[u8]) -> u64 {
    u64::from_le_bytes(row[9..17].try_into().unwrap())
}

fn key(id: u64) -> RecordKey {
    RecordKey { table: TABLE_REDEEMED_GRANT, id }
}

#[derive(Default)]
pub(super) struct Edit {
    remove: Vec<u64>,
    pages: Vec<(u64, Option<Arc<[u8]>>)>,
    pub(super) pruned: usize,
}

impl History {
    pub(super) fn len(&self) -> usize {
        self.recent.len() + self.packed
    }

    fn proof(&self, id: u64) -> Option<&[u8]> {
        let page = self.pages.get(&(id / SPAN))?;
        entries(page).find(|row| row[0] == offset(id))
    }

    pub(super) fn contains(&self, id: u64) -> bool {
        self.recent.contains_key(&id) || self.proof(id).is_some()
    }

    pub(super) fn confirms(&self, receipt: &FederatedAttestationWire) -> bool {
        let id = receipt.outbound_grant_id;
        if let Some((r, mac)) = self.recent.get(&id) {
            return r.local_account_id == receipt.player.local_account_id
                && r.attestation_id == receipt.attestation_id
                && r.completed_ms == receipt.completed_ms
                && *mac == Some(receipt.host_to_home_mac);
        }
        // The caller has verified the incoming signature over all NF01 fields.
        self.proof(id).is_some_and(|row| {
            row[1..9] == receipt.player.local_account_id.to_le_bytes()
                && time(row) == receipt.completed_ms
                && row[21..] == receipt.host_to_home_mac
        })
    }

    pub(super) fn insert(&mut self, record: DurableRedeemedRecord, mac: [u8; 32]) {
        self.recent.insert(record.grant_id, (record, Some(mac)));
    }

    pub(super) fn restore(
        &mut self, id: u64, value: &Arc<[u8]>,
        mut audit: impl FnMut(u64, u64, u32) -> Result<(), StoreLedgerError>,
    ) -> Result<u64, StoreLedgerError> {
        // Legacy attestation IDs can start with the same bytes as the header.
        if matches!(value.len(), 28 | 60) {
            let (r, mac) = DurableRedeemedRecord::decode(id, value)?;
            if self.contains(id) { return Err(Bad); }
            audit(r.local_account_id, r.completed_ms, r.accepted_honor)?;
            self.recent.insert(id, (r, mac));
            return Ok(id);
        }
        if !value.starts_with(HEADER) || value.len() <= HEADER.len()
            || (value.len() - HEADER.len()) % WIDTH != 0
            || value[HEADER.len()] != offset(id) || self.pages.contains_key(&(id / SPAN))
        {
            return Err(Bad);
        }
        let mut last = None;
        for row in entries(value) {
            let slot = u64::from(row[0]);
            if slot >= SPAN { return Err(Bad); }
            let grant = id / SPAN * SPAN + slot;
            if last.is_some_and(|v| grant <= v) || self.recent.contains_key(&grant) {
                return Err(Bad);
            }
            last = Some(grant);
            audit(u64::from_le_bytes(row[1..9].try_into().unwrap()), time(row),
                u32::from_le_bytes(row[17..21].try_into().unwrap()))?;
        }
        self.packed += entries(value).count();
        self.pages.insert(id / SPAN, Arc::clone(value));
        Ok(last.unwrap())
    }

    // Visit at most one range per foreground flush. Preserve the newest
    // grants, including the durable high water mark and unsigned legacy rows.
    pub(super) fn compact(&mut self) -> Option<Edit> {
        if self.recent.len() < HOT + SPAN as usize { return None; }
        let start = self.recent.range(self.cursor..).next()
            .or_else(|| self.recent.first_key_value())?.0;
        let block = start / SPAN;
        let lo = block * SPAN;
        let hi = lo + SPAN - 1;
        let newest = *self.recent.last_key_value()?.0;
        // Never rotate into the hot tail when scanning around unsigned rows.
        self.cursor = hi.checked_add(1).unwrap_or(0);
        if newest.saturating_sub(hi) < HOT as u64 {
            self.cursor = 0;
            return None;
        }
        let mut edit = Edit::default();
        let mut rows = Vec::<[u8; WIDTH]>::new();
        if let Some(page) = self.pages.get(&block) {
            rows.extend(entries(page).map(|r| <[u8; WIDTH]>::try_from(r).unwrap()));
        }
        for (&id, (r, mac)) in self.recent.range(lo..=hi) {
            let Some(mac) = mac else { continue };
            let mut row = [0; WIDTH];
            row[0] = offset(id);
            row[1..9].copy_from_slice(&r.local_account_id.to_le_bytes());
            row[9..17].copy_from_slice(&r.completed_ms.to_le_bytes());
            row[17..21].copy_from_slice(&r.accepted_honor.to_le_bytes());
            row[21..].copy_from_slice(mac);
            rows.push(row);
            edit.remove.push(id);
        }
        if edit.remove.is_empty() { return None; }
        rows.sort_unstable_by_key(|r| r[0]);
        let mut page = HEADER.to_vec();
        page.extend_from_slice(rows.as_flattened());
        edit.pages.push((block, Some(page.into())));
        Some(edit)
    }

    pub(super) fn prune(&self, before: u64, limit: usize) -> Option<Edit> {
        let mut edit = Edit::default();
        let highest = self.recent.last_key_value().map(|(&k, _)| k).into_iter()
            .chain(self.pages.last_key_value().map(|(&b, p)| {
                b * SPAN + u64::from(entries(p).last().unwrap()[0])
            })).max()?;
        for (&block, page) in &self.pages {
            let remove = |row: &[u8]| {
                block * SPAN + u64::from(row[0]) != highest && time(row) < before
            };
            if !entries(page).any(remove) { continue; }
            let mut kept = HEADER.to_vec();
            for row in entries(page) {
                if edit.pruned < limit && remove(row) {
                    edit.pruned += 1;
                } else {
                    kept.extend_from_slice(row);
                }
            }
            let value = (kept.len() > HEADER.len()).then(|| kept.into());
            edit.pages.push((block, value));
            // Sparse cutoffs may remove just one receipt from each page.
            // Cap rewritten payload below 128 KiB even with a 1024-row budget.
            if edit.pruned == limit || edit.pages.len() == 16 { return Some(edit); }
        }
        for (&id, (r, _)) in &self.recent {
            if edit.pruned == limit { break; }
            if id != highest && r.completed_ms < before {
                edit.remove.push(id);
                edit.pruned += 1;
            }
        }
        (edit.pruned != 0).then_some(edit)
    }

    pub(super) fn changes(&self, edit: &Edit) -> Vec<Change> {
        let mut values = BTreeMap::new();
        for &id in &edit.remove {
            values.insert(key(id), None);
        }
        for (block, replacement) in &edit.pages {
            if let Some(old) = self.pages.get(block) {
                values.insert(key(first(*block, old)), None);
            }
            if let Some(page) = replacement {
                values.insert(key(first(*block, page)), Some(Arc::clone(page)));
            }
        }
        values.into_iter().map(|(key, value)| Change { key, value }).collect()
    }

    pub(super) fn apply(&mut self, edit: Edit) {
        for id in edit.remove {
            self.recent.remove(&id);
        }
        for (block, replacement) in edit.pages {
            if let Some(old) = self.pages.remove(&block) {
                self.packed -= entries(&old).count();
            }
            if let Some(page) = replacement {
                self.packed += entries(&page).count();
                self.pages.insert(block, page);
            }
        }
    }
}

#[cfg(test)]
mod tests;
