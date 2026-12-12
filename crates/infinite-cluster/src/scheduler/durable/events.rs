//! A bounded tail of conditional, fixed-width edits after a map snapshot.
//! Replay only builds private bytes. It never invokes application side effects.
use super::*;
use ControlError::{InvalidEvent as Bad, RevisionConflict as Conflict};
use sha2::{Digest, Sha256};

#[cfg(test)]
mod tests;

// The last possible image block is table 38. All keys use the same channel ID.
pub(super) const HEAD: u16 = 39;
const WINDOW: u16 = 64;
const MAX_BYTES: usize = 16 * 1024;
const MAX_EDITS: usize = 256;

/// One edit to an application-defined binary image. Offsets are measured in
/// bytes. The application supplies both the expected and the new value.
#[derive(Debug, Clone, Copy)]
pub struct MapEdit<'a> {
    pub offset: u32,
    pub expected: &'a [u8],
    pub replacement: &'a [u8],
}

struct Head {
    count: u16,
    stamp: ImageStamp,
    chain: [u8; 32],
}

fn key(k: ChannelKey, part: u16) -> RecordKey {
    RecordKey {
        table: HEAD + part,
        id: codec::packed(k),
    }
}

fn head(records: &Records, owner: Authority) -> Result<Option<Head>> {
    let Some(bytes) = records.get(&key(owner.key, 0)) else {
        return Ok(None);
    };
    if bytes.len() != 78 || &bytes[..4] != b"IME1" {
        return Err(Bad);
    }
    let count = u16::from_le_bytes(bytes[4..6].try_into().unwrap());
    let revision = u64::from_le_bytes(bytes[6..14].try_into().unwrap());
    if !(1..=WINDOW).contains(&count) || revision <= u64::from(count) {
        return Err(Bad);
    }
    Ok(Some(Head {
        count,
        stamp: ImageStamp {
            authority: owner,
            revision,
            digest: bytes[14..46].try_into().unwrap(),
        },
        chain: bytes[46..].try_into().unwrap(),
    }))
}

pub(super) fn encode_event(previous: ImageStamp, edits: &[MapEdit<'_>]) -> Result<Arc<[u8]>> {
    if edits.is_empty() || edits.len() > MAX_EDITS {
        return Err(Bad);
    }
    // Reject oversized input before allocating. The wire format has a
    // fixed predecessor and each edit carries an offset and a length.
    let mut size = 40;
    for edit in edits {
        let len = edit.expected.len();
        if len == 0 || len > MAX_BYTES || edit.replacement.len() != len {
            return Err(Bad);
        }
        size += 6 + len * 2;
        if size > MAX_BYTES {
            return Err(Bad);
        }
    }
    let mut bytes = Vec::with_capacity(size);
    bytes.extend(previous.revision.to_le_bytes());
    bytes.extend(previous.digest);
    for edit in edits {
        bytes.extend(edit.offset.to_le_bytes());
        bytes.extend((edit.expected.len() as u16).to_le_bytes());
        bytes.extend(edit.expected);
        bytes.extend(edit.replacement);
    }
    Ok(bytes.into())
}

// Both the writer and recovery use the exact same checks. Mutations are
// restricted to a disposable image until the single journal commit succeeds.
fn apply(image: &mut MapImage, event: &[u8]) -> Result<()> {
    if !(41..=MAX_BYTES).contains(&event.len()) || event[..8] != image.stamp.revision.to_le_bytes()
    {
        return Err(Bad);
    }
    let mut bytes = &event[40..];
    let mut end = 0;
    let mut count = 0;
    while !bytes.is_empty() {
        count += 1;
        if count > MAX_EDITS || bytes.len() < 6 {
            return Err(Bad);
        }
        let start = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
        let len = u16::from_le_bytes(bytes[4..6].try_into().unwrap()) as usize;
        if start < end || len == 0 || bytes.len() < 6 + 2 * len {
            return Err(Bad);
        }
        end = start.checked_add(len).ok_or(Bad)?;
        let range = image.bytes.get_mut(start..end).ok_or(Bad)?;
        let expected = &bytes[6..6 + len];
        let next = &bytes[6 + len..6 + len * 2];
        if range != expected || next == expected {
            return Err(Bad);
        }
        range.copy_from_slice(next);
        bytes = &bytes[6 + 2 * len..];
    }
    image.stamp.revision = image.stamp.revision.checked_add(1).ok_or(Bad)?;
    Ok(())
}

fn link(prev: [u8; 32], event: &[u8]) -> [u8; 32] {
    Sha256::new()
        .chain_update(prev)
        .chain_update(event)
        .finalize()
        .into()
}

pub(super) fn latest(records: &Records, owner: Authority) -> Result<Option<ImageStamp>> {
    match head(records, owner)? {
        Some(h) => Ok(Some(h.stamp)),
        None => codec::stamp(records, owner),
    }
}

pub(super) fn read(records: &Records, owner: Authority) -> Result<MapImage> {
    let mut image = codec::read_image(records, owner)?;
    let Some(h) = head(records, owner)? else {
        return Ok(image);
    };
    let mut chain = image.stamp.digest;
    for i in 1..=h.count {
        let event = records.get(&key(owner.key, i)).ok_or(Bad)?;
        if i == 1 && event.get(8..40) != Some(chain.as_slice()) {
            return Err(Bad);
        }
        apply(&mut image, event)?;
        chain = link(chain, event);
    }
    if image.stamp.revision != h.stamp.revision
        || chain != h.chain
        || <[u8; 32]>::from(Sha256::digest(&image.bytes)) != h.stamp.digest
    {
        return Err(Bad);
    }
    image.stamp = h.stamp;
    Ok(image)
}

pub(super) fn validate(layout: &Layout, records: &Records) -> Result<()> {
    let mut expected = 0usize;
    let mut actual = 0usize;
    for (k, _) in records.range(RecordKey { table: HEAD, id: 0 }..) {
        actual += 1;
        if k.table == HEAD {
            let owner = layout.authority(codec::unpack(k.id)?).ok_or(Bad)?;
            let h = head(records, owner)?.ok_or(Bad)?;
            expected += 1 + usize::from(h.count);
            if codec::stamp(records, owner)?.is_none() {
                return Err(ControlError::MissingImage);
            }
        }
    }
    if actual != expected {
        return Err(Bad);
    }
    Ok(())
}

pub(super) struct Prepared {
    pub stamp: ImageStamp,
    pub changes: Vec<Change>,
    pub image: Option<MapImage>,
}

impl Prepared {
    fn retry(stamp: ImageStamp) -> Self {
        Self {
            stamp,
            changes: Vec::new(),
            image: None,
        }
    }
}

impl DurableCluster {
    /// Apply a batch as one revision. Repeating the last exact request after a
    /// lost ACK returns the same stamp without another write. Use 1 to 256
    /// sorted, disjoint edits with equal nonzero lengths and changed bytes.
    /// The encoded event (40 + sum of 6 + twice each length) is at most
    /// 16 KiB. Appending to a full 64-entry tail folds it into a new base.
    pub fn append_map_event(
        &mut self,
        previous: ImageStamp,
        edits: &[MapEdit<'_>],
        now_ms: u64,
    ) -> Result<ImageStamp> {
        self.verify_live_owner(previous.authority, now_ms)?;
        let event = encode_event(previous, edits)?;
        let prepared = self.prepare_event(previous, event, || None)?;
        self.commit(&prepared.changes)?;
        if prepared.image.is_some() {
            self.last_append = prepared.image;
        }
        Ok(prepared.stamp)
    }

    pub(super) fn prepare_event(
        &mut self,
        previous: ImageStamp,
        event: Arc<[u8]>,
        cached: impl FnOnce() -> Option<MapImage>,
    ) -> Result<Prepared> {
        let owner = previous.authority;
        let records = self.journal.records();
        let old = head(records, owner)?;
        let current = if let Some(h) = &old {
            if records.get(&key(owner.key, h.count)) == Some(&event) {
                return Ok(Prepared::retry(h.stamp));
            }
            h.stamp
        } else {
            codec::stamp(records, owner)?.ok_or(ControlError::MissingImage)?
        };
        if current != previous {
            return Err(Conflict);
        }
        if previous.revision == u64::MAX {
            return Err(ControlError::SequenceExhausted);
        }
        // Consult caches only after checking the journal and predecessor.
        // Take ownership before applying edits so failures cannot poison retries.
        let mut image = match cached().or_else(|| self.last_append.take()) {
            Some(image) if image.stamp == previous => image,
            _ => read(records, owner)?,
        };
        let (count, chain) = old.map_or((0, previous.digest), |h| (h.count, h.chain));
        let mut changes = Vec::new();
        let (index, chain) = if count == WINDOW {
            // Fold the previous tail and append the new event atomically. The
            // newest event remains available for an exact retry across a fold.
            let (_, base) = codec::save_image(records, owner, previous.revision, &image.bytes)?;
            changes = base;
            (1, previous.digest)
        } else {
            (count + 1, chain)
        };
        apply(&mut image, &event)?;
        image.stamp.digest = Sha256::digest(&image.bytes).into();
        // Match head() exactly. Only the final, shared record needs a heap allocation.
        let mut header = [0; 78];
        header[..4].copy_from_slice(b"IME1");
        header[4..6].copy_from_slice(&index.to_le_bytes());
        header[6..14].copy_from_slice(&image.stamp.revision.to_le_bytes());
        header[14..46].copy_from_slice(&image.stamp.digest);
        header[46..].copy_from_slice(&link(chain, &event));
        changes.reserve_exact(2 + usize::from(count.saturating_sub(index)));
        changes.push(Change {
            key: key(owner.key, 0),
            value: Some(Arc::new(header)),
        });
        changes.push(Change {
            key: key(owner.key, index),
            value: Some(event),
        });
        for part in index + 1..=count {
            changes.push(Change {
                key: key(owner.key, part),
                value: None,
            });
        }
        Ok(Prepared {
            stamp: image.stamp,
            changes,
            image: Some(image),
        })
    }

    /// Replace the complete application image after consuming all edits. The
    /// supplied predecessor prevents a delayed snapshot erasing newer events.
    pub fn replace_map_image(
        &mut self,
        previous: ImageStamp,
        revision: u64,
        bytes: &[u8],
        now_ms: u64,
    ) -> Result<ImageStamp> {
        self.verify_live_owner(previous.authority, now_ms)?;
        self.save_checked(previous.authority, Some(previous), revision, bytes)
    }

    pub(super) fn save_checked(
        &mut self,
        owner: Authority,
        previous: Option<ImageStamp>,
        revision: u64,
        bytes: &[u8],
    ) -> Result<ImageStamp> {
        let prepared = self.prepare_snapshot(owner, previous, revision, bytes)?;
        self.commit(&prepared.changes)?;
        Ok(prepared.stamp)
    }

    pub(super) fn prepare_snapshot(
        &self,
        owner: Authority,
        previous: Option<ImageStamp>,
        revision: u64,
        bytes: &[u8],
    ) -> Result<Prepared> {
        let records = self.journal.records();
        let tail = head(records, owner)?;
        let current = match &tail {
            Some(h) => Some(h.stamp),
            None => codec::stamp(records, owner)?,
        };
        if let Some(stamp) = current {
            if revision == stamp.revision && <[u8; 32]>::from(Sha256::digest(bytes)) == stamp.digest
            {
                return Ok(Prepared::retry(stamp));
            }
            if tail.is_some() && previous.is_none() {
                return Err(Conflict);
            }
            if revision <= stamp.revision {
                return Err(ControlError::InvalidImage);
            }
        }
        if previous.is_some() && previous != current {
            return Err(Conflict);
        }
        let (stamp, mut changes) = codec::save_image(records, owner, revision, bytes)?;
        if let Some(h) = tail {
            for part in 0..=h.count {
                changes.push(Change {
                    key: key(owner.key, part),
                    value: None,
                });
            }
        }
        Ok(Prepared {
            stamp,
            changes,
            image: None,
        })
    }
}
