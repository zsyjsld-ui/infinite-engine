//! Complementary 2D `(CPU, Bandwidth)` vector bin-packing scheduler, liquid gateway
//! displacement/rebalancer, and zero-downtime elastic scaling advisor (`ClusterDirector`).

use std::collections::BTreeMap;

#[cfg(feature = "persistence")]
pub mod durable;
mod shared_egress;
pub use shared_egress::{EgressShare, SharedEgressStatus};

use infinite_protocol::cluster::EdgeHeartbeatWire;

use crate::telemetry::{NodeCapacity, NodeId, NodeLifecycle, NodeSnapshot};
use crate::workload::WorkloadDemand;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LeaseId(pub u64);

#[derive(Clone, Debug)]
pub struct HostedLease {
    pub lease_id: LeaseId,
    pub lease_epoch: u64,
    pub node_id: NodeId,
    pub demand: WorkloadDemand,
    pub placed_at_ms: u64,
}

impl HostedLease {
    pub fn to_wire(&self) -> infinite_protocol::cluster::WorkloadLeaseWire {
        infinite_protocol::cluster::WorkloadLeaseWire {
            lease_id: self.lease_id.0,
            lease_epoch: self.lease_epoch,
            target_node_id: self.node_id.0,
            archetype_code: self.demand.archetype.to_code(),
            expected_players: self.demand.expected_players,
            cpu_millicores: self.demand.cpu_millicores,
            egress_kbps: self.demand.egress_kbps,
            memory_mib: self.demand.memory_mib,
            migratable: self.demand.migratable,
        }
    }
}

/// Detailed integer breakdown of how well a workload fits a candidate sub-server's residual vector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComplementaryScore {
    /// Cosine alignment `cos(Free_i, Demand_w)` in basis points (`0..=10_000`).
    /// `10_000` means the incoming workload's `(CPU, BW)` ratio matches the node's unused `(CPU, BW)` ratio identically!
    pub cosine_alignment_bps: i64,
    /// Reduction in `|u_cpu - u_bw|` imbalance after placement (`> 0` means the node moves closer to the `1:1` diagonal).
    pub diagonal_convergence_bps: i64,
    /// Bonus for consolidating onto an already-warm node so idle nodes stay free for scale-in or burst.
    pub warm_packing_bonus_bps: i64,
    /// Composite deterministic score (higher is better).
    pub total_score: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GatewayMigrationMove {
    pub lease_id: LeaseId,
    pub new_lease_epoch: u64,
    pub from_node: NodeId,
    pub to_node: NodeId,
    pub players: u16,
    pub egress_kbps: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacementDecision {
    pub lease_id: LeaseId,
    pub lease_epoch: u64,
    pub target_node: NodeId,
    pub score: ComplementaryScore,
    /// Non-empty when liquid MMORPG gateway slices were automatically shifted to high-CPU/low-BW
    /// sibling nodes to make room for this non-migratable match!
    pub displaced_gateways: Vec<GatewayMigrationMove>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduleRejectReason {
    NoActiveNodes,
    InsufficientClusterCapacity {
        bottleneck_cpu: bool,
        bottleneck_egress: bool,
        bottleneck_memory: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClusterBottleneck {
    Cpu,
    Bandwidth,
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClusterAutoscaleAdvice {
    /// Cluster has healthy dual-resource headroom and no redundant idle nodes.
    Stable,
    /// Cluster utilization exceeded high watermark or cannot fit standard workloads; add `recommended_nodes`.
    ScaleOut {
        recommended_nodes: u16,
        bottleneck: ClusterBottleneck,
    },
    /// Player count dropped: `candidate_node` can be placed into `Draining` (its liquid gateways move
    /// immediately and its few remaining RPG matches finish naturally).
    ScaleInCandidate {
        candidate_node: NodeId,
        remaining_matches: usize,
        migratable_gateway_slices: usize,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClusterUtilizationSummary {
    pub active_nodes: usize,
    pub draining_nodes: usize,
    pub total_safe_cpu_mcpu: u64,
    pub used_cpu_mcpu: u64,
    pub total_safe_egress_kbps: u64,
    pub used_egress_kbps: u64,
    pub aggregate_cpu_bps: u16,
    pub aggregate_egress_bps: u16,
    pub active_match_leases: usize,
    pub active_gateway_leases: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChannelPressure {
    Normal,
    Elevated,
    Saturated,
}

/// One known installed generation at the time of a resource report.
#[derive(Clone, Copy)]
struct LeaseSample {
    id: LeaseId,
    epoch: u64,
    cpu: u32,
    egress: u32,
    memory: u32,
}

#[derive(Clone)]
struct NodeEntry {
    node_id: NodeId,
    ws_endpoint: String,
    capacity: NodeCapacity,
    lifecycle: NodeLifecycle,
    measured_cpu_mcpu: u32,
    reported_rooms: u16,
    reported_cpu_reservation: u32,
    reported_egress_reservation: u32,
    // In lease ID order. Reuse the allocation across heartbeats.
    leases_at_report: Vec<LeaseSample>,
    last_report_ms: Option<u64>,
    edge_ready_to_terminate: bool,
    measured_egress_kbps: u32,
    measured_memory_mib: u32,
    last_heartbeat_ms: u64,
    leases: BTreeMap<LeaseId, HostedLease>,
}

impl NodeEntry {
    // The edge can still have pending settlements or migrating connections
    // after the director releases its final lease. In a lease-only simulation
    // there is no heartbeat to await.
    fn refresh_drain_completion(&mut self) {
        if self.lifecycle == NodeLifecycle::Draining
            && self.leases.is_empty()
            && (self.last_report_ms.is_none() || self.edge_ready_to_terminate)
        {
            self.lifecycle = NodeLifecycle::ReadyToTerminate;
        }
    }

    fn snapshot(&self) -> NodeSnapshot {
        self.projected(None)
    }

    // When a heartbeat includes a parked map's reservation, discount it
    // only from the reservation floor. CPU and traffic still grow on start.
    fn projected(&self, prepared: Option<WorkloadDemand>) -> NodeSnapshot {
        let mut r_cpu = 0u32;
        let mut r_bw = 0u32;
        let mut r_mem = 0u32;
        let mut added_cpu = 0u32;
        let mut added_bw = 0u32;
        let mut added_mem = 0u32;
        let mut mig_cpu = 0u32;
        let mut mig_bw = 0u32;
        let mut matches = 0usize;
        let mut gateways = 0usize;
        let mut sampled = self.leases_at_report.iter().peekable();
        for lease in self.leases.values() {
            // A smaller or released lease must not hide growth elsewhere.
            // Match one generation at a time in a single ordered scan.
            while sampled.peek().is_some_and(|old| old.id < lease.lease_id) {
                sampled.next();
            }
            let old = sampled
                .next_if(|old| old.id == lease.lease_id)
                .filter(|old| old.epoch == lease.lease_epoch);
            let demand = lease.demand;
            r_cpu = r_cpu.saturating_add(demand.cpu_millicores);
            r_bw = r_bw.saturating_add(demand.egress_kbps);
            r_mem = r_mem.saturating_add(demand.memory_mib);
            added_cpu = added_cpu
                .saturating_add(demand.cpu_millicores.saturating_sub(old.map_or(0, |s| s.cpu)));
            added_bw = added_bw
                .saturating_add(demand.egress_kbps.saturating_sub(old.map_or(0, |s| s.egress)));
            added_mem = added_mem
                .saturating_add(demand.memory_mib.saturating_sub(old.map_or(0, |s| s.memory)));
            if demand.migratable {
                mig_cpu = mig_cpu.saturating_add(demand.cpu_millicores);
                mig_bw = mig_bw.saturating_add(demand.egress_kbps);
                gateways += 1;
            } else {
                matches += 1;
            }
        }
        let budget = |current: u32, added: u32, reported: u32, measured: u32, mounted: u32| {
            let reserved = reported.saturating_add(added.saturating_sub(mounted));
            let projected = if added == 0 { 0 } else { measured.saturating_add(added) };
            current.max(reserved).max(projected)
        };
        NodeSnapshot {
            node_id: self.node_id,
            lifecycle: self.lifecycle,
            capacity: self.capacity,
            measured_cpu_millicores: self.measured_cpu_mcpu,
            measured_egress_kbps: self.measured_egress_kbps,
            reserved_cpu_millicores: budget(
                r_cpu, added_cpu, self.reported_cpu_reservation, self.measured_cpu_mcpu,
                prepared.map_or(0, |d| d.cpu_millicores),
            ),
            reserved_egress_kbps: budget(
                r_bw, added_bw, self.reported_egress_reservation, self.measured_egress_kbps,
                prepared.map_or(0, |d| d.egress_kbps),
            ),
            reserved_memory_mib: budget(
                r_mem, added_mem, self.measured_memory_mib, 0, prepared.map_or(0, |d| d.memory_mib),
            ),
            migratable_cpu_millicores: mig_cpu,
            migratable_egress_kbps: mig_bw,
            active_matches: matches,
            active_gateway_slices: gateways,
            last_heartbeat_ms: self.last_heartbeat_ms,
        }
    }
}

/// Multi-server complementary 2D `(CPU, Bandwidth)` scheduler & liquid gateway coordinator.
#[derive(Clone)]
pub struct ClusterDirector {
    links: shared_egress::SharedLinks,
    nodes: BTreeMap<NodeId, NodeEntry>,
    lease_index: BTreeMap<LeaseId, NodeId>,
    gateway_exclusions: BTreeMap<LeaseId, NodeId>,
    recovery_cursor: LeaseId,
    rejected_targets: BTreeMap<LeaseId, NodeId>,
    next_lease_id: u64,
    next_epoch: u64,
    heartbeat_timeout_ms: u64,
}

impl Default for ClusterDirector {
    fn default() -> Self {
        Self::new(15_000)
    }
}

impl ClusterDirector {
    pub fn new(heartbeat_timeout_ms: u64) -> Self {
        Self {
            links: Default::default(),
            nodes: BTreeMap::new(),
            lease_index: BTreeMap::new(),
            gateway_exclusions: BTreeMap::new(),
            recovery_cursor: LeaseId(0),
            rejected_targets: BTreeMap::new(),
            next_lease_id: 1,
            next_epoch: 1,
            heartbeat_timeout_ms: heartbeat_timeout_ms.max(1000),
        }
    }

    pub fn register_node(
        &mut self,
        node_id: NodeId,
        ws_endpoint: impl Into<String>,
        capacity: NodeCapacity,
        now_ms: u64,
    ) {
        self.links.invalidate(node_id);
        let endpoint = ws_endpoint.into();
        if let Some(existing) = self.nodes.get_mut(&node_id) {
            existing.ws_endpoint = endpoint;
            existing.capacity = capacity;
            existing.lifecycle = NodeLifecycle::Active;
            existing.last_heartbeat_ms = now_ms;
            existing.last_report_ms = None;
            existing.edge_ready_to_terminate = false;
            existing.reported_rooms = 0;
            existing.reported_cpu_reservation = 0;
            existing.reported_egress_reservation = 0;
            existing.measured_cpu_mcpu = 0;
            existing.measured_egress_kbps = 0;
            existing.measured_memory_mib = 0;
            existing.leases_at_report.clear();
            return;
        }
        self.nodes.insert(
            node_id,
            NodeEntry {
                node_id,
                ws_endpoint: endpoint,
                capacity,
                lifecycle: NodeLifecycle::Active,
                measured_cpu_mcpu: 0,
                reported_rooms: 0,
                reported_cpu_reservation: 0,
                reported_egress_reservation: 0,
                leases_at_report: Vec::new(),
                last_report_ms: None,
                edge_ready_to_terminate: false,
                measured_egress_kbps: 0,
                measured_memory_mib: 0,
                last_heartbeat_ms: now_ms,
                leases: BTreeMap::new(),
            },
        );
    }

    pub fn node_endpoint(&self, node_id: NodeId) -> Option<&str> {
        self.nodes.get(&node_id).map(|n| n.ws_endpoint.as_str())
    }

    /// Lightweight routing hint for existing maps. None excludes non-active nodes.
    pub(crate) fn ingress_pressure(&self, node_id: NodeId) -> Option<bool> {
        let node = self.nodes.get(&node_id)?;
        (node.lifecycle == NodeLifecycle::Active).then(|| {
            node.reported_cpu_reservation.max(node.measured_cpu_mcpu)
                >= node.capacity.safe_cpu_ceiling_mcpu()
                || node.reported_egress_reservation.max(node.measured_egress_kbps)
                    >= node.capacity.safe_egress_ceiling_kbps()
                || self.shared_egress(node_id).is_some_and(|link| link.remaining_kbps() == 0)
        })
    }

    /// A live host can signal pressure itself or share a busy public link.
    /// Reservations at the ceiling include explicit node protection signals.
    fn channel_pressure(&self, node: NodeId, now_ms: u64) -> ChannelPressure {
        let Some(n) = self.nodes.get(&node).filter(|n| self.active_at(n, now_ms)) else {
            return ChannelPressure::Normal;
        };
        let link = self.shared_egress(node);
        if n.last_report_ms.is_none() && link.is_none() {
            return ChannelPressure::Normal;
        }
        if self.ingress_pressure(node) == Some(true) {
            return ChannelPressure::Saturated;
        }
        let near = |used: u32, ceiling: u32| u64::from(used) * 5 >= u64::from(ceiling) * 4;
        if link.is_some_and(|l| l.peak_after(0) >= 8000)
            || near(n.measured_cpu_mcpu, n.capacity.safe_cpu_ceiling_mcpu())
            || near(n.measured_egress_kbps, n.capacity.safe_egress_ceiling_kbps())
        {
            return ChannelPressure::Elevated;
        }
        ChannelPressure::Normal
    }

    pub(crate) fn channel_soft_limit(&self, node: NodeId, soft: u16, now_ms: u64) -> u16 {
        match self.channel_pressure(node, now_ms) {
            ChannelPressure::Normal => soft,
            ChannelPressure::Elevated => soft - soft / 4,
            ChannelPressure::Saturated => soft.div_ceil(2),
        }
    }

    /// Early expansion may only use spare capacity. Do not displace a
    /// gateway or add another process to the node that raised the alarm.
    pub(crate) fn spare_channel_target(
        &self, demand: WorkloadDemand, now_ms: u64, hosts: &std::collections::BTreeSet<NodeId>,
    ) -> Option<NodeId> {
        self.nodes.values()
            .filter(|n| self.active_at(n, now_ms) && self.channel_pressure(n.node_id, now_ms) == ChannelPressure::Normal)
            .filter_map(|n| {
                if !self.link_fits(n.node_id, demand.egress_kbps) {
                    return None;
                }
                let score = Self::score_candidate(&n.snapshot(), &demand)?;
                // A fast-growing channel may still be on a cool host. Prefer spreading out.
                Some((!hosts.contains(&n.node_id), score.total_score, std::cmp::Reverse(n.node_id)))
            })
            .max()
            .map(|(_, _, id)| id.0)
    }

    pub fn node_snapshot(&self, node_id: NodeId) -> Option<NodeSnapshot> {
        self.nodes.get(&node_id).map(NodeEntry::snapshot)
    }

    pub fn all_snapshots(&self) -> Vec<NodeSnapshot> {
        self.nodes.values().map(NodeEntry::snapshot).collect()
    }

    /// Ingest a real-time `NC01` `EdgeHeartbeatWire` from a sub-server.
    pub fn ingest_heartbeat(&mut self, hb: EdgeHeartbeatWire) -> bool {
        self.ingest_heartbeat_at(hb, hb.timestamp_ms)
    }

    /// Use the director's clock for expiry when nodes have independent uptime clocks.
    /// Re-register a restarted node before accepting its new timestamp sequence.
    pub fn ingest_heartbeat_at(&mut self, hb: EdgeHeartbeatWire, received_ms: u64) -> bool {
        self.ingest_with_inventory(hb, received_ms, |_| true)
    }

    fn ingest_with_inventory(
        &mut self,
        hb: EdgeHeartbeatWire,
        received_ms: u64,
        installed: impl Fn(LeaseId) -> bool,
    ) -> bool {
        let Some(node) = self.nodes.get_mut(&NodeId(hb.node_id)) else {
            return false;
        };
        if node.last_report_ms.is_some_and(|last| hb.timestamp_ms <= last) {
            return false;
        }
        if hb.lifecycle_code > NodeLifecycle::Offline as u8 {
            return false;
        }
        let reported = NodeLifecycle::from_code(hb.lifecycle_code);
        node.edge_ready_to_terminate = reported == NodeLifecycle::ReadyToTerminate
            && hb.active_match_rooms == 0 && hb.active_gateway_conns == 0;
        // Only registration can reactivate a cordoned or expired node.
        if reported == NodeLifecycle::Offline || node.lifecycle == NodeLifecycle::Offline {
            node.lifecycle = NodeLifecycle::Offline;
        } else if reported != NodeLifecycle::Active || node.lifecycle != NodeLifecycle::Active {
            node.lifecycle = NodeLifecycle::Draining;
        }
        node.last_report_ms = Some(hb.timestamp_ms);
        // The durable controller may have committed an assignment while
        // its installation is still pending. A heartbeat is not a receipt.
        node.leases_at_report.clear();
        node.leases_at_report.extend(
            node.leases.values()
                .filter(|lease| installed(lease.lease_id))
                .map(|lease| LeaseSample {
                    id: lease.lease_id,
                    epoch: lease.lease_epoch,
                    cpu: lease.demand.cpu_millicores,
                    egress: lease.demand.egress_kbps,
                    memory: lease.demand.memory_mib,
                }),
        );
        node.reported_rooms = hb.active_match_rooms;
        node.reported_cpu_reservation = hb.reserved_cpu_millicores;
        node.reported_egress_reservation = hb.reserved_egress_kbps;
        node.measured_cpu_mcpu = hb.measured_cpu_millicores;
        node.measured_egress_kbps = hb.measured_egress_kbps;
        self.links.invalidate(node.node_id);
        node.measured_memory_mib = hb.used_memory_mib;
        node.last_heartbeat_ms = received_ms;
        node.refresh_drain_completion();
        true
    }

    // Avoid routing new work to a stale node between maintenance passes.
    // Leave expiry notifications and the existing leases for the caller.
    fn timed_out(&self, node: &NodeEntry, now_ms: u64) -> bool {
        now_ms.saturating_sub(node.last_heartbeat_ms) > self.heartbeat_timeout_ms
    }

    fn active_at(&self, node: &NodeEntry, now_ms: u64) -> bool {
        node.lifecycle == NodeLifecycle::Active && !self.timed_out(node, now_ms)
    }

    /// Mark nodes whose heartbeats timed out as `Offline`.
    pub fn expire_stale_nodes(&mut self, now_ms: u64) -> Vec<NodeId> {
        let mut expired = Vec::new();
        for node in self.nodes.values_mut() {
            if node.lifecycle != NodeLifecycle::Offline
                && now_ms.saturating_sub(node.last_heartbeat_ms) > self.heartbeat_timeout_ms
            {
                node.lifecycle = NodeLifecycle::Offline;
                expired.push(node.node_id);
            }
        }
        expired
    }

    /// Initiate smooth scale-in on `node_id` (`Active -> Draining`), immediately planning
    /// zero-drop migration of all liquid gateway slices off `node_id` onto complementary active nodes.
    pub fn begin_draining_node(&mut self, node_id: NodeId, now_ms: u64) -> Vec<GatewayMigrationMove> {
        if let Some(node) = self.nodes.get_mut(&node_id) {
            if node.lifecycle == NodeLifecycle::Offline {
                return Vec::new();
            }
            node.lifecycle = NodeLifecycle::Draining;
            node.refresh_drain_completion();
        } else {
            return Vec::new();
        }
        self.evacuate_draining_gateways(node_id, now_ms)
    }

    /// Remove a `ReadyToTerminate` or `Offline` node from the cluster directory.
    pub fn remove_terminated_node(&mut self, node_id: NodeId) -> bool {
        let Some(node) = self.nodes.get(&node_id) else {
            return false;
        };
        if !node.leases.is_empty()
            || !matches!(node.lifecycle, NodeLifecycle::ReadyToTerminate | NodeLifecycle::Offline)
        {
            return false;
        }
        self.links.invalidate(node_id);
        self.nodes.remove(&node_id).is_some()
    }

    pub fn current_lease(&self, id: LeaseId) -> Option<&HostedLease> {
        self.nodes.get(self.lease_index.get(&id)?)?.leases.get(&id)
    }

    /// Valid only within one continuous, non-reusing allocation history.
    pub fn retired_lease_prefix(&self) -> Option<LeaseId> {
        let next = self
            .lease_index
            .first_key_value()
            .map_or(self.next_lease_id, |(id, _)| id.0);
        (next > 1).then(|| LeaseId(next - 1))
    }

    /// Use this for completion messages that may arrive after a move.
    pub fn release_lease_if_current(
        &mut self,
        id: LeaseId,
        owner: NodeId,
        epoch: u64,
    ) -> Option<HostedLease> {
        let lease = self.current_lease(id)?;
        if lease.node_id != owner || lease.lease_epoch != epoch {
            return None;
        }
        self.release_lease(id)
    }

    /// Unconditional administrative release of the current owner.
    pub fn release_lease(&mut self, lease_id: LeaseId) -> Option<HostedLease> {
        let node_id = self.lease_index.remove(&lease_id)?;
        self.gateway_exclusions.remove(&lease_id);
        self.rejected_targets.remove(&lease_id);
        let node = self.nodes.get_mut(&node_id)?;
        self.links.invalidate(node.node_id);
        let removed = node.leases.remove(&lease_id);
        node.refresh_drain_completion();
        removed
    }

    /// Update the live resource reservation of a long-running lease (such as an isolated persistent
    /// Open-World map shard whose player/monster population changes dynamically over time).
    pub fn update_lease_demand(&mut self, lease_id: LeaseId, new_demand: WorkloadDemand) -> bool {
        let Some(&node_id) = self.lease_index.get(&lease_id) else {
            return false;
        };
        let Some(node) = self.nodes.get_mut(&node_id) else {
            return false;
        };
        let Some(lease) = node.leases.get_mut(&lease_id) else {
            return false;
        };
        if lease.demand.egress_kbps != new_demand.egress_kbps {
            self.links.invalidate(node_id);
        }
        lease.demand = new_demand;
        true
    }

    /// Pure deterministic complementary 2D vector fitness evaluation for placing `demand` on `snap`.
    pub fn score_candidate(snap: &NodeSnapshot, demand: &WorkloadDemand) -> Option<ComplementaryScore> {
        if snap.lifecycle != NodeLifecycle::Active {
            return None;
        }
        let cpu_ceil = snap.capacity.safe_cpu_ceiling_mcpu().max(1);
        let bw_ceil = snap.capacity.safe_egress_ceiling_kbps().max(1);
        let mem_ceil = snap.capacity.safe_memory_ceiling_mib().max(1);

        let used_cpu = snap.effective_cpu_mcpu();
        let used_bw = snap.effective_egress_kbps();
        let used_mem = snap.reserved_memory_mib;

        if used_cpu >= cpu_ceil || demand.cpu_millicores > cpu_ceil - used_cpu
            || used_bw.saturating_add(demand.egress_kbps) > bw_ceil
            || used_mem.saturating_add(demand.memory_mib) > mem_ceil
        {
            return None;
        }

        let u_cpu_bps = ((u64::from(used_cpu) * 10_000) / u64::from(cpu_ceil)) as i64;
        let u_bw_bps = ((u64::from(used_bw) * 10_000) / u64::from(bw_ceil)) as i64;
        let f_cpu = (10_000 - u_cpu_bps).max(1) as u128;
        let f_bw = (10_000 - u_bw_bps).max(1) as u128;

        let d_cpu = ((u64::from(demand.cpu_millicores) * 10_000) / u64::from(cpu_ceil)).max(1) as u128;
        let d_bw = ((u64::from(demand.egress_kbps) * 10_000) / u64::from(bw_ceil)).max(1) as u128;

        // 1) Integer Cosine Alignment: cos(F, D) * 10_000 in [0..=10_000].
        //    High-CPU/low-BW server has F = (small_cpu, large_bw), which aligns ~10_000 with
        //    low-CPU/high-BW workloads D = (small_cpu, large_bw), and vice versa!
        let dot = f_cpu * d_cpu + f_bw * d_bw;
        let norm_f = (f_cpu * f_cpu + f_bw * f_bw).isqrt().max(1);
        let norm_d = (d_cpu * d_cpu + d_bw * d_bw).isqrt().max(1);
        let cosine_alignment_bps = ((dot * 10_000) / (norm_f * norm_d)).min(10_000) as i64;

        // 2) Post-Placement Diagonal Convergence: reward shrinking |u_cpu - u_bw| toward 0.
        let post_u_cpu = u_cpu_bps + d_cpu as i64;
        let post_u_bw = u_bw_bps + d_bw as i64;
        let pre_imbalance = (u_cpu_bps - u_bw_bps).abs();
        let post_imbalance = (post_u_cpu - post_u_bw).abs();
        let diagonal_convergence_bps = pre_imbalance - post_imbalance;

        // 3) Warm-Node Best-Fit Consolidation Bonus:
        //    - Prefer filling already-running warm nodes over waking cold empty CVMs (`pre_peak == 0`);
        //    - Because `cpu_ceil` and `bw_ceil` ALREADY enforce safe watermarks (85% CPU, 88% BW),
        //      reward smooth Best-Fit tightness (`(post_u_cpu + post_u_bw) / 4`) all the way up to `100%`
        //      of safe ceiling so 3x Athena (`90.0%` safe CPU) packs tightly instead of leaving unusable
        //      `~400 mCPU` fragments across every CVM!
        let pre_peak = u_cpu_bps.max(u_bw_bps);
        let warm_packing_bonus_bps = if pre_peak == 0 {
            0
        } else {
            4800 + (post_u_cpu + post_u_bw) / 4
        };

        // Weighted total: Cosine Alignment (2.0x) + Diagonal Convergence (1.2x) + Warm Packing (1.0x).
        let total_score = cosine_alignment_bps * 2
            + (diagonal_convergence_bps * 12) / 10
            + warm_packing_bonus_bps;

        Some(ComplementaryScore {
            cosine_alignment_bps,
            diagonal_convergence_bps,
            warm_packing_bonus_bps,
            total_score,
        })
    }

    /// Schedule `demand` onto the optimal complementary sub-server, automatically displacing
    /// liquid MMORPG gateway slices to high-CPU/low-BW sibling servers if needed to eliminate
    /// arrival-order bandwidth fragmentation!
    pub fn schedule_workload(
        &mut self,
        demand: WorkloadDemand,
        now_ms: u64,
    ) -> Result<PlacementDecision, ScheduleRejectReason> {
        self.schedule_workload_preferring(demand, None, None, now_ms)
    }

    /// Schedule `demand` with optional operator `preferred_node` pin (manual target CVM) and
    /// optional `exclude_node` (e.g. splitting a hot map off an overloaded shared host or placing
    /// a VPC overflow relay onto a sibling server `!= authority_node`).
    pub fn schedule_workload_preferring(
        &mut self,
        demand: WorkloadDemand,
        preferred_node: Option<NodeId>,
        exclude_node: Option<NodeId>,
        now_ms: u64,
    ) -> Result<PlacementDecision, ScheduleRejectReason> {
        // 1) If manual preferred_node is specified and fits, honor operator override immediately!
        if let Some(pref_id) = preferred_node {
            if exclude_node != Some(pref_id) && self.link_fits(pref_id, demand.egress_kbps) {
                if let Some(pref_node) = self.nodes.get(&pref_id).filter(|node| self.active_at(node, now_ms)) {
                    let snap = pref_node.snapshot();
                    if let Some(score) = Self::score_candidate(&snap, &demand) {
                        return Ok(self.commit_placement(pref_id, demand, score, Vec::new(), exclude_node, now_ms));
                    }
                }
            }
        }

        let mut active_count = 0usize;
        let mut best: Option<(NodeId, ComplementaryScore)> = None;
        let mut any_cpu_fit = false;
        let mut any_bw_fit = false;
        let mut any_mem_fit = false;

        for node in self.nodes.values() {
            if !self.active_at(node, now_ms) || exclude_node == Some(node.node_id) {
                continue;
            }
            active_count += 1;
            let snap = node.snapshot();
            let cpu_ceil = snap.capacity.safe_cpu_ceiling_mcpu().max(1);
            let used_cpu = snap.effective_cpu_mcpu();
            let cpu_ok = used_cpu < cpu_ceil && demand.cpu_millicores <= cpu_ceil - used_cpu;
            let bw_ok = snap.effective_egress_kbps().saturating_add(demand.egress_kbps)
                <= snap.capacity.safe_egress_ceiling_kbps()
                && self.link_fits(node.node_id, demand.egress_kbps);
            let mem_ok = snap.reserved_memory_mib.saturating_add(demand.memory_mib)
                <= snap.capacity.safe_memory_ceiling_mib();
            any_cpu_fit |= cpu_ok;
            any_bw_fit |= bw_ok;
            any_mem_fit |= mem_ok;
            if !bw_ok {
                continue;
            }

            if let Some(score) = Self::score_candidate(&snap, &demand) {
                let take = match best {
                    None => true,
                    Some((inc_id, inc_score)) => {
                        (score.total_score, std::cmp::Reverse(node.node_id))
                            > (inc_score.total_score, std::cmp::Reverse(inc_id))
                    }
                };
                if take {
                    best = Some((node.node_id, score));
                }
            }
        }

        if active_count == 0 {
            return Err(ScheduleRejectReason::NoActiveNodes);
        }

        if let Some((target_node, score)) = best {
            let decision = self.commit_placement(target_node, demand, score, Vec::new(), exclude_node, now_ms);
            return Ok(decision);
        }

        // If direct placement failed for a non-migratable workload and no node exclusion prevents it,
        // check whether displacing liquid Open-World Gateway slices onto sibling nodes frees space!
        if !demand.migratable && exclude_node.is_none() {
            if let Some(decision) = self.try_schedule_via_gateway_displacement(demand, now_ms) {
                return Ok(decision);
            }
        }

        Err(ScheduleRejectReason::InsufficientClusterCapacity {
            bottleneck_cpu: !any_cpu_fit,
            bottleneck_egress: !any_bw_fit,
            bottleneck_memory: !any_mem_fit,
        })
    }

    fn try_schedule_via_gateway_displacement(
        &mut self,
        demand: WorkloadDemand,
        now_ms: u64,
    ) -> Option<PlacementDecision> {
        let candidate_hosts: Vec<NodeId> = self
            .nodes
            .values()
            .filter(|n| {
                if !self.active_at(n, now_ms) {
                    return false;
                }
                let snap = n.snapshot();
                // A full edge reservation protects live sessions even if some
                // gateway leases could otherwise be moved to free capacity.
                if n.reported_cpu_reservation >= snap.capacity.safe_cpu_ceiling_mcpu()
                    || n.reported_egress_reservation >= snap.capacity.safe_egress_ceiling_kbps()
                {
                    return false;
                }
                let non_mig_cpu = snap
                    .reserved_cpu_millicores
                    .saturating_sub(snap.migratable_cpu_millicores);
                let non_mig_bw = snap
                    .reserved_egress_kbps
                    .saturating_sub(snap.migratable_egress_kbps);
                non_mig_cpu.saturating_add(demand.cpu_millicores)
                    <= snap.capacity.safe_cpu_ceiling_mcpu()
                    && non_mig_bw.saturating_add(demand.egress_kbps)
                        <= snap.capacity.safe_egress_ceiling_kbps()
                    && snap.migratable_egress_kbps > 0
            })
            .map(|n| n.node_id)
            .collect();

        for host_id in candidate_hosts {
            // Collect migratable gateway leases on `host_id` largest-first so minimal moves free space.
            let mut migratable_leases: Vec<HostedLease> = self.nodes[&host_id]
                .leases
                .values()
                .filter(|l| l.demand.migratable)
                .cloned()
                .collect();
            migratable_leases.sort_by_key(|l| std::cmp::Reverse(l.demand.egress_kbps));

            // Plan dry-run moves onto other active nodes without mutating state until proven feasible!
            let mut virtual_snaps: BTreeMap<NodeId, NodeSnapshot> = self
                .nodes
                .iter()
                .filter(|(_, n)| self.active_at(n, now_ms))
                .map(|(&id, n)| (id, n.snapshot()))
                .collect();

            let mut budget = self.move_budget(host_id);
            let mut planned_moves: Vec<(LeaseId, NodeId, WorkloadDemand)> = Vec::new();
            let mut feasible = false;

            for gw_lease in migratable_leases {
                // Find the best complementary recipient node `R != host_id` for `gw_lease`.
                let mut best_recipient: Option<(NodeId, i64)> = None;
                for (&other_id, other_snap) in &virtual_snaps {
                    if other_id == host_id || self.gateway_exclusions.get(&gw_lease.lease_id) == Some(&other_id) {
                        continue;
                    }
                    if !budget.fits(other_id, gw_lease.demand.egress_kbps, true) {
                        continue;
                    }
                    // Moving within the bottleneck link cannot make room on it.
                    if self.links.id(host_id) == self.links.id(other_id)
                        && !budget.fits(host_id, demand.egress_kbps, false)
                    {
                        continue;
                    }
                    if let Some(sc) = Self::score_candidate(other_snap, &gw_lease.demand) {
                        if best_recipient.is_none_or(|(_, b_sc)| sc.total_score > b_sc) {
                            best_recipient = Some((other_id, sc.total_score));
                        }
                    }
                }
                let Some((dest_id, _)) = best_recipient else {
                    continue;
                };

                budget.transfer(host_id, dest_id, gw_lease.demand.egress_kbps);
                // Apply virtual move `host_id -> dest_id`.
                if let Some(h_snap) = virtual_snaps.get_mut(&host_id) {
                    h_snap.reserved_cpu_millicores = h_snap
                        .reserved_cpu_millicores
                        .saturating_sub(gw_lease.demand.cpu_millicores);
                    h_snap.reserved_egress_kbps = h_snap
                        .reserved_egress_kbps
                        .saturating_sub(gw_lease.demand.egress_kbps);
                    h_snap.reserved_memory_mib = h_snap
                        .reserved_memory_mib
                        .saturating_sub(gw_lease.demand.memory_mib);
                    // Shared links retain the source traffic floor until a fresh report.
                    h_snap.measured_cpu_millicores = h_snap
                        .measured_cpu_millicores
                        .saturating_sub(gw_lease.demand.cpu_millicores);
                    if self.links.id(host_id).is_some() {
                        h_snap.reserved_egress_kbps = h_snap.reserved_egress_kbps
                            .max(self.nodes[&host_id].reported_egress_reservation);
                    } else {
                        h_snap.measured_egress_kbps = h_snap
                            .measured_egress_kbps
                            .saturating_sub(gw_lease.demand.egress_kbps);
                    }
                }
                if let Some(d_snap) = virtual_snaps.get_mut(&dest_id) {
                    d_snap.reserved_cpu_millicores = d_snap
                        .reserved_cpu_millicores
                        .saturating_add(gw_lease.demand.cpu_millicores);
                    d_snap.reserved_egress_kbps = d_snap
                        .effective_egress_kbps()
                        .saturating_add(gw_lease.demand.egress_kbps);
                    d_snap.reserved_memory_mib = d_snap
                        .reserved_memory_mib
                        .saturating_add(gw_lease.demand.memory_mib);
                }
                planned_moves.push((gw_lease.lease_id, dest_id, gw_lease.demand));

                if budget.fits(host_id, demand.egress_kbps, false)
                    && Self::score_candidate(&virtual_snaps[&host_id], &demand).is_some()
                {
                    feasible = true;
                    break;
                }
            }

            if feasible {
                let score = Self::score_candidate(&virtual_snaps[&host_id], &demand)?;
                let mut executed_moves = Vec::with_capacity(planned_moves.len());
                for (lease_id, dest_id, _) in planned_moves {
                    if let Some(mv) = self.execute_gateway_move(lease_id, host_id, dest_id, now_ms) {
                        executed_moves.push(mv);
                    }
                }
                return Some(self.commit_placement(host_id, demand, score, executed_moves, None, now_ms));
            }
        }
        None
    }

    /// Run after expiry and external fencing of the failed edges. Probe at
    /// most `limit` stateless slices per pass. Only publish a new owner after
    /// the target accepts the exact lease. Clients must obtain fresh tickets.
    pub fn recover_offline_gateways(
        &mut self,
        limit: usize,
        now_ms: u64,
        mut install: impl FnMut(&HostedLease) -> bool,
    ) -> Vec<GatewayMigrationMove> {
        use std::ops::Bound::{Excluded, Unbounded};
        let after = self.recovery_cursor;
        let pending: Vec<_> = self
            .lease_index
            .range((Excluded(after), Unbounded))
            .chain(self.lease_index.range(..=after))
            .filter_map(|(&id, node_id)| {
                let node = &self.nodes[node_id];
                if node.lifecycle != NodeLifecycle::Offline {
                    return None;
                }
                let lease = &node.leases[&id];
                (lease.demand.migratable
                    && lease.demand.archetype
                        == crate::workload::GameArchetype::OpenWorldGatewayShard)
                    .then(|| lease.clone())
            })
            .take(limit)
            .collect();
        let mut moved = Vec::new();
        for mut lease in pending {
            let id = lease.lease_id;
            let source = lease.node_id;
            self.recovery_cursor = id;
            let budget = self.move_budget(source);
            let dest = self
                .nodes
                .values()
                .filter(|node| {
                    self.active_at(node, now_ms)
                        && self.gateway_exclusions.get(&id) != Some(&node.node_id)
                        && budget.fits(node.node_id, lease.demand.egress_kbps, true)
                })
                .filter_map(|node| {
                    let score = Self::score_candidate(&node.snapshot(), &lease.demand)?;
                    // First attempt picks the best score. After a rejection
                    // rotate through all eligible nodes, even when two high
                    // scoring nodes are both missing the backing pack.
                    let priority = match self.rejected_targets.get(&id) {
                        None => (true, score.total_score),
                        Some(last) => (node.node_id > *last, 0),
                    };
                    Some((priority, std::cmp::Reverse(node.node_id)))
                })
                .max();
            let Some((_, std::cmp::Reverse(target))) = dest else {
                continue;
            };
            lease.node_id = target;
            lease.lease_epoch = self.alloc_epoch();
            lease.placed_at_ms = now_ms;
            if !install(&lease) {
                self.rejected_targets.insert(id, target);
                continue;
            }
            let change = self
                .commit_gateway_move(id, source, target, now_ms, lease.lease_epoch)
                .expect("source and confirmed target remain registered during recovery");
            moved.push(change);
        }
        moved
    }

    /// Proactively shift liquid MMORPG gateway slices:
    /// 1) Off any `Draining` node immediately (`0` player drop);
    /// 2) From **BW-skewed** servers onto **CPU-skewed (high-CPU / low-BW RPG)** servers so every
    ///    sub-server's paid 5M bandwidth pipe is harvested while freeing symmetric capacity!
    pub fn plan_gateway_rebalance(&mut self, max_moves: usize, now_ms: u64) -> Vec<GatewayMigrationMove> {
        let mut moves = Vec::new();
        if max_moves == 0 {
            return moves;
        }

        // Phase 1: Evacuate any remaining migratable gateways on Draining nodes.
        let draining_ids: Vec<NodeId> = self
            .nodes
            .values()
            .filter(|n| n.lifecycle == NodeLifecycle::Draining)
            .map(|n| n.node_id)
            .collect();
        for d_id in draining_ids {
            if moves.len() >= max_moves {
                return moves;
            }
            let evacuated = self.evacuate_draining_gateways_bounded(
                d_id,
                max_moves - moves.len(),
                now_ms,
            );
            moves.extend(evacuated);
        }

        // Phase 2: Complementary Liquid Leveling between Active nodes.
        while moves.len() < max_moves {
            // Find the most BW-skewed donor node holding migratable gateway slices (`u_bw - u_cpu >= 2500 bps`).
            let mut donor_pick: Option<(NodeId, LeaseId, WorkloadDemand, i64)> = None;
            for node in self.nodes.values() {
                if !self.active_at(node, now_ms) {
                    continue;
                }
                let snap = node.snapshot();
                let skew = i64::from(snap.egress_utilization_bps()) - i64::from(snap.cpu_utilization_bps());
                if skew < 2500 {
                    continue;
                }
                if let Some(gw) = node.leases.values().find(|l| l.demand.migratable) {
                    if donor_pick.is_none_or(|(_, _, _, best_skew)| skew > best_skew) {
                        donor_pick = Some((node.node_id, gw.lease_id, gw.demand, skew));
                    }
                }
            }
            let Some((donor_id, lease_id, gw_demand, _)) = donor_pick else {
                break;
            };

            // Find the best CPU-skewed RPG server (`u_cpu - u_bw >= 2000 bps`) that welcomes this BW ballast!
            let mut receiver_pick: Option<(NodeId, i64)> = None;
            let budget = self.move_budget(donor_id);
            for node in self.nodes.values() {
                if !self.active_at(node, now_ms) || node.node_id == donor_id
                    || !budget.fits(node.node_id, gw_demand.egress_kbps, true)
                    || self.gateway_exclusions.get(&lease_id) == Some(&node.node_id) {
                    continue;
                }
                let snap = node.snapshot();
                let cpu_skew =
                    i64::from(snap.cpu_utilization_bps()) - i64::from(snap.egress_utilization_bps());
                if cpu_skew < 2000 {
                    continue;
                }
                if let Some(sc) = Self::score_candidate(&snap, &gw_demand) {
                    if receiver_pick.is_none_or(|(_, best_sc)| sc.total_score > best_sc) {
                        receiver_pick = Some((node.node_id, sc.total_score));
                    }
                }
            }

            let Some((receiver_id, _)) = receiver_pick else {
                break;
            };
            let Some(mv) = self.execute_gateway_move(lease_id, donor_id, receiver_id, now_ms) else {
                break;
            };
            moves.push(mv);
        }

        moves
    }

    fn evacuate_draining_gateways(
        &mut self,
        draining_id: NodeId,
        now_ms: u64,
    ) -> Vec<GatewayMigrationMove> {
        self.evacuate_draining_gateways_bounded(draining_id, usize::MAX, now_ms)
    }

    fn evacuate_draining_gateways_bounded(
        &mut self,
        draining_id: NodeId,
        limit: usize,
        now_ms: u64,
    ) -> Vec<GatewayMigrationMove> {
        let gw_ids: Vec<(LeaseId, WorkloadDemand)> = self
            .nodes
            .get(&draining_id)
            .filter(|node| !self.timed_out(node, now_ms))
            .map(|n| {
                n.leases
                    .values()
                    .filter(|l| l.demand.migratable)
                    .take(limit)
                    .map(|l| (l.lease_id, l.demand))
                    .collect()
            })
            .unwrap_or_default();

        let mut out = Vec::new();
        for (lease_id, demand) in gw_ids {
            let mut best_dest: Option<(NodeId, i64)> = None;
            let budget = self.move_budget(draining_id);
            for node in self.nodes.values() {
                if !self.active_at(node, now_ms) || node.node_id == draining_id
                    || !budget.fits(node.node_id, demand.egress_kbps, true)
                    || self.gateway_exclusions.get(&lease_id) == Some(&node.node_id) {
                    continue;
                }
                let snap = node.snapshot();
                if let Some(sc) = Self::score_candidate(&snap, &demand) {
                    if best_dest.is_none_or(|(_, b_sc)| sc.total_score > b_sc) {
                        best_dest = Some((node.node_id, sc.total_score));
                    }
                }
            }
            if let Some((dest_id, _)) = best_dest {
                if let Some(mv) = self.execute_gateway_move(lease_id, draining_id, dest_id, now_ms)
                {
                    out.push(mv);
                }
            }
        }
        if let Some(d_node) = self.nodes.get_mut(&draining_id) {
            d_node.refresh_drain_completion();
        }
        out
    }

    fn execute_gateway_move(
        &mut self,
        lease_id: LeaseId,
        from_node: NodeId,
        to_node: NodeId,
        now_ms: u64,
    ) -> Option<GatewayMigrationMove> {
        let epoch = self.alloc_epoch();
        self.commit_gateway_move(lease_id, from_node, to_node, now_ms, epoch)
    }

    fn commit_gateway_move(
        &mut self,
        lease_id: LeaseId,
        from_node: NodeId,
        to_node: NodeId,
        now_ms: u64,
        new_epoch: u64,
    ) -> Option<GatewayMigrationMove> {
        let mut lease = self.nodes.get_mut(&from_node)?.leases.remove(&lease_id)?;
        self.rejected_targets.remove(&lease_id);
        if let Some(src) = self.nodes.get_mut(&from_node) {
            src.measured_cpu_mcpu = src
                .measured_cpu_mcpu
                .saturating_sub(lease.demand.cpu_millicores);
            if self.links.id(from_node).is_none() {
                src.measured_egress_kbps = src
                    .measured_egress_kbps
                    .saturating_sub(lease.demand.egress_kbps);
            }
            src.refresh_drain_completion();
        }
        lease.lease_epoch = new_epoch;
        lease.node_id = to_node;
        lease.placed_at_ms = now_ms;
        let players = lease.demand.expected_players;
        let egress_kbps = lease.demand.egress_kbps;

        self.nodes.get_mut(&to_node)?.leases.insert(lease_id, lease);
        self.links.invalidate(from_node);
        self.links.invalidate(to_node);
        self.lease_index.insert(lease_id, to_node);

        Some(GatewayMigrationMove {
            lease_id,
            new_lease_epoch: new_epoch,
            from_node,
            to_node,
            players,
            egress_kbps,
        })
    }

    fn commit_placement(
        &mut self,
        target_node: NodeId,
        demand: WorkloadDemand,
        score: ComplementaryScore,
        displaced_gateways: Vec<GatewayMigrationMove>,
        exclude_node: Option<NodeId>,
        now_ms: u64,
    ) -> PlacementDecision {
        let lease_id = LeaseId(self.next_lease_id);
        self.next_lease_id += 1;
        let lease_epoch = self.alloc_epoch();
        let hosted = HostedLease {
            lease_id,
            lease_epoch,
            node_id: target_node,
            demand,
            placed_at_ms: now_ms,
        };
        if let Some(node) = self.nodes.get_mut(&target_node) {
            node.leases.insert(lease_id, hosted);
        }
        self.links.invalidate(target_node);
        self.lease_index.insert(lease_id, target_node);
        if let Some(excluded) = exclude_node.filter(|_| demand.migratable) {
            self.gateway_exclusions.insert(lease_id, excluded);
        }
        PlacementDecision {
            lease_id,
            lease_epoch,
            target_node,
            score,
            displaced_gateways,
        }
    }

    fn alloc_epoch(&mut self) -> u64 {
        let e = self.next_epoch;
        self.next_epoch += 1;
        e
    }

    /// Compute cluster-wide `(CPU, Bandwidth)` utilization summary across all active & draining nodes.
    pub fn summarize_utilization(&self) -> ClusterUtilizationSummary {
        self.utilization_with_links().0
    }

    fn utilization_with_links(&self) -> (ClusterUtilizationSummary, BTreeMap<u32, u64>) {
        let mut out = ClusterUtilizationSummary::default();
        let mut raw = BTreeMap::<u32, u64>::new();
        for node in self.nodes.values() {
            match node.lifecycle {
                NodeLifecycle::Active => out.active_nodes += 1,
                NodeLifecycle::Draining => out.draining_nodes += 1,
                _ => continue,
            }
            let snap = node.snapshot();
            let active = node.lifecycle == NodeLifecycle::Active;
            if active {
                out.total_safe_cpu_mcpu += u64::from(snap.capacity.safe_cpu_ceiling_mcpu());
            }
            let capacity = u64::from(snap.capacity.safe_egress_ceiling_kbps());
            if let Some(link) = self.shared_egress(node.node_id) {
                // Include unresolved sibling traffic once, even if that
                // sibling timed out and no longer contributes capacity.
                let total = raw.entry(link.group_id).or_insert_with(|| {
                    out.used_egress_kbps += link.used_kbps;
                    0
                });
                if active {
                    *total += capacity;
                }
            } else {
                if active {
                    out.total_safe_egress_kbps += capacity;
                }
                out.used_egress_kbps += u64::from(snap.effective_egress_kbps());
            }
            out.used_cpu_mcpu += u64::from(snap.effective_cpu_mcpu());
            out.active_match_leases += snap.active_matches;
            out.active_gateway_leases += snap.active_gateway_slices;
        }
        for (&id, &total) in &raw {
            out.total_safe_egress_kbps += total.min(u64::from(self.links.groups[&id].safe_kbps));
        }
        out.aggregate_cpu_bps = if out.total_safe_cpu_mcpu == 0 {
            0
        } else {
            (((out.used_cpu_mcpu * 10_000) / out.total_safe_cpu_mcpu).min(10_000)) as u16
        };
        out.aggregate_egress_bps = if out.total_safe_egress_kbps == 0 {
            0
        } else {
            (((out.used_egress_kbps * 10_000) / out.total_safe_egress_kbps).min(10_000)) as u16
        };
        (out, raw)
    }

    /// Recommend smooth elastic `ScaleOut` or `ScaleInCandidate` transitions based on live cluster headroom.
    pub fn evaluate_autoscaling(&self, min_active_nodes: usize) -> ClusterAutoscaleAdvice {
        let (summary, raw) = self.utilization_with_links();
        if summary.active_nodes == 0 {
            return ClusterAutoscaleAdvice::ScaleOut {
                recommended_nodes: min_active_nodes.max(1) as u16,
                bottleneck: ClusterBottleneck::Both,
            };
        }

        // High-watermark Scale-Out trigger: >= 82.00% of aggregate safe ceiling on CPU or Bandwidth.
        let cpu_hot = summary.aggregate_cpu_bps >= 8200;
        let bw_hot = summary.aggregate_egress_bps >= 8200;
        if cpu_hot || bw_hot {
            let bottleneck = match (cpu_hot, bw_hot) {
                (true, true) => ClusterBottleneck::Both,
                (true, false) => ClusterBottleneck::Cpu,
                _ => ClusterBottleneck::Bandwidth,
            };
            return ClusterAutoscaleAdvice::ScaleOut {
                recommended_nodes: 1,
                bottleneck,
            };
        }

        // Low-watermark Scale-In check: only if no node is already draining, active_nodes > min_active_nodes,
        // and removing the least-pinned node keeps remaining cluster comfortably <= 65% of safe ceiling!
        if summary.draining_nodes == 0 && summary.active_nodes > min_active_nodes.max(1) {
            let mut best_candidate: Option<(NodeId, usize, usize, u32)> = None;
            for node in self.nodes.values() {
                if node.lifecycle != NodeLifecycle::Active {
                    continue;
                }
                let snap = node.snapshot();
                let rem_cpu_cap = summary
                    .total_safe_cpu_mcpu
                    .saturating_sub(u64::from(snap.capacity.safe_cpu_ceiling_mcpu()));
                let local = u64::from(snap.capacity.safe_egress_ceiling_kbps());
                let lost = self.links.id(node.node_id).map_or(local, |id| {
                    let safe = u64::from(self.links.groups[&id].safe_kbps);
                    raw[&id].min(safe) - (raw[&id] - local).min(safe)
                });
                let rem_bw_cap = summary.total_safe_egress_kbps.saturating_sub(lost);
                if rem_cpu_cap == 0 || rem_bw_cap == 0 {
                    continue;
                }
                // Non-migratable matches stay on candidate until natural finish; liquid gateways move to remaining nodes.
                let post_cpu = summary
                    .used_cpu_mcpu
                    .saturating_sub(u64::from(snap.reserved_cpu_millicores))
                    .saturating_add(u64::from(snap.migratable_cpu_millicores));
                let post_bw = summary
                    .used_egress_kbps
                    .saturating_sub(u64::from(snap.reserved_egress_kbps))
                    .saturating_add(u64::from(snap.migratable_egress_kbps));

                if post_cpu * 10_000 <= rem_cpu_cap * 6500 && post_bw * 10_000 <= rem_bw_cap * 6500
                {
                    // Prefer draining the node with the FEWEST non-migratable RPG matches (0 matches = instant shutdown!).
                    let key = (
                        snap.active_matches,
                        snap.active_gateway_slices,
                        snap.effective_cpu_mcpu(),
                    );
                    if best_candidate
                        .is_none_or(|(_, m, g, c)| key < (m, g, c))
                    {
                        best_candidate = Some((
                            snap.node_id,
                            snap.active_matches,
                            snap.active_gateway_slices,
                            snap.effective_cpu_mcpu(),
                        ));
                    }
                }
            }

            if let Some((candidate_node, remaining_matches, migratable_gateway_slices, _)) =
                best_candidate
            {
                return ClusterAutoscaleAdvice::ScaleInCandidate {
                    candidate_node,
                    remaining_matches,
                    migratable_gateway_slices,
                };
            }
        }

        ClusterAutoscaleAdvice::Stable
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workload::ResourceQuadrant;

    pub(super) fn heartbeat(id: NodeId, time: u64) -> EdgeHeartbeatWire {
        EdgeHeartbeatWire {
            node_id: id.0,
            timestamp_ms: time,
            lifecycle_code: NodeLifecycle::Active as u8,
            reserved_cpu_millicores: 0,
            measured_cpu_millicores: 0,
            measured_egress_kbps: 0,
            measured_ingress_kbps: 0,
            used_memory_mib: 0,
            active_match_rooms: 0,
            active_gateway_conns: 0,
            reserved_egress_kbps: 0,
        }
    }

    #[test]
    fn edge_bandwidth_and_new_leases_share_the_same_budget() {
        let mut d = ClusterDirector::new(1000);
        let id = NodeId(1);
        let cap = NodeCapacity::standard_2c_5m();
        d.register_node(id, "ws://first", cap, 0);
        let mut hb = heartbeat(id, 1);
        let slice = WorkloadDemand::open_world_gateway_slice(5);
        hb.reserved_egress_kbps = cap.safe_egress_ceiling_kbps() - slice.egress_kbps;
        assert!(d.ingest_heartbeat(hb));
        let first = d.schedule_workload(slice, 2).unwrap();
        assert!(d.schedule_workload(slice, 2).is_err());
        hb.timestamp_ms = 2;
        hb.reserved_egress_kbps = cap.safe_egress_ceiling_kbps();
        assert!(d.ingest_heartbeat(hb));
        assert_eq!(d.ingress_pressure(id), Some(true));
        assert_eq!(d.node_snapshot(id).unwrap().reserved_egress_kbps, hb.reserved_egress_kbps);
        d.release_lease(first.lease_id).unwrap();
        hb.timestamp_ms = 3;
        hb.reserved_egress_kbps = 0;
        assert!(d.ingest_heartbeat(hb));
        assert!(d.schedule_workload(slice, 4).is_ok());
    }

    #[test]
    fn capacity_window_released_lease_cannot_offset_new_or_growing_work() {
        let mut d = ClusterDirector::new(1000);
        let id = NodeId(1);
        d.register_node(id, "ws://node", NodeCapacity::standard_2c_5m(), 0);
        let slice = WorkloadDemand::open_world_gateway_slice(5);
        let first = d.schedule_workload(slice, 1).unwrap();
        let second = d.schedule_workload(slice, 1).unwrap();
        let mut hb = heartbeat(id, 2);
        hb.measured_cpu_millicores = 1000;
        hb.measured_egress_kbps = 2500;
        hb.used_memory_mib = 1000;
        assert!(d.ingest_heartbeat(hb));

        d.release_lease(first.lease_id).unwrap();
        d.schedule_workload(slice, 3).unwrap();
        let larger = WorkloadDemand::open_world_gateway_slice(12);
        assert!(d.update_lease_demand(second.lease_id, larger));
        // The new slice plus the second slice's growth equals one larger slice.
        let snap = d.node_snapshot(id).unwrap();
        assert_eq!(snap.effective_cpu_mcpu(), 1000 + larger.cpu_millicores);
        assert_eq!(snap.effective_egress_kbps(), 2500 + larger.egress_kbps);
        assert_eq!(snap.reserved_memory_mib, 1000 + larger.memory_mib);
    }

    #[test]
    fn heartbeat_headroom_counts_each_new_placement_once() {
        let mut d = ClusterDirector::new(1000);
        let id = NodeId(1);
        let cap = NodeCapacity::standard_2c_5m();
        let demand = WorkloadDemand::open_world_gateway_slice(5);
        d.register_node(id, "ws://node", cap, 0);
        let mut hb = heartbeat(id, 1);
        hb.measured_cpu_millicores = cap.safe_cpu_ceiling_mcpu() - 2 * demand.cpu_millicores;
        hb.used_memory_mib = cap.safe_memory_ceiling_mib() - 2 * demand.memory_mib;
        assert!(d.ingest_heartbeat(hb));
        d.schedule_workload(demand, 2).unwrap();
        d.schedule_workload(demand, 3).unwrap();
        let snapshot = d.node_snapshot(id).unwrap();
        assert_eq!(snapshot.effective_cpu_mcpu(), cap.safe_cpu_ceiling_mcpu());
        assert_eq!(snapshot.reserved_memory_mib, cap.safe_memory_ceiling_mib());
        assert!(d.schedule_workload(demand, 4).is_err());
        hb.timestamp_ms = 5;
        hb.measured_cpu_millicores = 0;
        hb.reserved_cpu_millicores = 2 * demand.cpu_millicores;
        hb.used_memory_mib = 2 * demand.memory_mib;
        assert!(d.ingest_heartbeat(hb));
        let snapshot = d.node_snapshot(id).unwrap();
        assert_eq!(snapshot.reserved_cpu_millicores, hb.reserved_cpu_millicores);
        assert_eq!(snapshot.reserved_memory_mib, hb.used_memory_mib);
        assert!(d.schedule_workload(demand, 6).is_ok());
    }

    #[test]
    fn recovery_tries_all_eligible_nodes_without_consuming_an_extra_slot() {
        let mut d = ClusterDirector::new(1000);
        let cap = NodeCapacity::standard_2c_5m();
        d.register_node(NodeId(1), "ws://first", cap, 0);
        d.schedule_workload(WorkloadDemand::open_world_gateway_slice(5), 1).unwrap();
        for i in 2..=4 {
            d.register_node(NodeId(i), format!("ws://node{i}"), cap, 1001);
        }
        d.expire_stale_nodes(1001);
        let mut attempts = Vec::new();
        for time in 1002..=1004 {
            let moves = d.recover_offline_gateways(1, time, |lease| {
                attempts.push(lease.node_id);
                lease.node_id == NodeId(4)
            });
            assert_eq!(moves.len(), usize::from(time == 1004));
        }
        assert_eq!(attempts, [NodeId(2), NodeId(3), NodeId(4)]);
    }

    #[test]
    fn offline_gateway_cutover_requires_confirmation_and_fences_late_release() {
        let mut d = ClusterDirector::new(1000);
        let cap = NodeCapacity::standard_2c_5m();
        let source = NodeId(1);
        d.register_node(source, "ws://first", cap, 0);
        let slice = WorkloadDemand::open_world_gateway_slice(5);
        let a = d.schedule_workload(slice, 1).unwrap();
        let b = d.schedule_workload(slice, 2).unwrap();
        let room = d
            .schedule_workload(WorkloadDemand::moba_arena(2), 3)
            .unwrap();
        assert!(
            d.recover_offline_gateways(2, 1001, |_| panic!("not expired"))
                .is_empty()
        );
        assert_eq!(d.expire_stale_nodes(1001), [source]);
        assert!(
            d.recover_offline_gateways(2, 1001, |_| panic!("no targets"))
                .is_empty()
        );
        d.register_node(NodeId(2), "ws://second", cap, 1001);
        d.register_node(NodeId(3), "ws://third", cap, 1001);
        assert!(
            d.recover_offline_gateways(0, 1002, |_| panic!("zero budget"))
                .is_empty()
        );
        let mut rejected = None;
        assert!(
            d.recover_offline_gateways(1, 1002, |proposed| {
                rejected = Some(proposed.clone());
                false
            })
            .is_empty()
        );
        let rejected = rejected.unwrap();
        assert_eq!(rejected.lease_id, a.lease_id);
        assert_eq!(d.current_lease(a.lease_id).unwrap().node_id, source);
        let moved = d.recover_offline_gateways(1, 1003, |_| true);
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].lease_id, b.lease_id);
        let moved = d.recover_offline_gateways(2, 1004, |_| true);
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].lease_id, a.lease_id);
        assert_ne!(moved[0].to_node, rejected.node_id);
        assert!(moved[0].new_lease_epoch > rejected.lease_epoch);
        assert!(
            d.release_lease_if_current(a.lease_id, source, a.lease_epoch)
                .is_none()
        );
        assert!(
            d.release_lease_if_current(a.lease_id, moved[0].to_node, a.lease_epoch)
                .is_none()
        );
        assert_eq!(d.current_lease(room.lease_id).unwrap().node_id, source);
        assert!(!d.remove_terminated_node(source));
        d.register_node(source, "ws://returned", cap, 1005);
        assert_eq!(d.node_snapshot(source).unwrap().active_gateway_slices, 0);
        assert_eq!(d.retired_lease_prefix(), None);
        d.release_lease_if_current(a.lease_id, moved[0].to_node, moved[0].new_lease_epoch)
            .unwrap();
        assert_eq!(d.retired_lease_prefix(), Some(a.lease_id));
    }

    #[test]
    fn stale_placement_skips_preferred_node_without_consuming_expiry_event() {
        let mut d = ClusterDirector::new(1000);
        let a = NodeId(1);
        let b = NodeId(2);
        let cap = NodeCapacity::standard_2c_5m();
        let slice = WorkloadDemand::open_world_gateway_slice(5);
        d.register_node(a, "ws://first", cap, 0);
        assert!(d.ingest_heartbeat_at(heartbeat(a, 90_000), 100));
        let original = d.schedule_workload(slice, 1100).unwrap();
        d.register_node(b, "ws://second", cap, 1101);
        assert_eq!(d.schedule_workload_preferring(slice, Some(a), None, 1101).unwrap().target_node, b);
        assert!(d.begin_draining_node(b, 1101).is_empty());
        assert_eq!(d.expire_stale_nodes(1101), vec![a]);
        assert!(!d.remove_terminated_node(a));
        d.release_lease(original.lease_id).unwrap();
        assert!(d.remove_terminated_node(a));
        d.register_node(a, "ws://replacement", cap, 1200);
        assert!(d.ingest_heartbeat_at(heartbeat(a, 1), 1201));
        assert_eq!(d.plan_gateway_rebalance(1, 1201).len(), 1);
    }

    #[test]
    fn re_registration_clears_old_samples_but_keeps_outstanding_leases() {
        let mut d = ClusterDirector::new(1000);
        let id = NodeId(1);
        let cap = NodeCapacity::standard_2c_5m();
        d.register_node(id, "ws://first", cap, 0);
        let demand = WorkloadDemand::hero_defense_athena(2, 5);
        let lease = d.schedule_workload(demand, 1).unwrap();
        let mut hb = heartbeat(id, 90_000);
        hb.measured_cpu_millicores = cap.total_cpu_millicores;
        hb.measured_egress_kbps = cap.total_egress_kbps;
        hb.used_memory_mib = cap.total_memory_mib;
        assert!(d.ingest_heartbeat_at(hb, 10));
        assert_eq!(d.expire_stale_nodes(1011), vec![id]);
        d.register_node(id, "ws://replacement", cap, 1012);
        let snapshot = d.node_snapshot(id).unwrap();
        assert_eq!(snapshot.measured_cpu_millicores, 0);
        assert_eq!(snapshot.measured_egress_kbps, 0);
        assert_eq!(snapshot.reserved_memory_mib, demand.memory_mib);
        assert!(d.ingest_heartbeat_at(heartbeat(id, 1), 1013));
        assert_eq!(d.node_snapshot(id).unwrap().active_matches, 1);
        assert!(d.release_lease(lease.lease_id).is_some());
    }

    #[test]
    fn heartbeat_draining_requires_both_local_release_and_edge_confirmation() {
        let mut director = ClusterDirector::new(5000);
        let id = NodeId(1);
        director.register_node(id, "ws://node", NodeCapacity::default(), 0);
        let demand = WorkloadDemand::hero_defense_athena(4, 600);
        let lease = director.schedule_workload(demand, 0).unwrap().lease_id;
        let mut report = heartbeat(id, 1);
        assert!(director.ingest_heartbeat(report));
        director.begin_draining_node(id, 1);
        report.timestamp_ms = 2;
        assert!(director.ingest_heartbeat(report));
        assert!(director.schedule_workload(demand, 2).is_err());
        director.release_lease(lease).unwrap();
        assert!(!director.remove_terminated_node(id));
        report.timestamp_ms = 3;
        report.lifecycle_code = NodeLifecycle::ReadyToTerminate as u8;
        report.active_gateway_conns = 1;
        assert!(director.ingest_heartbeat(report));
        assert!(!director.remove_terminated_node(id));
        report.active_gateway_conns = 0;
        assert!(!director.ingest_heartbeat(report));
        report.timestamp_ms = 4;
        assert!(director.ingest_heartbeat(report));
        assert!(director.remove_terminated_node(id));
    }

    #[test]
    fn complementary_scheduler_pairs_high_cpu_rpg_node_with_high_bw_workloads() {
        let cap = NodeCapacity::standard_2c_5m();
        let athena = WorkloadDemand::hero_defense_athena(4, 600);
        let brawl = WorkloadDemand::party_brawl_survival(20);
        let gateway = WorkloadDemand::open_world_gateway_slice(25);

        assert_eq!(athena.classify_quadrant(cap), ResourceQuadrant::CpuHeavyLowBw);
        assert_eq!(brawl.classify_quadrant(cap), ResourceQuadrant::BwHeavyLowCpu);
        assert_eq!(gateway.classify_quadrant(cap), ResourceQuadrant::BwHeavyLowCpu);

        let mut director = ClusterDirector::new(10_000);
        director.register_node(NodeId(1), "ws://10.0.0.1:8002", cap, 1000);
        director.register_node(NodeId(2), "ws://10.0.0.2:8002", cap, 1000);

        // Place 3 heavy Defense of Athena rooms: Node 1 becomes High-CPU (~85% safe CPU) / Low-BW (~22% safe BW)!
        let d1 = director.schedule_workload(athena, 1000).unwrap();
        let d2 = director.schedule_workload(athena, 1010).unwrap();
        assert_eq!(d1.target_node, NodeId(1));
        assert_eq!(d2.target_node, NodeId(1));

        // Now place a Low-CPU / High-BW 20-player Party Brawl (Pudge Wars / Troll & Elves)!
        // Complementary scheduler MUST place it onto Node 1 (harvesting Node 1's stranded 5M bandwidth!)
        // rather than polluting idle Node 2!
        let brawl_dec = director.schedule_workload(brawl, 1020).unwrap();
        assert_eq!(brawl_dec.target_node, NodeId(1));
        assert!(brawl_dec.score.cosine_alignment_bps > 9000);
        assert!(brawl_dec.score.diagonal_convergence_bps > 0);

        // Also add 2 liquid Open-World Gateway slices -> they also pack onto Node 1's remaining BW!
        assert_eq!(director.schedule_workload(gateway, 1030).unwrap().target_node, NodeId(1));
        assert_eq!(director.schedule_workload(gateway, 1040).unwrap().target_node, NodeId(1));

        // Node 2 stayed 100% idle and clean, so it can either host another huge Athena wave OR scale-in!
        let snap1 = director.node_snapshot(NodeId(1)).unwrap();
        let snap2 = director.node_snapshot(NodeId(2)).unwrap();
        assert!(snap1.cpu_utilization_bps() > 6000 && snap1.egress_utilization_bps() > 7500);
        assert_eq!(snap2.active_matches, 0);
        assert_eq!(snap2.active_gateway_slices, 0);
    }

    #[test]
    fn liquid_gateway_displacement_and_zero_drop_draining_work() {
        let cap = NodeCapacity::standard_2c_5m();
        let mut director = ClusterDirector::new(10_000);
        director.register_node(NodeId(1), "ws://10.0.0.1:8002", cap, 1000);

        // Node 1 fills its 5M pipe with 7 liquid Open-World Gateway slices (175 players = 4375/4400 kbps, 196 mCPU).
        let gw = WorkloadDemand::open_world_gateway_slice(25);
        for t in 0..7 {
            let dec = director.schedule_workload(gw, 1000 + t).unwrap();
            assert_eq!(dec.target_node, NodeId(1));
        }

        // Node 2 comes online and hosts 3 heavy *Defense of Athena* rooms (1530/1700 mCPU = 90% CPU, only 960/4400 kbps BW!).
        director.register_node(NodeId(2), "ws://10.0.0.2:8002", cap, 1050);
        let athena = WorkloadDemand::hero_defense_athena(4, 600);
        for t in 0..3 {
            let dec = director.schedule_workload(athena, 1100 + t).unwrap();
            assert_eq!(dec.target_node, NodeId(2));
        }

        // Now a non-migratable *5v5 DotA* match (260 mCPU, 580 kbps) arrives:
        // - Cannot fit directly on Node 1 (BW 4375 + 580 > 4400)!
        // - Cannot fit directly on Node 2 (CPU 1530 + 260 > 1700)!
        // `schedule_workload` automatically displaces 1 liquid gateway slice from Node 1 -> Node 2's idle 5M pipe,
        // admitting *5v5 DotA* onto Node 1 with ZERO rejections!
        let dota = WorkloadDemand::moba_arena(10);
        let dota_dec = director.schedule_workload(dota, 1150).unwrap();
        assert_eq!(dota_dec.target_node, NodeId(1));
        assert_eq!(dota_dec.displaced_gateways.len(), 1);
        assert_eq!(dota_dec.displaced_gateways[0].from_node, NodeId(1));
        assert_eq!(dota_dec.displaced_gateways[0].to_node, NodeId(2));

        // Release DotA match, rebalance remaining gateways, and verify smooth zero-drop Drain on Node 1!
        director.release_lease(dota_dec.lease_id).unwrap();
        let rebalanced = director.plan_gateway_rebalance(2, 1200);
        assert!(!rebalanced.is_empty());
        assert!(rebalanced.iter().all(|m| m.from_node == NodeId(1) && m.to_node == NodeId(2)));

        // Register Node 3 (or after off-peak logoff) and verify smooth zero-drop Drain on Node 1!
        director.register_node(NodeId(3), "ws://10.0.0.3:8002", cap, 1250);
        let drain_moves = director.begin_draining_node(NodeId(1), 1300);
        assert!(!drain_moves.is_empty());
        assert_eq!(
            director.node_snapshot(NodeId(1)).unwrap().lifecycle,
            NodeLifecycle::ReadyToTerminate
        );
        assert!(director.remove_terminated_node(NodeId(1)));
    }
}
