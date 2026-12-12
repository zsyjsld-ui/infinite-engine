use super::{ClusterDirector, NodeId};
use crate::telemetry::NodeLifecycle;

// Compare receive times on the director, never uptimes of different hosts.
const MAX_REPORT_SKEW_MS: u64 = 1500;

/// A soft payload target for the edge's replaceable motion. The full
/// admission reservation is independent of this short-lived allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EgressShare {
    pub node_id: NodeId,
    pub group_id: u32,
    pub group_safe_kbps: u32,
    pub group_measured_kbps: u64,
    pub target_kbps: u32,
    pub fair_kbps: u32,
    /// Echo of the edge's monotonic heartbeat clock, not the director's.
    pub report_ms: u64,
}

impl ClusterDirector {
    /// Compute once after a heartbeat batch. Idle members lend capacity
    /// without losing their floor. Unknown members keep an equal share.
    pub fn egress_shares(&self, group_id: u32) -> Vec<EgressShare> {
        let Some(group) = self.links.groups.get(&group_id) else {
            return Vec::new();
        };
        let safe = group.safe_kbps;
        let fair = safe / group.members.len() as u32;
        let newest = group.members.keys().filter_map(|id| self.nodes.get(id))
            .filter(|n| n.last_report_ms.is_some())
            .map(|n| n.last_heartbeat_ms).max().unwrap_or(0);
        let mut measured = 0u64;
        let mut requests = Vec::with_capacity(group.members.len());
        for &id in group.members.keys() {
            let member = self.nodes.get(&id).filter(|n| {
                n.lifecycle != NodeLifecycle::Offline
                    && newest.saturating_sub(n.last_heartbeat_ms) <= MAX_REPORT_SKEW_MS
            });
            let report = member.and_then(|n| n.last_report_ms);
            let desired = match member {
                Some(n) if report.is_some() => {
                    measured += u64::from(n.measured_egress_kbps);
                    let demand = n.snapshot().effective_egress_kbps();
                    // Leave growth room for normal traffic between heartbeats.
                    let floor = if n.lifecycle == NodeLifecycle::Active { fair.div_ceil(2) } else { fair };
                    demand.saturating_add(demand / 4).max(floor)
                }
                _ => fair,
            };
            requests.push((desired, id, report));
        }
        // Max-min sharing. Reserve light demand first and split the remainder
        // among heavier senders. Do not cut any target on a quiet link.
        let borrow = requests.iter().any(|r| r.0 > fair);
        requests.sort_unstable_by_key(|r| (r.0, r.1));
        let mut left = safe;
        let mut count = requests.len() as u32;
        let mut out = Vec::with_capacity(requests.len());
        for (desired, node_id, report) in requests {
            let split = left / count;
            let target = if borrow { desired.min(split) } else { split };
            left -= target;
            count -= 1;
            if let Some(report_ms) = report {
                out.push(EgressShare {
                    node_id,
                    group_id,
                    group_safe_kbps: safe,
                    group_measured_kbps: measured,
                    target_kbps: target,
                    fair_kbps: fair,
                    report_ms,
                });
            }
        }
        out
    }
}
