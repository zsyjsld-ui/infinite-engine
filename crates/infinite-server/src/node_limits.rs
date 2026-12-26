//! Optional process-wide ceilings for an application sharing a machine and uplink.
//! Without an explicit installation the normal cluster and deployment contracts apply.
use crate::UnifiedEdgeConfig;
use infinite_cluster::NodeCapacity;
use std::{num::NonZeroUsize, sync::OnceLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Limits {
    cpu: u32,
    memory: u32,
    uplink: u32,
}

static LIMITS: OnceLock<Limits> = OnceLock::new();

impl UnifiedEdgeConfig {
    /// Install once, before constructing the owner profile or starting any edge.
    /// Multiple hosts may share the same ceiling. This is not a per-host reservation.
    /// Pinned open-world maps share an idle reservation. Match leases, memory,
    /// and measured utilization are never discounted.
    /// Use the contracted uplink in kbps, not the virtual interface's line rate.
    pub fn install_machine_limits(
        cpu_millicores: u32,
        memory_mib: u32,
        uplink_kbps: u32,
    ) -> Result<(), &'static str> {
        if cpu_millicores < 2 || memory_mib == 0 || uplink_kbps < 2 {
            return Err("invalid machine capacity");
        }
        let requested = Limits {
            cpu: cpu_millicores,
            memory: memory_mib,
            uplink: uplink_kbps,
        };
        if LIMITS.get_or_init(|| requested) != &requested {
            return Err("machine capacity already installed with different limits");
        }
        Ok(())
    }
}

impl Limits {
    fn constrain(self, cfg: &mut UnifiedEdgeConfig) {
        let c = &mut cfg.capacity;
        c.total_cpu_millicores = c.total_cpu_millicores.min(self.cpu);
        c.total_memory_mib = c.total_memory_mib.min(self.memory);
        c.total_egress_kbps = c.total_egress_kbps.min(self.uplink);
        let defaults = NodeCapacity::standard_2c_5m();
        c.safe_memory_watermark_bps = c
            .safe_memory_watermark_bps
            .min(defaults.safe_memory_watermark_bps);
        c.safe_egress_watermark_bps = c
            .safe_egress_watermark_bps
            .min(defaults.safe_egress_watermark_bps);
        c.safe_cpu_watermark_bps = c
            .safe_cpu_watermark_bps
            .min(defaults.safe_cpu_watermark_bps);
        cfg.worker_threads = cfg
            .worker_threads
            .min(NonZeroUsize::new(c.total_cpu_millicores.div_ceil(1000).max(1) as usize).unwrap());
    }
}

pub(crate) fn constrain(cfg: &mut UnifiedEdgeConfig) {
    if let Some(limits) = LIMITS.get() {
        limits.constrain(cfg);
    }
}

pub(crate) fn permitted(workers: usize, cpu: u32, net: u32) -> bool {
    LIMITS
        .get()
        .is_none_or(|l| cpu <= l.cpu && net <= l.uplink && workers <= cpu.div_ceil(1000) as usize)
}

// A pinned world runs in one shared pool. Per-map peak demand is not
// simultaneous idle demand. Preserve room for the actual active sessions.
pub(crate) fn pooled() -> bool {
    LIMITS.get().is_some()
}

pub(crate) fn idle_reserve(c: NodeCapacity, cpu: u32, net: u32) -> (u32, u32) {
    (
        cpu.min(c.safe_cpu_ceiling_mcpu() / 2),
        net.min(c.safe_egress_ceiling_kbps() / 2),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use infinite_cluster::NodeId;
    #[test]
    fn ceilings_are_idempotent_and_never_raise_an_operator_limit() {
        let mut c = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [2; 32]);
        c.capacity.total_egress_kbps = 200_000;
        let limits = Limits {
            cpu: 1000,
            memory: 1200,
            uplink: 5000,
        };
        limits.constrain(&mut c);
        assert_eq!(c.worker_threads.get(), 1);
        assert_eq!(c.capacity.safe_cpu_ceiling_mcpu(), 850);
        assert_eq!(c.capacity.safe_egress_ceiling_kbps(), 4400);
        assert_eq!(c.capacity.safe_memory_ceiling_mib(), 1020);
        assert_eq!(idle_reserve(c.capacity, 3350, 16750), (425, 2200));
        assert_eq!(idle_reserve(c.capacity, 10, 50), (10, 50));
        c.capacity.total_cpu_millicores = 750;
        c.capacity.total_egress_kbps = 3000;
        c.capacity.safe_cpu_watermark_bps = 6500;
        limits.constrain(&mut c);
        assert_eq!(c.capacity.total_cpu_millicores, 750);
        assert_eq!(c.capacity.total_egress_kbps, 3000);
        assert_eq!(c.capacity.safe_cpu_watermark_bps, 6500);
    }
}
