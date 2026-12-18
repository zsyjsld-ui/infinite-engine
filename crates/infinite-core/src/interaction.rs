//! Trusted application eligibility at selection and at the actual settlement.
//! This is not a client-supplied authorization or a replacement health store.
use crate::{DamageOutcome,EffectId,EntityId,HealthOutcome,PeriodicKind,ResourceOutcome,Tick,World};
use std::num::NonZeroU32;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum InteractionTime { SimulationTick(Tick), Milliseconds(u64) }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum InteractionKind {
    Direct { skill:u16 },
    Projectile { skill:u16 },
    Periodic { effect:EffectId,key:u16,kind:PeriodicKind },
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Interaction {
    pub source:EntityId,pub target:EntityId,pub time:InteractionTime,pub kind:InteractionKind,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum InteractionOutcome { Damage(DamageOutcome), Health(HealthOutcome), Resource(ResourceOutcome) }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct DamageRuleRejected;

/// Trusted application data copied once into each admitted action. No network
/// decoding, heap ownership, handles or hidden lifetime obligations. Applications
/// define the layout and must keep its interpretation valid for in-flight casts.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct ApplicationCastSnapshot { pub words:[u32;24] }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct ApplicationCastRequest {
    pub source:EntityId, pub target:EntityId, pub skill:u16,
    pub sequence:u64, pub accepted_ms:u64,
}
/// Scale is selected once from the admitted area rule before settling its hits.
/// Ordinal is the area-hit index or the projectile pellet index. A limited
/// piercing projectile reports its own successful contact index instead.
#[derive(Clone,Copy,Debug)]
pub struct CastImpact<'a> {
    pub snapshot:&'a ApplicationCastSnapshot, pub scale_per_mille:u16, pub ordinal:u32,
}

/// One target's quote before any damage is settled. The optional pulse amount
/// replaces only the damage of an already bound/reserved on-hit status. It
/// cannot create a status, change its key/timing, or reserve additional work.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct CastDamageQuote {
    pub damage:NonZeroU32,
    pub hit_status_damage:Option<NonZeroU32>,
}

/// Requested or actually restored source resources for one committed hit.
/// Recovery never recursively attacks, schedules effects or revives a source.
#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub struct HitRecovery { pub health:u32, pub resource:u32 }

/// Collision-checked knockback or pull requested on a committed hit.
/// If `(direction_x, direction_y) == (0, 0)` and `distance > 0`, runtime pushes
/// the target away from the attacker along `(target - attacker)`.
#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub struct HitDisplacementSpec {
    pub direction_x:i32,
    pub direction_y:i32,
    pub distance:u32,
    pub interrupt_cast:bool,
}

#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub struct HitDisplacementOutcome {
    pub before:crate::GridPosition,
    pub after:crate::GridPosition,
    pub motion_revision:u32,
}

/// Extended atomic on-hit settlement plan (composite damage breakdown, lifesteal,
/// mana/stamina burn, and wall-safe knockback/pull displacement).
#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub struct HitSettlementExt {
    pub breakdown:Option<crate::DamageBreakdown>,
    pub source_recovery:HitRecovery,
    pub target_resource_burn:u32,
    /// Proportion of actual `target_resource_burn` restored to living source resource (`10_000` = 100%).
    pub burn_to_source_bps:u16,
    pub displacement:Option<HitDisplacementSpec>,
}

/// Queries must be pure, bounded and nonblocking. They can run more than once
/// per target: candidate filtering never grants permission for a later hit.
/// `committed` runs once after each successful settlement, including damage
/// fully absorbed by a shield, before the next eligibility query. It may update
/// application metadata, but cannot mutate world health or recursively attack.
/// Hosts must use the same policy for command-boundary effects and simulation.
pub trait InteractionPolicy: Send {
    /// Quote during preflight. A rejected or duplicate cast never commits the quote.
    fn cast_resource_cost(&self,_cast:ApplicationCastRequest,base:u32)->u32{base}
    fn cast_resource_committed(&self,_cast:ApplicationCastRequest,_base:u32,_paid:u32){}
    /// Break equal cursor distances using the application's stable public identity.
    fn prefer_aim_target(&self, _world: &World, candidate: EntityId, current: EntityId) -> bool {
        (candidate.index, candidate.generation) < (current.index, current.generation)
    }
    /// Trusted instant treatment selection/quote, separate from hostile
    /// eligibility. Called after due boundary effects. Default is denial.
    fn treatment(&mut self,_world:&World,_request:crate::ApplicationTreatmentRequest)->Result<crate::ApplicationTreatment,DamageRuleRejected>{Err(DamageRuleRejected)}
    /// Bounded application feedback admission, after world/output checks and
    /// before cadence/resource mutation. False rejects with capacity feedback.
    /// Only temporary preparation is allowed: cadence may still reject. Every
    /// call replaces an abandoned preparation; it must not consume output slots.
    fn prepare_treatment_feedback(&mut self,_world:&World,_commit:crate::TreatmentCommit)->bool{true}
    /// Called exactly once after accepted restoration, before later commands or
    /// combat. Must complete using the prepared reservation, cannot fail/mutate
    /// World, and must not run for duplicate commands or rejected admission.
    fn committed_treatment(&mut self,_world:&World,_commit:crate::TreatmentCommit){}
    /// Trusted treatment eligibility plus a stable tie rank. Separate from
    /// hostile permissions; unknown actors and policies deny by default.
    fn treatment_candidate(&self,_world:&World,_source:EntityId,_target:EntityId,_range:u32,_at_ms:u64)->Option<u64>{None}
    fn permits(&self,world:&World,interaction:Interaction)->bool;
    /// A temporary application action can own this actor without applying a crowd-control effect.
    /// Cancellation and movement stop/keepalive still use the ordinary input path.
    fn blocks_action_input(&self, _source: EntityId, _now_ms: u64) -> bool { false }
    /// Eligibility for one action, including each flight contact and final hit.
    /// Flags are input intent only. Applications must still check live permissions.
    fn permits_cast(&self,world:&World,interaction:Interaction,_flags:u8)->bool{self.permits(world,interaction)}
    /// Pure capture at acceptance, after ordinary capacity checks and before
    /// resource/cooldown mutation. Waiting intents are not captured. Validate
    /// arithmetic for all admitted targets, including future target identities.
    fn snapshot_cast(&self,_world:&World,_cast:ApplicationCastRequest)->Result<Option<ApplicationCastSnapshot>,DamageRuleRejected>{Ok(None)}
    /// Allow this skill to repeat after shared recovery while its own cooldown is active.
    /// The runtime checks the previous accepted skill and the recovery deadline.
    fn permits_early_repeat(&self,_source:EntityId,_skill:u16)->bool{false}
    /// Wait for this actor's previous volley of the same skill to finish dealing
    /// damage. Terminal visuals and attached status effects do not block a cast.
    fn requires_previous_flight_settled(&self,_source:EntityId,_skill:u16)->bool{false}
    /// Capture the cadence actually granted at admission for use at later impacts.
    fn snapshot_cast_with_cadence(&self,world:&World,cast:ApplicationCastRequest,_early_repeat:bool)->Result<Option<ApplicationCastSnapshot>,DamageRuleRejected>{
        self.snapshot_cast(world,cast)
    }
    /// Charge is measured by the runtime at release and capped at 10,000 basis points.
    fn snapshot_charged_cast(&self,world:&World,cast:ApplicationCastRequest,early_repeat:bool,_charge_bps:u16)->Result<Option<ApplicationCastSnapshot>,DamageRuleRejected>{
        self.snapshot_cast_with_cadence(world,cast,early_repeat)
    }
    /// Resolve application damage from the immutable accepted snapshot and live
    /// World/metadata. Called only for Some(snapshot), after hit eligibility and
    /// before prepare_damage/shields/reflection. Must remain valid for its whole
    /// damaging lifetime; an arithmetic/configuration error is not backpressure.
    fn cast_damage(&self,_world:&World,_interaction:Interaction,_cast:CastImpact<'_>)->Result<NonZeroU32,DamageRuleRejected>{Err(DamageRuleRejected)}
    /// Quote direct and attached periodic damage together, allowing an
    /// application to share expensive per-target formula work. Periodic damage
    /// stays frozen on attachment; each pulse still runs live eligibility and
    /// prepare_damage. Existing fixed-status applications use the default.
    fn cast_damage_quote(&self,world:&World,interaction:Interaction,cast:CastImpact<'_>)->Result<CastDamageQuote,DamageRuleRejected>{
        self.cast_damage(world,interaction,cast).map(|damage|CastDamageQuote{damage,hit_status_damage:None})
    }
    /// Unified damage + optional multi-channel breakdown resolver for both snapshot-backed
    /// casts (`cast: Some`) and ordinary/autonomous attacks (`cast: None`).
    fn resolve_hit_damage(&self,world:&World,interaction:Interaction,cast:Option<CastImpact<'_>>,base_damage:NonZeroU32)->Result<(CastDamageQuote,Option<crate::DamageBreakdown>),DamageRuleRejected>{
        match cast{
            Some(c)=>self.cast_damage_quote(world,interaction,c).map(|q|(q,None)),
            None=>Ok((CastDamageQuote{damage:base_damage,hit_status_damage:None},None)),
        }
    }
    /// Live application restrictions, independent of the captured damage type.
    fn permits_hit_recovery(&self,_world:&World,_interaction:Interaction)->bool{true}
    /// Pure, infallible quote after primary damage and its reflection. Runtime
    /// invokes it only for a living source and positive actual primary HP loss,
    /// then clamps both amounts to the authoritative current maxima. Missing
    /// resource components restore nothing. No extra output/effect allocation.
    fn cast_recovery(&self,_world:&World,_interaction:Interaction,_cast:CastImpact<'_>,_primary:DamageOutcome)->HitRecovery{HitRecovery::default()}
    /// Unified post-primary side-effects quote (lifesteal, mana/stamina burn, knockback/pull,
    /// and retained breakdown) invoked for both `cast: Some` and `cast: None` hits.
    fn resolve_hit_side_effects(&self,world:&World,interaction:Interaction,cast:Option<CastImpact<'_>>,primary:DamageOutcome,breakdown:Option<crate::DamageBreakdown>)->HitSettlementExt{
        let source_recovery=if let Some(c)=cast{
            if primary.health.before.current>primary.health.after.current
                &&world.health(interaction.source).is_ok_and(|h|!h.is_depleted())
                &&self.permits_hit_recovery(world,interaction)
            {
                self.cast_recovery(world,interaction,c,primary)
            }else{
                HitRecovery::default()
            }
        }else{
            HitRecovery::default()
        };
        HitSettlementExt{
            breakdown,
            source_recovery,
            target_resource_burn:0,
            burn_to_source_bps:0,
            displacement:None,
        }
    }
    /// Target-specific negative-status duration multiplier in basis points (`10_000` = 1.0x,
    /// `5_000` = 0.5x tenacity, `0` = complete immunity). Defaults to `World::debuff_duration_bps`.
    fn debuff_duration_bps(&self,world:&World,_source:EntityId,target:EntityId)->u16{
        world.debuff_duration_bps(target).unwrap_or(10_000)
    }
    /// Validate and transform final damage before either participant changes.
    /// Also preflight any numeric limits needed by `reflected_damage`.
    fn prepare_damage(&self,_world:&World,_interaction:Interaction,amount:NonZeroU32)->Result<NonZeroU32,DamageRuleRejected>{Ok(amount)}
    /// Same preflight using the accepted application's classification. Default
    /// preserves ordinary policies; the core never interprets snapshot words.
    fn prepare_cast_damage(&self,world:&World,interaction:Interaction,_cast:CastImpact<'_>,amount:NonZeroU32)->Result<NonZeroU32,DamageRuleRejected>{self.prepare_damage(world,interaction,amount)}
    /// Stable for one simulation step. Enables bounded reaction reservations;
    /// returning false guarantees no reflected damage for that step.
    fn may_reflect(&self)->bool{false}
    /// Called at most once after a direct/projectile primary hit, before the
    /// metadata commit. Never invoked for periodic damage or another reaction.
    /// A lethal reflector is allowed. Implementations must use the actual HP
    /// loss and the limits validated by prepare_damage; no World mutations.
    fn reflected_damage(&self,_world:&World,_interaction:Interaction,_primary:DamageOutcome)->u32{0}
    /// Paired with prepare_cast_damage and the same accepted snapshot; this
    /// cannot consult a different live classification after numeric preflight.
    fn reflected_cast_damage(&self,world:&World,interaction:Interaction,_cast:CastImpact<'_>,primary:DamageOutcome)->u32{self.reflected_damage(world,interaction,primary)}
    fn committed(&mut self,_world:&World,_interaction:Interaction,_outcome:InteractionOutcome) {}
    /// Notify the policy after the primary hit settles, with the same immutable
    /// snapshot and contact ordinal used to quote its damage.
    fn committed_cast(&mut self,world:&World,interaction:Interaction,_cast:Option<CastImpact<'_>>,outcome:InteractionOutcome){
        self.committed(world,interaction,outcome)
    }
}

/// Compatibility policy for applications without additional interaction rules.
pub struct OpenInteractions;
impl InteractionPolicy for OpenInteractions {
    #[inline] fn permits(&self,_world:&World,_interaction:Interaction)->bool{true}
}
