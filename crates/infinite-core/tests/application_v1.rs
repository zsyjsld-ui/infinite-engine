use infinite_core::application_v1::*;
use infinite_core::{CadenceGrace, InteractionPolicy, Tick};
#[test]
fn repeated_reductions_respect_the_initial_floor_and_reset_after_recast() {
    let mut c = ActionCadence::new(CadenceGrace {
        maximum: 0,
        divisor: NonZeroU32::new(10).unwrap(),
    });
    let timing = CadenceTiming {
        cooldown: 1000,
        recovery: None,
    };
    c.accept_authorized(2, timing, Tick(100)).unwrap();
    for now in [150, 160, 170] {
        c.reduce_pending(Tick(now), |key, _, _| (key == 2).then_some((400, 350)));
    }
    assert_eq!(c.cooldowns()[0].ready, Tick(450));
    assert_eq!(c.original_deadlines(), &[(2, Tick(1100))]);
    c.accept_authorized(2, timing, Tick(451)).unwrap();
    assert!(c.original_deadlines().is_empty());
    assert_eq!(c.cooldowns()[0].ready, Tick(1451));
}

struct PolicyV1 {
    paid: std::cell::Cell<u32>,
}
impl CombatV1 for PolicyV1 {
    fn cast_resource_cost(&self, _cast: ApplicationCastRequest, base: u32) -> u32 {
        base.saturating_sub(1)
    }
    fn cast_resource_committed(&self, _cast: ApplicationCastRequest, _base: u32, paid: u32) {
        self.paid.set(paid)
    }
    fn may_reflect(&self) -> bool {
        false
    }
    fn reflected_damage(&self, _world: &World, _hit: Interaction, _primary: DamageOutcome) -> u32 {
        0
    }
    fn blocks_action_input(&self, _source: EntityId, _now_ms: u64) -> bool {
        false
    }
    fn prepare_damage(
        &self,
        _world: &World,
        _hit: Interaction,
        amount: NonZeroU32,
    ) -> Result<NonZeroU32, DamageRuleRejected> {
        Ok(amount)
    }
    fn prefer_aim_target(&self, _world: &World, _candidate: EntityId, _current: EntityId) -> bool {
        false
    }
    fn permits(&self, _world: &World, _interaction: Interaction) -> bool {
        false
    }
    fn permits_cast(&self, _world: &World, _interaction: Interaction, _flags: u8) -> bool {
        false
    }
    fn treatment(
        &mut self,
        _world: &World,
        _request: ApplicationTreatmentRequest,
    ) -> Result<ApplicationTreatment, DamageRuleRejected> {
        Err(DamageRuleRejected)
    }
    fn committed_treatment(&mut self, _world: &World, _commit: TreatmentCommit) {}
    fn treatment_candidate(
        &self,
        _world: &World,
        _source: EntityId,
        _target: EntityId,
        _range: u32,
        _at_ms: u64,
    ) -> Option<u64> {
        None
    }
    fn snapshot_cast(
        &self,
        _world: &World,
        _cast: ApplicationCastRequest,
    ) -> Result<Option<ApplicationCastSnapshot>, DamageRuleRejected> {
        Ok(None)
    }
    fn permits_early_repeat(&self, _source: EntityId, _skill: u16) -> bool {
        false
    }
    fn requires_previous_flight_settled(&self, _source: EntityId, _skill: u16) -> bool {
        false
    }
    fn snapshot_cast_with_cadence(
        &self,
        _world: &World,
        _cast: ApplicationCastRequest,
        _early_repeat: bool,
    ) -> Result<Option<ApplicationCastSnapshot>, DamageRuleRejected> {
        Ok(None)
    }
    fn committed_cast(
        &mut self,
        _world: &World,
        _interaction: Interaction,
        _cast: Option<CastImpact<'_>>,
        _outcome: InteractionOutcome,
    ) {
    }
    fn resolve_hit_damage(
        &self,
        _world: &World,
        _interaction: Interaction,
        _cast: Option<CastImpact<'_>>,
        base_damage: NonZeroU32,
    ) -> Result<(CastDamageQuote, Option<DamageBreakdown>), DamageRuleRejected> {
        Ok((
            CastDamageQuote {
                damage: base_damage,
                hit_status_damage: None,
            },
            None,
        ))
    }
    fn cast_recovery(
        &self,
        _world: &World,
        _interaction: Interaction,
        _cast: CastImpact<'_>,
        _primary: DamageOutcome,
    ) -> HitRecovery {
        HitRecovery::default()
    }
    fn resolve_hit_side_effects(
        &self,
        _world: &World,
        _interaction: Interaction,
        _cast: Option<CastImpact<'_>>,
        _primary: DamageOutcome,
        _breakdown: Option<DamageBreakdown>,
    ) -> HitSettlementExt {
        HitSettlementExt::default()
    }
}
infinite_core::bind_combat_v1!(PolicyV1);

#[test]
fn forwarding_preserves_the_owner_and_separates_cost_from_commit() {
    let policy = PolicyV1 {
        paid: std::cell::Cell::new(0),
    };
    let source = EntityId {
        index: 1,
        generation: 1,
    };
    let cast = ApplicationCastRequest {
        source,
        target: source,
        skill: 2,
        sequence: 3,
        accepted_ms: 5,
    };
    let native: &dyn InteractionPolicy = &policy;
    let amount = native.cast_resource_cost(cast, 7);
    assert_eq!(amount, 6);
    assert_eq!(policy.paid.get(), 0);
    native.cast_resource_committed(cast, 7, amount);
    assert_eq!(policy.paid.get(), 6);
}
