//! Read-only placement diagnosis. Never allocate a lease or append to the journal.
use super::{ChannelId, ChannelPlan, ControlError, DurableCluster, MapId, NodeId, Result, WorkloadDemand, choose};
use crate::scheduler::{ChannelPressure, ClusterDirector};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelAdvice {
    /// A channel is unconfirmed or its authority is no longer active.
    AwaitAuthority,
    Policy,
    AtLimit,
    /// One channel that has not yet crossed its trigger.
    Hold { channel: ChannelId, players: u16, open_at: u16 },
    Open { node: NodeId, early: bool },
    /// A snapshot for one representative node, not a sum across machines.
    NeedCapacity { early: bool, gap: CapacityGap },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapacityGap {
    pub node: NodeId,
    pub cpu_millicores: u64,
    pub memory_mib: u64,
    pub egress_kbps: u64,
    pub shared_group: Option<u32>,
    pub shared_kbps: u64,
    /// An early split also requires a healthy target even if all deficits are zero.
    pub requires_cool_node: bool,
}

impl DurableCluster {
    /// Call after current map observations and heartbeats. The decision is
    /// recomputed on open_channel_if_needed, never accepted as a reservation.
    pub fn channel_advice(&self, map: MapId, now_ms: u64) -> Result<ChannelAdvice> {
        use ChannelAdvice as Advice;
        let Some(plan) = self.checked_plan(map, now_ms)? else {
            return Ok(Advice::AwaitAuthority);
        };
        let director = &self.layout.director;
        let (early, demand) = match plan {
            ChannelPlan::Policy => return Ok(Advice::Policy),
            ChannelPlan::AtLimit => return Ok(Advice::AtLimit),
            ChannelPlan::Hold { channel, players, open_at } => {
                return Ok(Advice::Hold { channel, players, open_at });
            }
            ChannelPlan::NoSpare { demand } => (true, demand),
            ChannelPlan::Open { preferred, demand } => {
                self.layout.ensure_capacity(true, true)?;
                if let Some(node) = preferred {
                    return Ok(Advice::Open { node, early: true });
                }
                match choose(director, demand, None, now_ms, |_| true) {
                    Ok((node, _)) => return Ok(Advice::Open { node, early: false }),
                    Err(ControlError::Unavailable) => (false, demand),
                    Err(other) => return Err(other),
                }
            }
        };
        let gap = capacity_gap(director, demand, early, now_ms).ok_or(ControlError::Unavailable)?;
        Ok(Advice::NeedCapacity { early, gap })
    }
}

fn capacity_gap(d: &ClusterDirector, demand: WorkloadDemand, early: bool, now: u64) -> Option<CapacityGap> {
    // Prefer a cool candidate for an early split, then the smallest worst
    // relative deficit. Keep CPU, RAM, host and shared uplinks on the SAME node.
    let missing = |used: u32, add: u32, cap: u32| {
        (u64::from(used) + u64::from(add)).saturating_sub(u64::from(cap.max(1)))
    };
    let fraction = |amount: u64, cap: u32| amount.saturating_mul(10_000) / u64::from(cap.max(1));
    d.nodes.values().filter(|n| d.active_at(n, now)).map(|n| {
        let snap = n.snapshot();
        let cpu = n.capacity.safe_cpu_ceiling_mcpu();
        let mem = n.capacity.safe_memory_ceiling_mib();
        let bw = n.capacity.safe_egress_ceiling_kbps();
        let link = d.shared_egress(n.node_id);
        let gap = CapacityGap {
            node: n.node_id,
            cpu_millicores: missing(snap.effective_cpu_mcpu(), demand.cpu_millicores, cpu),
            memory_mib: missing(snap.reserved_memory_mib, demand.memory_mib, mem),
            egress_kbps: missing(snap.effective_egress_kbps(), demand.egress_kbps, bw),
            shared_group: link.map(|l| l.group_id),
            shared_kbps: link.map_or(0, |l| l.shortfall_kbps(demand.egress_kbps)),
            requires_cool_node: early && d.channel_pressure(n.node_id, now) != ChannelPressure::Normal,
        };
        let peak = fraction(gap.cpu_millicores, cpu)
            .max(fraction(gap.memory_mib, mem))
            .max(fraction(gap.egress_kbps, bw))
            .max(link.map_or(0, |l| fraction(gap.shared_kbps, l.safe_kbps)));
        ((gap.requires_cool_node, peak, n.node_id), gap)
    }).min_by_key(|(key, _)| *key).map(|(_, gap)| gap)
}

impl fmt::Display for ChannelAdvice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AwaitAuthority => write!(f, "请等待分线对账或检查权威节点心跳"),
            Self::Policy => write!(f, "当前地图策略或排空状态不允许自动开线"),
            Self::AtLimit => write!(f, "已达到分线数量或编号上限"),
            Self::Hold { channel, players, open_at } => {
                write!(f, "分线 {} 当前 {players} 人，开线门槛 {open_at} 人", channel.0)
            }
            Self::Open { node, early } => {
                let when = if *early { "提前" } else { "" };
                write!(f, "建议在节点 {} {when}开线", node.0)
            }
            Self::NeedCapacity { gap, .. } => {
                write!(f, "暂无合适节点，按节点 {} 评估", gap.node.0)?;
                if gap.requires_cool_node {
                    write!(f, "，提前开线需另选未受压节点或等待恢复")?;
                }
                if gap.cpu_millicores > 0 { write!(f, "，缺 CPU {} mCPU", gap.cpu_millicores)?; }
                if gap.memory_mib > 0 { write!(f, "，缺内存 {} MiB", gap.memory_mib)?; }
                if gap.egress_kbps > 0 { write!(f, "，缺本机出口 {} kbps", gap.egress_kbps)?; }
                if let Some(group) = gap.shared_group.filter(|_| gap.shared_kbps > 0) {
                    write!(f, "，共享出口组 {group} 缺 {} kbps，优先增加独立出口", gap.shared_kbps)?;
                }
                Ok(())
            }
        }
    }
}
