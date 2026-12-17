//! Application commands for the single-owner simulation.
//!
//! Define a skill with [ProjectileRule::single] and override only the required options.
//! The runtime validates the shape and work budget at admission. A homing lock contains
//! both the entity generation and the control epoch. Terminal visuals are presentation only.
//! Persist offline actors with the runtime writer (IOP2). The reader also accepts IOP1.
//! New enum variants require reviewing exhaustive matches when migrating from pre-v1.

pub use crate::{
    AreaRule, AreaShape, AttackSkill, BattleRuntime, BattleSkill, CastCommand, ChargeRule,
    ChargeTiming, ControlToken, HitControl, MAX_VOLLEY_PELLETS, OfflinePlayer, Pellet,
    ProjectileMode, ProjectileRule, ProjectileVolley, TargetedAttack,
};

/// Opaque player fields. The runtime determines visibility and validates ownership.
/// Fields sent to a map or nearby audience must contain only public data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum DisplayChannel {
    Nearby = 1,
    MapMarker = 2,
    NearbyExtension = 4,
    Preparation = 8,
}
