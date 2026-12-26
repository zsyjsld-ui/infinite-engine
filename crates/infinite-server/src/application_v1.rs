//! Shard lifecycle interface for applications.
#![doc = include_str!("application_v1.md")]

pub use crate::battle_application::{ApplicationClose, OwnerProjection, PrivateDeltaEnvelope};
pub use infinite_core::{EntityId, GridPosition, InteractionPolicy, MapWork, ResourceState};
pub use infinite_protocol::{
    application::{PayloadRequest, Reply as AppReply, Request},
    battle::ExtendedBattleInput,
};
pub use infinite_runtime::{BattleRuntime, ControlToken};

/// Strict, statically bound policy. Implement all callbacks on the same state owner.
/// See the module documentation for callback ordering and lifetime guarantees.
pub trait RealmV1: Send {
    fn retain_disconnected(
        &mut self,
        rt: &mut BattleRuntime,
        token: ControlToken,
        entity: EntityId,
    ) -> Option<std::time::Instant>;
    fn has_disconnected_simulation(&self) -> bool;
    fn disconnected_deadline(
        &self,
        token: ControlToken,
        entity: EntityId,
    ) -> Option<std::time::Instant>;
    fn expire_disconnected(
        &mut self,
        rt: &mut BattleRuntime,
        token: ControlToken,
        entity: EntityId,
    ) -> Result<(), String>;
    fn take_session_close(&mut self) -> Option<ControlToken>;
    fn take_session_close_with_reason(
        &mut self,
    ) -> Option<(ControlToken, Option<ApplicationClose>)>;
    fn observe_battle_input(
        &mut self,
        rt: &BattleRuntime,
        account: u64,
        sequence: u64,
        input: ExtendedBattleInput,
    );
    fn near_motion_radius(&self) -> Option<u32>;
    fn initialize(&mut self, runtime: &mut BattleRuntime) -> Result<(), String>;
    fn preferred_spawn_position(&self, account: u64) -> Option<GridPosition>;
    fn initial_resource(&self, account: u64) -> Option<ResourceState>;
    fn interaction_policy(&mut self) -> Option<&mut dyn InteractionPolicy>;
    fn map_work(&self) -> MapWork;
    fn before_step(
        &mut self,
        runtime: &mut BattleRuntime,
        _players: &[EntityId],
    ) -> Result<(), String>;
    fn can_spawn(&self, _count: usize) -> bool;
    fn born(&mut self, entities: &[EntityId]) -> Result<(), String>;
    fn joined(&mut self, _account: u64, _entity: EntityId) -> Result<(), String>;
    fn admit_session(
        &mut self,
        runtime: &mut BattleRuntime,
        account: u64,
        token: ControlToken,
        entity: EntityId,
    ) -> Result<bool, String>;
    fn session_detaching(
        &mut self,
        runtime: &mut BattleRuntime,
        token: ControlToken,
        entity: EntityId,
    ) -> Result<(), String>;
    fn restore_cold_player(
        &self,
        runtime: &mut BattleRuntime,
        _account: u64,
        token: ControlToken,
    ) -> Result<(), String>;
    fn session_closed(&mut self, token: ControlToken, entity: EntityId) -> Result<(), String>;
    fn before_commands(&mut self, runtime: &mut BattleRuntime) -> Result<(), String>;
    fn account_request(
        &mut self,
        runtime: &mut BattleRuntime,
        account: u64,
        token: ControlToken,
        request: Request,
    ) -> Result<AppReply, String>;
    fn account_payload_request(
        &mut self,
        runtime: &mut BattleRuntime,
        account: u64,
        token: ControlToken,
        request: PayloadRequest,
    ) -> Result<AppReply, String>;
    fn handle_extended_battle_input(
        &mut self,
        runtime: &mut BattleRuntime,
        account: u64,
        token: ControlToken,
        sequence: u64,
        input: ExtendedBattleInput,
    ) -> Result<(), u8>;
    fn observe(&mut self, runtime: &BattleRuntime) -> Result<(), String>;
    fn drain_private_deltas(&mut self, account: u64, out: &mut Vec<PrivateDeltaEnvelope>);
    /// Opt in to short, bounded pacing of large non-urgent updates when
    /// many receivers are backed up. The default preserves immediate delivery.
    /// Eligibility is advisory. Snapshots are exempt and FIFO is preserved.
    fn private_bulk(&self, _delta: &PrivateDeltaEnvelope) -> bool { false }
    fn projections(&self) -> &[OwnerProjection];
}

/// Attach v1 gameplay to the engine with a single, statically checked bridge.
#[macro_export]
macro_rules! bind_realm_v1 {
    ($app:ty) => {
        const _: () = {
            use $crate::application_v1::*;
            impl $crate::battle_application::BattleApplication for $app {
                fn retain_disconnected(
                    &mut self,
                    rt: &mut BattleRuntime,
                    token: ControlToken,
                    entity: EntityId,
                ) -> Option<std::time::Instant> {
                    <$app as $crate::application_v1::RealmV1>::retain_disconnected(self, rt, token, entity)
                }
                fn has_disconnected_simulation(&self) -> bool {
                    <$app as $crate::application_v1::RealmV1>::has_disconnected_simulation(self)
                }
                fn disconnected_deadline(
                    &self,
                    token: ControlToken,
                    entity: EntityId,
                ) -> Option<std::time::Instant> {
                    <$app as $crate::application_v1::RealmV1>::disconnected_deadline(self, token, entity)
                }
                fn expire_disconnected(
                    &mut self,
                    rt: &mut BattleRuntime,
                    token: ControlToken,
                    entity: EntityId,
                ) -> Result<(), String> {
                    <$app as $crate::application_v1::RealmV1>::expire_disconnected(self, rt, token, entity)
                }
                fn take_session_close(&mut self) -> Option<ControlToken> {
                    <$app as $crate::application_v1::RealmV1>::take_session_close(self)
                }
                fn take_session_close_with_reason(
                    &mut self,
                ) -> Option<(ControlToken, Option<ApplicationClose>)> {
                    <$app as $crate::application_v1::RealmV1>::take_session_close_with_reason(self)
                }
                fn observe_battle_input(
                    &mut self,
                    rt: &BattleRuntime,
                    account: u64,
                    sequence: u64,
                    input: ExtendedBattleInput,
                ) {
                    <$app as $crate::application_v1::RealmV1>::observe_battle_input(
                        self, rt, account, sequence, input,
                    )
                }
                fn near_motion_radius(&self) -> Option<u32> {
                    <$app as $crate::application_v1::RealmV1>::near_motion_radius(self)
                }
                fn initialize(&mut self, runtime: &mut BattleRuntime) -> Result<(), String> {
                    <$app as $crate::application_v1::RealmV1>::initialize(self, runtime)
                }
                fn preferred_spawn_position(&self, account: u64) -> Option<GridPosition> {
                    <$app as $crate::application_v1::RealmV1>::preferred_spawn_position(self, account)
                }
                fn initial_resource(&self, account: u64) -> Option<ResourceState> {
                    <$app as $crate::application_v1::RealmV1>::initial_resource(self, account)
                }
                fn interaction_policy(&mut self) -> Option<&mut dyn InteractionPolicy> {
                    <$app as $crate::application_v1::RealmV1>::interaction_policy(self)
                }
                fn map_work(&self) -> MapWork {
                    <$app as $crate::application_v1::RealmV1>::map_work(self)
                }
                fn before_step(
                    &mut self,
                    runtime: &mut BattleRuntime,
                    _players: &[EntityId],
                ) -> Result<(), String> {
                    <$app as $crate::application_v1::RealmV1>::before_step(self, runtime, _players)
                }
                fn can_spawn(&self, _count: usize) -> bool {
                    <$app as $crate::application_v1::RealmV1>::can_spawn(self, _count)
                }
                fn born(&mut self, entities: &[EntityId]) -> Result<(), String> {
                    <$app as $crate::application_v1::RealmV1>::born(self, entities)
                }
                fn joined(&mut self, _account: u64, _entity: EntityId) -> Result<(), String> {
                    <$app as $crate::application_v1::RealmV1>::joined(self, _account, _entity)
                }
                fn admit_session(
                    &mut self,
                    runtime: &mut BattleRuntime,
                    account: u64,
                    token: ControlToken,
                    entity: EntityId,
                ) -> Result<bool, String> {
                    <$app as $crate::application_v1::RealmV1>::admit_session(self, runtime, account, token, entity)
                }
                fn session_detaching(
                    &mut self,
                    runtime: &mut BattleRuntime,
                    token: ControlToken,
                    entity: EntityId,
                ) -> Result<(), String> {
                    <$app as $crate::application_v1::RealmV1>::session_detaching(self, runtime, token, entity)
                }
                fn restore_cold_player(
                    &self,
                    runtime: &mut BattleRuntime,
                    _account: u64,
                    token: ControlToken,
                ) -> Result<(), String> {
                    <$app as $crate::application_v1::RealmV1>::restore_cold_player(self, runtime, _account, token)
                }
                fn session_closed(
                    &mut self,
                    token: ControlToken,
                    entity: EntityId,
                ) -> Result<(), String> {
                    <$app as $crate::application_v1::RealmV1>::session_closed(self, token, entity)
                }
                fn before_commands(&mut self, runtime: &mut BattleRuntime) -> Result<(), String> {
                    <$app as $crate::application_v1::RealmV1>::before_commands(self, runtime)
                }
                fn account_request(
                    &mut self,
                    runtime: &mut BattleRuntime,
                    account: u64,
                    token: ControlToken,
                    request: Request,
                ) -> Result<AppReply, String> {
                    <$app as $crate::application_v1::RealmV1>::account_request(
                        self, runtime, account, token, request,
                    )
                }
                fn account_payload_request(
                    &mut self,
                    runtime: &mut BattleRuntime,
                    account: u64,
                    token: ControlToken,
                    request: PayloadRequest,
                ) -> Result<AppReply, String> {
                    <$app as $crate::application_v1::RealmV1>::account_payload_request(
                        self, runtime, account, token, request,
                    )
                }
                fn handle_extended_battle_input(
                    &mut self,
                    runtime: &mut BattleRuntime,
                    account: u64,
                    token: ControlToken,
                    sequence: u64,
                    input: ExtendedBattleInput,
                ) -> Result<(), u8> {
                    <$app as $crate::application_v1::RealmV1>::handle_extended_battle_input(
                        self, runtime, account, token, sequence, input,
                    )
                }
                fn observe(&mut self, runtime: &BattleRuntime) -> Result<(), String> {
                    <$app as $crate::application_v1::RealmV1>::observe(self, runtime)
                }
                fn drain_private_deltas(
                    &mut self,
                    account: u64,
                    out: &mut Vec<PrivateDeltaEnvelope>,
                ) {
                    <$app as $crate::application_v1::RealmV1>::drain_private_deltas(self, account, out)
                }
                fn private_bulk(&self, delta: &PrivateDeltaEnvelope) -> bool {
                    <$app as $crate::application_v1::RealmV1>::private_bulk(self, delta)
                }
                fn projections(&self) -> &[OwnerProjection] {
                    <$app as $crate::application_v1::RealmV1>::projections(self)
                }
            }
        };
    };
}

mod admission;
pub use admission::{AdmissionV1, SessionV1, install_admission};
pub use crate::multi_room_daemon::{ClientAddressPolicy, TickPressure, TickSample};
