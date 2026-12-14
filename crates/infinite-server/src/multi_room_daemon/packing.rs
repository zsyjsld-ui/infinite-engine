//! Negotiate at the public edge. A relay can compress for its own client
//! without requiring its authority or the private trunk to change formats.
use infinite_protocol::{battle, bundle};
use crate::adaptive::PackingEffort;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};

#[cfg(test)]
mod tests;

const LINK: u8 = 1;
const CPU: u8 = 2;
const REDUCED: u8 = 4;
const HOLD_MS: u64 = 3_000;

/// Cumulative counters for automatic edge packing since host startup.
/// Worker-forced packing and transport framing are excluded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PackingStats {
    pub automatic: bool,
    pub negotiated_sessions: u64,
    pub packed_batches: u64,
    pub saved_body_bytes: u64,
    pub egress_pressure: bool,
    pub cpu_paused: bool,
}

#[derive(Default)]
pub(crate) struct Meter {
    disabled: AtomicBool,
    state: AtomicU8,
    negotiated: AtomicU64,
    negotiated_v2: AtomicU64,
    batches: AtomicU64,
    saved: AtomicU64,
}

impl Meter {
    pub fn set_enabled(&self, enabled: bool) {
        self.disabled.store(!enabled, Relaxed);
    }

    pub fn record(&self, saved: usize) {
        if saved != 0 {
            self.saved.fetch_add(saved as u64, Relaxed);
            self.batches.fetch_add(1, Relaxed);
        }
    }

    pub fn v2_sessions(&self) -> u64 {
        self.negotiated_v2.load(Relaxed)
    }

    pub fn effort(&self) -> PackingEffort {
        let state = self.state.load(Relaxed);
        if state & CPU != 0 { PackingEffort::Paused }
        else if state & REDUCED != 0 { PackingEffort::Reduced }
        else { PackingEffort::Full }
    }

    pub fn stats(&self) -> PackingStats {
        let state = self.state.load(Relaxed);
        PackingStats {
            automatic: !self.disabled.load(Relaxed),
            negotiated_sessions: self.negotiated.load(Relaxed),
            packed_batches: self.batches.load(Relaxed),
            saved_body_bytes: self.saved.load(Relaxed),
            egress_pressure: state & LINK != 0,
            cpu_paused: state & CPU != 0,
        }
    }
}

/// Owned by the coordinator. Socket tasks only read one atomic flag byte.
#[derive(Default)]
pub(crate) struct Controller {
    last_ms: u64,
    last_demand: u64,
    hot: bool,
    hold_until: u64,
    cpu_until: u64,
    reduced_until: u64,
}

impl Controller {
    pub fn observe(&mut self, meter: &Meter, now: u64, bytes: u64, health: crate::EgressHealth, effort: PackingEffort) {
        match effort {
            PackingEffort::Paused => {
                self.cpu_until = now.saturating_add(1_000);
                self.reduced_until = now.saturating_add(2_000);
            }
            PackingEffort::Reduced => self.reduced_until = self.reduced_until.max(now.saturating_add(1_000)),
            PackingEffort::Full => {}
        }
        if health.saturated || health.coordinate_stride > 1 {
            self.hot = true;
            self.hold_until = now.saturating_add(HOLD_MS);
        }
        let elapsed = now.saturating_sub(self.last_ms);
        if elapsed >= 500 {
            // Include savings in the estimated uncompressed demand. Otherwise
            // successful compression would turn itself off every other window.
            let demand = bytes.wrapping_add(meter.saved.load(Relaxed));
            let kbps = demand.wrapping_sub(self.last_demand).saturating_mul(8) / elapsed;
            self.last_ms = now;
            self.last_demand = demand;
            let target = u64::from(health.target_kbps);
            if target != 0 && kbps.saturating_mul(5) >= target * 4 {
                self.hot = true;
                self.hold_until = now.saturating_add(HOLD_MS);
            } else if now >= self.hold_until && (target == 0 || kbps.saturating_mul(5) <= target * 3) {
                self.hot = false;
            }
        }
        let mut state = if self.hot { LINK } else { 0 };
        if now < self.cpu_until { state |= CPU; }
        else if now < self.reduced_until { state |= REDUCED; }
        meter.state.store(state, Relaxed);
    }
}

#[derive(Default)]
pub(crate) struct Session {
    expected: Option<[u8; 22]>,
    packing: bundle::RecordPacking,
    slow_until: u64,
}

impl Session {
    pub fn bind(&mut self, welcome: &[u8]) {
        *self = Self::default();
        if let Ok(battle::ServerFrame::Welcome(w)) = battle::decode_server(welcome) {
            self.expected = bundle::packed_records_ack(w.epoch, w.stream);
        }
    }

    /// Consume the dedicated capability only on the reliable stream, after
    /// envelope validation. No data ACK, command, or sequence is synthesized.
    pub fn consume(&mut self, bytes: &[u8], meter: &Meter) -> bool {
        if !bytes.starts_with(bundle::PACKED_ACK_PREFIX) { return false; }
        if let Some(mut expected) = self.expected {
            let mode = match bytes.get(5) {
                Some(1) => bundle::RecordPacking::V1,
                Some(2) => bundle::RecordPacking::V2,
                _ => return true,
            };
            expected[5] = bytes[5];
            if bytes == expected {
                self.expected = None;
                self.packing = mode;
                meter.negotiated.fetch_add(1, Relaxed);
                if mode == bundle::RecordPacking::V2 {
                    meter.negotiated_v2.fetch_add(1, Relaxed);
                }
            }
        }
        true
    }

    pub fn slow_path(&mut self, now: u64) {
        self.slow_until = now.saturating_add(HOLD_MS);
    }

    pub fn plan(&self, meter: &Meter, now: u64, packet: &[u8]) -> bundle::PackingPlan {
        let min = if self.packing == bundle::RecordPacking::V2 { 64 } else { 128 };
        if self.packing == bundle::RecordPacking::Off || packet.len() < min {
            return bundle::RecordPacking::Off.into();
        }
        // Preserve the zero-copy path for standalone motion. Its cadence
        // already responds to ACK delays, including during mass re-entry.
        let batch = packet.starts_with(&bundle::BUNDLE_V2_MAGIC) && packet[4] & 0x80 != 0;
        if !batch && (packet.starts_with(b"IS") || !bundle::packable_record(packet, self.packing)) {
            return bundle::RecordPacking::Off.into();
        }
        // Decide from a single snapshot. Escalating CPU pressure never enables
        // packing by itself, including on a legacy or unnegotiated connection.
        let state = meter.state.load(Relaxed);
        if state & CPU != 0 || (state & LINK == 0 && now >= self.slow_until) || meter.disabled.load(Relaxed) {
            return bundle::RecordPacking::Off.into();
        }
        bundle::PackingPlan { version: self.packing, reduced: state & REDUCED != 0 }
    }
}
