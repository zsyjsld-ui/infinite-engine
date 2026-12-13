//! Persistent Open-World Hot-Map Isolation, Dual-Mode Scaling (`SingleWorldFanout` vs
//! `DynamicChannelSplit`), and Auto-by-Default + Manual-Override Topology Controller (`C6`).
//!
//! Solves two fundamental Open-World MMORPG bottlenecks on cheap `2C + 5M` CVM clusters:
//! 1. **Noisy-Neighbor CPU/BW Isolation (`热点地图自动单列剥离`)**:
//!    Co-locates cold/warm ordinary maps on shared hosts by default, and automatically (or via
//!    manual pin) promotes overloaded persistent maps onto dedicated `2C + 5M` sub-servers with
//!    monotonic `map_epoch` fencing, folding them back during off-peak so idle CVMs can scale in.
//! 2. **Breaking the Single-Server `5M` (`~175p`) Wall Without Sharding Contested Maps**:
//!    - `MapScalingMode::SingleWorldFanout` (for Siege / unique World Boss / PvP maps): keeps ONE
//!      authoritative `World` (`ChannelId(1)`) on the dedicated sub-server (using `2C` CPU up to
//!      `1,200+` players), serves the first `~150` players out its own `5M` public NIC, and
//!      automatically attaches `VpcOverflowRelay` gateway slices onto high-CPU/low-BW sibling
//!      RPG servers (*Defense of Athena* / *Element TD*), borrowing their idle `5M` public pipes
//!      over free internal VPC!
//!    - `MapScalingMode::DynamicChannelSplit` (for PVE leveling caves / towns): automatically
//!      spawns parallel `2线 / 3线...` channels on complementary sub-servers when crowd contention
//!      exceeds `soft_players_per_channel`, and retires empty extra channels after cooldown.

mod growth;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::scheduler::{ClusterDirector, LeaseId, ScheduleRejectReason};
use crate::telemetry::NodeId;
use crate::workload::WorkloadDemand;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MapId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChannelId(pub u16);

impl ChannelId {
    pub const PRIMARY: Self = Self(1);
}

/// Configurable dual-mode scaling behavior when an isolated Open-World map grows crowded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapScalingMode {
    /// **Mode A — Single Unified World + Multi-Node VPC Public Bandwidth Borrowing**:
    /// Never splits into `1线/2线`. Keeps all players in one authoritative map instance while
    /// borrowing unused `5M` public egress from sibling RPG sub-servers over free internal VPC
    /// once `players > max_direct_public_players`.
    SingleWorldFanout {
        max_direct_public_players: u16,
        overflow_relay_slice_players: u16,
        max_total_world_players: u16,
    },
    /// **Mode B — Parallel Channel Split (`1线 / 2线 / 3线...`)**:
    /// Spawns parallel map channels on complementary sub-servers when active channels reach
    /// `soft_players_per_channel`, and retires empty `>= 2线` channels after `empty_retire_ms`.
    DynamicChannelSplit {
        soft_players_per_channel: u16,
        hard_players_per_channel: u16,
        max_channels: u16,
        empty_retire_ms: u64,
    },
}

impl MapScalingMode {
    pub const fn default_single_world_siege() -> Self {
        Self::SingleWorldFanout {
            max_direct_public_players: 150,
            overflow_relay_slice_players: 25,
            max_total_world_players: 1200,
        }
    }

    pub const fn default_dynamic_channels() -> Self {
        Self::DynamicChannelSplit {
            soft_players_per_channel: 80,
            hard_players_per_channel: 150,
            max_channels: 8,
            empty_retire_ms: 180_000,
        }
    }
}

/// Management posture per map: **defaults to `Auto`**, with full live manual override support.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MapControlPolicy {
    /// Fully automatic isolation (`Colocated <-> Dedicated`), automatic VPC overflow relays or
    /// channel splitting, and automatic off-peak re-consolidation.
    #[default]
    Auto,
    /// Manually pinned to run as a standalone dedicated map (optionally preferring `preferred_node`);
    /// never auto-remerged into a shared bundle, while still auto-scaling VPC relays / channels!
    ManualPinnedDedicated { preferred_node: Option<NodeId> },
    /// Manually pinned inside its co-located shared host bundle (never auto-isolated).
    ManualPinnedColocated,
}

/// Thresholds governing automatic `Colocated <-> Dedicated` transitions under `MapControlPolicy::Auto`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoMapThresholds {
    pub isolate_cpu_mcpu: u32,
    pub isolate_egress_kbps: u32,
    pub isolate_players: u16,
    /// When the shared host's CPU or BW utilization exceeds this bps (`7500` = 75%), even a
    /// moderately warm map (`>= noisy_neighbor_min_cpu_mcpu`) is split out to protect quiet maps.
    pub noisy_host_utilization_bps: u16,
    pub noisy_neighbor_min_cpu_mcpu: u32,
    pub remerge_cpu_mcpu: u32,
    pub remerge_players: u16,
    pub remerge_cooldown_ms: u64,
}

impl Default for AutoMapThresholds {
    fn default() -> Self {
        Self {
            isolate_cpu_mcpu: 420,
            isolate_egress_kbps: 1350,
            isolate_players: 48,
            noisy_host_utilization_bps: 7500,
            noisy_neighbor_min_cpu_mcpu: 250,
            remerge_cpu_mcpu: 110,
            remerge_players: 10,
            remerge_cooldown_ms: 300_000,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VpcOverflowRelay {
    pub lease_id: LeaseId,
    pub relay_node: NodeId,
    pub slice_capacity_players: u16,
    pub assigned_players: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MapChannelInstance {
    pub channel_id: ChannelId,
    pub map_epoch: u64,
    pub is_dedicated: bool,
    pub authority_node: NodeId,
    /// `Some(lease_id)` when running as a standalone `OpenWorldDedicatedMap` on `ClusterDirector`;
    /// `None` when co-located inside the shared bundle on `colocated_home_node`.
    pub dedicated_lease: Option<LeaseId>,
    pub active_players: u16,
    pub active_monsters: u16,
    pub measured_cpu_mcpu: u32,
    pub draining: bool,
    pub empty_since_ms: Option<u64>,
    pub quiet_since_ms: Option<u64>,
    pub vpc_relays: Vec<VpcOverflowRelay>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MapChannelObservation {
    pub map_id: MapId,
    pub channel_id: ChannelId,
    pub active_players: u16,
    pub active_monsters: u16,
    pub measured_cpu_mcpu: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TopologyTransition {
    MapIsolatedToDedicated {
        map_id: MapId,
        channel_id: ChannelId,
        new_map_epoch: u64,
        from_shared_node: NodeId,
        to_dedicated_node: NodeId,
        lease_id: LeaseId,
    },
    MapRemergedToColocated {
        map_id: MapId,
        new_map_epoch: u64,
        from_dedicated_node: NodeId,
        to_shared_node: NodeId,
    },
    VpcOverflowRelayAdded {
        map_id: MapId,
        authority_node: NodeId,
        relay_node: NodeId,
        relay_lease_id: LeaseId,
        slice_players: u16,
    },
    VpcOverflowRelayReleased {
        map_id: MapId,
        relay_node: NodeId,
        relay_lease_id: LeaseId,
    },
    ChannelSpawned {
        map_id: MapId,
        channel_id: ChannelId,
        map_epoch: u64,
        authority_node: NodeId,
        lease_id: LeaseId,
    },
    ChannelRetired {
        map_id: MapId,
        channel_id: ChannelId,
        former_node: NodeId,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MapEntryRoute {
    pub map_id: MapId,
    pub channel_id: ChannelId,
    pub map_epoch: u64,
    pub authority_node: NodeId,
    pub ingress_gateway_node: NodeId,
    pub ws_endpoint: String,
    pub via_vpc_overflow_relay: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopologyControlError {
    UnknownMap,
    UnknownChannel,
    CannotDrainPrimaryChannel,
    ModeDoesNotSupportChannels,
    MaxChannelsReached,
    AlreadyInTargetState,
    ScheduleRejected(ScheduleRejectReason),
}

#[derive(Clone)]
pub(crate) struct ManagedMapRecord {
    pub(crate) name: String,
    pub(crate) scaling_mode: MapScalingMode,
    pub(crate) control_policy: MapControlPolicy,
    pub(crate) colocated_home_node: NodeId,
    pub(crate) next_channel_num: u16,
    pub(crate) channels: BTreeMap<ChannelId, MapChannelInstance>,
    pub(crate) growth: BTreeMap<ChannelId, growth::Growth>,
}

/// Read-only result of the same threshold check used by reconcile_auto.
/// A normal opening still needs placement. An early opening needs a cool target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelPlan {
    Policy,
    AtLimit,
    Hold { channel: ChannelId, players: u16, open_at: u16 },
    NoSpare { demand: WorkloadDemand },
    Open { preferred: Option<NodeId>, demand: WorkloadDemand },
}

/// Coordinates automatic & manual persistent Open-World map isolation, VPC bandwidth borrowing,
/// and dynamic parallel channel splitting on top of `ClusterDirector`.
pub struct WorldMapTopologyController {
    pub(crate) thresholds: AutoMapThresholds,
    pub(crate) maps: BTreeMap<MapId, ManagedMapRecord>,
    pub(crate) next_map_epoch: u64,
    relay_rr_cursor: AtomicUsize,
}

impl Default for WorldMapTopologyController {
    fn default() -> Self {
        Self::new(AutoMapThresholds::default())
    }
}

impl WorldMapTopologyController {
    pub fn new(thresholds: AutoMapThresholds) -> Self {
        Self {
            thresholds,
            maps: BTreeMap::new(),
            next_map_epoch: 1,
            relay_rr_cursor: AtomicUsize::new(0),
        }
    }

    #[cfg(feature = "persistence")]
    pub(crate) fn fork(&self) -> Self {
        Self {
            thresholds: self.thresholds,
            maps: self.maps.clone(),
            next_map_epoch: self.next_map_epoch,
            relay_rr_cursor: AtomicUsize::new(self.relay_rr_cursor.load(Ordering::Relaxed)),
        }
    }

    pub(crate) fn alloc_epoch(&mut self) -> u64 {
        let e = self.next_map_epoch;
        self.next_map_epoch += 1;
        e
    }

    /// Register a persistent Open-World map starting in a shared co-located host (`colocated_home_node`).
    /// Defaults to **`MapControlPolicy::Auto`** (`默认自动操作`).
    pub fn register_map(
        &mut self,
        map_id: MapId,
        name: impl Into<String>,
        scaling_mode: MapScalingMode,
        colocated_home_node: NodeId,
        initial_monsters: u16,
    ) {
        let epoch = self.alloc_epoch();
        let mut channels = BTreeMap::new();
        channels.insert(
            ChannelId::PRIMARY,
            MapChannelInstance {
                channel_id: ChannelId::PRIMARY,
                map_epoch: epoch,
                is_dedicated: false,
                authority_node: colocated_home_node,
                dedicated_lease: None,
                active_players: 0,
                active_monsters: initial_monsters,
                measured_cpu_mcpu: 0,
                draining: false,
                empty_since_ms: None,
                quiet_since_ms: None,
                vpc_relays: Vec::new(),
            },
        );
        self.maps.insert(
            map_id,
            ManagedMapRecord {
                name: name.into(),
                scaling_mode,
                control_policy: MapControlPolicy::Auto,
                colocated_home_node,
                growth: BTreeMap::new(),
                next_channel_num: 2,
                channels,
            },
        );
    }

    pub fn map_name(&self, map_id: MapId) -> Option<&str> {
        self.maps.get(&map_id).map(|m| m.name.as_str())
    }

    pub fn map_policy(&self, map_id: MapId) -> Option<MapControlPolicy> {
        self.maps.get(&map_id).map(|m| m.control_policy)
    }

    pub fn map_scaling_mode(&self, map_id: MapId) -> Option<MapScalingMode> {
        self.maps.get(&map_id).map(|m| m.scaling_mode)
    }

    pub fn channel_snapshots(&self, map_id: MapId) -> Option<Vec<MapChannelInstance>> {
        self.maps
            .get(&map_id)
            .map(|m| m.channels.values().cloned().collect())
    }

    // ========================================================================
    // Manual Operator Configuration & Immediate Override Commands (`支持手动配置`)
    // ========================================================================

    pub fn set_control_policy(
        &mut self,
        map_id: MapId,
        policy: MapControlPolicy,
    ) -> Result<(), TopologyControlError> {
        let map = self
            .maps
            .get_mut(&map_id)
            .ok_or(TopologyControlError::UnknownMap)?;
        map.control_policy = policy;
        Ok(())
    }

    pub fn set_scaling_mode(
        &mut self,
        map_id: MapId,
        mode: MapScalingMode,
    ) -> Result<(), TopologyControlError> {
        let map = self
            .maps
            .get_mut(&map_id)
            .ok_or(TopologyControlError::UnknownMap)?;
        map.scaling_mode = mode;
        Ok(())
    }

    /// Manually split `map_id` out of its shared host onto a dedicated sub-server immediately
    /// (e.g. pre-isolating a Siege map 10 minutes before 20:00 war start!), pinning it as
    /// `ManualPinnedDedicated`.
    pub fn manual_isolate_map(
        &mut self,
        director: &mut ClusterDirector,
        map_id: MapId,
        preferred_node: Option<NodeId>,
        now_ms: u64,
    ) -> Result<TopologyTransition, TopologyControlError> {
        {
            let map = self
                .maps
                .get_mut(&map_id)
                .ok_or(TopologyControlError::UnknownMap)?;
            map.control_policy = MapControlPolicy::ManualPinnedDedicated { preferred_node };
            let primary = map
                .channels
                .get(&ChannelId::PRIMARY)
                .ok_or(TopologyControlError::UnknownChannel)?;
            if primary.is_dedicated {
                return Err(TopologyControlError::AlreadyInTargetState);
            }
        }
        self.isolate_primary_channel(director, map_id, preferred_node, now_ms)
    }

    /// Manually fold an isolated single-channel map back into its shared co-located host.
    pub fn manual_remerge_map(
        &mut self,
        director: &mut ClusterDirector,
        map_id: MapId,
        pin_colocated: bool,
    ) -> Result<TopologyTransition, TopologyControlError> {
        if pin_colocated {
            let map = self
                .maps
                .get_mut(&map_id)
                .ok_or(TopologyControlError::UnknownMap)?;
            map.control_policy = MapControlPolicy::ManualPinnedColocated;
        }
        self.remerge_primary_channel(director, map_id)
    }

    /// Manually open an additional parallel channel (`2线 / 3线...`) on a `DynamicChannelSplit` map.
    pub fn manual_open_channel(
        &mut self,
        director: &mut ClusterDirector,
        map_id: MapId,
        preferred_node: Option<NodeId>,
        now_ms: u64,
    ) -> Result<TopologyTransition, TopologyControlError> {
        self.spawn_extra_channel(director, map_id, preferred_node, now_ms)
    }

    /// Manually initiate graceful drain on a parallel channel (`channel_id >= 2`).
    pub fn manual_drain_channel(
        &mut self,
        director: &mut ClusterDirector,
        map_id: MapId,
        channel_id: ChannelId,
    ) -> Result<Option<TopologyTransition>, TopologyControlError> {
        if channel_id == ChannelId::PRIMARY {
            return Err(TopologyControlError::CannotDrainPrimaryChannel);
        }
        let map = self
            .maps
            .get_mut(&map_id)
            .ok_or(TopologyControlError::UnknownMap)?;
        let ch = map
            .channels
            .get_mut(&channel_id)
            .ok_or(TopologyControlError::UnknownChannel)?;
        map.growth.remove(&channel_id);
        ch.draining = true;
        if ch.active_players == 0 {
            let removed = map.channels.remove(&channel_id).unwrap();
            if let Some(lid) = removed.dedicated_lease {
                let _ = director.release_lease(lid);
            }
            return Ok(Some(TopologyTransition::ChannelRetired {
                map_id,
                channel_id,
                former_node: removed.authority_node,
            }));
        }
        Ok(None)
    }

    // ========================================================================
    // Default Automatic Reconciler (`默认自动操作：单列剥离 + 内网借带宽 / 自动分线 + 低谷回收`)
    // ========================================================================

    pub(crate) fn apply_observations(
        &mut self,
        director: &mut ClusterDirector,
        observations: &[MapChannelObservation],
        now_ms: u64,
    ) {
        // 1) Update live counters on tracked channels & sync their reservations on ClusterDirector.
        for obs in observations {
            let Some(map) = self.maps.get_mut(&obs.map_id) else {
                continue;
            };
            let max_direct = match map.scaling_mode {
                MapScalingMode::SingleWorldFanout {
                    max_direct_public_players,
                    ..
                } => max_direct_public_players,
                MapScalingMode::DynamicChannelSplit {
                    hard_players_per_channel,
                    ..
                } => hard_players_per_channel,
            };
            let Some(ch) = map.channels.get_mut(&obs.channel_id) else {
                continue;
            };
            if !ch.draining && matches!(map.scaling_mode, MapScalingMode::DynamicChannelSplit { .. }) {
                map.growth.entry(obs.channel_id).or_default()
                    .observe(ch.map_epoch, obs.active_players, now_ms);
            }
            ch.active_players = obs.active_players;
            ch.active_monsters = obs.active_monsters;
            ch.measured_cpu_mcpu = obs.measured_cpu_mcpu;

            if obs.active_players == 0 {
                ch.empty_since_ms.get_or_insert(now_ms);
            } else {
                ch.empty_since_ms = None;
            }

            if ch.is_dedicated {
                if let Some(lid) = ch.dedicated_lease {
                    let direct_p = obs.active_players.min(max_direct);
                    let mut updated = WorkloadDemand::dedicated_open_world_map(
                        obs.active_players.max(1),
                        obs.active_monsters,
                        direct_p,
                    );
                    updated.cpu_millicores = updated.cpu_millicores.max(obs.measured_cpu_mcpu);
                    let _ = director.update_lease_demand(lid, updated);
                }
            }
        }
    }

    /// Returns None for an unknown map. No leases or channels are created.
    pub fn plan_channel_open(
        &self,
        director: &ClusterDirector,
        map_id: MapId,
        now_ms: u64,
    ) -> Option<ChannelPlan> {
        let map = self.maps.get(&map_id)?;
        let MapScalingMode::DynamicChannelSplit {
            soft_players_per_channel: soft, max_channels, ..
        } = map.scaling_mode else { return Some(ChannelPlan::Policy); };
        if map.control_policy == MapControlPolicy::ManualPinnedColocated {
            return Some(ChannelPlan::Policy);
        }
        if map.channels.len() >= usize::from(max_channels) || map.next_channel_num == u16::MAX {
            return Some(ChannelPlan::AtLimit);
        }
        let mut any = false;
        let mut early = false;
        for channel in map.channels.values().filter(|c| !c.draining) {
            any = true;
            if channel.active_players < soft {
                let limit = director.channel_soft_limit(channel.authority_node, soft, now_ms);
                // Pressure and projected arrivals may each trigger a split.
                // Never subtract the same load twice from the soft threshold.
                let limit = map.growth.get(&channel.channel_id).map_or(limit, |trend| {
                    limit.min(trend.open_at(channel.map_epoch, soft, now_ms))
                });
                if channel.active_players < limit {
                    return Some(ChannelPlan::Hold {
                        channel: channel.channel_id, players: channel.active_players, open_at: limit,
                    });
                }
                early = true;
            }
        }
        if !any { return Some(ChannelPlan::Policy); }
        let monsters = map.channels.get(&ChannelId::PRIMARY)?.active_monsters;
        let demand = WorkloadDemand::dedicated_open_world_map(soft / 2, monsters, soft / 2);
        let preferred = if early {
            let hosts: BTreeSet<_> = map.channels.values().map(|c| c.authority_node).collect();
            let Some(target) = director.spare_channel_target(demand, now_ms, &hosts) else {
                return Some(ChannelPlan::NoSpare { demand });
            };
            Some(target)
        } else {
            None
        };
        Some(ChannelPlan::Open { preferred, demand })
    }

    /// Ingest live per-map observations and automatically execute any needed hot-map splits,
    /// VPC overflow bandwidth relays, parallel channel spawns/retirements, or off-peak remerges.
    pub fn reconcile_auto(
        &mut self,
        director: &mut ClusterDirector,
        observations: &[MapChannelObservation],
        now_ms: u64,
    ) -> Vec<TopologyTransition> {
        self.apply_observations(director, observations, now_ms);

        let mut transitions = Vec::new();
        let map_ids: Vec<MapId> = self.maps.keys().copied().collect();

        for map_id in map_ids {
            let (policy, mode, shared_node) = {
                let m = &self.maps[&map_id];
                (m.control_policy, m.scaling_mode, m.colocated_home_node)
            };

            // Step A: Colocated -> Dedicated authority migration.
            // Per architecture Decision #5: persistent Open-World maps ONLY migrate authority hosts
            // automatically when `active_players == 0` (empty map boundary) or under explicit
            // operator maintenance override (`ManualPinnedDedicated`). Populated hot maps keep their
            // live world state intact and scale via `SingleWorldFanout` (`IVPC`) or `DynamicChannelSplit`!
            let primary_is_dedicated = self.maps[&map_id].channels[&ChannelId::PRIMARY].is_dedicated;
            if !primary_is_dedicated {
                let should_isolate = match policy {
                    MapControlPolicy::ManualPinnedColocated => false,
                    MapControlPolicy::ManualPinnedDedicated { .. } => true,
                    MapControlPolicy::Auto => {
                        let ch = &self.maps[&map_id].channels[&ChannelId::PRIMARY];
                        if ch.active_players > 0 {
                            false
                        } else {
                            let est_demand = WorkloadDemand::dedicated_open_world_map(
                                1,
                                ch.active_monsters,
                                0,
                            );
                            let eff_cpu = ch.measured_cpu_mcpu.max(est_demand.cpu_millicores);
                            let direct_hot = eff_cpu >= self.thresholds.isolate_cpu_mcpu
                                || est_demand.egress_kbps >= self.thresholds.isolate_egress_kbps;

                            let noisy_host = director
                                .node_snapshot(shared_node)
                                .is_some_and(|snap| {
                                    snap.cpu_utilization_bps()
                                        .max(snap.egress_utilization_bps())
                                        >= self.thresholds.noisy_host_utilization_bps
                                        && eff_cpu >= self.thresholds.noisy_neighbor_min_cpu_mcpu
                                });
                            direct_hot || noisy_host
                        }
                    }
                };

                if should_isolate {
                    let pref = match policy {
                        MapControlPolicy::ManualPinnedDedicated { preferred_node } => preferred_node,
                        _ => None,
                    };
                    if let Ok(tr) = self.isolate_primary_channel(director, map_id, pref, now_ms) {
                        transitions.push(tr);
                    }
                }
            }

            // Step B: Dual-Mode Overflow & Scaling (`SingleWorldFanout` via IVPC vs `DynamicChannelSplit`),
            // active for BOTH co-located and dedicated Open-World maps whenever populated!
            match mode {
                MapScalingMode::SingleWorldFanout {
                    max_direct_public_players,
                    overflow_relay_slice_players,
                    max_total_world_players,
                } => {
                    let slice_cap = overflow_relay_slice_players.max(1);
                    let (total_p, auth_node, curr_relays) = {
                        let ch = &self.maps[&map_id].channels[&ChannelId::PRIMARY];
                        (
                            ch.active_players.min(max_total_world_players),
                            ch.authority_node,
                            ch.vpc_relays.len(),
                        )
                    };
                    let overflow_players = total_p.saturating_sub(max_direct_public_players);
                    let needed_relays =
                        ((overflow_players + slice_cap - 1) / slice_cap) as usize;

                    if needed_relays > curr_relays {
                        for _ in curr_relays..needed_relays {
                            let relay_demand =
                                WorkloadDemand::open_world_gateway_slice(slice_cap);
                            // Borrow 5M bandwidth from a sibling server (`exclude_node = Some(auth_node)`)!
                            // Complementary scoring automatically picks high-CPU / low-BW RPG servers!
                            if let Ok(dec) = director.schedule_workload_preferring(
                                relay_demand,
                                None,
                                Some(auth_node),
                                now_ms,
                            ) {
                                let ch = self
                                    .maps
                                    .get_mut(&map_id)
                                    .unwrap()
                                    .channels
                                    .get_mut(&ChannelId::PRIMARY)
                                    .unwrap();
                                ch.vpc_relays.push(VpcOverflowRelay {
                                    lease_id: dec.lease_id,
                                    relay_node: dec.target_node,
                                    slice_capacity_players: slice_cap,
                                    assigned_players: 0,
                                });
                                transitions.push(TopologyTransition::VpcOverflowRelayAdded {
                                    map_id,
                                    authority_node: auth_node,
                                    relay_node: dec.target_node,
                                    relay_lease_id: dec.lease_id,
                                    slice_players: slice_cap,
                                });
                            } else {
                                break;
                            }
                        }
                    } else if needed_relays < curr_relays {
                        let ch = self
                            .maps
                            .get_mut(&map_id)
                            .unwrap()
                            .channels
                            .get_mut(&ChannelId::PRIMARY)
                            .unwrap();
                        while ch.vpc_relays.len() > needed_relays {
                            let removed = ch.vpc_relays.pop().unwrap();
                            let Some(owner) = director.release_lease(removed.lease_id) else { continue; };
                            transitions.push(TopologyTransition::VpcOverflowRelayReleased {
                                map_id,
                                relay_node: owner.node_id,
                                relay_lease_id: removed.lease_id,
                            });
                        }
                    }

                    // Distribute overflow player counts across active VPC relays cleanly.
                    let ch = self
                        .maps
                        .get_mut(&map_id)
                        .unwrap()
                        .channels
                        .get_mut(&ChannelId::PRIMARY)
                        .unwrap();
                    let mut rem = overflow_players;
                    for relay in &mut ch.vpc_relays {
                        if let Some(owner) = director.current_lease(relay.lease_id) {
                            relay.relay_node = owner.node_id;
                        }
                        let take = rem.min(relay.slice_capacity_players);
                        relay.assigned_players = take;
                        rem -= take;
                    }
                }
                MapScalingMode::DynamicChannelSplit { empty_retire_ms, .. } => {
                    if let Some(ChannelPlan::Open { preferred, .. }) = self.plan_channel_open(director, map_id, now_ms) {
                        if let Ok(tr) = self.spawn_extra_channel(director, map_id, preferred, now_ms) {
                            transitions.push(tr);
                        }
                    }

                    // 2) Retire extra channels (`channel_id >= 2`) that stayed empty >= empty_retire_ms!
                    let retire_ids: Vec<ChannelId> = self.maps[&map_id]
                        .channels
                        .values()
                        .filter(|c| {
                            c.channel_id != ChannelId::PRIMARY
                                && c.active_players == 0
                                && (c.draining
                                    || c.empty_since_ms.is_some_and(|t0| {
                                        now_ms.saturating_sub(t0) >= empty_retire_ms
                                    }))
                        })
                        .map(|c| c.channel_id)
                        .collect();

                    for cid in retire_ids {
                        let map = self.maps.get_mut(&map_id).unwrap();
                        map.growth.remove(&cid);
                        if let Some(removed) = map.channels.remove(&cid) {
                            if let Some(lid) = removed.dedicated_lease {
                                let _ = director.release_lease(lid);
                            }
                            transitions.push(TopologyTransition::ChannelRetired {
                                map_id,
                                channel_id: cid,
                                former_node: removed.authority_node,
                            });
                        }
                    }
                }
            }

            // Step C: Off-Peak Automatic Re-Consolidation (`Dedicated -> Colocated`) when `Auto`
            // ONLY when `active_players == 0` (Decision #5: never wipe world state while players are online)!
            if policy == MapControlPolicy::Auto
                && self.maps[&map_id].channels[&ChannelId::PRIMARY].is_dedicated
                && self.maps[&map_id].channels.len() == 1
            {
                let remerge_ready = {
                    let ch = self
                        .maps
                        .get_mut(&map_id)
                        .unwrap()
                        .channels
                        .get_mut(&ChannelId::PRIMARY)
                        .unwrap();
                    let is_quiet = ch.vpc_relays.is_empty()
                        && ch.active_players == 0
                        && ch.measured_cpu_mcpu <= self.thresholds.remerge_cpu_mcpu;
                    if is_quiet {
                        let since = *ch.quiet_since_ms.get_or_insert(now_ms);
                        now_ms.saturating_sub(since) >= self.thresholds.remerge_cooldown_ms
                    } else {
                        ch.quiet_since_ms = None;
                        false
                    }
                };
                if remerge_ready {
                    if let Ok(tr) = self.remerge_primary_channel(director, map_id) {
                        transitions.push(tr);
                    }
                }
            }
        }

        transitions
    }

    /// Route an entering or transferring player to `(map_id, optional_preferred_channel)`.
    /// Automatically selects either the dedicated map host's direct `5M` public endpoint, a sibling
    /// **VPC Overflow Relay** endpoint (`SingleWorldFanout`), or the best active channel (`DynamicChannelSplit`).
    pub fn route_player_to_map(
        &self,
        director: &ClusterDirector,
        map_id: MapId,
        preferred_channel: Option<ChannelId>,
    ) -> Option<MapEntryRoute> {
        self.route_confirmed(director, map_id, preferred_channel, |_| true, |_| true)
    }

    pub(crate) fn route_confirmed(
        &self,
        director: &ClusterDirector,
        map_id: MapId,
        preferred_channel: Option<ChannelId>,
        ready: impl Fn(ChannelId) -> bool,
        relay_ready: impl Fn(LeaseId) -> bool,
    ) -> Option<MapEntryRoute> {
        let map = self.maps.get(&map_id)?;
        match map.scaling_mode {
            MapScalingMode::SingleWorldFanout {
                max_direct_public_players,
                ..
            } => {
                let ch = map.channels.get(&ChannelId::PRIMARY)?;
                if !ready(ch.channel_id) { return None; }
                // A relay cannot replace an unavailable authoritative simulation.
                director.ingress_pressure(ch.authority_node)?;
                if ch.active_players < max_direct_public_players || ch.vpc_relays.is_empty() {
                    let ep = director.node_endpoint(ch.authority_node)?.to_owned();
                    return Some(MapEntryRoute {
                        map_id,
                        channel_id: ChannelId::PRIMARY,
                        map_epoch: ch.map_epoch,
                        authority_node: ch.authority_node,
                        ingress_gateway_node: ch.authority_node,
                        ws_endpoint: ep,
                        via_vpc_overflow_relay: false,
                    });
                }
                // Prefer healthy links, then balance load across equivalent slices.
                let ranked = ch.vpc_relays.iter().filter_map(|relay| {
                    if !relay_ready(relay.lease_id) { return None; }
                    let owner = director.current_lease(relay.lease_id)?.node_id;
                    if owner == ch.authority_node { return None; }
                    let busy = director.ingress_pressure(owner)?;
                    Some(((busy, relay.assigned_players), owner))
                });
                let best = ranked.clone().map(|(key, _)| key).min()?;
                let mut tied = ranked.filter(|(key, _)| *key == best);
                let tied_count = tied.clone().count();
                let pick = self.relay_rr_cursor.fetch_add(1, Ordering::Relaxed) % tied_count;
                let (_, owner) = tied.nth(pick)?;
                let ep = director.node_endpoint(owner)?.to_owned();
                Some(MapEntryRoute {
                    map_id,
                    channel_id: ChannelId::PRIMARY,
                    map_epoch: ch.map_epoch,
                    authority_node: ch.authority_node,
                    ingress_gateway_node: owner,
                    ws_endpoint: ep,
                    via_vpc_overflow_relay: true,
                })
            }
            MapScalingMode::DynamicChannelSplit {
                hard_players_per_channel,
                ..
            } => {
                if let Some(pref_cid) = preferred_channel {
                    if let Some(ch) = map.channels.get(&pref_cid) {
                        // Keep explicit party affinity on an active, non-full channel.
                        if ready(ch.channel_id) && !ch.draining && ch.active_players < hard_players_per_channel
                            && director.ingress_pressure(ch.authority_node).is_some()
                        {
                            let ep = director.node_endpoint(ch.authority_node)?.to_owned();
                            return Some(MapEntryRoute {
                                map_id,
                                channel_id: ch.channel_id,
                                map_epoch: ch.map_epoch,
                                authority_node: ch.authority_node,
                                ingress_gateway_node: ch.authority_node,
                                ws_endpoint: ep,
                                via_vpc_overflow_relay: false,
                            });
                        }
                    }
                }
                let ch = map
                    .channels
                    .values()
                    .filter(|c| ready(c.channel_id) && !c.draining && c.active_players < hard_players_per_channel)
                    .filter_map(|c| Some((director.ingress_pressure(c.authority_node)?, c)))
                    .min_by_key(|(busy, c)| (*busy, c.active_players, c.channel_id))?.1;
                let ep = director.node_endpoint(ch.authority_node)?.to_owned();
                Some(MapEntryRoute {
                    map_id,
                    channel_id: ch.channel_id,
                    map_epoch: ch.map_epoch,
                    authority_node: ch.authority_node,
                    ingress_gateway_node: ch.authority_node,
                    ws_endpoint: ep,
                    via_vpc_overflow_relay: false,
                })
            }
        }
    }

    fn isolate_primary_channel(
        &mut self,
        director: &mut ClusterDirector,
        map_id: MapId,
        preferred_node: Option<NodeId>,
        now_ms: u64,
    ) -> Result<TopologyTransition, TopologyControlError> {
        let (shared_node, players, monsters, measured_cpu, max_direct) = {
            let m = self
                .maps
                .get(&map_id)
                .ok_or(TopologyControlError::UnknownMap)?;
            let ch = m
                .channels
                .get(&ChannelId::PRIMARY)
                .ok_or(TopologyControlError::UnknownChannel)?;
            let md = match m.scaling_mode {
                MapScalingMode::SingleWorldFanout {
                    max_direct_public_players,
                    ..
                } => max_direct_public_players,
                MapScalingMode::DynamicChannelSplit {
                    hard_players_per_channel,
                    ..
                } => hard_players_per_channel,
            };
            (
                m.colocated_home_node,
                ch.active_players,
                ch.active_monsters,
                ch.measured_cpu_mcpu,
                md,
            )
        };

        let mut demand = WorkloadDemand::dedicated_open_world_map(
            players.max(16),
            monsters,
            players.max(16).min(max_direct),
        );
        demand.cpu_millicores = demand.cpu_millicores.max(measured_cpu);

        // Try splitting off `shared_node` onto a separate complementary sub-server first;
        // if preferred_node WAS explicitly `Some(shared_node)`, honor operator override.
        let exclude = if preferred_node == Some(shared_node) {
            None
        } else {
            Some(shared_node)
        };
        let dec = director
            .schedule_workload_preferring(demand, preferred_node, exclude, now_ms)
            .map_err(TopologyControlError::ScheduleRejected)?;

        let new_epoch = self.alloc_epoch();
        let ch = self
            .maps
            .get_mut(&map_id)
            .unwrap()
            .channels
            .get_mut(&ChannelId::PRIMARY)
            .unwrap();
        ch.is_dedicated = true;
        ch.map_epoch = new_epoch;
        ch.authority_node = dec.target_node;
        ch.dedicated_lease = Some(dec.lease_id);
        ch.quiet_since_ms = None;

        Ok(TopologyTransition::MapIsolatedToDedicated {
            map_id,
            channel_id: ChannelId::PRIMARY,
            new_map_epoch: new_epoch,
            from_shared_node: shared_node,
            to_dedicated_node: dec.target_node,
            lease_id: dec.lease_id,
        })
    }

    fn remerge_primary_channel(
        &mut self,
        director: &mut ClusterDirector,
        map_id: MapId,
    ) -> Result<TopologyTransition, TopologyControlError> {
        let (former_node, shared_node, old_lease, old_relays) = {
            let m = self
                .maps
                .get(&map_id)
                .ok_or(TopologyControlError::UnknownMap)?;
            let ch = m
                .channels
                .get(&ChannelId::PRIMARY)
                .ok_or(TopologyControlError::UnknownChannel)?;
            if !ch.is_dedicated {
                return Err(TopologyControlError::AlreadyInTargetState);
            }
            (
                ch.authority_node,
                m.colocated_home_node,
                ch.dedicated_lease,
                ch.vpc_relays.clone(),
            )
        };

        for r in old_relays {
            let _ = director.release_lease(r.lease_id);
        }
        if let Some(lid) = old_lease {
            let _ = director.release_lease(lid);
        }

        let new_epoch = self.alloc_epoch();
        let ch = self
            .maps
            .get_mut(&map_id)
            .unwrap()
            .channels
            .get_mut(&ChannelId::PRIMARY)
            .unwrap();
        ch.is_dedicated = false;
        ch.map_epoch = new_epoch;
        ch.authority_node = shared_node;
        ch.dedicated_lease = None;
        ch.vpc_relays.clear();
        ch.quiet_since_ms = None;

        Ok(TopologyTransition::MapRemergedToColocated {
            map_id,
            new_map_epoch: new_epoch,
            from_dedicated_node: former_node,
            to_shared_node: shared_node,
        })
    }

    fn spawn_extra_channel(
        &mut self,
        director: &mut ClusterDirector,
        map_id: MapId,
        preferred_node: Option<NodeId>,
        now_ms: u64,
    ) -> Result<TopologyTransition, TopologyControlError> {
        let (max_ch, soft_p, base_monsters) = {
            let m = self
                .maps
                .get(&map_id)
                .ok_or(TopologyControlError::UnknownMap)?;
            let MapScalingMode::DynamicChannelSplit {
                soft_players_per_channel,
                max_channels,
                ..
            } = m.scaling_mode
            else {
                return Err(TopologyControlError::ModeDoesNotSupportChannels);
            };
            if m.channels.len() as u16 >= max_channels || m.next_channel_num == u16::MAX {
                return Err(TopologyControlError::MaxChannelsReached);
            }
            let mon = m
                .channels
                .get(&ChannelId::PRIMARY)
                .map_or(100, |c| c.active_monsters);
            (max_channels, soft_players_per_channel, mon)
        };
        let _ = max_ch;

        let demand = WorkloadDemand::dedicated_open_world_map(soft_p / 2, base_monsters, soft_p / 2);
        let dec = director
            .schedule_workload_preferring(demand, preferred_node, None, now_ms)
            .map_err(TopologyControlError::ScheduleRejected)?;

        let new_epoch = self.alloc_epoch();
        let map = self.maps.get_mut(&map_id).unwrap();
        let cid = ChannelId(map.next_channel_num);
        map.next_channel_num = map.next_channel_num.saturating_add(1);

        map.channels.insert(
            cid,
            MapChannelInstance {
                channel_id: cid,
                map_epoch: new_epoch,
                is_dedicated: true,
                authority_node: dec.target_node,
                dedicated_lease: Some(dec.lease_id),
                active_players: 0,
                active_monsters: base_monsters,
                measured_cpu_mcpu: 0,
                draining: false,
                empty_since_ms: Some(now_ms),
                quiet_since_ms: None,
                vpc_relays: Vec::new(),
            },
        );

        Ok(TopologyTransition::ChannelSpawned {
            map_id,
            channel_id: cid,
            map_epoch: new_epoch,
            authority_node: dec.target_node,
            lease_id: dec.lease_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::NodeCapacity;

    fn report_load(director: &mut ClusterDirector, node: NodeId, ms: u64, blocked: bool) {
        let hb = infinite_protocol::cluster::EdgeHeartbeatWire {
            node_id: node.0,
            timestamp_ms: ms,
            lifecycle_code: 0,
            reserved_cpu_millicores: if blocked { 2000 } else { 0 },
            measured_cpu_millicores: 0,
            measured_egress_kbps: 0,
            measured_ingress_kbps: 0,
            used_memory_mib: 0,
            active_match_rooms: 0,
            active_gateway_conns: 0,
            reserved_egress_kbps: 0,
        };
        assert!(director.ingest_heartbeat(hb));
    }

    #[test]
    fn relay_failover_preserves_the_authority_and_routes_only_to_the_new_owner() {
        let mut director = ClusterDirector::new(1000);
        let cap = NodeCapacity::standard_2c_5m();
        let map = MapId(11);
        let mut topo = WorldMapTopologyController::default();
        director.register_node(NodeId(1), "ws://authority", cap, 0);
        director.register_node(NodeId(2), "ws://relay", cap, 0);
        topo.register_map(
            map,
            "test",
            MapScalingMode::default_single_world_siege(),
            NodeId(1),
            20,
        );
        let mut obs = MapChannelObservation {
            map_id: map,
            channel_id: ChannelId::PRIMARY,
            active_players: 151,
            active_monsters: 1,
            measured_cpu_mcpu: 1,
        };
        topo.reconcile_auto(&mut director, std::slice::from_ref(&obs), 1);
        let route = |director: &ClusterDirector| topo.route_player_to_map(director, map, None);
        let original = route(&director).unwrap();
        assert_eq!(original.ingress_gateway_node, NodeId(2));
        report_load(&mut director, NodeId(1), 900, false);
        assert_eq!(director.expire_stale_nodes(1001), [NodeId(2)]);
        assert!(route(&director).is_none());
        assert!(
            director
                .recover_offline_gateways(1, 1002, |_| panic!("authority excluded"))
                .is_empty()
        );
        director.register_node(NodeId(3), "ws://new", cap, 1002);
        let moves = director.recover_offline_gateways(1, 1003, |_| true);
        assert_eq!(moves.len(), 1);
        director.register_node(NodeId(2), "ws://old", cap, 1004);
        let new = route(&director).unwrap();
        assert_eq!(new.authority_node, original.authority_node);
        assert_eq!(new.map_epoch, original.map_epoch);
        assert_eq!(new.ws_endpoint, "ws://new");
        obs.active_players = 10;
        let events = topo.reconcile_auto(&mut director, &[obs], 1005);
        assert!(events.iter().any(|e| matches!(
            e,
            TopologyTransition::VpcOverflowRelayReleased {
                relay_node: NodeId(3),
                ..
            }
        )));
    }

    #[test]
    fn pressure_opens_channels_early_only_on_spare_nodes() {
        let map = MapId(70);
        let cap = NodeCapacity::default();
        let mut director = ClusterDirector::new(1000);
        let mut topo = WorldMapTopologyController::default();
        director.register_node(NodeId(1), "ws://first", cap, 0);
        topo.register_map(map, "valley", MapScalingMode::default_dynamic_channels(), NodeId(1), 20);
        let obs = |active_players| MapChannelObservation {
            map_id: map, channel_id: ChannelId::PRIMARY,
            active_players, active_monsters: 20, measured_cpu_mcpu: 200,
        };
        let report = |director: &mut ClusterDirector, t, kbps, cpu| {
            assert!(director.ingest_heartbeat(infinite_protocol::cluster::EdgeHeartbeatWire {
                node_id: 1, timestamp_ms: t, lifecycle_code: 0,
                reserved_cpu_millicores: 0, measured_cpu_millicores: cpu,
                measured_egress_kbps: kbps, measured_ingress_kbps: 0, used_memory_mib: 0,
                active_match_rooms: 0, active_gateway_conns: 60, reserved_egress_kbps: 0,
            }));
        };
        let near = cap.safe_egress_ceiling_kbps() * 4 / 5;
        report(&mut director, 1, near, 0);
        // There is room for a small lease here, but no independent exit.
        assert!(topo.reconcile_auto(&mut director, &[obs(60)], 1).is_empty());
        director.register_node(NodeId(2), "ws://second", cap, 2);
        report(&mut director, 2, near - 1, 0);
        assert!(topo.reconcile_auto(&mut director, &[obs(79)], 2).is_empty());
        report(&mut director, 3, 0, cap.safe_cpu_ceiling_mcpu() * 4 / 5);
        assert!(topo.reconcile_auto(&mut director, &[obs(59)], 3).is_empty());
        assert_eq!(director.channel_soft_limit(NodeId(1), 80, 3), 60);
        report(&mut director, 4, near, 0);
        report_load(&mut director, NodeId(2), 4, true);
        assert!(topo.reconcile_auto(&mut director, &[obs(60)], 4).is_empty());
        report_load(&mut director, NodeId(2), 5, false);
        let transitions = topo.reconcile_auto(&mut director, &[obs(60)], 5);
        assert!(matches!(transitions.as_slice(), [TopologyTransition::ChannelSpawned {
            authority_node: NodeId(2), channel_id: ChannelId(2), ..
        }]));
        assert!(topo.reconcile_auto(&mut director, &[obs(79)], 6).is_empty());
        assert_eq!(topo.route_player_to_map(&director, map, None).unwrap().authority_node, NodeId(2));
        let party = topo.route_player_to_map(&director, map, Some(ChannelId::PRIMARY)).unwrap();
        assert_eq!(party.authority_node, NodeId(1));
        assert_eq!(director.channel_soft_limit(NodeId(1), 80, 1005), 80);
    }

    #[test]
    fn pressure_respects_map_policy_population_and_stale_targets() {
        let map = MapId(71);
        let mut director = ClusterDirector::new(1000);
        for i in 1..=2 {
            director.register_node(NodeId(i), format!("ws://node{i}"), NodeCapacity::default(), 0);
        }
        let mut topo = WorldMapTopologyController::default();
        topo.register_map(map, "valley", MapScalingMode::default_dynamic_channels(), NodeId(1), 20);
        report_load(&mut director, NodeId(1), 1010, true);
        let mut obs = MapChannelObservation {
            map_id: map, channel_id: ChannelId::PRIMARY,
            active_players: 40, active_monsters: 20, measured_cpu_mcpu: 200,
        };
        assert!(topo.reconcile_auto(&mut director, std::slice::from_ref(&obs), 1010).is_empty());
        report_load(&mut director, NodeId(2), 1011, false);
        obs.active_players = 39;
        assert!(topo.reconcile_auto(&mut director, std::slice::from_ref(&obs), 1011).is_empty());
        obs.active_players = 40;
        topo.set_control_policy(map, MapControlPolicy::ManualPinnedColocated).unwrap();
        assert!(topo.reconcile_auto(&mut director, std::slice::from_ref(&obs), 1012).is_empty());
        topo.set_control_policy(map, MapControlPolicy::Auto).unwrap();
        assert_eq!(topo.reconcile_auto(&mut director, &[obs], 1013).len(), 1);
        report_load(&mut director, NodeId(1), 1014, false);
        assert_eq!(director.channel_soft_limit(NodeId(1), 80, 1014), 80);
    }

    #[test]
    fn sustained_arrivals_split_to_another_host_before_pressure_without_moving_parties() {
        let mut d = ClusterDirector::new(15_000);
        for id in 1..=2 {
            d.register_node(NodeId(id), format!("ws://node{id}"), NodeCapacity::default(), 0);
        }
        let mut t = WorldMapTopologyController::default();
        let map = MapId(9);
        let primary = ChannelId::PRIMARY;
        t.register_map(map, "town", MapScalingMode::default_dynamic_channels(), NodeId(1), 20);
        let obs = |active_players| MapChannelObservation {
            map_id: map, channel_id: primary, active_players, active_monsters: 20, measured_cpu_mcpu: 200,
        };
        assert!(t.reconcile_auto(&mut d, &[obs(20)], 0).is_empty());
        assert!(t.reconcile_auto(&mut d, &[obs(40)], 500).is_empty());
        assert!(t.reconcile_auto(&mut d, &[obs(59)], 1_000).is_empty());
        assert!(matches!(t.plan_channel_open(&d, map, 1_000),
            Some(ChannelPlan::Hold { open_at: 60, .. })));
        assert!(matches!(t.plan_channel_open(&d, map, 3_001),
            Some(ChannelPlan::Hold { open_at: 80, .. })));
        let opened = t.reconcile_auto(&mut d, &[obs(60)], 1_050);
        assert!(matches!(opened.as_slice(), [TopologyTransition::ChannelSpawned {
            authority_node: NodeId(2), channel_id: ChannelId(2), ..
        }]));
        assert!(t.reconcile_auto(&mut d, &[obs(78)], 1_500).is_empty());
        assert_eq!(t.route_player_to_map(&d, map, None).unwrap().channel_id, ChannelId(2));
        assert_eq!(t.route_player_to_map(&d, map, Some(primary)).unwrap().channel_id, primary);
        assert!(t.reconcile_auto(&mut d, &[obs(150)], 2_000).is_empty());
        assert_eq!(t.route_player_to_map(&d, map, Some(primary)).unwrap().channel_id, ChannelId(2));
    }

    #[test]
    fn automatic_routing_prefers_healthy_channels_without_splitting_parties() {
        let mut director = ClusterDirector::new(15_000);
        for id in 1..=2 {
            director.register_node(NodeId(id), format!("ws://node{id}"), NodeCapacity::default(), 0);
        }
        let mut topo = WorldMapTopologyController::default();
        let map = MapId(10);
        topo.register_map(map, "cave", MapScalingMode::default_dynamic_channels(), NodeId(1), 20);
        topo.manual_open_channel(&mut director, map, Some(NodeId(2)), 1).unwrap();
        report_load(&mut director, NodeId(1), 2, true);
        let route = |director: &ClusterDirector, preferred| {
            topo.route_player_to_map(director, map, preferred).unwrap().authority_node
        };
        assert_eq!(route(&director, None), NodeId(2));
        assert_eq!(route(&director, Some(ChannelId::PRIMARY)), NodeId(1));
        report_load(&mut director, NodeId(1), 3, false);
        assert_eq!(route(&director, None), NodeId(1));
        director.begin_draining_node(NodeId(1), 4);
        assert_eq!(route(&director, Some(ChannelId::PRIMARY)), NodeId(2));
    }

    #[test]
    fn siege_map_auto_isolates_and_borrows_5m_pipes_from_rpg_nodes_for_400_players() {
        let cap = NodeCapacity::standard_2c_5m();
        let mut director = ClusterDirector::new(15_000);
        // Node 1: Shared Main-World Co-located Host
        director.register_node(NodeId(1), "ws://10.0.0.1:8002", cap, 1000);
        // Node 2: Dedicated candidate CVM
        director.register_node(NodeId(2), "ws://10.0.0.2:8002", cap, 1000);
        // Node 3 & Node 4: Running heavy *Defense of Athena* RPG rooms (High CPU ~60%, ~80% of 5M BW idle!)
        director.register_node(NodeId(3), "ws://10.0.0.3:8002", cap, 1000);
        director.register_node(NodeId(4), "ws://10.0.0.4:8002", cap, 1000);
        let athena = WorkloadDemand::hero_defense_athena(4, 600);
        assert_eq!(
            director.schedule_workload_preferring(athena, Some(NodeId(3)), None, 1000).unwrap().target_node,
            NodeId(3)
        );
        assert_eq!(
            director.schedule_workload_preferring(athena, Some(NodeId(3)), None, 1005).unwrap().target_node,
            NodeId(3)
        );
        assert_eq!(
            director.schedule_workload_preferring(athena, Some(NodeId(4)), None, 1010).unwrap().target_node,
            NodeId(4)
        );
        assert_eq!(
            director.schedule_workload_preferring(athena, Some(NodeId(4)), None, 1015).unwrap().target_node,
            NodeId(4)
        );

        let mut topo = WorldMapTopologyController::default();
        let siege_map = MapId(900);
        topo.register_map(
            siege_map,
            "沙巴克皇宫",
            MapScalingMode::default_single_world_siege(),
            NodeId(1),
            50,
        );
        assert_eq!(topo.map_policy(siege_map), Some(MapControlPolicy::Auto));

        // Step 1 (Decision #5): While `active_players == 400 > 0`, Auto policy NEVER migrates
        // authority off Node 1 (preserving live World Boss HP / drops / timers!), and instead
        // borrows 10 VPC overflow relay slices (`250` overflow players) from Node 3 & Node 4!
        let populated_transitions = topo.reconcile_auto(
            &mut director,
            &[MapChannelObservation {
                map_id: siege_map,
                channel_id: ChannelId::PRIMARY,
                active_players: 400,
                active_monsters: 50,
                measured_cpu_mcpu: 620,
            }],
            2000,
        );
        assert!(
            !populated_transitions
                .iter()
                .any(|t| matches!(t, TopologyTransition::MapIsolatedToDedicated { .. })),
            "Decision #5: populated persistent map must not auto-migrate authority host"
        );
        let relay_count = populated_transitions
            .iter()
            .filter(|t| {
                matches!(
                    t,
                    TopologyTransition::VpcOverflowRelayAdded {
                        relay_node: NodeId(3) | NodeId(4),
                        ..
                    }
                )
            })
            .count();
        assert_eq!(relay_count, 10);

        // Player #401 routes to Authority Node 1 via a borrowed 5M public pipe on Node 3 or Node 4!
        let route = topo.route_player_to_map(&director, siege_map, None).unwrap();
        assert_eq!(route.channel_id, ChannelId::PRIMARY);
        assert_eq!(route.authority_node, NodeId(1));
        assert!(matches!(route.ingress_gateway_node, NodeId(3) | NodeId(4)));
        assert!(route.via_vpc_overflow_relay);
        report_load(&mut director, route.ingress_gateway_node, 2100, true);
        let alternate = topo.route_player_to_map(&director, siege_map, None).unwrap();
        assert_ne!(alternate.ingress_gateway_node, route.ingress_gateway_node);
        assert_eq!(alternate.authority_node, route.authority_node);
        report_load(&mut director, route.ingress_gateway_node, 2200, false);

        // Step 2: When empty (`active_players == 0`) with hot world/monster CPU, Auto policy
        // safely isolates authority onto dedicated Node 2!
        let empty_hot_tr = topo.reconcile_auto(
            &mut director,
            &[MapChannelObservation {
                map_id: siege_map,
                channel_id: ChannelId::PRIMARY,
                active_players: 0,
                active_monsters: 50,
                measured_cpu_mcpu: 700,
            }],
            5000,
        );
        assert!(empty_hot_tr.iter().any(|t| matches!(
            t,
            TopologyTransition::MapIsolatedToDedicated {
                map_id: MapId(900),
                from_shared_node: NodeId(1),
                to_dedicated_node: NodeId(2),
                ..
            }
        )));

        // Step 3 (Decision #5): While 5 players remain online, Auto policy must NOT remerge/wipe Node 2!
        let _ = topo.reconcile_auto(
            &mut director,
            &[MapChannelObservation {
                map_id: siege_map,
                channel_id: ChannelId::PRIMARY,
                active_players: 5,
                active_monsters: 20,
                measured_cpu_mcpu: 40,
            }],
            10_000,
        );
        let populated_quiet = topo.reconcile_auto(
            &mut director,
            &[MapChannelObservation {
                map_id: siege_map,
                channel_id: ChannelId::PRIMARY,
                active_players: 5,
                active_monsters: 20,
                measured_cpu_mcpu: 40,
            }],
            320_000,
        );
        assert!(
            !populated_quiet
                .iter()
                .any(|t| matches!(t, TopologyTransition::MapRemergedToColocated { .. })),
            "Decision #5: dedicated persistent map must not remerge while players are online"
        );

        // Once `active_players == 0` for >= cooldown, Auto policy cleanly folds back into Node 1!
        let _ = topo.reconcile_auto(
            &mut director,
            &[MapChannelObservation {
                map_id: siege_map,
                channel_id: ChannelId::PRIMARY,
                active_players: 0,
                active_monsters: 20,
                measured_cpu_mcpu: 40,
            }],
            330_000,
        );
        let fold_transitions = topo.reconcile_auto(
            &mut director,
            &[MapChannelObservation {
                map_id: siege_map,
                channel_id: ChannelId::PRIMARY,
                active_players: 0,
                active_monsters: 20,
                measured_cpu_mcpu: 40,
            }],
            650_000,
        );
        assert!(fold_transitions
            .iter()
            .any(|t| matches!(t, TopologyTransition::MapRemergedToColocated { map_id: MapId(900), .. })));
        assert_eq!(director.node_snapshot(NodeId(2)).unwrap().active_matches, 0);
    }

    #[test]
    fn leveling_cave_auto_splits_channels_and_supports_manual_overrides() {
        let cap = NodeCapacity::standard_2c_5m();
        let mut director = ClusterDirector::new(15_000);
        for id in 1..=4 {
            director.register_node(NodeId(id), format!("ws://10.0.0.{id}:8002"), cap, 1000);
        }

        let mut topo = WorldMapTopologyController::default();
        let cave = MapId(205);
        topo.register_map(
            cave,
            "魔龙练级谷",
            MapScalingMode::default_dynamic_channels(),
            NodeId(1),
            800,
        );

        // Manual operator pre-isolation onto Node 3 before prime-time event!
        let manual_tr = topo
            .manual_isolate_map(&mut director, cave, Some(NodeId(3)), 1500)
            .unwrap();
        assert!(matches!(
            manual_tr,
            TopologyTransition::MapIsolatedToDedicated {
                to_dedicated_node: NodeId(3),
                ..
            }
        ));
        assert_eq!(
            topo.map_policy(cave),
            Some(MapControlPolicy::ManualPinnedDedicated {
                preferred_node: Some(NodeId(3))
            })
        );

        // Line 1 hits 85 players (>= 80 soft cap) -> automatically spawns Line 2 (`ChannelId(2)`)!
        let auto_tr = topo.reconcile_auto(
            &mut director,
            &[MapChannelObservation {
                map_id: cave,
                channel_id: ChannelId::PRIMARY,
                active_players: 85,
                active_monsters: 800,
                measured_cpu_mcpu: 520,
            }],
            2000,
        );
        assert!(auto_tr.iter().any(|t| matches!(
            t,
            TopologyTransition::ChannelSpawned {
                map_id: MapId(205),
                channel_id: ChannelId(2),
                ..
            }
        )));

        // New solo entrant automatically routes to fresher Line 2, while party member requesting Line 1 joins Line 1!
        let auto_route = topo.route_player_to_map(&director, cave, None).unwrap();
        assert_eq!(auto_route.channel_id, ChannelId(2));
        let party_route = topo
            .route_player_to_map(&director, cave, Some(ChannelId::PRIMARY))
            .unwrap();
        assert_eq!(party_route.channel_id, ChannelId::PRIMARY);

        // Manual drain of empty Line 2 retires it immediately.
        let retired = topo
            .manual_drain_channel(&mut director, cave, ChannelId(2))
            .unwrap();
        assert!(matches!(
            retired,
            Some(TopologyTransition::ChannelRetired {
                channel_id: ChannelId(2),
                ..
            })
        ));
    }
}
