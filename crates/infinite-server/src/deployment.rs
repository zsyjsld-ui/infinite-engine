//! Narrow, versioned numeric subset of TOML emitted by the deployment check.
//! Loading a report never starts a host or modifies a live controller.
use crate::UnifiedEdgeConfig;
use std::{fmt, num::NonZeroUsize, str::FromStr};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeploymentProfile {
    workers: NonZeroUsize,
    cpu_millicores: u32,
    egress_kbps: Option<u32>,
    cpu_watermark_bps: u16,
}

impl DeploymentProfile {
    pub fn new(
        workers: usize,
        cpu_millicores: u32,
        egress_kbps: Option<u32>,
        cpu_watermark_bps: u16,
    ) -> Result<Self, &'static str> {
        if !(1..=64).contains(&workers) || cpu_millicores == 0 || egress_kbps == Some(0)
            || !(1..=10_000).contains(&cpu_watermark_bps)
            || u64::from(cpu_millicores) * u64::from(cpu_watermark_bps) < 10_000
        {
            return Err("invalid deployment capacity");
        }
        Ok(Self {
            workers: NonZeroUsize::new(workers).unwrap(),
            cpu_millicores,
            egress_kbps,
            cpu_watermark_bps,
        })
    }

    pub(crate) fn values(&self) -> (usize, u32, Option<u32>, u16) {
        (self.workers.get(), self.cpu_millicores, self.egress_kbps, self.cpu_watermark_bps)
    }

    /// Apply before startup. Keep stricter CPU margins and preserve the
    /// application's uplink if the operator did not specify one in the check.
    pub fn apply(&self, config: &mut UnifiedEdgeConfig) {
        config.worker_threads = self.workers;
        config.capacity.total_cpu_millicores = self.cpu_millicores;
        config.capacity.safe_cpu_watermark_bps =
            config.capacity.safe_cpu_watermark_bps.min(self.cpu_watermark_bps);
        if let Some(kbps) = self.egress_kbps {
            config.capacity.total_egress_kbps = kbps;
        }
    }
}

impl fmt::Display for DeploymentProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "deployment_version = 1")?;
        writeln!(f, "worker_threads = {}", self.workers)?;
        writeln!(f, "total_cpu_millicores = {}", self.cpu_millicores)?;
        writeln!(f, "safe_cpu_watermark_bps = {}", self.cpu_watermark_bps)?;
        if let Some(kbps) = self.egress_kbps {
            writeln!(f, "total_egress_kbps = {kbps}")?;
        }
        Ok(())
    }
}

impl FromStr for DeploymentProfile {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut fields = std::collections::BTreeMap::new();
        for line in text.lines() {
            let line = line.split('#').next().unwrap().trim();
            if line.is_empty() { continue; }
            let (key, value) = line.split_once('=').ok_or("expected a deployment field")?;
            let value = value.trim();
            if !value.bytes().all(|b| b.is_ascii_digit()) || (value.len() > 1 && value.starts_with('0')) {
                return Err("expected a decimal integer");
            }
            let number = value.parse::<u32>().map_err(|_| "invalid deployment number")?;
            if fields.insert(key.trim(), number).is_some() {
                return Err("duplicate deployment field");
            }
        }
        if fields.remove("deployment_version") != Some(1) {
            return Err("unsupported deployment version");
        }
        let workers = fields.remove("worker_threads").ok_or("missing worker_threads")?;
        let cpu = fields.remove("total_cpu_millicores").ok_or("missing CPU budget")?;
        let margin = fields.remove("safe_cpu_watermark_bps").ok_or("missing CPU watermark")?;
        let egress = fields.remove("total_egress_kbps");
        if !fields.is_empty() { return Err("unknown deployment field"); }
        Self::new(workers as usize, cpu, egress, margin.try_into().map_err(|_| "invalid CPU watermark")?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use infinite_cluster::NodeId;

    #[test]
    fn deployment_roundtrip_preserves_unrelated_settings_and_unknown_bandwidth() {
        let mut cfg = UnifiedEdgeConfig::loopback_2c_5m(NodeId(7), [3; 32]);
        cfg.capacity.total_egress_kbps = 8000;
        cfg.capacity.safe_cpu_watermark_bps = 6500;
        let before = cfg.clone();
        for egress in [None, Some(3000)] {
            let profile = DeploymentProfile::new(1, 1500, egress, 7000).unwrap();
            let parsed = format!("# sample\n{profile}").parse::<DeploymentProfile>().unwrap();
            assert_eq!(profile, parsed);
            parsed.apply(&mut cfg);
            assert_eq!(cfg.capacity.total_egress_kbps, egress.unwrap_or(8000));
            assert_eq!(cfg.capacity.safe_cpu_watermark_bps, 6500);
            assert_eq!(cfg.capacity.total_cpu_millicores, 1500);
            assert_eq!(cfg.worker_threads.get(), 1);
            assert_eq!(cfg.max_connections, before.max_connections);
            assert_eq!(cfg.bind_addr, before.bind_addr);
            assert_eq!(cfg.cluster_secret, before.cluster_secret);
        }
    }

    #[test]
    fn deployment_rejects_duplicates_unknown_keys_and_numeric_overflow() {
        let profile = DeploymentProfile::new(2, 2000, None, 8500).unwrap().to_string();
        for bad in ["worker_threads = 1", "unknown = 1", "total_egress_kbps = 0",
            "total_egress_kbps = 4294967296", "total_egress_kbps = 03000"] {
            assert!(format!("{profile}{bad}").parse::<DeploymentProfile>().is_err());
        }
        for (key, bad) in [("worker_threads", "65"), ("deployment_version", "2"),
            ("safe_cpu_watermark_bps", "75536")] {
            let s = profile.lines().map(|s| if s.starts_with(key) {
                format!("{key} = {bad}")
            } else {
                s.to_string()
            }).collect::<Vec<_>>().join("\n");
            assert!(s.parse::<DeploymentProfile>().is_err());
        }
    }
}
