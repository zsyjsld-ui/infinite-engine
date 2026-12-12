//! Crash-recoverable single-writer control plane. Commit assignments before
//! dispatch. Placement and routing resume only after a fresh inventory check.
//! The embedding application fences failed machines and supplies map state.
use super::{ClusterDirector, HostedLease, LeaseId};
use crate::{
    AutoMapThresholds, ChannelId, GameArchetype, MapEntryRoute, MapId, MapScalingMode,
    NodeCapacity, NodeId, NodeLifecycle, WorkloadDemand, WorldMapTopologyController,
};
use infinite_protocol::cluster::{EdgeHeartbeatWire, WorkloadLeaseWire};
use infinite_store::{Change, Journal, JournalError, JournalOptions, RecordKey, Records};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
    time::Duration,
};

mod advice;
pub use advice::{CapacityGap, ChannelAdvice};
use crate::world_topology::ChannelPlan;
mod codec;
mod events;
mod recovery;
pub use recovery::RecoveryPhase;
pub mod writer;
pub use events::MapEdit;
#[cfg(test)]
mod tests;

#[derive(Debug)]
pub enum ControlError {
    Storage(JournalError),
    InvalidHistory,
    InvalidLayout,
    SequenceExhausted,
    InventoryMismatch,
    StaleOwner,
    Unavailable,
    MissingImage,
    InvalidImage,
    InvalidEvent,
    RevisionConflict,
}

impl From<JournalError> for ControlError {
    fn from(e: JournalError) -> Self {
        Self::Storage(e)
    }
}

type Result<T> = std::result::Result<T, ControlError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ChannelKey {
    pub map: MapId,
    pub channel: ChannelId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Authority {
    pub key: ChannelKey,
    pub node: NodeId,
    pub epoch: u64,
}

/// Produced by a trusted local edge or an authenticated management channel.
/// Dedicated map reservations appear in maps, never as extra RPG leases.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inventory {
    pub node: NodeId,
    pub leases: BTreeMap<LeaseId, WorkloadLeaseWire>,
    pub maps: BTreeMap<ChannelKey, u64>,
}

impl Inventory {
    pub fn empty(node: NodeId) -> Self {
        Self {
            node,
            leases: BTreeMap::new(),
            maps: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageStamp {
    pub authority: Authority,
    pub revision: u64,
    pub digest: [u8; 32],
}

#[derive(Debug)]
pub struct MapImage {
    pub stamp: ImageStamp,
    pub bytes: Vec<u8>,
}

impl MapImage {
    pub fn verify(&self) -> bool {
        use sha2::{Digest, Sha256};
        self.stamp.revision > 0
            && !self.bytes.is_empty()
            && <[u8; 32]>::from(Sha256::digest(&self.bytes)) == self.stamp.digest
    }
}

struct Layout {
    recovery: BTreeMap<ChannelKey, RecoveryPhase>,
    director: ClusterDirector,
    topology: WorldMapTopologyController,
}

impl Layout {
    fn ingest_heartbeat_at(
        &mut self,
        report: EdgeHeartbeatWire,
        received_ms: u64,
        pending: &BTreeSet<LeaseId>,
    ) -> bool {
        // A queued report from before reconciliation must not roll back
        // the new registration's local clock or affect its lifecycle.
        self.director
            .nodes
            .get(&NodeId(report.node_id))
            .is_some_and(|node| received_ms >= node.last_heartbeat_ms)
            && self.director.ingest_with_inventory(report, received_ms, |id| !pending.contains(&id))
    }

    fn routable_lease(
        &self,
        id: LeaseId,
        now_ms: u64,
        pending_leases: &BTreeSet<LeaseId>,
    ) -> Option<&HostedLease> {
        if pending_leases.contains(&id) {
            return None;
        }
        let lease = self.director.current_lease(id)?;
        let d = &self.director;
        d.active_at(d.nodes.get(&lease.node_id)?, now_ms)
            .then_some(lease)
    }

    fn route(
        &self,
        map: MapId,
        preferred: Option<ChannelId>,
        now_ms: u64,
        pending_maps: &BTreeSet<ChannelKey>,
        pending_leases: &BTreeSet<LeaseId>,
    ) -> Option<MapEntryRoute> {
        let d = &self.director;
        let channels = &self.topology.maps.get(&map)?.channels;
        // Do not consume the operator's expiry notifications during lookups.
        self.topology.route_confirmed(
            d,
            map,
            preferred,
            |channel| {
                !pending_maps.contains(&ChannelKey { map, channel })
                    && d.nodes
                        .get(&channels[&channel].authority_node)
                        .is_some_and(|n| d.active_at(n, now_ms))
            },
            |id| self.routable_lease(id, now_ms, pending_leases).is_some(),
        )
    }

    fn fork(&self) -> Self {
        Self {
            recovery: self.recovery.clone(),
            director: self.director.clone(),
            topology: self.topology.fork(),
        }
    }

    fn authority(&self, key: ChannelKey) -> Option<Authority> {
        let ch = self
            .topology
            .maps
            .get(&key.map)?
            .channels
            .get(&key.channel)?;
        Some(Authority {
            key,
            node: ch.authority_node,
            epoch: ch.map_epoch,
        })
    }

    fn inventory(&self, node: NodeId) -> Inventory {
        let mut result = Inventory::empty(node);
        if let Some(edge) = self.director.nodes.get(&node) {
            result
                .leases
                .extend(edge.leases.iter().map(|(&id, lease)| (id, lease.to_wire())));
        }
        for (&map, record) in &self.topology.maps {
            for (&channel, ch) in &record.channels {
                if ch.authority_node == node {
                    let key = ChannelKey { map, channel };
                    // Neither a failed shard nor its unconfirmed replacement
                    // is required to bring the rest of this node online.
                    if !self.recovery.contains_key(&key) {
                        result.maps.insert(key, ch.map_epoch);
                    }
                    if let Some(lease) = ch.dedicated_lease {
                        result.leases.remove(&lease);
                    }
                }
            }
        }
        result
    }

    fn quarantine(&mut self, id: NodeId) {
        if let Some(node) = self.director.nodes.get_mut(&id) {
            node.lifecycle = NodeLifecycle::Offline;
        }
    }

    fn ensure_capacity(&self, lease: bool, map: bool) -> Result<()> {
        if self.director.next_epoch == u64::MAX
            || (lease && self.director.next_lease_id == u64::MAX)
            || (map && self.topology.next_map_epoch == u64::MAX)
        {
            return Err(ControlError::SequenceExhausted);
        }
        Ok(())
    }
}

fn checkpoint_due(journal: &Journal) -> bool {
    journal.retained_log_files() >= 256 || journal.retained_log_bytes() >= 8 * 1024 * 1024
}

/// All disk operations are synchronous. Keep this owner on a control worker.
/// Never use a missing or empty directory as an implicit replacement history.
pub struct DurableCluster {
    layout: Layout,
    journal: Journal,
    // Only the last successful append. A full stamp match is required for reuse.
    last_append: Option<MapImage>,
    // Cold start makes every owner offline. These finer-grained gates keep
    // unrelated rooms usable during installations on a running node.
    pending_leases: BTreeSet<LeaseId>,
    pending_maps: BTreeSet<ChannelKey>,
}

impl DurableCluster {
    fn cold(layout: Layout, journal: Journal) -> Self {
        let pending_maps = layout.recovery.keys().copied().collect();
        let pending_leases = layout
            .recovery
            .keys()
            .filter_map(|key| layout.topology.maps[&key.map].channels[&key.channel].dedicated_lease)
            .collect();
        Self {
            layout,
            journal,
            last_append: None,
            pending_leases,
            pending_maps,
        }
    }

    /// Import a consistent initial layout, including existing channels and leases.
    /// Volatile endpoints, timers and heartbeat samples are deliberately discarded.
    pub fn create(
        path: impl AsRef<Path>,
        history: [u8; 16],
        director: ClusterDirector,
        topology: WorldMapTopologyController,
    ) -> Result<Self> {
        let records = codec::encode(&Layout {
            director,
            topology,
            recovery: BTreeMap::new(),
        })?;
        let layout = codec::decode(&records)?;
        let journal =
            Journal::create_with_records(path, history, records, JournalOptions::default())?;
        Ok(Self::cold(layout, journal))
    }

    pub fn open(
        path: impl AsRef<Path>,
        history: [u8; 16],
        stale_timeout: Duration,
    ) -> Result<Self> {
        let journal =
            Journal::open_with_lease_recovery(path, JournalOptions::default(), stale_timeout)?;
        if journal.mark().history != history {
            return Err(ControlError::InvalidHistory);
        }
        let layout = codec::decode(journal.records())?;
        codec::validate_images(&layout, journal.records())?;
        events::validate(&layout, journal.records())?;
        Ok(Self::cold(layout, journal))
    }

    fn ready(&self) -> Result<()> {
        if self.journal.stopped() {
            return Err(JournalError::Stopped.into());
        }
        Ok(())
    }

    fn commit(&mut self, changes: &[Change]) -> Result<()> {
        self.ready()?;
        if changes.is_empty() {
            return Ok(());
        }
        self.checkpoint_if_due()?;
        self.journal.commit(self.journal.mark(), changes)?;
        Ok(())
    }

    fn checkpoint_due(&self) -> bool {
        checkpoint_due(&self.journal)
    }

    fn checkpoint_if_due(&mut self) -> Result<()> {
        if self.checkpoint_due() && !self.journal.background_checkpoint_pending() {
            self.journal.checkpoint()?;
        }
        Ok(())
    }

    fn publish(&mut self, next: Layout) -> Result<()> {
        let records = codec::encode(&next)?;
        let old = self.journal.records();
        let mut changes: Vec<_> = old
            .keys()
            .take_while(|k| k.table < codec::IMAGE)
            .filter(|k| !records.contains_key(k))
            .map(|&key| Change { key, value: None })
            .collect();
        changes.extend(
            records
                .into_iter()
                .filter(|(k, v)| old.get(k) != Some(v))
                .map(|(key, value)| Change {
                    key,
                    value: Some(value),
                }),
        );
        changes.sort_unstable_by_key(|c| c.key);
        self.commit(&changes)?;
        self.layout = next;
        Ok(())
    }

    /// Configure once using advertised Mbps, with the default safety margin.
    pub fn set_shared_egress_mbps(
        &mut self,
        group_id: u32,
        mbps: u32,
        members: &[NodeId],
    ) -> Result<()> {
        let cap = NodeCapacity::default().with_egress_mbps(mbps)
            .ok_or(ControlError::InvalidLayout)?;
        self.set_shared_egress(group_id, cap.safe_egress_ceiling_kbps(), members)
    }

    pub fn egress_shares(&self, group_id: u32) -> Vec<super::EgressShare> {
        self.layout.director.egress_shares(group_id)
    }

    /// Journal a complete group definition before changing admission policy.
    /// Existing work is not evicted when a smaller ceiling is configured.
    pub fn set_shared_egress(
        &mut self,
        group_id: u32,
        safe_kbps: u32,
        members: &[NodeId],
    ) -> Result<()> {
        self.ready()?;
        let mut next = self.layout.fork();
        if !next.director.set_shared_egress(group_id, safe_kbps, members) {
            return Err(ControlError::InvalidLayout);
        }
        self.publish(next)
    }

    /// Remove the shared limit atomically. Individual limits still apply.
    pub fn remove_shared_egress(&mut self, group_id: u32) -> Result<()> {
        self.ready()?;
        let mut next = self.layout.fork();
        if !next.director.remove_shared_egress(group_id) {
            return Err(ControlError::InvalidLayout);
        }
        self.publish(next)
    }

    pub fn shared_egress(&self, node: NodeId) -> Option<super::SharedEgressStatus> {
        self.layout.director.shared_egress(node)
    }

    /// Desired inventory for repair. It is not proof of what an edge actually runs.
    pub fn expected_inventory(&self, node: NodeId) -> Inventory {
        self.layout.inventory(node)
    }

    /// Verify a fresh edge inventory and the exact snapshots it applied before
    /// making it routable. A mismatch also quarantines a previously active edge.
    pub fn reconcile_node(
        &mut self,
        node: NodeId,
        endpoint: impl Into<String>,
        capacity: NodeCapacity,
        live: &Inventory,
        applied: &[ImageStamp],
        now_ms: u64,
    ) -> Result<()> {
        self.ready()?;
        let endpoint = endpoint.into();
        let verify = || -> Result<()> {
            let mut expected = self.expected_inventory(node);
            // Activation may have succeeded just before the reply was lost.
            // Accept either observed state, still requiring exact image proofs.
            // Never let reconciliation itself publish a pending generation.
            for &key in live.maps.keys() {
                if self.layout.recovery.get(&key) == Some(&RecoveryPhase::Activating) {
                    let owner = self.layout.authority(key).ok_or(ControlError::InvalidLayout)?;
                    if owner.node == node {
                        expected.maps.insert(key, owner.epoch);
                    }
                }
            }
            if endpoint.is_empty() || expected != *live {
                return Err(ControlError::InventoryMismatch);
            }
            let mut required = BTreeMap::new();
            for &key in live.maps.keys() {
                let authority = self
                    .layout
                    .authority(key)
                    .ok_or(ControlError::InvalidLayout)?;
                if let Some(stamp) = events::latest(self.journal.records(), authority)? {
                    required.insert(key, stamp);
                }
            }
            for stamp in applied {
                if required.remove(&stamp.authority.key) != Some(*stamp) {
                    return Err(ControlError::InventoryMismatch);
                }
            }
            if !required.is_empty() {
                return Err(ControlError::InventoryMismatch);
            }
            Ok(())
        };
        if let Err(error) = verify() {
            self.layout.quarantine(node);
            return Err(error);
        }
        let d = &mut self.layout.director;
        if let Some(edge) = d
            .nodes
            .get_mut(&node)
            .filter(|n| n.lifecycle == NodeLifecycle::Active && n.ws_endpoint == endpoint)
        {
            edge.capacity = capacity;
            edge.last_heartbeat_ms = now_ms;
        } else {
            d.register_node(node, endpoint, capacity, now_ms);
        }
        self.pending_leases
            .retain(|id| d.lease_index.get(id) != Some(&node));
        self.pending_maps.retain(|k| {
            self.layout.recovery.contains_key(k) || !live.maps.contains_key(k)
        });
        // Dedicated map leases are absent from the general lease inventory.
        // Re-registering a healthy sibling must never open a recovery gate.
        for key in self.layout.recovery.keys() {
            if let Some(id) =
                self.layout.topology.maps[&key.map].channels[&key.channel].dedicated_lease
            {
                self.pending_leases.insert(id);
            }
        }
        Ok(())
    }

    pub fn ingest_heartbeat_at(&mut self, report: EdgeHeartbeatWire, received_ms: u64) -> bool {
        self.ready().is_ok()
            && self.layout.ingest_heartbeat_at(report, received_ms, &self.pending_leases)
    }

    pub fn expire_stale_nodes(&mut self, now_ms: u64) -> Vec<NodeId> {
        self.layout.director.expire_stale_nodes(now_ms)
    }

    pub fn retired_lease_prefix(&self) -> Option<LeaseId> {
        self.ready().ok()?;
        self.layout.director.retired_lease_prefix()
    }

    /// Returns the recorded assignment even while offline, for administration.
    pub fn lease(&self, id: LeaseId) -> Option<&HostedLease> {
        self.ready().ok()?;
        self.layout.director.current_lease(id)
    }

    pub fn routable_lease(&self, id: LeaseId, now_ms: u64) -> Option<&HostedLease> {
        self.ready().ok()?;
        self.layout.routable_lease(id, now_ms, &self.pending_leases)
    }

    pub fn map_lease(&self, key: ChannelKey) -> Option<&HostedLease> {
        let id = self
            .layout
            .topology
            .maps
            .get(&key.map)?
            .channels
            .get(&key.channel)?
            .dedicated_lease?;
        self.lease(id)
    }

    pub fn authority(&self, key: ChannelKey) -> Option<Authority> {
        self.ready().ok()?;
        self.layout.authority(key)
    }

    pub fn route(
        &self,
        map: MapId,
        preferred: Option<ChannelId>,
        now_ms: u64,
    ) -> Option<MapEntryRoute> {
        self.ready().ok()?;
        self.layout.route(
            map,
            preferred,
            now_ms,
            &self.pending_maps,
            &self.pending_leases,
        )
    }

    /// Reserve a single lease without silently displacing live gateways.
    /// Install the returned wire and reconcile the target before issuing tickets.
    pub fn schedule(
        &mut self,
        demand: WorkloadDemand,
        preferred: Option<NodeId>,
        now_ms: u64,
    ) -> Result<HostedLease> {
        self.ready()?;
        self.layout.ensure_capacity(true, false)?;
        let d = &self.layout.director;
        let (target, score) = choose(d, demand, preferred, now_ms, |_| true)?;
        // The hot path writes exactly two rows, independent of resident map count.
        let lease = HostedLease {
            lease_id: LeaseId(d.next_lease_id),
            lease_epoch: d.next_epoch,
            node_id: target,
            demand,
            placed_at_ms: now_ms,
        };
        self.commit(&codec::placement(&self.layout, &lease)?)?;
        let decision =
            self.layout
                .director
                .commit_placement(target, demand, score, vec![], None, now_ms);
        debug_assert_eq!(
            (decision.lease_id, decision.lease_epoch),
            (lease.lease_id, lease.lease_epoch)
        );
        self.pending_leases.insert(lease.lease_id);
        Ok(lease)
    }

    /// Map and relay leases are owned by the topology and cannot be released here.
    pub fn release_if_current(&mut self, id: LeaseId, node: NodeId, epoch: u64) -> Result<()> {
        self.ready()?;
        let current = self.lease(id).ok_or(ControlError::StaleOwner)?;
        if current.node_id != node || current.lease_epoch != epoch {
            return Err(ControlError::StaleOwner);
        }
        if self
            .layout
            .topology
            .maps
            .values()
            .flat_map(|m| m.channels.values())
            .any(|ch| {
                ch.dedicated_lease == Some(id) || ch.vpc_relays.iter().any(|r| r.lease_id == id)
            })
        {
            return Err(ControlError::InvalidLayout);
        }
        self.commit(&[Change {
            key: codec::lease_key(id),
            value: None,
        }])?;
        self.layout.director.release_lease(id);
        self.pending_leases.remove(&id);
        Ok(())
    }

    /// Call only after externally isolating the source. An expiry alone does
    /// not establish that a previous owner has stopped serving traffic.
    pub fn reassign_fenced_gateway(
        &mut self,
        id: LeaseId,
        source: NodeId,
        epoch: u64,
        now_ms: u64,
    ) -> Result<HostedLease> {
        self.ready()?;
        self.layout.ensure_capacity(false, false)?;
        let mut next = self.layout.fork();
        let d = &mut next.director;
        let old = d.current_lease(id).ok_or(ControlError::StaleOwner)?;
        if old.node_id != source
            || old.lease_epoch != epoch
            || !old.demand.migratable
            || old.demand.archetype != GameArchetype::OpenWorldGatewayShard
            || d.nodes[&source].lifecycle != NodeLifecycle::Offline
        {
            return Err(ControlError::StaleOwner);
        }
        let (target, _) = choose_ranked(d, old.demand, None, now_ms, Some(source), |_| 0, |id2| {
            d.gateway_exclusions.get(&id) != Some(&id2)
        })?;
        let new_epoch = d.alloc_epoch();
        d.commit_gateway_move(id, source, target, now_ms, new_epoch)
            .ok_or(ControlError::StaleOwner)?;
        let lease = d.current_lease(id).unwrap().clone();
        for map in next.topology.maps.values_mut() {
            for ch in map.channels.values_mut() {
                for relay in &mut ch.vpc_relays {
                    if relay.lease_id == id {
                        relay.relay_node = target;
                    }
                }
            }
        }
        self.publish(next)?;
        self.pending_leases.insert(lease.lease_id);
        Ok(lease)
    }

    pub fn register_map(
        &mut self,
        map: MapId,
        name: impl Into<String>,
        mode: MapScalingMode,
        home: NodeId,
        monsters: u16,
    ) -> Result<Authority> {
        self.ready()?;
        self.layout.ensure_capacity(false, true)?;
        if self.layout.topology.maps.contains_key(&map) {
            return Err(ControlError::InvalidLayout);
        }
        let mut next = self.layout.fork();
        next.topology.register_map(map, name, mode, home, monsters);
        let owner = next
            .authority(ChannelKey {
                map,
                channel: ChannelId::PRIMARY,
            })
            .unwrap();
        codec::offline(&mut next.director, home);
        self.publish(next)?;
        self.pending_maps.insert(owner.key);
        Ok(owner)
    }

    /// Evaluate a dynamic map after applying fresh observations and heartbeats.
    /// Like open_channel, this commits before dispatch. The caller must install
    /// the returned authority and reconcile inventory before it can be routed.
    pub fn open_channel_if_needed(&mut self, map: MapId, now_ms: u64) -> Result<Option<Authority>> {
        let Some(ChannelPlan::Open { preferred, .. }) = self.checked_plan(map, now_ms)? else {
            return Ok(None);
        };
        self.open_channel(map, preferred, now_ms).map(Some)
    }

    fn checked_plan(&self, map: MapId, now_ms: u64) -> Result<Option<ChannelPlan>> {
        self.ready()?;
        let record = self.layout.topology.maps.get(&map).ok_or(ControlError::InvalidLayout)?;
        let director = &self.layout.director;
        for ch in record.channels.values() {
            let key = ChannelKey { map, channel: ch.channel_id };
            if self.pending_maps.contains(&key)
                || !director.nodes.get(&ch.authority_node).is_some_and(|n| director.active_at(n, now_ms))
            {
                return Ok(None);
            }
        }
        Ok(self.layout.topology.plan_channel_open(director, map, now_ms))
    }

    /// Add a parallel channel without displacing existing gateways. An
    /// unconfirmed channel is skipped when routing players to other channels.
    pub fn open_channel(
        &mut self,
        map: MapId,
        preferred: Option<NodeId>,
        now_ms: u64,
    ) -> Result<Authority> {
        self.ready()?;
        self.layout.ensure_capacity(true, true)?;
        let mut next = self.layout.fork();
        let record = next
            .topology
            .maps
            .get(&map)
            .ok_or(ControlError::InvalidLayout)?;
        let MapScalingMode::DynamicChannelSplit {
            soft_players_per_channel,
            ..
        } = record.scaling_mode
        else {
            return Err(ControlError::InvalidLayout);
        };
        let players = soft_players_per_channel / 2;
        let monsters = record.channels[&ChannelId::PRIMARY].active_monsters;
        let demand = WorkloadDemand::dedicated_open_world_map(players, monsters, players);
        let (target, _) = choose(&next.director, demand, preferred, now_ms, |_| true)?;
        let key = ChannelKey {
            map,
            channel: ChannelId(record.next_channel_num),
        };
        next.topology
            .manual_open_channel(&mut next.director, map, Some(target), now_ms)
            .map_err(|_| ControlError::Unavailable)?;
        let authority = next.authority(key).ok_or(ControlError::InvalidLayout)?;
        let lease = next.topology.maps[&map].channels[&key.channel]
            .dedicated_lease
            .ok_or(ControlError::InvalidLayout)?;
        self.publish(next)?;
        self.pending_leases.insert(lease);
        self.pending_maps.insert(key);
        Ok(authority)
    }

    fn verify_live_owner(&self, owner: Authority, now_ms: u64) -> Result<()> {
        self.ready()?;
        let d = &self.layout.director;
        if self.pending_maps.contains(&owner.key)
            || self.authority(owner.key) != Some(owner)
            || !d
                .nodes
                .get(&owner.node)
                .is_some_and(|n| d.active_at(n, now_ms))
        {
            return Err(ControlError::StaleOwner);
        }
        Ok(())
    }

    /// Apply a fresh per-channel sample without a synchronous disk write.
    /// Samples affect channel selection and reservation estimates, never ownership.
    pub fn observe_map(
        &mut self,
        owner: Authority,
        sample: crate::MapChannelObservation,
        now_ms: u64,
    ) -> Result<()> {
        self.verify_live_owner(owner, now_ms)?;
        if owner.key.map != sample.map_id || owner.key.channel != sample.channel_id {
            return Err(ControlError::StaleOwner);
        }
        self.layout
            .topology
            .apply_observations(&mut self.layout.director, &[sample], now_ms);
        Ok(())
    }

    /// Save a complete application image. A repeat is accepted only if the
    /// revision and bytes match. A superseded owner cannot overwrite it.
    pub fn save_map_image(
        &mut self,
        owner: Authority,
        revision: u64,
        bytes: &[u8],
        now_ms: u64,
    ) -> Result<ImageStamp> {
        self.verify_live_owner(owner, now_ms)?;
        self.save_checked(owner, None, revision, bytes)
    }

    pub fn map_image(&self, key: ChannelKey) -> Result<MapImage> {
        self.ready()?;
        let owner = self.authority(key).ok_or(ControlError::StaleOwner)?;
        events::read(self.journal.records(), owner)
    }

    /// The caller must fence the old machine first. Reserve a fresh map epoch
    /// and target before returning any instruction to install the image.
    /// Until the new node proves restoration, no route targets the new owner.
    pub fn reassign_fenced_map(
        &mut self,
        old: Authority,
        preferred: Option<NodeId>,
        now_ms: u64,
    ) -> Result<MapImage> {
        self.reassign_matching(old, preferred, now_ms, |_, _| true)
    }

    fn reassign_matching(
        &mut self,
        old: Authority,
        preferred: Option<NodeId>,
        now_ms: u64,
        eligible: impl Fn(NodeId, &str) -> bool,
    ) -> Result<MapImage> {
        self.ready()?;
        self.layout.ensure_capacity(true, true)?;
        let isolated = self.layout.recovery.get(&old.key) == Some(&RecoveryPhase::Isolated);
        if self.authority(old.key) != Some(old)
            || (!isolated
                && !self
                    .layout
                    .director
                    .nodes
                    .get(&old.node)
                    .is_some_and(|n| n.lifecycle == NodeLifecycle::Offline))
        {
            return Err(ControlError::StaleOwner);
        }
        let mut image = self.map_image(old.key)?;
        let mut next = self.layout.fork();
        let ch = &next.topology.maps[&old.key.map].channels[&old.key.channel];
        let d = &mut next.director;
        let previous_lease = ch.dedicated_lease;
        let demand = if let Some(id) = previous_lease {
            d.release_lease(id)
                .ok_or(ControlError::InvalidLayout)?
                .demand
        } else {
            let direct = match next.topology.maps[&old.key.map].scaling_mode {
                MapScalingMode::SingleWorldFanout {
                    max_direct_public_players,
                    ..
                } => max_direct_public_players,
                MapScalingMode::DynamicChannelSplit {
                    hard_players_per_channel,
                    ..
                } => hard_players_per_channel,
            };
            let mut demand = WorkloadDemand::dedicated_open_world_map(
                ch.active_players.max(16),
                ch.active_monsters,
                ch.active_players.max(16).min(direct),
            );
            demand.cpu_millicores = demand.cpu_millicores.max(ch.measured_cpu_mcpu);
            demand
        };
        let peak = |snapshot: &crate::NodeSnapshot| {
            if isolated {
                let local = recovery::post_recovery_peak(snapshot, demand);
                let shared = d.shared_egress(snapshot.node_id)
                    .map_or(0, |link| link.peak_after(demand.egress_kbps));
                local.max(shared)
            } else {
                0
            }
        };
        let (target, score) = choose_ranked(d, demand, preferred, now_ms, None, peak, |node| {
            node != old.node
                && eligible(node, &d.nodes[&node].ws_endpoint)
                && !ch.vpc_relays.iter().any(|r| {
                    d.current_lease(r.lease_id)
                        .is_some_and(|l| l.node_id == node)
                })
        })?;
        let lease = d.commit_placement(target, demand, score, vec![], None, now_ms);
        let epoch = next.topology.alloc_epoch();
        let ch = next
            .topology
            .maps
            .get_mut(&old.key.map)
            .unwrap()
            .channels
            .get_mut(&old.key.channel)
            .unwrap();
        ch.authority_node = target;
        ch.is_dedicated = true;
        ch.dedicated_lease = Some(lease.lease_id);
        ch.map_epoch = epoch;
        ch.empty_since_ms = None;
        ch.quiet_since_ms = None;
        for relay in &ch.vpc_relays {
            d.gateway_exclusions.insert(relay.lease_id, target);
        }
        image.stamp.authority = Authority {
            key: old.key,
            node: target,
            epoch,
        };
        if let Some(phase) = next.recovery.get_mut(&old.key) {
            *phase = RecoveryPhase::Restoring;
        }
        self.publish(next)?;
        if let Some(id) = previous_lease {
            self.pending_leases.remove(&id);
        }
        self.pending_maps.insert(old.key);
        self.pending_leases.insert(lease.lease_id);
        Ok(image)
    }
}

fn choose(
    d: &ClusterDirector,
    demand: WorkloadDemand,
    preferred: Option<NodeId>,
    now_ms: u64,
    allow: impl Fn(NodeId) -> bool,
) -> Result<(NodeId, super::ComplementaryScore)> {
    choose_ranked(d, demand, preferred, now_ms, None, |_| 0, allow)
}

fn choose_ranked(
    d: &ClusterDirector,
    demand: WorkloadDemand,
    preferred: Option<NodeId>,
    now_ms: u64,
    moving_from: Option<NodeId>,
    pressure: impl Fn(&crate::NodeSnapshot) -> u64,
    allow: impl Fn(NodeId) -> bool,
) -> Result<(NodeId, super::ComplementaryScore)> {
    let budget = moving_from.map(|source| d.move_budget(source));
    d.nodes
        .values()
        .filter(|n| d.active_at(n, now_ms) && allow(n.node_id))
        .filter(|n| match &budget {
            Some(plan) => plan.fits(n.node_id, demand.egress_kbps, true),
            None => d.link_fits(n.node_id, demand.egress_kbps),
        })
        .filter_map(|n| {
            let snapshot = n.snapshot();
            let score = ClusterDirector::score_candidate(&snapshot, &demand)?;
            Some((n.node_id, score, pressure(&snapshot)))
        })
        .max_by_key(|(id, s, peak)| {
            (
                Some(*id) == preferred,
                std::cmp::Reverse(*peak),
                s.total_score,
                std::cmp::Reverse(*id),
            )
        })
        .map(|(node, score, _)| (node, score))
        .ok_or(ControlError::Unavailable)
}
