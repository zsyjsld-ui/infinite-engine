//! Multi-server cooperation, complementary 2D `(CPU, Bandwidth)` bin-packing scheduler,
//! liquid MMORPG gateway rebalancing, and Warcraft III RPG workload profiles for Infinite Engine.

#![forbid(unsafe_code)]

pub mod federation;
pub mod pack_manifest;
pub mod scheduler;
#[cfg(feature = "persistence")]
pub use scheduler::durable;
pub mod telemetry;
pub mod ticket;
pub mod workload;
pub mod world_topology;

pub use pack_manifest::{
    BlockedCellRect, GamePackManifest, PackLaneSpec, PackManifestError, PackMapSpec,
    PackRulesSpec, PackTowerSpec, PackWaveSpec,
};

pub use world_topology::{
    AutoMapThresholds, ChannelId, MapChannelInstance, MapChannelObservation, MapControlPolicy,
    MapEntryRoute, MapId, MapScalingMode, TopologyControlError, TopologyTransition,
    VpcOverflowRelay, WorldMapTopologyController,
};

pub use federation::{
    CrossRealmQueueTicket, FederatedNodeOffer, FederationAuthError, FederationHub,
    FederationPeerRegistry, FormedFederatedMatch, HomeRealmSovereignVault, HomeRewardPolicy,
    HostContributionQuota, NormalizedGuestStats, PeerRealmEntry, RealmTrustTier,
    SovereignHomeCredit, SovereignRedeemError, StatClampEnvelope,
};

pub use scheduler::{
    ClusterAutoscaleAdvice, ClusterBottleneck, ClusterDirector, ClusterUtilizationSummary,
    ComplementaryScore, GatewayMigrationMove, HostedLease, LeaseId, PlacementDecision,
    EgressShare, ScheduleRejectReason, SharedEgressStatus,
};
pub use telemetry::{NodeCapacity, NodeId, NodeLifecycle, NodeSnapshot, SlidingBandwidthMeter};
pub use ticket::{
    ClusterPlacementTicket, MatchSettlementReceipt, PlayerSettlementReward, SettlementDisposition,
    SettlementError, SettlementLedger, TicketVerifyError,
};
pub use workload::{GameArchetype, ResourceQuadrant, WorkloadDemand};
