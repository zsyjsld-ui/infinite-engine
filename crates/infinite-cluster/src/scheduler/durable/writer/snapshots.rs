//! Optional simulation-side coalescing for self-contained replacement images.
//! Never coalesce events, accepted jobs, or writes requiring a receipt per revision.
use super::*;

#[derive(Clone, Debug)]
pub enum SnapshotError {
    Admission(MapSubmitError),
    Write(Arc<ControlError>),
    /// No receipt. Reopen and reconcile the submitted revision before retrying.
    Disconnected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotState {
    /// Every staged image has been covered by a confirmed snapshot.
    Idle,
    /// An accepted write is waiting for its receipt.
    Pending,
    /// No new write was accepted. Call poll again on a subsequent tick.
    Retry(MapSubmitError),
}

struct Image {
    revision: u64,
    bytes: Arc<[u8]>,
}

/// One channel with one confirmed predecessor, at most one accepted image,
/// and one replaceable image outside the writer's queue. Keep this buffer
/// until it is idle. Dropping it loses unsent work and never cancels a commit.
pub struct SnapshotBuffer {
    client: MapSubmitter,
    confirmed: ImageStamp,
    submitted: Option<(Image, MapTicket)>,
    staged: Option<Image>,
    stopped: Option<SnapshotError>,
}

impl MapSubmitter {
    /// Use one exclusive producer per channel, starting from a confirmed stamp.
    pub fn snapshot_buffer(&self, confirmed: ImageStamp) -> SnapshotBuffer {
        SnapshotBuffer {
            client: self.clone(),
            confirmed,
            submitted: None,
            staged: None,
            stopped: None,
        }
    }
}

impl SnapshotBuffer {
    pub fn confirmed(&self) -> ImageStamp {
        self.confirmed
    }

    /// The accepted image, retained even when a receipt was lost.
    pub fn submitted(&self) -> Option<(u64, &Arc<[u8]>)> {
        self.submitted.as_ref().map(|(i, _)| (i.revision, &i.bytes))
    }

    /// The newest unsent image. This image is volatile.
    pub fn staged(&self) -> Option<(u64, &Arc<[u8]>)> {
        self.staged.as_ref().map(|i| (i.revision, &i.bytes))
    }

    /// Replace only an unsent snapshot and return its superseded revision.
    /// Staging never submits or confirms anything. Revisions must increase.
    pub fn stage(
        &mut self,
        revision: u64,
        bytes: &Arc<[u8]>,
    ) -> std::result::Result<Option<u64>, SnapshotError> {
        if let Some(error) = &self.stopped {
            return Err(error.clone());
        }
        let latest = self
            .staged
            .as_ref()
            .or_else(|| self.submitted.as_ref().map(|(i, _)| i))
            .map_or(self.confirmed.revision, |i| i.revision);
        if revision <= latest || !(1..=codec::MAX_IMAGE).contains(&bytes.len()) {
            return Err(SnapshotError::Write(Arc::new(ControlError::InvalidImage)));
        }
        if bytes.len() > self.client.options.max_pending_bytes {
            return Err(SnapshotError::Admission(MapSubmitError::Oversize));
        }
        let next = Image {
            revision,
            bytes: bytes.clone(),
        };
        Ok(self.staged.replace(next).map(|i| i.revision))
    }

    /// Check at most one receipt and attempt at most one submission. A terminal
    /// error freezes both images for reconciliation. No automatic replay.
    pub fn poll(&mut self) -> std::result::Result<SnapshotState, SnapshotError> {
        if let Some(error) = &self.stopped {
            return Err(error.clone());
        }
        if !self.receive(None)? {
            return Ok(SnapshotState::Pending);
        }
        let result = self.submit_staged();
        if let Err(error) = &result {
            self.stopped = Some(error.clone());
        }
        result
    }

    // Advisory only. A concurrent producer can change either credit before
    // admission, so the ordinary nonblocking checks still apply to each write.
    pub(super) fn writer_space(&self) -> usize {
        let Ok(state) = self.client.admission_lock() else {
            return 0;
        };
        if state.stats.pending == self.client.options.max_pending {
            return 0;
        }
        self.client.options.max_pending_bytes - state.stats.pending_bytes
    }

    // Pool scheduling separates collecting a receipt from assigning a new
    // slot. Only the shutdown path may pass a blocking timeout.
    pub(super) fn receive(
        &mut self,
        wait: Option<Duration>,
    ) -> std::result::Result<bool, SnapshotError> {
        let Some((_, ticket)) = &self.submitted else {
            return Ok(true);
        };
        let outcome = match wait {
            Some(timeout) => match ticket.recv_timeout(timeout) {
                Err(mpsc::RecvTimeoutError::Timeout) => return Ok(false),
                result => result.ok(),
            },
            None => match ticket.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return Ok(false),
                result => result.ok(),
            },
        };
        let error = match outcome {
            Some(Ok(stamp)) => {
                self.confirmed = stamp;
                self.submitted = None;
                return Ok(true);
            }
            Some(Err(e)) => SnapshotError::Write(e),
            None => SnapshotError::Disconnected,
        };
        self.stopped = Some(error.clone());
        Err(error)
    }

    fn submit_staged(&mut self) -> std::result::Result<SnapshotState, SnapshotError> {
        let Some(next) = &self.staged else {
            return Ok(SnapshotState::Idle);
        };
        // Only the newly confirmed predecessor can authorize this snapshot.
        let request = MapWrite::replace(self.confirmed, next.revision, next.bytes.clone())
            .map_err(|e| SnapshotError::Write(Arc::new(e)))?;
        match self.client.try_submit(&request) {
            Ok(ticket) => {
                self.submitted = Some((self.staged.take().unwrap(), ticket));
                Ok(SnapshotState::Pending)
            }
            Err(e @ (MapSubmitError::Busy | MapSubmitError::Full)) => Ok(SnapshotState::Retry(e)),
            Err(e) => Err(SnapshotError::Admission(e)),
        }
    }
}
