//! Operator-declared public links. Node IDs are stable across restarts.
//! Each member belongs to at most one link, independently of its CPU budget.
use super::{ClusterDirector, NodeId};
use std::collections::BTreeMap;
use std::sync::OnceLock;

mod allocation;
pub use allocation::EgressShare;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SharedEgressStatus {
    pub group_id: u32,
    /// Usable bandwidth, after the operator's safety margin.
    pub safe_kbps: u32,
    /// Includes pending work. May exceed the ceiling after a load spike.
    pub used_kbps: u64,
}

impl SharedEgressStatus {
    pub fn remaining_kbps(self) -> u32 {
        u64::from(self.safe_kbps).saturating_sub(self.used_kbps) as u32
    }

    /// Additional usable kbps needed to admit this demand on the link.
    pub fn shortfall_kbps(self, added: u32) -> u64 {
        self.used_kbps.saturating_add(u64::from(added)).saturating_sub(u64::from(self.safe_kbps))
    }

    pub(super) fn peak_after(self, added: u32) -> u64 {
        self.used_kbps.saturating_add(u64::from(added)).saturating_mul(10_000)
            / u64::from(self.safe_kbps)
    }
}

#[derive(Clone)]
pub(super) struct Group {
    pub safe_kbps: u32,
    // A new report from A must not rescan all leases on B.
    pub members: BTreeMap<NodeId, OnceLock<u32>>,
    // Derived only. Reuse across placement candidates and route lookups.
    usage: OnceLock<u64>,
}

#[derive(Clone, Default)]
pub(super) struct SharedLinks {
    pub groups: BTreeMap<u32, Group>,
    by_node: BTreeMap<NodeId, u32>,
}

impl SharedLinks {
    pub fn id(&self, node: NodeId) -> Option<u32> {
        self.by_node.get(&node).copied()
    }

    pub fn invalidate(&mut self, node: NodeId) {
        if let Some(id) = self.id(node) {
            let group = self.groups.get_mut(&id).unwrap();
            group.usage.take();
            group.members.get_mut(&node).unwrap().take();
        }
    }
}

impl ClusterDirector {
    /// Configure a shared uplink in whole Mbps using the default safety margin.
    pub fn set_shared_egress_mbps(&mut self, group_id: u32, mbps: u32, members: &[NodeId]) -> bool {
        crate::NodeCapacity::default().with_egress_mbps(mbps).is_some_and(|cap| {
            self.set_shared_egress(group_id, cap.safe_egress_ceiling_kbps(), members)
        })
    }

    /// Create or replace one link atomically. Group ID and usable kbps
    /// must be positive. Invalid or overlapping membership leaves it unchanged.
    /// Members may be configured before they register.
    pub fn set_shared_egress(&mut self, group_id: u32, safe_kbps: u32, members: &[NodeId]) -> bool {
        if group_id == 0 || safe_kbps == 0 || members.is_empty() {
            return false;
        }
        let mut unique = BTreeMap::new();
        for &node in members {
            if self.links.id(node).is_some_and(|id| id != group_id)
                || unique.insert(node, OnceLock::new()).is_some()
            {
                return false;
            }
        }
        self.remove_shared_egress(group_id);
        for &node in unique.keys() {
            self.links.by_node.insert(node, group_id);
        }
        self.links.groups.insert(group_id, Group {
            safe_kbps,
            members: unique,
            usage: OnceLock::new(),
        });
        true
    }

    /// Return members to individual scheduling without moving live leases.
    pub fn remove_shared_egress(&mut self, group_id: u32) -> bool {
        let Some(group) = self.links.groups.remove(&group_id) else {
            return false;
        };
        for node in group.members.into_keys() {
            self.links.by_node.remove(&node);
        }
        true
    }

    /// A timeout alone does not prove that a sibling stopped sending.
    pub fn shared_egress(&self, node: NodeId) -> Option<SharedEgressStatus> {
        let group_id = self.links.id(node)?;
        let group = &self.links.groups[&group_id];
        let used_kbps = *group.usage.get_or_init(|| {
            group.members.iter().map(|(id, cached)| {
                u64::from(*cached.get_or_init(|| {
                    self.nodes.get(id).map_or(0, |n| n.snapshot().effective_egress_kbps())
                }))
            }).sum()
        });
        Some(SharedEgressStatus { group_id, safe_kbps: group.safe_kbps, used_kbps })
    }

    pub(super) fn link_fits(&self, node: NodeId, kbps: u32) -> bool {
        self.shared_egress(node).is_none_or(|link| {
            link.shortfall_kbps(kbps) == 0
        })
    }

    // A move between siblings cannot create bandwidth. Keep the source's
    // reported floor until the next heartbeat shows that traffic has left.
    pub(super) fn move_budget(&self, source: NodeId) -> MoveBudget<'_> {
        MoveBudget {
            director: self,
            credit: self.links.id(source).filter(|_| {
                let node = &self.nodes[&source];
                node.measured_egress_kbps == 0 && node.reported_egress_reservation == 0
            }),
            projected: BTreeMap::new(),
        }
    }

    // The prepared lease is already included in group usage. Replace just
    // this node with its activation projection, preserving sibling demand.
    #[cfg(feature = "persistence")]
    pub(super) fn activation_fits(&self, node: NodeId, projected: u32) -> bool {
        self.shared_egress(node).is_none_or(|link| {
            let current = self.nodes[&node].snapshot().effective_egress_kbps();
            link.used_kbps - u64::from(current) + u64::from(projected) <= u64::from(link.safe_kbps)
        })
    }
}

/// A dry run may move several gateways before committing any of them.
pub(super) struct MoveBudget<'a> {
    director: &'a ClusterDirector,
    credit: Option<u32>,
    projected: BTreeMap<u32, u64>,
}

impl MoveBudget<'_> {
    fn used(&self, link: SharedEgressStatus) -> u64 {
        self.projected.get(&link.group_id).copied().unwrap_or(link.used_kbps)
    }

    pub fn fits(&self, node: NodeId, kbps: u32, moving: bool) -> bool {
        self.director.shared_egress(node).is_none_or(|link| {
            let added = if moving && self.credit == Some(link.group_id) { 0 } else { kbps };
            self.used(link) + u64::from(added) <= u64::from(link.safe_kbps)
        })
    }

    pub fn transfer(&mut self, source: NodeId, target: NodeId, kbps: u32) {
        if self.credit.is_some() {
            let link = self.director.shared_egress(source).unwrap();
            self.projected.insert(link.group_id, self.used(link).saturating_sub(u64::from(kbps)));
        }
        if let Some(link) = self.director.shared_egress(target) {
            self.projected.insert(link.group_id, self.used(link) + u64::from(kbps));
        }
    }
}
