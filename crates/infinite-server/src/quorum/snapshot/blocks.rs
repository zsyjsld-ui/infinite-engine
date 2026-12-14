//! Ephemeral manifests. References select an immutable block of the receiver's
//! image, never a filesystem path. The result still requires replica::verify.
use super::*;
use std::{collections::BTreeMap, ops::Range};

pub(crate) const MIN_IMAGE: usize = 128 * 1024;
const MAX_BLOCKS: usize = 8192;
pub(crate) const MAX_MANIFEST: usize = MAX_BLOCKS * 32;
const LITERAL: u16 = u16::MAX;
const HEADER: usize = 4 + 4 + 32;

pub(in crate::quorum) struct Base {
    pub bytes: Vec<u8>,
    ranges: Vec<Range<usize>>,
}

impl Base {
    pub fn new(mark: JournalMark, rows: &Records) -> Result<Self, Error> {
        let bytes = replica::image(mark, rows)?;
        let ranges = replica::image_blocks(rows);
        Ok(Self { bytes, ranges })
    }

    pub fn manifest(&self) -> Option<Vec<u8>> {
        if self.bytes.len() < MIN_IMAGE || self.ranges.len() > MAX_BLOCKS { return None; }
        let mut hashes = Vec::with_capacity(self.ranges.len() * 32);
        for r in &self.ranges {
            hashes.extend(Sha256::digest(self.bytes.get(r.clone())?));
        }
        Some(hashes)
    }

    pub fn apply(&self, patch: &[u8]) -> Option<Vec<u8>> {
        if patch.len() > replica::IMAGE_LIMIT || patch.get(..4)? != b"ISB1" { return None; }
        let size = u32::from_le_bytes(patch.get(4..8)?.try_into().ok()?) as usize;
        let digest = patch.get(8..HEADER)?;
        if !(MIN_IMAGE..=replica::IMAGE_LIMIT).contains(&size) || patch.len() >= size {
            return None;
        }
        let mut input = &patch[HEADER..];
        let mut out = Vec::with_capacity(size);
        let mut count = 0;
        while !input.is_empty() {
            count += 1;
            if count > MAX_BLOCKS { return None; }
            let (id, rest) = input.split_at_checked(2)?;
            let id = u16::from_le_bytes(id.try_into().ok()?);
            let block = if id == LITERAL {
                let (len, rest) = rest.split_at_checked(4)?;
                let len = u32::from_le_bytes(len.try_into().ok()?) as usize;
                let (payload, tail) = rest.split_at_checked(len)?;
                input = tail;
                payload
            } else {
                input = rest;
                self.bytes.get(self.ranges.get(usize::from(id))?.clone())?
            };
            if block.is_empty() || block.len() > size - out.len() { return None; }
            out.extend_from_slice(block);
        }
        if out.len() != size || &Sha256::digest(&out)[..] != digest { return None; }
        Some(out)
    }
}

/// Fall back if the manifest and patch together would save less than 8 KiB.
/// The sender only keeps a compact plan until it knows the encoded size.
pub(super) fn encode(bytes: &[u8], ranges: &[Range<usize>], hashes: &[u8]) -> Option<Vec<u8>> {
    with_prefix(bytes, ranges, hashes, Vec::new())
}

pub(super) fn with_prefix(bytes: &[u8], ranges: &[Range<usize>], hashes: &[u8], mut patch: Vec<u8>) -> Option<Vec<u8>> {
    if hashes.is_empty() || hashes.len() > MAX_MANIFEST || hashes.len() % 32 != 0
        || ranges.len() > MAX_BLOCKS || !(MIN_IMAGE..=replica::IMAGE_LIMIT).contains(&bytes.len()) {
        return None;
    }
    let index: BTreeMap<_, _> = hashes.chunks_exact(32).enumerate()
        .map(|(i, hash)| (hash, i as u16)).collect();
    let mut size = HEADER;
    let mut plan = Vec::with_capacity(ranges.len());
    for r in ranges {
        let block = bytes.get(r.clone())?;
        let hash = Sha256::digest(block);
        let id = index.get(&hash[..]).copied().unwrap_or(LITERAL);
        size += if id == LITERAL { 6 + block.len() } else { 2 };
        // INSTALL also carries a 40-byte base mark.
        if size + hashes.len() + 40 + 8192 > bytes.len() { return None; }
        plan.push(id);
    }
    patch.reserve_exact(size);
    patch.extend(b"ISB1");
    patch.extend((bytes.len() as u32).to_le_bytes());
    patch.extend(Sha256::digest(bytes));
    for (r, id) in ranges.iter().zip(plan) {
        patch.extend(id.to_le_bytes());
        if id == LITERAL {
            patch.extend((r.len() as u32).to_le_bytes());
            patch.extend_from_slice(&bytes[r.clone()]);
        }
    }
    Some(patch)
}
