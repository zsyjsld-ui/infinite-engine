#![forbid(unsafe_code)]
#[cfg(not(target_arch="wasm32"))]
pub use infinite_runtime::diagnostics;

pub mod asset;
pub mod machine;
pub mod resources;
pub mod wire;
pub mod service;
pub mod battle_service;
pub mod visibility;
pub mod application;
pub mod battle_application;
pub mod guard_session;
pub mod world_host;
pub mod cluster_edge;
pub mod sovereign_store;
pub mod critical_store;
pub mod transfer;
pub mod quorum;
pub mod owner;
pub mod settlement_outbox;
pub mod world_worker_pool;
pub mod pack_loader;
pub mod edge_http;
#[cfg(feature = "webtransport")]
pub mod webtransport_gateway;
mod adaptive;
mod capacity;
mod deployment;
mod node_limits;
mod slow_frame;
pub use deployment::DeploymentProfile;
pub use capacity::{
    CapacityAssessment, CapacityDiagnostics, CapacityPressure, CapacityReport, QuicSummary,
    ArchiveMemory, ShardPeaks, ShardSample, StorageHealth, StoragePhase,
};
mod egress;
pub use egress::{BandwidthNotice, BandwidthState, EgressHealth, EgressReplay, MotionQuality};
mod edge_outbox;
#[cfg(feature = "webtransport")]
mod datagram_health;
pub use adaptive::TickHealth;
pub mod multi_room_daemon;
mod application_requests;

pub use edge_http::{
    EdgeHttpBody, EdgeHttpHandler, EdgeHttpRequest, EdgeHttpResponse, async_http_handler,
    guess_mime_type, sync_http_handler,
};
pub use multi_room_daemon::{
    AdmissionStats, CombatQueueStats, DirectMapSessionGrant, InboundRateLimitConfig, IngressStats, PackingEffort, PackingStats, UnifiedEdgeConfig, UnifiedEdgeHost,
};
pub use world_worker_pool::{OfflineArchive, OfflineArchiveStats, WorldShardSpec};

pub mod application_v1;
