//! A single allowance for the whole generation, never one per map.
//! Only the immutable, verified bootstrap rows can acquire a pin.
use std::{sync::{Arc, Mutex}, time::Duration};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ArchiveRecoveryStats {
    /// Role restore, including fallback disk writes, after quorum acquisition.
    pub restore_us: u64,
    /// Initial roles shared or rebuilt on local disk, respectively.
    pub shared_roles: u64,
    pub disk_roles: u64,
    /// Snapshot payload bytes shared at startup (one local write avoided).
    pub shared_bytes: u64,
    /// Snapshot payload reads avoided, including the initial disk readback.
    pub avoided_read_bytes: u64,
    /// Includes in-flight readers, even after the corresponding admission.
    pub pinned_roles: u64,
    /// Budget charge includes the complete row and a metadata allowance.
    pub charged_bytes: u64,
    pub budget_bytes: u64,
}

#[derive(Clone)]
pub(crate) struct Recovery(Arc<Mutex<ArchiveRecoveryStats>>);

impl Recovery {
    pub(crate) fn new(budget_bytes: u64) -> Self {
        Self(Arc::new(Mutex::new(ArchiveRecoveryStats { budget_bytes, ..Default::default() })))
    }

    pub(crate) fn stats(&self) -> ArchiveRecoveryStats {
        *self.0.lock().expect("role recovery")
    }

    pub(crate) fn finish(&self, elapsed: Duration) {
        self.0.lock().expect("role recovery").restore_us =
            elapsed.as_micros().min(u128::from(u64::MAX)) as u64;
    }

    pub(crate) fn disk(&self, count: usize) {
        self.0.lock().expect("role recovery").disk_roles += count as u64;
    }

    pub(crate) fn pin(&self, row: &Arc<[u8]>, payload_bytes: usize) -> Option<Pin> {
        // Charge even the bytes already owned by the mirror. They may outlive
        // a later replacement. Allow space for Arc headers and index metadata.
        let charge = row.len() as u64 + 256;
        let mut s = self.0.lock().expect("role recovery");
        if charge > s.budget_bytes.saturating_sub(s.charged_bytes) { return None; }
        s.charged_bytes += charge;
        s.pinned_roles += 1;
        s.shared_roles += 1;
        s.shared_bytes += payload_bytes as u64;
        s.avoided_read_bytes += payload_bytes as u64;
        Some(Pin { row: row.clone(), payload_bytes: payload_bytes as u64, charge, recovery: self.clone() })
    }
}

/// Shared by the cold index and all pending reads. No new pin on a retry.
pub(crate) struct Pin {
    row: Arc<[u8]>,
    payload_bytes: u64,
    charge: u64,
    recovery: Recovery,
}

impl Pin {
    pub(crate) fn bytes(&self) -> &[u8] { &self.row }

    pub(crate) fn read_complete(&self) {
        let mut s = self.recovery.0.lock().expect("role recovery");
        s.avoided_read_bytes = s.avoided_read_bytes.saturating_add(self.payload_bytes);
    }
}

impl Drop for Pin {
    fn drop(&mut self) {
        let mut s = self.recovery.0.lock().expect("role recovery");
        s.pinned_roles -= 1;
        s.charged_bytes -= self.charge;
    }
}
