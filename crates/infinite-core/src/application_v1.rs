//! Combat settlement interface for applications.
#![doc = include_str!("application_v1.md")]

pub use crate::{
    ApplicationCastRequest, ApplicationCastSnapshot, ApplicationTreatment,
    ApplicationTreatmentRequest, CastDamageQuote, CastImpact, DamageBreakdown, DamageOutcome,
    DamageRuleRejected, EntityId, HitRecovery, HitSettlementExt, Interaction, InteractionOutcome,
    TreatmentCommit, World,
};
pub use std::num::NonZeroU32;

/// Strict, statically bound policy. Implement all callbacks on the same state owner.
/// See the module documentation for callback ordering and lifetime guarantees.
pub trait CombatV1: Send {
    fn cast_resource_cost(&self, cast: ApplicationCastRequest, base: u32) -> u32;
    fn cast_resource_committed(&self, cast: ApplicationCastRequest, base: u32, paid: u32);
    fn may_reflect(&self) -> bool;
    fn reflected_damage(&self, world: &World, hit: Interaction, primary: DamageOutcome) -> u32;
    fn blocks_action_input(&self, source: EntityId, now_ms: u64) -> bool;
    fn prepare_damage(
        &self,
        world: &World,
        hit: Interaction,
        amount: NonZeroU32,
    ) -> Result<NonZeroU32, DamageRuleRejected>;
    fn prefer_aim_target(&self, _world: &World, candidate: EntityId, current: EntityId) -> bool;
    fn permits(&self, world: &World, interaction: Interaction) -> bool;
    fn permits_cast(&self, world: &World, interaction: Interaction, flags: u8) -> bool;
    fn treatment(
        &mut self,
        world: &World,
        request: ApplicationTreatmentRequest,
    ) -> Result<ApplicationTreatment, DamageRuleRejected>;
    fn committed_treatment(&mut self, _world: &World, commit: TreatmentCommit);
    fn treatment_candidate(
        &self,
        world: &World,
        source: EntityId,
        target: EntityId,
        range: u32,
        _at_ms: u64,
    ) -> Option<u64>;
    fn snapshot_cast(
        &self,
        world: &World,
        cast: ApplicationCastRequest,
    ) -> Result<Option<ApplicationCastSnapshot>, DamageRuleRejected>;
    fn permits_early_repeat(&self, source: EntityId, skill: u16) -> bool;
    fn requires_previous_flight_settled(&self, source: EntityId, skill: u16) -> bool;
    fn snapshot_cast_with_cadence(
        &self,
        world: &World,
        cast: ApplicationCastRequest,
        early_repeat: bool,
    ) -> Result<Option<ApplicationCastSnapshot>, DamageRuleRejected>;
    fn committed_cast(
        &mut self,
        world: &World,
        interaction: Interaction,
        cast: Option<CastImpact<'_>>,
        outcome: InteractionOutcome,
    );
    fn resolve_hit_damage(
        &self,
        world: &World,
        interaction: Interaction,
        cast: Option<CastImpact<'_>>,
        base_damage: NonZeroU32,
    ) -> Result<(CastDamageQuote, Option<DamageBreakdown>), DamageRuleRejected>;
    fn cast_recovery(
        &self,
        world: &World,
        interaction: Interaction,
        cast: CastImpact<'_>,
        primary: DamageOutcome,
    ) -> HitRecovery;
    fn resolve_hit_side_effects(
        &self,
        world: &World,
        interaction: Interaction,
        cast: Option<CastImpact<'_>>,
        primary: DamageOutcome,
        breakdown: Option<DamageBreakdown>,
    ) -> HitSettlementExt;
}

/// Attach v1 gameplay to the engine with a single, statically checked bridge.
#[macro_export]
macro_rules! bind_combat_v1 {
    ($app:ty) => {
        const _: () = {
            use $crate::application_v1::*;
            impl $crate::InteractionPolicy for $app {
                fn cast_resource_cost(&self, cast: ApplicationCastRequest, base: u32) -> u32 {
                    <$app as $crate::application_v1::CombatV1>::cast_resource_cost(self, cast, base)
                }
                fn cast_resource_committed(
                    &self,
                    cast: ApplicationCastRequest,
                    base: u32,
                    paid: u32,
                ) {
                    <$app as $crate::application_v1::CombatV1>::cast_resource_committed(self, cast, base, paid)
                }
                fn may_reflect(&self) -> bool {
                    <$app as $crate::application_v1::CombatV1>::may_reflect(self)
                }
                fn reflected_damage(
                    &self,
                    world: &World,
                    hit: Interaction,
                    primary: DamageOutcome,
                ) -> u32 {
                    <$app as $crate::application_v1::CombatV1>::reflected_damage(self, world, hit, primary)
                }
                fn blocks_action_input(&self, source: EntityId, now_ms: u64) -> bool {
                    <$app as $crate::application_v1::CombatV1>::blocks_action_input(self, source, now_ms)
                }
                fn prepare_damage(
                    &self,
                    world: &World,
                    hit: Interaction,
                    amount: NonZeroU32,
                ) -> Result<NonZeroU32, DamageRuleRejected> {
                    <$app as $crate::application_v1::CombatV1>::prepare_damage(self, world, hit, amount)
                }
                fn prefer_aim_target(
                    &self,
                    _world: &World,
                    candidate: EntityId,
                    current: EntityId,
                ) -> bool {
                    <$app as $crate::application_v1::CombatV1>::prefer_aim_target(self, _world, candidate, current)
                }
                fn permits(&self, world: &World, interaction: Interaction) -> bool {
                    <$app as $crate::application_v1::CombatV1>::permits(self, world, interaction)
                }
                fn permits_cast(&self, world: &World, interaction: Interaction, flags: u8) -> bool {
                    <$app as $crate::application_v1::CombatV1>::permits_cast(self, world, interaction, flags)
                }
                fn treatment(
                    &mut self,
                    world: &World,
                    request: ApplicationTreatmentRequest,
                ) -> Result<ApplicationTreatment, DamageRuleRejected> {
                    <$app as $crate::application_v1::CombatV1>::treatment(self, world, request)
                }
                fn committed_treatment(&mut self, _world: &World, commit: TreatmentCommit) {
                    <$app as $crate::application_v1::CombatV1>::committed_treatment(self, _world, commit)
                }
                fn treatment_candidate(
                    &self,
                    world: &World,
                    source: EntityId,
                    target: EntityId,
                    range: u32,
                    _at_ms: u64,
                ) -> Option<u64> {
                    <$app as $crate::application_v1::CombatV1>::treatment_candidate(
                        self, world, source, target, range, _at_ms,
                    )
                }
                fn snapshot_cast(
                    &self,
                    world: &World,
                    cast: ApplicationCastRequest,
                ) -> Result<Option<ApplicationCastSnapshot>, DamageRuleRejected> {
                    <$app as $crate::application_v1::CombatV1>::snapshot_cast(self, world, cast)
                }
                fn permits_early_repeat(&self, source: EntityId, skill: u16) -> bool {
                    <$app as $crate::application_v1::CombatV1>::permits_early_repeat(self, source, skill)
                }
                fn requires_previous_flight_settled(&self, source: EntityId, skill: u16) -> bool {
                    <$app as $crate::application_v1::CombatV1>::requires_previous_flight_settled(
                        self, source, skill,
                    )
                }
                fn snapshot_cast_with_cadence(
                    &self,
                    world: &World,
                    cast: ApplicationCastRequest,
                    early_repeat: bool,
                ) -> Result<Option<ApplicationCastSnapshot>, DamageRuleRejected> {
                    <$app as $crate::application_v1::CombatV1>::snapshot_cast_with_cadence(
                        self,
                        world,
                        cast,
                        early_repeat,
                    )
                }
                fn committed_cast(
                    &mut self,
                    world: &World,
                    interaction: Interaction,
                    cast: Option<CastImpact<'_>>,
                    outcome: InteractionOutcome,
                ) {
                    <$app as $crate::application_v1::CombatV1>::committed_cast(
                        self,
                        world,
                        interaction,
                        cast,
                        outcome,
                    )
                }
                fn resolve_hit_damage(
                    &self,
                    world: &World,
                    interaction: Interaction,
                    cast: Option<CastImpact<'_>>,
                    base_damage: NonZeroU32,
                ) -> Result<(CastDamageQuote, Option<DamageBreakdown>), DamageRuleRejected>
                {
                    <$app as $crate::application_v1::CombatV1>::resolve_hit_damage(
                        self,
                        world,
                        interaction,
                        cast,
                        base_damage,
                    )
                }
                fn cast_recovery(
                    &self,
                    world: &World,
                    interaction: Interaction,
                    cast: CastImpact<'_>,
                    primary: DamageOutcome,
                ) -> HitRecovery {
                    <$app as $crate::application_v1::CombatV1>::cast_recovery(
                        self,
                        world,
                        interaction,
                        cast,
                        primary,
                    )
                }
                fn resolve_hit_side_effects(
                    &self,
                    world: &World,
                    interaction: Interaction,
                    cast: Option<CastImpact<'_>>,
                    primary: DamageOutcome,
                    breakdown: Option<DamageBreakdown>,
                ) -> HitSettlementExt {
                    <$app as $crate::application_v1::CombatV1>::resolve_hit_side_effects(
                        self,
                        world,
                        interaction,
                        cast,
                        primary,
                        breakdown,
                    )
                }
            }
        };
    };
}

pub use crate::{ActionCadence, CadenceTiming, ShieldProfile, ShieldBreakFloor, ShieldSpec, SpawnGroupId, MotionLodPolicy, IntegerSlide, slide_integer};
