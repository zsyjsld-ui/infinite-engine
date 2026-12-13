//! Admission reserves room for a future retirement. Writes are never rejected
//! for lack of memory, even when an old generation is still being saved.
use std::sync::{Arc, Mutex};

/// Leave one maximum-size archive frame per map/account in addition to the
/// measured pending payloads. No buffers are allocated for this allowance.
pub(crate) const FRAME_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ArchiveMemory {
    /// One eighth of safe RAM above the host baseline, capped at 512 MiB.
    pub budget_bytes: u64,
    /// Online, in grace or dirty. A warm reconnect reuses its reservation.
    pub reserved_accounts: u64,
    /// Estimated payload and job bytes, including old generations in flight.
    pub pending_bytes: u64,
    /// Only admissions needing another map/account reservation are blocked.
    pub blocked: bool,
    /// Cumulative memory refusals, separate from the slowdown rate limiter.
    pub denied: u64,
}

impl ArchiveMemory {
    pub fn charged_bytes(self) -> u64 {
        self.reserved_accounts.saturating_mul(FRAME_BYTES as u64).saturating_add(self.pending_bytes)
    }

    fn refresh(&mut self) {
        let charged = self.charged_bytes();
        self.blocked = self.budget_bytes.saturating_sub(charged) < FRAME_BYTES as u64
            || (self.blocked && self.pending_bytes > 0 && charged > self.budget_bytes * 3 / 4);
    }

    fn check(&mut self) -> Result<(), String> {
        if self.blocked {
            self.denied = self.denied.saturating_add(1);
            return Err("offline archive memory budget exhausted, retry later".into());
        }
        Ok(())
    }
}

pub(crate) struct Budget {
    usage: Mutex<ArchiveMemory>,
}

impl Budget {
    pub(crate) fn limit(headroom_mib: u32) -> u64 {
        u64::from(headroom_mib.min(4096)) * 1024 * 1024 / 8
    }

    pub fn new(headroom_mib: u32) -> Self {
        let budget_bytes = Self::limit(headroom_mib);
        Self { usage: Mutex::new(ArchiveMemory { budget_bytes, blocked: budget_bytes == 0, ..Default::default() }) }
    }

    pub fn snapshot(&self) -> ArchiveMemory {
        *self.usage.lock().expect("archive memory")
    }

    // Cheap preflight before allocating handles, issuing tickets or reading
    // from disk. Only reserve() authorizes the actual attachment.
    pub fn check(&self) -> Result<(), String> {
        self.usage.lock().expect("archive memory").check()
    }

    pub fn reserve(self: &Arc<Self>) -> Result<Reservation, String> {
        let mut m = self.usage.lock().expect("archive memory");
        m.check()?;
        m.reserved_accounts += 1;
        m.refresh();
        Ok(Reservation(self.clone()))
    }

    pub fn pending(self: &Arc<Self>, bytes: usize) -> Pending {
        let mut pending = Pending { budget: self.clone(), bytes: 0 };
        pending.resize(bytes);
        pending
    }
}

impl Default for Budget {
    fn default() -> Self { Self::new(4096) }
}

/// Held through admission rollback, disconnect, retries and unmount.
pub(crate) struct Reservation(Arc<Budget>);

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut m = self.0.usage.lock().expect("archive memory");
        m.reserved_accounts -= 1;
        m.refresh();
    }
}

/// Travels with the Write, not the queue: submit, requeue and a full channel
/// move ownership without ever freeing or charging the same bytes twice.
pub(crate) struct Pending {
    budget: Arc<Budget>,
    bytes: u64,
}

impl Pending {
    pub fn resize(&mut self, bytes: usize) {
        let mut m = self.budget.usage.lock().expect("archive memory");
        m.pending_bytes = m.pending_bytes - self.bytes + bytes as u64;
        self.bytes = bytes as u64;
        m.refresh();
    }
}

impl Drop for Pending {
    fn drop(&mut self) { self.resize(0); }
}
