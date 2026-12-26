//! Hybrid edge sub-server runtime coordinator (`HybridEdgeNode`):
//! - Co-hosts stateful War3 RPG match rooms (e.g. *Defense of Athena*, *Element TD*, *DotA*)
//!   alongside liquid, live-migratable Open-World MMORPG gateway connections on a single `2C + 5M` CVM;
//! - Measures real-time `(CPU, Egress, Ingress)` via `SlidingBandwidthMeter` and emits `NC01`
//!   `EdgeHeartbeatWire` frames to `ClusterDirector`;
//! - Executes `ClusterPlacementTicket` admission, silent `GatewayRedirectWire` client migrations,
//!   and smooth `Active -> Draining -> ReadyToTerminate` scale-in transitions.

use std::collections::BTreeMap;

use infinite_cluster::{
    ChannelId, ClusterPlacementTicket, FederationAuthError, FederationPeerRegistry, GameArchetype,
    LeaseId, MapEntryRoute, MapId, MatchSettlementReceipt, NodeCapacity, NodeId, NodeLifecycle,
    NormalizedGuestStats, PlayerSettlementReward, SlidingBandwidthMeter, StatClampEnvelope,
    TicketVerifyError, WorkloadDemand,
};
use infinite_protocol::cluster::{
    ClientRedirectResumeWire, DrainDirectiveWire, EdgeHeartbeatWire, GatewayRedirectWire,
    MapCutoverRedirectWire, WorkloadLeaseWire,
};
use infinite_protocol::federation::{
    CrossRealmMode, FederatedAttestationWire, FederatedPlayerId, RealmPassportWire,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FederatedGuestSlot {
    pub player: FederatedPlayerId,
    pub outbound_grant_id: u64,
    pub mode: CrossRealmMode,
    pub display_tag: String,
    pub sanitized_stats: NormalizedGuestStats,
}

use crate::world_worker_pool::ShardAccount;

#[derive(Clone, Debug)]
enum MatchSeat {
    Local(u64),
    Guest(FederatedGuestSlot),
}

impl MatchSeat {
    fn identity(&self) -> ShardAccount {
        match self {
            Self::Local(id) => ShardAccount::Local(*id),
            Self::Guest(guest) => ShardAccount::Guest(guest.player),
        }
    }
}

#[derive(Debug)]
pub(crate) struct SeatClaim {
    lease: LeaseId,
    epoch: u64,
    seat: MatchSeat,
}

#[derive(Clone, Debug)]
pub struct ActiveMatchSlot {
    pub lease_id: LeaseId,
    pub lease_epoch: u64,
    pub demand: WorkloadDemand,
    pub started_ms: u64,
    pub connected_accounts: Vec<u64>,
    pub federated_guests: Vec<FederatedGuestSlot>,
}

struct HostedMatch {
    active: ActiveMatchSlot,
    pending: BTreeMap<ShardAccount, usize>,
}

impl HostedMatch {
    fn reserve(&mut self, seat: MatchSeat) -> Result<SeatClaim, EdgeAdmissionError> {
        let identity = seat.identity();
        if let Some(attempts) = self.pending.get_mut(&identity) {
            *attempts += 1;
        } else {
            let occupied = self.active.connected_accounts.len() + self.active.federated_guests.len() + self.pending.len();
            if occupied >= self.active.demand.expected_players as usize { return Err(EdgeAdmissionError::RoomFull); }
            self.pending.insert(identity, 1);
        }
        Ok(SeatClaim { lease: self.active.lease_id, epoch: self.active.lease_epoch, seat })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FrozenSettlement {
    pub(crate) epoch: u64,
    pub(crate) receipts: Vec<(FederatedAttestationWire, bool)>,
}

struct PendingGatewayMigration {
    deadline_ms: u64,
    sessions: std::collections::BTreeSet<u64>,
    demand: WorkloadDemand,
}

/// Distinguish gateway session handles from game accounts when releasing an admission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EdgeAdmission {
    Gateway(u64),
    Player(u64),
}

impl EdgeAdmission {
    fn id(self) -> u64 {
        match self {
            Self::Gateway(id) | Self::Player(id) => id,
        }
    }
}

#[derive(Clone, Debug)]
pub struct GatewaySessionSlot {
    pub guest_stats: Option<NormalizedGuestStats>,
    pub home_realm: Option<u32>,
    pub session_id: u64,
    pub account_id: u64,
    pub lease_id: LeaseId,
    pub lease_epoch: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientRedirectDirective {
    pub session_id: u64,
    pub account_id: u64,
    pub wire: GatewayRedirectWire,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeAdmissionError {
    NodeNotAcceptingNewWorkloads,
    Ticket(TicketVerifyError),
    Federation(FederationAuthError),
    UnknownLease,
    EpochMismatch,
    RoomFull,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostedWorldMapShard {
    pub map_id: MapId,
    pub channel_id: ChannelId,
    pub map_epoch: u64,
    pub demand: WorkloadDemand,
}

/// One room slot is reserved before play and held through durable acknowledgement.
/// The bound counts rooms, not the number of players or reward bytes in each room.
pub const DEFAULT_SETTLEMENT_ROOM_LIMIT: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettlementBacklog {
    pub active_rooms: usize,
    pub pending_local: usize,
    pub pending_federated: usize,
    pub room_limit: usize,
}

impl SettlementBacklog {
    pub fn at_capacity(&self) -> bool {
        self.active_rooms + self.pending_local + self.pending_federated >= self.room_limit
    }
}

/// Dual-role edge sub-server controller maximizing CPU + 5M bandwidth value on a single CVM.
pub struct HybridEdgeNode {
    node_id: NodeId,
    capacity: NodeCapacity,
    cluster_secret: [u8; 32],
    lifecycle: NodeLifecycle,
    drain_epoch: u64,
    meter: SlidingBandwidthMeter,
    matches: BTreeMap<LeaseId, HostedMatch>,
    settlement_room_limit: usize,
    local_receipts: BTreeMap<(LeaseId, u64), MatchSettlementReceipt>,
    pub(crate) settlements: BTreeMap<LeaseId, FrozenSettlement>,
    pub(crate) retired_matches: BTreeMap<LeaseId, u64>,
    pub(crate) retired_through: Option<LeaseId>,
    lease_versions:BTreeMap<LeaseId,(WorkloadLeaseWire,Option<String>)>,
    world_map_shards: BTreeMap<(MapId, ChannelId), HostedWorldMapShard>,
    retired_map_epochs: BTreeMap<(MapId, ChannelId), u64>,
    gateway_leases: BTreeMap<LeaseId, (u64, WorkloadDemand)>,
    gateway_sessions: BTreeMap<u64, GatewaySessionSlot>,
    migrating: BTreeMap<LeaseId, PendingGatewayMigration>,
    next_session_id: u64,
    base_memory_mib: u32,
}

impl HybridEdgeNode {
    pub fn new(
        node_id: NodeId,
        capacity: NodeCapacity,
        cluster_secret: [u8; 32],
        base_memory_mib: u32,
    ) -> Self {
        Self {
            node_id,
            capacity,
            cluster_secret,
            lifecycle: NodeLifecycle::Active,
            drain_epoch: 0,
            meter: SlidingBandwidthMeter::new(),
            matches: BTreeMap::new(),
            settlements: BTreeMap::new(),
            retired_matches: BTreeMap::new(),
            retired_through: None,
            settlement_room_limit: DEFAULT_SETTLEMENT_ROOM_LIMIT,
            local_receipts: BTreeMap::new(),
            lease_versions:BTreeMap::new(),
            world_map_shards: BTreeMap::new(),
            retired_map_epochs: BTreeMap::new(),
            gateway_leases: BTreeMap::new(),
            gateway_sessions: BTreeMap::new(),
            migrating:BTreeMap::new(),
            next_session_id: 1,
            base_memory_mib,
        }
    }

    pub fn node_id(&self) -> NodeId {
        self.node_id
    }

    pub fn capacity(&self) -> NodeCapacity {
        self.capacity
    }

    pub fn lifecycle(&self) -> NodeLifecycle {
        self.lifecycle
    }

    pub fn world_map_shard(
        &self,
        map_id: MapId,
        channel_id: ChannelId,
    ) -> Option<&HostedWorldMapShard> {
        self.world_map_shards.get(&(map_id, channel_id))
    }

    /// Lowering the limit never evicts a running match or an unacknowledged receipt.
    pub fn set_settlement_room_limit(&mut self, limit: std::num::NonZeroUsize) {
        self.settlement_room_limit = limit.get();
    }

    pub fn settlement_backlog(&self) -> SettlementBacklog {
        SettlementBacklog {
            active_rooms: self.matches.len(),
            pending_local: self.local_receipts.len(),
            pending_federated: self.settlements.len(),
            room_limit: self.settlement_room_limit,
        }
    }

    /// Report only installed work. Retired generations and pending receipts
    /// cannot make an empty edge look like a live room host.
    pub fn control_inventory(&self) -> Option<infinite_cluster::durable::Inventory> {
        use infinite_cluster::durable::{ChannelKey, Inventory};
        if self.lifecycle != NodeLifecycle::Active { return None; }
        let mut live = Inventory::empty(self.node_id);
        for id in self.matches.keys().chain(self.gateway_leases.keys()) {
            let (wire, _) = self.lease_versions.get(id)?;
            live.leases.insert(*id, *wire);
        }
        for (&(map, channel), shard) in &self.world_map_shards {
            live.maps.insert(ChannelKey { map, channel }, shard.map_epoch);
        }
        Some(live)
    }

    pub fn active_match_count(&self) -> usize {
        self.matches.len()
    }

    /// Release the exact gateway session after its transport closes.
    pub fn close_gateway_session(&mut self, id: u64) {
        if let Some(slot) = self.gateway_sessions.remove(&id) {
            if let Some(migration) = self.migrating.get_mut(&slot.lease_id) {
                migration.sessions.remove(&id);
            }
        }
        self.refresh_drain_completion();
    }

    pub(crate) fn gateway_session_ids(&self, lease: LeaseId) -> Vec<u64> {
        self.gateway_sessions.iter().filter(|(_, slot)| slot.lease_id == lease)
            .map(|(&id, _)| id).collect()
    }

    pub fn active_gateway_session_count(&self) -> usize {
        self.gateway_sessions.len()
    }

    /// Accept a `WorkloadLeaseWire` pushed from `ClusterDirector` before players connect.
    pub fn install_workload_lease(&mut self, wire: WorkloadLeaseWire, now_ms: u64) -> bool {
        match self.lease_is_replay(wire,None) {
            Ok(true)=>true,
            Ok(false)=>{self.install_prepared_lease(wire,None,now_ms);true}
            Err(_)=>false,
        }
    }

    pub(crate) fn lease_is_replay(&self, wire: WorkloadLeaseWire, pack: Option<&str>) -> Result<bool, String> {
        let id = LeaseId(wire.lease_id);
        if wire.target_node_id != self.node_id.0 || self.settlements.contains_key(&id) || self.migrating.contains_key(&id) {
            return Err("lease unavailable".into());
        }
        if self.retired_through.is_some_and(|last| id <= last)
            || self.retired_matches.get(&id).is_some_and(|epoch| wire.migratable || wire.lease_epoch <= *epoch)
        {
            return Err("retired lease".into());
        }
        if let Some((old, old_pack)) = self.lease_versions.get(&id) {
            if wire.lease_epoch < old.lease_epoch || wire.migratable != old.migratable {
                return Err("stale or conflicting lease".into());
            }
            if wire.lease_epoch == old.lease_epoch {
                let installed = self.matches.contains_key(&id) || self.gateway_leases.contains_key(&id);
                if installed && wire == *old && pack == old_pack.as_deref() {
                    return Ok(true);
                }
                return Err("retired or conflicting lease".into());
            }
        }
        if self.lifecycle != NodeLifecycle::Active {
            return Err("node is draining".into());
        }
        // A later lease must not discard guests before their original
        // grants reach the settlement outbox. Exact replays returned above.
        if self.matches.get(&id).is_some_and(|room| {
            !room.active.federated_guests.is_empty()
                || room.pending.keys().any(|key| matches!(key, ShardAccount::Guest(_)))
        }) {
            return Err("unsettled guest room".into());
        }
        if !wire.migratable && !self.matches.contains_key(&id) && self.settlement_backlog().at_capacity() {
            return Err("settlement room limit reached".into());
        }
        Ok(false)
    }

    pub(crate) fn install_prepared_lease(&mut self, wire: WorkloadLeaseWire, pack: Option<&str>, now_ms: u64) {
        self.retired_matches.remove(&LeaseId(wire.lease_id));
        self.lease_versions.insert(LeaseId(wire.lease_id), (wire, pack.map(str::to_owned)));
        let demand = WorkloadDemand {
            archetype: GameArchetype::from_code(wire.archetype_code),
            expected_players: wire.expected_players,
            cpu_millicores: wire.cpu_millicores,
            egress_kbps: wire.egress_kbps,
            ingress_kbps: 0,
            memory_mib: wire.memory_mib,
            migratable: wire.migratable,
        };
        let lease_id = LeaseId(wire.lease_id);
        if wire.migratable {
            if self.gateway_leases.contains_key(&lease_id) {
                self.gateway_sessions.retain(|_, slot| slot.lease_id != lease_id);
            }
            self.gateway_leases
                .insert(lease_id, (wire.lease_epoch, demand));
        } else {
            self.matches.insert(
                lease_id,
                HostedMatch {
                    active: ActiveMatchSlot {
                        lease_id,
                        lease_epoch: wire.lease_epoch,
                        demand,
                        started_ms: now_ms,
                        connected_accounts: Vec::with_capacity(wire.expected_players as usize),
                        federated_guests: Vec::new(),
                    },
                    pending: BTreeMap::new(),
                },
            );
        }
    }

    /// Statelessly verify a player's `ClusterPlacementTicket` and attach them to either a local
    /// RPG match room or a liquid Open-World MMORPG gateway tunnel!
    pub fn admit_player_ticket(
        &mut self,
        ticket: &ClusterPlacementTicket,
        now_ms: u64,
    ) -> Result<u64, EdgeAdmissionError> {
        Ok(self.admit_player_ticket_scoped(ticket, now_ms)?.id())
    }

    pub fn admit_player_ticket_scoped(
        &mut self,
        ticket: &ClusterPlacementTicket,
        now_ms: u64,
    ) -> Result<EdgeAdmission, EdgeAdmissionError> {
        let (admission, claim) = self.prepare_player_ticket(ticket, now_ms)?;
        if let Some(claim) = claim { self.finish_seat(claim, true); }
        Ok(admission)
    }

    pub(crate) fn prepare_player_ticket(&mut self, ticket: &ClusterPlacementTicket, now_ms: u64)
        -> Result<(EdgeAdmission, Option<SeatClaim>), EdgeAdmissionError> {
        ticket
            .verify(&self.cluster_secret, self.node_id, now_ms)
            .map_err(EdgeAdmissionError::Ticket)?;

        let lease_id = LeaseId(ticket.lease_id);
        if let Some(&(epoch, _)) = self.gateway_leases.get(&lease_id) {
            if self.lifecycle != NodeLifecycle::Active {
                return Err(EdgeAdmissionError::NodeNotAcceptingNewWorkloads);
            }
            if epoch != ticket.lease_epoch {
                return Err(EdgeAdmissionError::EpochMismatch);
            }
            let sid = self.next_session_id;
            self.next_session_id += 1;
            self.gateway_sessions.insert(
                sid,
                GatewaySessionSlot {
                    session_id: sid,
                    account_id: ticket.account_id,
                    home_realm: None,
                    guest_stats: None,
                    lease_id,
                    lease_epoch: epoch,
                },
            );
            return Ok((EdgeAdmission::Gateway(sid), None));
        }

        if let Some(room) = self.matches.get_mut(&lease_id) {
            if room.active.lease_epoch != ticket.lease_epoch {
                return Err(EdgeAdmissionError::EpochMismatch);
            }
            if room.active.demand.archetype.to_code() != ticket.archetype.to_code() {
                return Err(EdgeAdmissionError::UnknownLease);
            }
            let account = ticket.account_id;
            let claim = if room.active.connected_accounts.contains(&account) { None } else {
                Some(room.reserve(MatchSeat::Local(account))?)
            };
            return Ok((EdgeAdmission::Player(account), claim));
        }

        Err(EdgeAdmissionError::UnknownLease)
    }

    /// Verify a cross-operator `NF01` `RealmPassportWire` against `peer_registry`, clamp/normalize
    /// the guest's stats via `clamp_envelope` (`FairTemplate` for War3 RPGs or `NormalizedBracket`
    /// for Cross-Server Mega Events), and admit the player into the local match room!
    pub fn admit_federated_passport(
        &mut self,
        peer_registry: &FederationPeerRegistry,
        clamp_envelope: &StatClampEnvelope,
        passport: &RealmPassportWire,
        now_ms: u64,
    ) -> Result<NormalizedGuestStats, EdgeAdmissionError> {
        let (stats, claim) = self.prepare_federated_passport(peer_registry, clamp_envelope, passport, now_ms)?;
        if let Some(claim) = claim { self.finish_seat(claim, true); }
        Ok(stats)
    }

    pub(crate) fn prepare_federated_passport(&mut self, peer_registry: &FederationPeerRegistry,
        clamp_envelope: &StatClampEnvelope, passport: &RealmPassportWire, now_ms: u64)
        -> Result<(NormalizedGuestStats, Option<SeatClaim>), EdgeAdmissionError> {
        peer_registry
            .verify_inbound_passport(passport, now_ms)
            .map_err(EdgeAdmissionError::Federation)?;

        let lease_id = LeaseId(passport.target_lease_id);
        let room = self
            .matches
            .get_mut(&lease_id)
            .ok_or(EdgeAdmissionError::UnknownLease)?;

        // The host signs the room archetype; the home ledger verifies it
        // against the original grant. Reject a mismatch before attachment.
        if room.active.demand.archetype.to_code() != passport.archetype_code {
            return Err(EdgeAdmissionError::UnknownLease);
        }
        let stats = clamp_envelope.sanitize(passport.mode, passport.character);
        if let Some(existing) = room.active
            .federated_guests
            .iter()
            .find(|g| g.player == passport.player)
        {
            if existing.outbound_grant_id != passport.outbound_grant_id || existing.mode != passport.mode {
                return Err(EdgeAdmissionError::UnknownLease);
            }
            return Ok((existing.sanitized_stats, None));
        }
        let claim = room.reserve(MatchSeat::Guest(FederatedGuestSlot {
            player: passport.player,
            outbound_grant_id: passport.outbound_grant_id,
            mode: passport.mode,
            display_tag: passport.display_tag.clone(),
            sanitized_stats: stats,
        }))?;
        Ok((stats, Some(claim)))
    }

    pub(crate) fn finish_seat(&mut self, claim: SeatClaim, accepted: bool) -> bool {
        let Some(room) = self.matches.get_mut(&claim.lease).filter(|r| r.active.lease_epoch == claim.epoch) else { return false; };
        let identity = claim.seat.identity();
        if accepted && !room.pending.contains_key(&identity) {
            // Another welcome won the race. Repeated confirmation is safe
            // only for the same participant and the same reward grant.
            return match claim.seat {
                MatchSeat::Local(id) => room.active.connected_accounts.contains(&id),
                MatchSeat::Guest(guest) => room.active.federated_guests.iter().any(|g| {
                    g.player == guest.player && g.outbound_grant_id == guest.outbound_grant_id
                        && g.mode == guest.mode
                }),
            };
        }
        if let Some(attempts) = room.pending.get_mut(&identity) {
            if !accepted && *attempts > 1 {
                *attempts -= 1;
            } else {
                room.pending.remove(&identity);
                if accepted {
                    match claim.seat {
                        MatchSeat::Local(id) => room.active.connected_accounts.push(id),
                        MatchSeat::Guest(guest) => room.active.federated_guests.push(guest),
                    }
                }
            }
        }
        true
    }

    /// Complete a cross-operator RPG match or Mega Event room, signing an objective `NF01`
    /// `FederatedAttestationWire` for each participant so their respective Home Server Owners
    /// can safely credit rewards under their own sovereign economy!
    pub fn complete_federated_match_attestations(
        &mut self,
        peer_registry: &FederationPeerRegistry,
        lease_id: LeaseId,
        expected_epoch: u64,
        first_attestation_id: u64,
        now_ms: u64,
        mut score_fn: impl FnMut(FederatedPlayerId) -> (u16, u16, u32, i16),
    ) -> Option<Vec<FederatedAttestationWire>> {
        if !self.settlements.contains_key(&lease_id) {
            let count = self.federated_settlement_size(lease_id, expected_epoch)?;
            first_attestation_id.checked_add(count as u64)?;
            let room = self.matches.remove(&lease_id)?.active;
            let epoch=room.lease_epoch;
            let duration_ms = now_ms.saturating_sub(room.started_ms).min(u64::from(u32::MAX)) as u32;
            let mut out = Vec::with_capacity(room.federated_guests.len());
            let mut next_id = first_attestation_id;

            for guest in room.federated_guests {
                let (placement_rank, cleared, raw_honor, mmr_delta) = score_fn(guest.player);
                let att = FederatedAttestationWire {
                    attestation_id: next_id,
                    outbound_grant_id: guest.outbound_grant_id,
                    host_realm: peer_registry.local_realm(),
                    player: guest.player,
                    target_lease_id: room.lease_id.0,
                    archetype_code: room.demand.archetype.to_code(),
                    mode: guest.mode,
                    placement_rank,
                    waves_or_objectives_cleared: cleared,
                    raw_honor_points: raw_honor,
                    mmr_delta,
                    duration_ms,
                    completed_ms: now_ms,
                    host_to_home_mac: [0u8; 32],
                };
                next_id = next_id.saturating_add(1);
                out.push((att,false));
            }
            self.retire_match(lease_id, epoch);
            self.settlements.insert(lease_id, FrozenSettlement { epoch, receipts: out });
        }
        let settlement = self.settlements.get_mut(&lease_id)?;
        if settlement.epoch != expected_epoch { return None; }
        for (attestation, signed) in &mut settlement.receipts {
            if !*signed {
                *signed = peer_registry.sign_outbound_attestation(attestation).is_ok();
            }
        }
        if settlement.receipts.iter().any(|(_, signed)| !signed) {
            return None;
        }
        Some(settlement.receipts.iter().map(|(attestation, _)| attestation.clone()).collect())
    }

    // Called before allocating attestation IDs or taking a snapshot. A seat
    // remains provisional until the welcome succeeds or its guard drops.
    pub(crate) fn federated_settlement_size(&self, id: LeaseId, epoch: u64) -> Option<usize> {
        let room = self.matches.get(&id)?;
        if room.active.lease_epoch != epoch || !room.pending.is_empty() { return None; }
        let guests = room.active.federated_guests.len();
        if guests == 0 && !room.active.connected_accounts.is_empty() { return None; }
        Some(guests)
    }

    pub(crate) fn has_settlement(&self, id: LeaseId, epoch: u64) -> bool {
        self.settlements.get(&id).is_some_and(|s| s.epoch == epoch)
    }

    /// The caller acknowledges durable delivery before releasing the replayable receipts.
    pub fn acknowledge_federated_settlement(&mut self,id:LeaseId,epoch:u64)->bool{
        if self.settlements.get(&id).is_some_and(|s|s.epoch==epoch && s.receipts.iter().all(|(_,signed)|*signed)){
            self.settlements.remove(&id);
            self.refresh_drain_completion();
            true
        }else{false}
    }

    /// Record real socket traffic and simulation tick CPU duration on this sub-server.
    pub fn record_step_metrics(
        &mut self,
        now_ms: u64,
        cpu_busy_us: u64,
        egress_bytes: usize,
        ingress_bytes: usize,
    ) {
        self.meter.record_tick_cpu(now_ms, cpu_busy_us);
        self.meter.record_traffic(now_ms, egress_bytes, ingress_bytes);
    }

    /// Migrate a liquid gateway slice (`lease_id`) to a complementary destination sub-server,
    /// issuing signed `GatewayRedirectWire` frames to every client on that slice.
    pub fn migrate_out_gateway_lease(
        &mut self,
        lease_id: LeaseId,
        target_node: NodeId,
        new_lease_epoch: u64,
        target_ws_endpoint: &str,
        grace_deadline_ms: u32,
        now_ms: u64,
    ) -> Vec<ClientRedirectDirective> {
        if target_ws_endpoint.is_empty() || target_ws_endpoint.len() > infinite_protocol::cluster::MAX_REDIRECT_ENDPOINT_BYTES {
            return Vec::new();
        }
        if !self.gateway_leases.get(&lease_id).is_some_and(|(epoch, _)| new_lease_epoch > *epoch) {
            return Vec::new();
        }
        let Ok(unix_now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else { return Vec::new() };
        let expires_ms = (unix_now.as_millis() as u64).saturating_add(u64::from(grace_deadline_ms));
        let (_, demand) = self.gateway_leases.remove(&lease_id).expect("validated gateway lease");
        self.lease_versions.get_mut(&lease_id).expect("installed lease").0.lease_epoch = new_lease_epoch;
        let session_ids = self.gateway_session_ids(lease_id);
        self.migrating.insert(lease_id, PendingGatewayMigration {
            deadline_ms: now_ms.saturating_add(u64::from(grace_deadline_ms)),
            sessions: session_ids.iter().copied().collect(),
            demand,
        });
        let mut directives = Vec::with_capacity(session_ids.len());
        for sid in session_ids {
            if let Some(slot) = self.gateway_sessions.get(&sid) {
                let mac = ClusterPlacementTicket::sign_profiled_redirect(
                    &self.cluster_secret, slot.home_realm, slot.guest_stats,
                    false,
                    0,
                    slot.account_id,
                    lease_id.0,
                    new_lease_epoch,
                    target_node.0,
                    target_node.0,
                    grace_deadline_ms,
                    expires_ms,
                );
                directives.push(ClientRedirectDirective {
                    session_id: slot.session_id,
                    account_id: slot.account_id,
                    wire: GatewayRedirectWire {
                        target_node_id: target_node.0,
                        lease_epoch: new_lease_epoch,
                        grace_deadline_ms,
                        resume_ticket_mac: mac,
                        guest_stats: slot.guest_stats,
                        ws_endpoint: target_ws_endpoint.to_owned(),
                    },
                });
            }
        }
        self.refresh_drain_completion();
        directives
    }

    pub(crate) fn has_migrations(&self) -> bool { !self.migrating.is_empty() }

    /// Return retired leases and sessions that must be disconnected at the deadline.
    pub fn finish_gateway_migrations(&mut self, now_ms: u64) -> Vec<(LeaseId, Vec<u64>)> {
        let ready: Vec<_> = self.migrating.iter()
            .filter(|(_, migration)| migration.sessions.is_empty() || now_ms >= migration.deadline_ms)
            .map(|(&id, _)| id).collect();
        let mut retired = Vec::with_capacity(ready.len());
        for id in ready {
            let migration = self.migrating.remove(&id).expect("selected pending migration");
            for session in &migration.sessions {
                self.gateway_sessions.remove(session);
            }
            retired.push((id, migration.sessions.into_iter().collect()));
        }
        self.refresh_drain_completion();
        retired
    }

    /// Complete a stateful RPG match room, freeing its CPU/BW reservation and producing a signed
    /// idempotent `MatchSettlementReceipt` for the main world ledger.
    pub fn complete_match_room(
        &mut self,
        lease_id: LeaseId,
        expected_epoch: u64,
        now_ms: u64,
        rewards: Vec<PlayerSettlementReward>,
    ) -> Option<MatchSettlementReceipt> {
        let key = (lease_id, expected_epoch);
        if let Some(receipt) = self.local_receipts.get(&key) {
            return Some(receipt.clone());
        }
        let room = self.matches.get(&lease_id)?;
        if room.active.lease_epoch != expected_epoch || !room.pending.is_empty()
            || !room.active.federated_guests.is_empty()
        {
            return None;
        }
        let room = self.matches.remove(&lease_id)?.active;
        let receipt = MatchSettlementReceipt::sign(
            &self.cluster_secret,
            room.lease_id.0,
            room.lease_epoch,
            self.node_id,
            room.demand.archetype,
            now_ms.saturating_sub(room.started_ms),
            rewards,
        );
        self.retire_match(lease_id, expected_epoch);
        self.local_receipts.insert(key, receipt.clone());
        Some(receipt)
    }

    fn retire_match(&mut self, id: LeaseId, epoch: u64) {
        self.lease_versions.remove(&id);
        self.retired_matches.insert(id, epoch);
    }

    /// Compact only a prefix permanently retired by the issuing director. Even
    /// a higher epoch cannot reopen a lease in this prefix.
    pub fn retire_lease_history_through(&mut self, last: LeaseId) -> bool {
        if self.retired_through.is_some_and(|old| last < old)
            || self.matches.range(..=last).next().is_some()
            || self.gateway_leases.range(..=last).next().is_some()
            || self.migrating.range(..=last).next().is_some()
            || self.settlements.range(..=last).next().is_some()
            || self
                .local_receipts
                .range(..=(last, u64::MAX))
                .next()
                .is_some()
        {
            return false;
        }
        self.retired_through = Some(last);
        while self
            .retired_matches
            .first_key_value()
            .is_some_and(|(id, _)| *id <= last)
        {
            self.retired_matches.pop_first();
        }
        while self
            .lease_versions
            .first_key_value()
            .is_some_and(|(id, _)| *id <= last)
        {
            self.lease_versions.pop_first();
        }
        true
    }

    /// After the application commits a receipt, it can release this generation's replay state.
    pub fn acknowledge_local_settlement(&mut self, lease_id: LeaseId, epoch: u64) -> bool {
        let removed = self.local_receipts.remove(&(lease_id, epoch)).is_some();
        self.refresh_drain_completion();
        removed
    }

    /// Apply a `DrainDirectiveWire` from `ClusterDirector` for smooth scale-in.
    pub fn apply_drain_directive(&mut self, directive: DrainDirectiveWire) -> bool {
        if directive.target_node_id != self.node_id.0 || directive.drain_epoch <= self.drain_epoch {
            return false;
        }
        self.drain_epoch = directive.drain_epoch;
        if self.lifecycle == NodeLifecycle::Active {
            self.lifecycle = NodeLifecycle::Draining;
        }
        self.refresh_drain_completion();
        true
    }

    fn refresh_drain_completion(&mut self) {
        if self.lifecycle == NodeLifecycle::Draining
            && self.matches.is_empty()
            && self.local_receipts.is_empty()
            && self.settlements.is_empty()
            && self.world_map_shards.is_empty()
            && self.gateway_leases.is_empty()
            && self.gateway_sessions.is_empty()
            && self.migrating.is_empty()
        {
            self.lifecycle = NodeLifecycle::ReadyToTerminate;
        }
    }

    pub(crate) fn accepts_map_epoch(&self, map: MapId, channel: ChannelId, epoch: u64) -> bool {
        let key = (map, channel);
        let last_epoch = self.world_map_shards.get(&key).map(|active| active.map_epoch)
            .or_else(|| self.retired_map_epochs.get(&key).copied());
        self.lifecycle == NodeLifecycle::Active && last_epoch.is_none_or(|old| epoch > old)
    }

    /// Mount an isolated persistent Open-World map shard (`单列热点地图` or `分线实例`) with
    /// monotonic `map_epoch` validation.
    pub fn mount_world_map_shard(&mut self, shard: HostedWorldMapShard) -> bool {
        let key = (shard.map_id, shard.channel_id);
        if !self.accepts_map_epoch(key.0, key.1, shard.map_epoch) {
            return false;
        }
        self.retired_map_epochs.remove(&key);
        self.world_map_shards.insert(key, shard);
        true
    }

    pub fn world_map_epoch(&self, map_id: MapId, channel_id: ChannelId) -> Option<u64> {
        self.world_map_shards
            .get(&(map_id, channel_id))
            .map(|s| s.map_epoch)
    }

    pub fn mounted_world_map_count(&self) -> usize {
        self.world_map_shards.len()
    }

    /// Unmount a persistent Open-World map shard after its players cut over to a new epoch/host.
    pub fn unmount_world_map_shard(
        &mut self,
        map_id: MapId,
        channel_id: ChannelId,
        expected_epoch: u64,
    ) -> Option<HostedWorldMapShard> {
        let key = (map_id, channel_id);
        if self.world_map_shards.get(&key)?.map_epoch != expected_epoch { return None; }
        let removed = self.world_map_shards.remove(&key)?;
        self.retired_map_epochs.insert(key, removed.map_epoch);
        self.refresh_drain_completion();
        Some(removed)
    }

    /// Build a signed `NC01` `MapCutoverRedirectWire` frame directing a transferring player
    /// to either the dedicated map host's direct `5M` endpoint or a sibling **VPC Overflow Relay**!
    /// The issuer supplies UTC Unix milliseconds so remote nodes can enforce the same deadline.
    pub fn issue_map_cutover_redirect(
        &self,
        account_id: u64,
        transfer_lease_id: u64,
        route: &MapEntryRoute,
        now_ms: u64,
        ttl_ms: u64,
    ) -> MapCutoverRedirectWire {
        self.issue_scoped_map_redirect(account_id, None, transfer_lease_id, route, now_ms, ttl_ms)
    }

    /// Guest handovers carry the profile approved when the passport was admitted.
    pub fn issue_scoped_map_redirect(
        &self, account_id: u64, guest: Option<(u32, NormalizedGuestStats)>,
        transfer_lease_id: u64, route: &MapEntryRoute, now_ms: u64, ttl_ms: u64,
    ) -> MapCutoverRedirectWire {
        let (home_realm, guest_stats) = guest.unzip();
        let mac = ClusterPlacementTicket::sign_profiled_redirect(
            &self.cluster_secret, home_realm, guest_stats, true,
            route.channel_id.0,
            account_id,
            transfer_lease_id,
            route.map_epoch,
            route.ingress_gateway_node.0,
            route.authority_node.0,
            route.map_id.0,
            now_ms.saturating_add(ttl_ms),
        );
        MapCutoverRedirectWire {
            map_id: route.map_id.0,
            channel_id: route.channel_id.0,
            new_map_epoch: route.map_epoch,
            authority_node_id: route.authority_node.0,
            ingress_gateway_node_id: route.ingress_gateway_node.0,
            transfer_lease_id,
            resume_ticket_mac: mac,
            guest_stats,
            ws_endpoint: route.ws_endpoint.clone(),
        }
    }

    /// Verify and admit a client presenting a `ClientRedirectResumeWire` after receiving a live
    /// `GatewayRedirectWire` or `MapCutoverRedirectWire` from a peer sub-server!
    pub fn admit_redirect_resume(
        &mut self,
        resume: &ClientRedirectResumeWire,
    ) -> Result<u64, EdgeAdmissionError> {
        Ok(self.admit_redirect_resume_scoped(resume)?.id())
    }

    pub fn admit_redirect_resume_scoped(
        &mut self,
        resume: &ClientRedirectResumeWire,
    ) -> Result<EdgeAdmission, EdgeAdmissionError> {
        self.admit_scoped_identity(resume, None)
    }

    pub fn admit_scoped_identity(&mut self, resume: &ClientRedirectResumeWire, home_realm: Option<u32>)
        -> Result<EdgeAdmission, EdgeAdmissionError> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| EdgeAdmissionError::Ticket(TicketVerifyError::Expired))?.as_millis() as u64;
        ClusterPlacementTicket::verify_scoped_redirect_at(&self.cluster_secret, self.node_id, resume, home_realm, now)
            .map_err(EdgeAdmissionError::Ticket)?;
        if self.lifecycle != NodeLifecycle::Active {
            return Err(EdgeAdmissionError::NodeNotAcceptingNewWorkloads);
        }

        if !resume.is_map_cutover {
            let lease_id = LeaseId(resume.lease_id);
            let &(epoch, _) = self
                .gateway_leases
                .get(&lease_id)
                .ok_or(EdgeAdmissionError::UnknownLease)?;
            if epoch != resume.epoch {
                return Err(EdgeAdmissionError::EpochMismatch);
            }
            let sid = self.next_session_id;
            self.next_session_id += 1;
            self.gateway_sessions.insert(
                sid,
                GatewaySessionSlot {
                    session_id: sid,
                    account_id: resume.account_id,
                    home_realm,
                    guest_stats: resume.guest_stats,
                    lease_id,
                    lease_epoch: epoch,
                },
            );
            return Ok(EdgeAdmission::Gateway(sid));
        }

        // Map cutover: either direct dedicated map shard on this authority node, or VPC overflow relay gateway slice!
        let key = (MapId(resume.aux_u32), ChannelId(resume.channel_id));
        if resume.authority_node_id == self.node_id.0 {
            if let Some(shard) = self.world_map_shards.get(&key) {
                if shard.map_epoch != resume.epoch {
                    return Err(EdgeAdmissionError::EpochMismatch);
                }
                return Ok(EdgeAdmission::Player(resume.account_id));
            }
            return Err(EdgeAdmissionError::UnknownLease);
        }
        let lease_id = LeaseId(resume.lease_id);
        if let Some(&(epoch, _)) = self.gateway_leases.get(&lease_id) {
            let sid = self.next_session_id;
            self.next_session_id += 1;
            self.gateway_sessions.insert(
                sid,
                GatewaySessionSlot {
                    session_id: sid,
                    account_id: resume.account_id,
                    home_realm,
                    guest_stats: resume.guest_stats,
                    lease_id,
                    lease_epoch: epoch,
                },
            );
            return Ok(EdgeAdmission::Gateway(sid));
        }
        Err(EdgeAdmissionError::UnknownLease)
    }

    /// Emit a compact 46-byte `NC01` `EdgeHeartbeatWire` combining live sliding-window measurements
    /// and local workload reservations.
    pub fn build_heartbeat(&mut self, now_ms: u64) -> EdgeHeartbeatWire {
        let (measured_cpu, measured_egress, measured_ingress) = self.meter.sample(now_ms);
        let mut r_cpu = 0u32;
        let mut r_bw = 0u32;
        let mut r_mem = self.base_memory_mib;

        for hosted in self.matches.values() {
            let room = &hosted.active;
            r_cpu = r_cpu.saturating_add(room.demand.cpu_millicores);
            r_bw = r_bw.saturating_add(room.demand.egress_kbps);
            r_mem = r_mem.saturating_add(room.demand.memory_mib);
        }
        let pooled = crate::node_limits::pooled();
        let (mut idle_cpu, mut idle_bw) = (0_u32, 0_u32);
        for shard in self.world_map_shards.values() {
            let d = &shard.demand;
            if pooled && !d.migratable && matches!(d.archetype, GameArchetype::OpenWorldGatewayShard) {
                idle_cpu = idle_cpu.saturating_add(d.cpu_millicores);
                idle_bw = idle_bw.saturating_add(d.egress_kbps);
            } else {
                r_cpu = r_cpu.saturating_add(d.cpu_millicores);
                r_bw = r_bw.saturating_add(d.egress_kbps);
            }
            r_mem = r_mem.saturating_add(d.memory_mib);
        }
        let idle = crate::node_limits::idle_reserve(self.capacity, idle_cpu, idle_bw);
        r_cpu = r_cpu.saturating_add(idle.0);
        r_bw = r_bw.saturating_add(idle.1);
        for demand in self.gateway_leases.values().map(|(_, demand)| demand)
            .chain(self.migrating.values().map(|migration| &migration.demand))
        {
            r_cpu = r_cpu.saturating_add(demand.cpu_millicores);
            r_bw = r_bw.saturating_add(demand.egress_kbps);
            r_mem = r_mem.saturating_add(demand.memory_mib);
        }

        // Advertise backpressure using the existing reservation signal. Keep
        // serving current sessions and replaying receipts while intake pauses.
        if self.settlement_backlog().at_capacity() {
            r_cpu = r_cpu.max(self.capacity.total_cpu_millicores);
        }
        let total_rooms = self.matches.len() + self.world_map_shards.len();
        EdgeHeartbeatWire {
            node_id: self.node_id.0,
            lifecycle_code: self.lifecycle as u8,
            measured_cpu_millicores: measured_cpu,
            measured_egress_kbps: measured_egress,
            measured_ingress_kbps: measured_ingress,
            used_memory_mib: r_mem,
            active_match_rooms: total_rooms.min(u16::MAX as usize) as u16,
            active_gateway_conns: self.gateway_sessions.len().min(u16::MAX as usize) as u16,
            reserved_cpu_millicores: r_cpu,
            reserved_egress_kbps: r_bw,
            timestamp_ms: now_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use infinite_cluster::{SettlementDisposition, SettlementLedger};

    #[test]
    fn long_running_matches_release_pack_names_and_bound_retired_history() {
        let mut edge = HybridEdgeNode::new(NodeId(1), NodeCapacity::standard_2c_5m(), [1; 32], 64);
        let room = |lease_id| WorkloadLeaseWire {
            lease_id,
            target_node_id: 1,
            archetype_code: GameArchetype::MobaArena.to_code(),
            expected_players: 2,
            cpu_millicores: 1,
            egress_kbps: 1,
            memory_mib: 1,
            migratable: false,
            lease_epoch: 7,
        };
        for i in 1..=20_000 {
            let id = LeaseId(i);
            assert_eq!(edge.lease_is_replay(room(i), Some("arena")), Ok(false));
            edge.install_prepared_lease(room(i), Some("arena"), 0);
            assert!(!edge.retire_lease_history_through(id));
            edge.complete_match_room(id, 7, 10, vec![]).unwrap();
            assert!(edge.lease_versions.is_empty());
            assert!(!edge.retire_lease_history_through(id));
            assert!(edge.acknowledge_local_settlement(id, 7));
            assert!(!edge.install_workload_lease(room(i), 11));
            assert!(edge.retired_matches.len() <= 100);
            if i % 100 == 0 {
                assert!(edge.retire_lease_history_through(id));
                assert!(edge.retired_matches.is_empty());
            }
        }
        assert!(!edge.retire_lease_history_through(LeaseId(1)));
        assert!(!edge.install_workload_lease(
            WorkloadLeaseWire {
                lease_epoch: 9,
                ..room(1)
            },
            20
        ));
        assert!(edge.install_workload_lease(room(20_001), 20));
    }

    #[test]
    fn settlement_slots_survive_backlog_retransmits_and_out_of_order_acks() {
        use infinite_cluster::{ClusterDirector, HomeRealmSovereignVault, HomeRewardPolicy, RealmTrustTier};
        use infinite_protocol::federation::{CarriedCharacterSummary, RealmId};
        let id = NodeId(1);
        let cap = NodeCapacity::standard_2c_5m();
        let mut edge = HybridEdgeNode::new(id, cap, [0x4a; 32], 64);
        let mut director = ClusterDirector::new(5000);
        director.register_node(id, "ws://first", cap, 0);
        let mut registry = FederationPeerRegistry::new(RealmId(1), [4; 32]);
        let mut home = FederationPeerRegistry::new(RealmId(2), [5; 32]);
        registry.upsert_peer(RealmId(2), "home", [6; 32], RealmTrustTier::NormalizedMegaEvent);
        home.upsert_peer(RealmId(1), "host", [6; 32], RealmTrustTier::NormalizedMegaEvent);
        let mut vault = HomeRealmSovereignVault::new(RealmId(2), HomeRewardPolicy::default());
        let demand = WorkloadDemand::moba_arena(2);
        let room = |lease_id| WorkloadLeaseWire {
            lease_id, target_node_id: id.0, archetype_code: demand.archetype.to_code(),
            expected_players: 2, cpu_millicores: 1, egress_kbps: 1, memory_mib: 1,
            migratable: false, lease_epoch: 7,
        };
        edge.set_settlement_room_limit(std::num::NonZeroUsize::new(128).unwrap());
        for i in 1..=128 {
            assert!(edge.install_workload_lease(room(i), 1));
        }
        assert!(edge.install_workload_lease(room(1), 2));
        assert!(!edge.install_workload_lease(room(129), 2));
        for i in 1..=128 {
            if i % 2 == 0 {
                let rewards = vec![PlayerSettlementReward {
                    account_id: i, currency_delta: 10, experience_delta: 5, rating_delta: 2,
                }];
                let receipt = edge.complete_match_room(LeaseId(i), 7, 3, rewards).unwrap();
                assert_eq!(edge.complete_match_room(LeaseId(i), 7, 4, vec![]), Some(receipt));
            } else {
                let passport = vault.issue_passport(
                    &home, i, format!("guest-{i}"), RealmId(1), i, GameArchetype::MobaArena,
                    CrossRealmMode::FairTemplate, 0, 1000,
                    CarriedCharacterSummary {
                        profession_code: 1, level: 1, raw_max_hp: 100, raw_attack: 10, raw_defense: 5, move_speed_bps: 10000,
                    },
                    1, 60_000,
                ).unwrap();
                edge.admit_federated_passport(&registry, &StatClampEnvelope::default(), &passport, 2).unwrap();
                let results = edge.complete_federated_match_attestations(
                    &registry, LeaseId(i), 7, i, 3, |_| (1, 2, 100, 10),
                ).unwrap();
                assert_eq!(results.len(), 1);
                home.verify_inbound_attestation(&results[0]).unwrap();
            }
        }
        let backlog = edge.settlement_backlog();
        assert_eq!((backlog.active_rooms, backlog.pending_local, backlog.pending_federated), (0, 64, 64));
        assert!(director.ingest_heartbeat(edge.build_heartbeat(5)));
        assert!(director.schedule_workload(demand, 5).is_err());
        assert!(!edge.acknowledge_local_settlement(LeaseId(128), 6));
        assert!(!edge.install_workload_lease(room(129), 5));
        assert!(edge.acknowledge_local_settlement(LeaseId(128), 7));
        assert!(!edge.acknowledge_local_settlement(LeaseId(128), 7));
        assert!(director.ingest_heartbeat(edge.build_heartbeat(6)));
        assert!(director.schedule_workload(demand, 6).is_ok());
        assert!(edge.install_workload_lease(room(129), 6));
        for i in (1..128).rev() {
            if i % 2 == 0 {
                assert!(edge.acknowledge_local_settlement(LeaseId(i), 7));
            } else {
                let replay = edge.complete_federated_match_attestations(
                    &registry, LeaseId(i), 7, 0, 8, |_| unreachable!(),
                ).unwrap();
                assert_eq!(replay[0].attestation_id, i);
                vault.redeem_attestation(&home, &replay[0]).unwrap();
                assert!(vault.redeem_attestation(&home, &replay[0]).is_err());
                assert!(edge.acknowledge_federated_settlement(LeaseId(i), 7));
            }
        }
        assert!(!edge.settlement_backlog().at_capacity());
    }

    #[test]
    fn hybrid_edge_cohosts_athena_and_liquid_gateway_then_drains_cleanly() {
        let secret = [0x5Au8; 32];
        let cap = NodeCapacity::standard_2c_5m();
        let mut edge = HybridEdgeNode::new(NodeId(2), cap, secret, 128);

        // 1) Install one HeroDefense (Athena) room + one liquid Open-World Gateway slice.
        let athena = WorkloadDemand::hero_defense_athena(4, 500);
        assert!(edge.install_workload_lease(
            WorkloadLeaseWire {
                lease_id: 101,
                target_node_id: 2,
                archetype_code: athena.archetype.to_code(),
                expected_players: athena.expected_players,
                cpu_millicores: athena.cpu_millicores,
                egress_kbps: athena.egress_kbps,
                memory_mib: athena.memory_mib,
                migratable: false,
                lease_epoch: 1,
            },
            1000,
        ));

        let gw = WorkloadDemand::open_world_gateway_slice(25);
        assert!(edge.install_workload_lease(
            WorkloadLeaseWire {
                lease_id: 102,
                target_node_id: 2,
                archetype_code: gw.archetype.to_code(),
                expected_players: gw.expected_players,
                cpu_millicores: gw.cpu_millicores,
                egress_kbps: gw.egress_kbps,
                memory_mib: gw.memory_mib,
                migratable: true,
                lease_epoch: 2,
            },
            1000,
        ));

        // 2) Admit players via signed HMAC tickets.
        let t_rpg = ClusterPlacementTicket::issue(
            &secret,
            101,
            NodeId(2),
            9001,
            GameArchetype::HeroDefense,
            1,
            1000,
            30_000,
        );
        edge.admit_player_ticket(&t_rpg, 1050).unwrap();

        let t_gw = ClusterPlacementTicket::issue(
            &secret,
            102,
            NodeId(2),
            9002,
            GameArchetype::OpenWorldGatewayShard,
            2,
            1000,
            30_000,
        );
        edge.admit_player_ticket(&t_gw, 1060).unwrap();

        // 3) Begin smooth scale-in Drain: node stays Draining while Athena match is still running,
        //    and immediately issues silent GatewayRedirectWire for the MMORPG player!
        assert!(edge.apply_drain_directive(DrainDirectiveWire {
            target_node_id: 2,
            drain_epoch: 1,
            hard_deadline_ms: 600_000,
        }));
        assert_eq!(edge.lifecycle(), NodeLifecycle::Draining);

        let redirects = edge.migrate_out_gateway_lease(
            LeaseId(102),
            NodeId(3),
            3,
            "ws://10.0.0.3:8002",
            5000,
            1200,
        );
        assert_eq!(redirects.len(), 1);
        assert_eq!(redirects[0].account_id, 9002);
        assert_eq!(edge.lifecycle(), NodeLifecycle::Draining); // Athena room 101 still playing!

        edge.close_gateway_session(redirects[0].session_id);
        assert_eq!(edge.finish_gateway_migrations(1300).len(),1);

        // 4) Athena match finishes naturally -> signed receipt commits idempotently & node hits ReadyToTerminate!
        let receipt = edge
            .complete_match_room(
                LeaseId(101),
                1,
                600_000,
                vec![PlayerSettlementReward {
                    account_id: 9001,
                    currency_delta: 1500,
                    experience_delta: 8000,
                    rating_delta: 25,
                }],
            )
            .unwrap();
        assert_eq!(edge.lifecycle(), NodeLifecycle::Draining);

        let mut ledger = SettlementLedger::new();
        assert_eq!(
            ledger.commit(&secret, &receipt).unwrap(),
            SettlementDisposition::CommittedNew
        );
        assert_eq!(
            ledger.commit(&secret, &receipt).unwrap(),
            SettlementDisposition::DuplicateIgnored
        );
        assert!(edge.acknowledge_local_settlement(LeaseId(101), 1));
        assert_eq!(edge.lifecycle(), NodeLifecycle::ReadyToTerminate);
    }

    #[test]
    fn hybrid_edge_hosts_cross_realm_guests_and_signs_attestations() {
        use infinite_cluster::{HomeRealmSovereignVault, HomeRewardPolicy, RealmTrustTier};
        use infinite_protocol::federation::{CarriedCharacterSummary, RealmId};

        let mut reg_home = FederationPeerRegistry::new(RealmId(1), [0x01; 32]);
        reg_home.upsert_peer(RealmId(2), "Host2", [0x88; 32], RealmTrustTier::NormalizedMegaEvent);
        let mut reg_host = FederationPeerRegistry::new(RealmId(2), [0x02; 32]);
        reg_host.upsert_peer(RealmId(1), "Home1", [0x88; 32], RealmTrustTier::NormalizedMegaEvent);

        let mut edge = HybridEdgeNode::new(NodeId(1), NodeCapacity::standard_2c_5m(), [0x44; 32], 128);
        let dota = WorkloadDemand::moba_arena(10);
        assert!(edge.install_workload_lease(
            WorkloadLeaseWire {
                lease_id: 777,
                target_node_id: 1,
                archetype_code: dota.archetype.to_code(),
                expected_players: 10,
                cpu_millicores: dota.cpu_millicores,
                egress_kbps: dota.egress_kbps,
                memory_mib: dota.memory_mib,
                migratable: false,
                lease_epoch: 1,
            },
            1000,
        ));

        let mut vault_home = HomeRealmSovereignVault::new(RealmId(1), HomeRewardPolicy::default());
        let passport = vault_home
            .issue_passport(
                &reg_home,
                42,
                "[一服]剑圣".to_owned(),
                RealmId(2),
                777,
                GameArchetype::MobaArena,
                CrossRealmMode::FairTemplate,
                3,
                1700,
                CarriedCharacterSummary {
                    profession_code: 1,
                    level: 99,
                    raw_max_hp: 500_000,
                    raw_attack: 50_000,
                    raw_defense: 50_000,
                    move_speed_bps: 18_000,
                },
                1000,
                60_000,
            )
            .unwrap();

        let clamp = StatClampEnvelope::default();
        edge.matches.get_mut(&LeaseId(777)).unwrap().active.demand.expected_players = 1;
        let local = ClusterPlacementTicket::issue(&[0x44;32],777,NodeId(1),7,GameArchetype::MobaArena,1,1000,30_000);
        let (_, first) = edge.prepare_federated_passport(&reg_host, &clamp, &passport, 1200).unwrap();
        let (_, retry) = edge.prepare_federated_passport(&reg_host, &clamp, &passport, 1200).unwrap();
        edge.finish_seat(first.unwrap(), false);
        assert_eq!(edge.admit_player_ticket(&local, 1200), Err(EdgeAdmissionError::RoomFull));
        assert!(edge.matches[&LeaseId(777)].active.federated_guests.is_empty());
        assert_eq!(edge.federated_settlement_size(LeaseId(777), 1), None);
        edge.finish_seat(retry.unwrap(), false);
        let (_, slot) = edge.prepare_player_ticket(&local, 1200).unwrap();
        edge.finish_seat(slot.unwrap(), false);
        let mut other = passport.clone();
        other.outbound_grant_id += 100;
        reg_home.sign_outbound_passport(&mut other).unwrap();
        let (_, abandoned) = edge.prepare_federated_passport(&reg_host, &clamp, &other, 1200).unwrap();
        let stats = edge
            .admit_federated_passport(&reg_host, &StatClampEnvelope::default(), &passport, 1200)
            .unwrap();
        edge.finish_seat(abandoned.unwrap(), false);
        assert!(edge.prepare_federated_passport(&reg_host, &clamp, &passport, 1200).unwrap().1.is_none());
        assert_eq!(edge.federated_settlement_size(LeaseId(777), 1), Some(1));
        assert_eq!(edge.matches[&LeaseId(777)].active.federated_guests[0].outbound_grant_id, passport.outbound_grant_id);
        assert_eq!(stats.effective_max_hp, 1000);
        assert_eq!(stats.effective_attack, 60);

        let mut second=edge.matches[&LeaseId(777)].active.federated_guests[0].clone();
        second.player.home_realm=RealmId(3);
        edge.matches.get_mut(&LeaseId(777)).unwrap().active.federated_guests.push(second);
        assert!(edge.complete_federated_match_attestations(&reg_host,LeaseId(777),1,1000,900_000,|_|(1,1,200,25)).is_none());
        assert!(!edge.acknowledge_federated_settlement(LeaseId(777),1));
        edge.set_settlement_room_limit(std::num::NonZeroUsize::MIN);
        assert!(edge.settlement_backlog().at_capacity());
        assert_eq!(edge.settlement_backlog().pending_federated, 1);
        assert!(edge.complete_federated_match_attestations(&reg_host, LeaseId(777), 2, 0, 0, |_| unreachable!()).is_none());
        reg_host.set_peer_enabled(RealmId(1),false);
        reg_host.upsert_peer(RealmId(3),"Home3",[3;32],RealmTrustTier::NormalizedMegaEvent);
        let attestations=edge.complete_federated_match_attestations(&reg_host,LeaseId(777),1,9000,990_000,|_|panic!("recalculated score")).unwrap();
        assert_eq!(attestations.len(),2);
        assert_eq!(attestations[1].attestation_id,1001);
        assert_eq!(attestations[1].completed_ms,900_000);
        assert_eq!(edge.complete_federated_match_attestations(&reg_host,LeaseId(777),1,0,0,|_|unreachable!()).unwrap(),attestations);
        assert!(!edge.acknowledge_federated_settlement(LeaseId(777),2));
        assert!(edge.acknowledge_federated_settlement(LeaseId(777),1));
        assert!(!edge.settlement_backlog().at_capacity());
        let credit = vault_home
            .redeem_attestation(&reg_home, &attestations[0])
            .unwrap();
        assert_eq!(credit.accepted_honor, 200);
        assert_eq!(credit.mmr_delta, 25);
    }

    #[test]
    fn dedicated_world_map_shard_blocks_premature_drain_and_emits_cutover_wire() {
        use infinite_protocol::cluster::{ClusterWireFrame, decode_cluster_frame};

        let secret = [0x66; 32];
        let mut edge = HybridEdgeNode::new(NodeId(4), NodeCapacity::standard_2c_5m(), secret, 128);
        assert!(edge.mount_world_map_shard(HostedWorldMapShard {
            map_id: MapId(900),
            channel_id: ChannelId::PRIMARY,
            map_epoch: 5,
            demand: WorkloadDemand::dedicated_open_world_map(400, 50, 150),
        }));

        // Rejects stale epoch mount!
        assert!(!edge.mount_world_map_shard(HostedWorldMapShard {
            map_id: MapId(900),
            channel_id: ChannelId::PRIMARY,
            map_epoch: 5,
            demand: WorkloadDemand::dedicated_open_world_map(400, 50, 150),
        }));

        // Emits valid NC01 MapCutoverRedirectWire for VPC overflow relay routing!
        let route = MapEntryRoute {
            map_id: MapId(900),
            channel_id: ChannelId::PRIMARY,
            map_epoch: 5,
            authority_node: NodeId(4),
            ingress_gateway_node: NodeId(6),
            ws_endpoint: "ws://10.0.0.6:8002".to_owned(),
            via_vpc_overflow_relay: true,
        };
        let wire = edge.issue_map_cutover_redirect(8801, 50001, &route, 1000, 30_000);
        let bytes = wire.encode().unwrap();
        assert_eq!(
            decode_cluster_frame(&bytes).unwrap(),
            ClusterWireFrame::MapCutoverRedirect(wire)
        );

        // Drain directive waits until persistent map shard is unmounted!
        assert!(edge.apply_drain_directive(DrainDirectiveWire {
            target_node_id: 4,
            drain_epoch: 1,
            hard_deadline_ms: 300_000,
        }));
        assert_eq!(edge.lifecycle(), NodeLifecycle::Draining);
        edge.unmount_world_map_shard(MapId(900), ChannelId::PRIMARY, 5)
            .unwrap();
        assert_eq!(edge.lifecycle(), NodeLifecycle::ReadyToTerminate);
    }
}

#[cfg(test)]
mod settlement_tests;
