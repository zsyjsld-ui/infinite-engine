//! Sub-server capacity envelopes, lifecycle states, and zero-allocation sliding-window
//! CPU & bandwidth telemetry meters.

use infinite_protocol::cluster::EdgeHeartbeatWire;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(pub u32);

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeLifecycle {
    /// Accepting new stateful RPG rooms and liquid MMORPG gateway connections.
    Active = 0,
    /// Smooth scale-in initiated: blocks new placements, immediately migrates out liquid
    /// gateway connections, and waits for in-progress RPG matches to reach `0`.
    Draining = 1,
    /// Zero rooms and zero gateway connections remain; CVM may be safely terminated.
    ReadyToTerminate = 2,
    /// Heartbeat timed out or administratively cordoned.
    Offline = 3,
}

impl NodeLifecycle {
    pub fn from_code(code: u8) -> Self {
        match code {
            0 => Self::Active,
            1 => Self::Draining,
            2 => Self::ReadyToTerminate,
            _ => Self::Offline,
        }
    }
}

/// Hardware & safe scheduling watermarks of an edge/sub-server node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeCapacity {
    /// Total CPU capacity in millicores (`2000` for a 2-vCPU CVM).
    pub total_cpu_millicores: u32,
    /// Paid fixed outbound NIC bandwidth ceiling in `kbps` (`5000` for a 5 Mbps BGP CVM).
    pub total_egress_kbps: u32,
    /// Total RAM in `MiB`.
    pub total_memory_mib: u32,
    /// Safe scheduling CPU watermark in basis points (`8500` = `85.00%`).
    pub safe_cpu_watermark_bps: u16,
    /// Safe scheduling egress watermark in basis points (`8800` = `88.00%` = `4400 kbps` on 5M).
    pub safe_egress_watermark_bps: u16,
    /// Safe scheduling RAM watermark in basis points (`8500` = `85.00%`).
    pub safe_memory_watermark_bps: u16,
}

impl Default for NodeCapacity {
    fn default() -> Self {
        Self::standard_2c_5m()
    }
}

impl NodeCapacity {
    /// Standard cost-optimal domestic cloud sub-server (`3.2 GHz 2-Core + 5 Mbps + 4 GiB`).
    pub const fn standard_2c_5m() -> Self {
        Self {
            total_cpu_millicores: 2000,
            total_egress_kbps: 5000,
            total_memory_mib: 4096,
            safe_cpu_watermark_bps: 8500,
            safe_egress_watermark_bps: 8800,
            safe_memory_watermark_bps: 8500,
        }
    }

    /// Change only the advertised uplink. Retain this node's CPU, memory
    /// and safety margins. Reject zero and overflowing Mbps values.
    pub fn with_egress_mbps(mut self, mbps: u32) -> Option<Self> {
        if mbps == 0 {
            return None;
        }
        self.total_egress_kbps = mbps.checked_mul(1000)?;
        Some(self)
    }

    #[inline]
    pub const fn safe_cpu_ceiling_mcpu(&self) -> u32 {
        ((self.total_cpu_millicores as u64 * self.safe_cpu_watermark_bps as u64) / 10_000) as u32
    }

    #[inline]
    pub const fn safe_egress_ceiling_kbps(&self) -> u32 {
        ((self.total_egress_kbps as u64 * self.safe_egress_watermark_bps as u64) / 10_000) as u32
    }

    #[inline]
    pub const fn safe_memory_ceiling_mib(&self) -> u32 {
        ((self.total_memory_mib as u64 * self.safe_memory_watermark_bps as u64) / 10_000) as u32
    }
}

const BUCKET_COUNT: usize = 16;
const BUCKET_DURATION_MS: u64 = 250;
const WINDOW_DURATION_MS: u64 = BUCKET_COUNT as u64 * BUCKET_DURATION_MS;

#[derive(Clone, Copy, Debug, Default)]
struct MeterBucket {
    bucket_id: u64,
    egress_bytes: u64,
    ingress_bytes: u64,
    cpu_busy_us: u64,
}

/// Zero-allocation 16-bucket (`4.0 s`) sliding-window meter converting raw socket bytes
/// and tick execution microseconds into exact `(measured_cpu_millicores, measured_egress_kbps)`.
#[derive(Clone, Debug)]
pub struct SlidingBandwidthMeter {
    buckets: [MeterBucket; BUCKET_COUNT],
    latest_bucket_id: u64,
    initialized: bool,
}

impl Default for SlidingBandwidthMeter {
    fn default() -> Self {
        Self::new()
    }
}

impl SlidingBandwidthMeter {
    pub const fn new() -> Self {
        Self {
            buckets: [MeterBucket {
                bucket_id: 0,
                egress_bytes: 0,
                ingress_bytes: 0,
                cpu_busy_us: 0,
            }; BUCKET_COUNT],
            latest_bucket_id: 0,
            initialized: false,
        }
    }

    fn advance_to(&mut self, now_ms: u64) -> usize {
        let target_id = now_ms / BUCKET_DURATION_MS;
        if !self.initialized {
            self.initialized = true;
            self.latest_bucket_id = target_id;
            let slot = (target_id as usize) % BUCKET_COUNT;
            self.buckets[slot] = MeterBucket {
                bucket_id: target_id,
                ..MeterBucket::default()
            };
            return slot;
        }
        if target_id > self.latest_bucket_id {
            let gap = (target_id - self.latest_bucket_id).min(BUCKET_COUNT as u64);
            for step in 1..=gap {
                // A long gap discards the whole ring. End the replacement
                // range at the current bucket so new deltas remain visible.
                let bid = target_id - gap + step;
                let slot = (bid as usize) % BUCKET_COUNT;
                self.buckets[slot] = MeterBucket {
                    bucket_id: bid,
                    ..MeterBucket::default()
                };
            }
            self.latest_bucket_id = target_id;
        }
        (self.latest_bucket_id as usize) % BUCKET_COUNT
    }

    pub fn record_traffic(&mut self, now_ms: u64, egress_bytes: usize, ingress_bytes: usize) {
        let slot = self.advance_to(now_ms);
        self.buckets[slot].egress_bytes = self.buckets[slot]
            .egress_bytes
            .saturating_add(egress_bytes as u64);
        self.buckets[slot].ingress_bytes = self.buckets[slot]
            .ingress_bytes
            .saturating_add(ingress_bytes as u64);
    }

    pub fn record_tick_cpu(&mut self, now_ms: u64, cpu_busy_us: u64) {
        let slot = self.advance_to(now_ms);
        self.buckets[slot].cpu_busy_us =
            self.buckets[slot].cpu_busy_us.saturating_add(cpu_busy_us);
    }

    /// Sample `(measured_cpu_millicores, measured_egress_kbps, measured_ingress_kbps)` over the active 4s window.
    pub fn sample(&mut self, now_ms: u64) -> (u32, u32, u32) {
        let _ = self.advance_to(now_ms);
        let min_valid_id = self.latest_bucket_id.saturating_sub(BUCKET_COUNT as u64 - 1);
        let mut total_egress_bytes = 0u64;
        let mut total_ingress_bytes = 0u64;
        let mut total_cpu_us = 0u64;

        for b in &self.buckets {
            if b.bucket_id >= min_valid_id && b.bucket_id <= self.latest_bucket_id {
                total_egress_bytes = total_egress_bytes.saturating_add(b.egress_bytes);
                total_ingress_bytes = total_ingress_bytes.saturating_add(b.ingress_bytes);
                total_cpu_us = total_cpu_us.saturating_add(b.cpu_busy_us);
            }
        }

        // bytes * 8 bits / 4000 ms = kbps (1 kbps = 1000 bits/s).
        let egress_kbps = ((total_egress_bytes * 8) / WINDOW_DURATION_MS) as u32;
        let ingress_kbps = ((total_ingress_bytes * 8) / WINDOW_DURATION_MS) as u32;
        // 1000 us busy per 1 ms wall time = 1000 mCPU (1 full core).
        let cpu_millicores = (total_cpu_us / WINDOW_DURATION_MS) as u32;
        (cpu_millicores, egress_kbps, ingress_kbps)
    }
}

/// Snapshot of a sub-server's effective resource state inside `ClusterDirector`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeSnapshot {
    pub node_id: NodeId,
    pub lifecycle: NodeLifecycle,
    pub capacity: NodeCapacity,
    pub measured_cpu_millicores: u32,
    pub measured_egress_kbps: u32,
    pub reserved_cpu_millicores: u32,
    pub reserved_egress_kbps: u32,
    pub reserved_memory_mib: u32,
    pub migratable_cpu_millicores: u32,
    pub migratable_egress_kbps: u32,
    pub active_matches: usize,
    pub active_gateway_slices: usize,
    pub last_heartbeat_ms: u64,
}

impl NodeSnapshot {
    #[inline]
    pub fn effective_cpu_mcpu(&self) -> u32 {
        self.measured_cpu_millicores.max(self.reserved_cpu_millicores)
    }

    #[inline]
    pub fn effective_egress_kbps(&self) -> u32 {
        self.measured_egress_kbps.max(self.reserved_egress_kbps)
    }

    #[inline]
    pub fn cpu_utilization_bps(&self) -> u16 {
        let ceil = self.capacity.safe_cpu_ceiling_mcpu().max(1);
        (((u64::from(self.effective_cpu_mcpu()) * 10_000) / u64::from(ceil)).min(10_000)) as u16
    }

    #[inline]
    pub fn egress_utilization_bps(&self) -> u16 {
        let ceil = self.capacity.safe_egress_ceiling_kbps().max(1);
        (((u64::from(self.effective_egress_kbps()) * 10_000) / u64::from(ceil)).min(10_000)) as u16
    }

    pub fn from_heartbeat(capacity: NodeCapacity, hb: EdgeHeartbeatWire) -> Self {
        Self {
            node_id: NodeId(hb.node_id),
            lifecycle: NodeLifecycle::from_code(hb.lifecycle_code),
            capacity,
            measured_cpu_millicores: hb.measured_cpu_millicores,
            measured_egress_kbps: hb.measured_egress_kbps,
            reserved_cpu_millicores: hb.reserved_cpu_millicores,
            reserved_egress_kbps: hb.reserved_egress_kbps,
            reserved_memory_mib: hb.used_memory_mib,
            migratable_cpu_millicores: 0,
            migratable_egress_kbps: 0,
            active_matches: hb.active_match_rooms as usize,
            active_gateway_slices: hb.active_gateway_conns as usize,
            last_heartbeat_ms: hb.timestamp_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_window_keeps_first_measurement_after_a_long_pause() {
        for gap in [15, 16, 17, 21, 32, 97, 1_000_000] {
            let mut meter = SlidingBandwidthMeter::new();
            let start = 7 * BUCKET_DURATION_MS;
            let now = start + gap * BUCKET_DURATION_MS;
            meter.record_traffic(start, 500_000, 50_000);
            meter.record_tick_cpu(start, 400_000);
            meter.record_tick_cpu(now, 800_000);
            meter.record_traffic(now, 1_500_000, 100_000);
            let expected = if gap < BUCKET_COUNT as u64 {
                (300, 4000, 300)
            } else {
                (200, 3000, 200)
            };
            assert_eq!(meter.sample(now), expected, "gap of {gap} buckets");
            assert_eq!(meter.sample(now + WINDOW_DURATION_MS - 1), (200, 3000, 200));
            assert_eq!(meter.sample(now + WINDOW_DURATION_MS), (0, 0, 0));
        }
    }
}
