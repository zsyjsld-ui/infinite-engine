//! Shared snapshot budget, FIFO admission and optional bounded backfill.
use super::*;
use std::collections::VecDeque;

#[derive(Debug, Clone)]
pub enum SnapshotPoolError {
    InvalidBudget,
    Duplicate(ChannelKey),
    Unknown(ChannelKey),
    Sealed,
    /// A stage request was rejected without changing the buffered image.
    Rejected(SnapshotError),
    /// Inspect the frozen images and take this channel out before continuing.
    Failed(ChannelKey, SnapshotError),
    Timeout,
}

#[derive(Debug, Copy, Clone, Default)]
pub struct SnapshotPoolStats {
    /// A frozen channel is excluded from ready and pending, but remains charged.
    pub failed: Option<ChannelKey>,
    pub ready: usize,
    pub pending: usize,
    pub staged_bytes: usize,
    pub submitted_bytes: usize,
    pub peak_bytes: usize,
    pub confirmed: u64,
    pub superseded: u64,
}

const LOOKAHEAD: usize = 8;
const MAX_BACKFILL: usize = 3;

/// Counts accepted backfills, including those still awaiting a receipt.
#[derive(Debug, Copy, Clone, Default)]
pub struct SnapshotBackfillStats {
    pub enabled: bool,
    /// Number of leading ready channels that cannot be passed again.
    pub protected: usize,
    pub admitted: u64,
    pub bytes: u64,
}

enum Attempt {
    Sent(usize),
    TooLarge(usize),
    Full(usize),
    Busy,
}

type PoolResult<T> = std::result::Result<T, SnapshotPoolError>;

/// One exclusive producer for a set of channels. Each channel reserves one
/// latest image. Accepted images share the rest of the payload budget, even
/// after the writer has released its credits but before receipts are read.
/// Dropping this pool discards unsent images. Drain before closing the writer.
pub struct SnapshotPool {
    channels: BTreeMap<ChannelKey, (usize, SnapshotBuffer)>,
    ready: VecDeque<ChannelKey>,
    pending: VecDeque<ChannelKey>,
    slots: usize,
    window: usize,
    stats: SnapshotPoolStats,
    backfill: SnapshotBackfillStats,
    failed: Option<(ChannelKey, SnapshotError)>,
    sealed: bool,
}

impl MapSubmitter {
    /// Pass each confirmed stamp and its maximum snapshot size in bytes.
    /// The total budget must cover the sum of those sizes plus the largest
    /// one, so a large head can always make progress once earlier writes clear.
    pub fn snapshot_pool(
        &self,
        channels: &[(ImageStamp, usize)],
        max_bytes: usize,
    ) -> PoolResult<SnapshotPool> {
        use SnapshotPoolError::*;
        let mut entries = BTreeMap::new();
        let mut window = max_bytes;
        let mut largest = 0;
        for &(stamp, cap) in channels {
            if cap == 0 || cap > codec::MAX_IMAGE.min(self.options.max_pending_bytes) {
                return Err(InvalidBudget);
            }
            let key = stamp.authority.key;
            if entries
                .insert(key, (cap, self.snapshot_buffer(stamp)))
                .is_some()
            {
                return Err(Duplicate(key));
            }
            window = window.checked_sub(cap).ok_or(InvalidBudget)?;
            largest = largest.max(cap);
        }
        if entries.is_empty() || window < largest {
            return Err(InvalidBudget);
        }
        let slots = entries.len().min(self.options.max_pending);
        Ok(SnapshotPool {
            ready: VecDeque::with_capacity(entries.len()),
            pending: VecDeque::with_capacity(slots),
            channels: entries,
            slots,
            window: window.min(self.options.max_pending_bytes),
            stats: SnapshotPoolStats::default(),
            backfill: SnapshotBackfillStats::default(),
            failed: None,
            sealed: false,
        })
    }
}

impl SnapshotPool {
    /// Read the confirmed stamp and any unconfirmed images without bypassing scheduling.
    pub fn channel(&self, key: ChannelKey) -> Option<&SnapshotBuffer> {
        self.channels.get(&key).map(|(_, b)| b)
    }

    pub fn stats(&self) -> SnapshotPoolStats {
        SnapshotPoolStats {
            failed: self.failed.as_ref().map(|(key, _)| *key),
            ready: self.ready.len(),
            pending: self.pending.len(),
            ..self.stats
        }
    }

    /// Opt in to filling byte gaps behind the head. The default is strict
    /// FIFO. Changing this setting never clears outstanding protection.
    pub fn set_backfill(&mut self, enabled: bool) {
        self.backfill.enabled = enabled;
    }

    pub fn backfill_stats(&self) -> SnapshotBackfillStats {
        self.backfill
    }

    pub fn is_idle(&self) -> bool {
        self.failed.is_none() && self.pending.is_empty() && self.ready.is_empty()
    }

    /// Replace an unsent image without changing its position in the queue.
    pub fn stage(
        &mut self,
        key: ChannelKey,
        revision: u64,
        bytes: &Arc<[u8]>,
    ) -> PoolResult<Option<u64>> {
        use SnapshotPoolError::*;
        if self.sealed {
            return Err(Sealed);
        }
        let (cap, b) = self.channels.get_mut(&key).ok_or(Unknown(key))?;
        if bytes.len() > *cap {
            return Err(Rejected(SnapshotError::Admission(MapSubmitError::Oversize)));
        }
        let old = b.staged().map_or(0, |(_, image)| image.len());
        let replaced = b.stage(revision, bytes).map_err(Rejected)?;
        let s = &mut self.stats;
        if replaced.is_some() {
            s.superseded = s.superseded.saturating_add(1);
        } else if b.submitted().is_none() {
            self.ready.push_back(key);
        }
        s.staged_bytes = s.staged_bytes - old + bytes.len();
        s.peak_bytes = s.peak_bytes.max(s.staged_bytes + s.submitted_bytes);
        Ok(replaced)
    }

    /// At most 32 receipt checks and 32 single admissions. Never wait on I/O.
    /// Optional backfill looks ahead at most eight positions and can admit
    /// up to three smaller snapshots while preserving the head's turn.
    pub fn poll(&mut self) -> PoolResult<SnapshotPoolStats> {
        self.check_failure()?;
        for _ in 0..self.pending.len().min(MAX_BATCH) {
            self.receive_front(None)?;
        }
        for attempt in 0..MAX_BATCH {
            if self.ready.is_empty() || self.pending.len() == self.slots {
                break;
            }
            let space = self.window - self.stats.submitted_bytes;
            match self.submit_at(0, space)? {
                Attempt::Sent(_) => continue,
                Attempt::Busy => break,
                Attempt::TooLarge(len) | Attempt::Full(len) => {
                    self.fill_gap(len, MAX_BATCH - attempt - 1)?;
                    break;
                }
            }
        }
        Ok(self.stats())
    }

    // Only one scan per poll. A fitting request never reorders the remaining
    // queue. After this pass, every skipped entry must leave before the next
    // pass, even if a producer replaces its bytes on every tick.
    fn fill_gap(&mut self, head_len: usize, remaining: usize) -> PoolResult<()> {
        let space = self.window - self.stats.submitted_bytes;
        if !self.backfill.enabled
            || self.backfill.protected != 0
            || self.ready.len() < 2
            || remaining == 0
            || space == 0
        {
            return Ok(());
        }
        let head = &self.channels[&self.ready[0]].1;
        let mut room = space.min(head.writer_space());
        if room == 0 || room >= head_len {
            // No credit, or the head fits again in our latest observation.
            return Ok(());
        }
        let mut index = 1;
        let mut added = 0;
        for _ in 0..remaining.min(LOOKAHEAD) {
            if index == self.ready.len() || self.pending.len() == self.slots || room == 0 {
                break;
            }
            let len = match self.submit_at(index, room)? {
                Attempt::TooLarge(_) => {
                    index += 1;
                    continue;
                }
                Attempt::Full(_) | Attempt::Busy => break,
                Attempt::Sent(len) => len,
            };
            self.backfill.protected = index;
            self.backfill.admitted = self.backfill.admitted.saturating_add(1);
            self.backfill.bytes = self.backfill.bytes.saturating_add(len as u64);
            room -= len;
            added += 1;
            if added == MAX_BACKFILL {
                break;
            }
        }
        Ok(())
    }

    fn submit_at(&mut self, index: usize, space: usize) -> PoolResult<Attempt> {
        let key = self.ready[index];
        let b = &mut self.channels.get_mut(&key).unwrap().1;
        let len = b.staged().unwrap().1.len();
        if len > space {
            return Ok(Attempt::TooLarge(len));
        }
        let result = match b.poll() {
            Ok(SnapshotState::Retry(MapSubmitError::Full)) => return Ok(Attempt::Full(len)),
            Ok(SnapshotState::Retry(_)) => return Ok(Attempt::Busy),
            Ok(SnapshotState::Pending) => {
                self.pending.push_back(key);
                self.stats.staged_bytes -= len;
                self.stats.submitted_bytes += len;
                Ok(Attempt::Sent(len))
            }
            Ok(SnapshotState::Idle) => unreachable!("ready image"),
            Err(e) => Err(self.freeze(key, e)),
        };
        if index == 0 {
            self.ready.pop_front();
            self.backfill.protected = self.backfill.protected.saturating_sub(1);
        } else {
            self.ready.remove(index);
        }
        result
    }

    fn receive_front(&mut self, wait: Option<Duration>) -> PoolResult<()> {
        let key = self.pending.pop_front().unwrap();
        let b = &mut self.channels.get_mut(&key).unwrap().1;
        let len = b.submitted().unwrap().1.len();
        match b.receive(wait) {
            Ok(false) => self.pending.push_back(key),
            Ok(true) => {
                self.stats.submitted_bytes -= len;
                self.stats.confirmed = self.stats.confirmed.saturating_add(1);
                if b.staged().is_some() {
                    self.ready.push_back(key);
                }
            }
            Err(e) => return Err(self.freeze(key, e)),
        }
        Ok(())
    }

    fn freeze(&mut self, key: ChannelKey, e: SnapshotError) -> SnapshotPoolError {
        self.failed = Some((key, e.clone()));
        SnapshotPoolError::Failed(key, e)
    }

    fn check_failure(&self) -> PoolResult<()> {
        if let Some((key, e)) = &self.failed {
            return Err(SnapshotPoolError::Failed(*key, e.clone()));
        }
        Ok(())
    }

    /// Transfer the failed channel and its retained bytes to the caller for
    /// reconciliation. The remaining channels can then resume polling.
    pub fn take_failed(&mut self) -> Option<(SnapshotBuffer, SnapshotError)> {
        let (key, error) = self.failed.take()?;
        let (_, b) = self.channels.remove(&key).unwrap();
        self.stats.submitted_bytes -= b.submitted().map_or(0, |(_, v)| v.len());
        self.stats.staged_bytes -= b.staged().map_or(0, |(_, v)| v.len());
        Some((b, error))
    }

    /// Permanently stop staging and wait on receipts outside simulation and
    /// writer threads. A timeout keeps all work intact for another drain.
    pub fn drain(&mut self, timeout: Duration) -> PoolResult<()> {
        self.sealed = true;
        self.check_failure()?;
        let start = Instant::now();
        while !self.is_idle() {
            if start.elapsed() >= timeout {
                return Err(SnapshotPoolError::Timeout);
            }
            self.poll()?;
            if self.is_idle() {
                break;
            }
            let remaining = timeout.saturating_sub(start.elapsed());
            if self.pending.is_empty() {
                // Other producers own all credits, or the admission lock is busy.
                thread::sleep(remaining.min(Duration::from_millis(1)));
            } else {
                self.receive_front(Some(remaining))?;
            }
        }
        Ok(())
    }
}
