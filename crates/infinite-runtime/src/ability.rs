//! Trusted attack-skill configuration. The application owns profession tables,
//! equipment, random rolls and permissions; clients supply none of these values.
use std::num::NonZeroU32;
use infinite_core::{ArmorCurve,AttributeError,CombatAttributes,physical_damage};
use crate::{AreaRule,TargetedAttack,ImpactError};

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct PhysicalSkill {
    pub multiplier_bps:u16,
    pub flat_damage:u32,
    pub ignore_defense_bps:u16,
    pub armor:ArmorCurve,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct AttackSkill {
    pub profile:TargetedAttack,
    pub area:Option<AreaRule>,
    pub resource_cost:u32,
    /// None uses the trusted profile damage unless InteractionPolicy supplies
    /// an accepted application snapshot. The two formula owners cannot overlap.
    pub physical:Option<PhysicalSkill>,
}
#[derive(Clone,Copy)]
pub(crate) struct DamageSnapshot { raw:NonZeroU32,break_power:u32,formula:PhysicalSkill }
impl DamageSnapshot {
    pub fn new(stats:CombatAttributes,formula:PhysicalSkill)->Result<Self,ImpactError>{
        if formula.ignore_defense_bps>10000{return Err(AttributeError::InvalidIgnoreRate.into());}
        let raw=((u64::from(stats.attack)*u64::from(formula.multiplier_bps)+5000)/10000+u64::from(formula.flat_damage)).min(u64::from(u32::MAX))as u32;
        Ok(Self{raw:NonZeroU32::new(raw).ok_or(ImpactError::ZeroDamage)?,break_power:stats.break_power,formula})
    }
    pub fn resolve(self,target:CombatAttributes)->Result<NonZeroU32,ImpactError>{
        let damage=physical_damage(self.raw.get(),target.defense,self.break_power,target.level,self.formula.ignore_defense_bps,self.formula.armor)?;
        Ok(NonZeroU32::new(damage).expect("positive physical damage"))
    }
}

/// Trusted instant self-buff. Shares attack cadence, resource and command owner.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct BuffSkill{pub id:u16,pub timing_ms:infinite_core::CadenceTiming,pub resource_cost:u32,pub duration_ms:NonZeroU32,pub modifiers:infinite_core::BuffModifiers}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct ShieldSkill{pub id:u16,pub timing_ms:infinite_core::CadenceTiming,pub resource_cost:u32,pub duration_ms:Option<NonZeroU32>,pub profile:infinite_core::ShieldProfile}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum BattleSkill{Attack(AttackSkill),Buff(BuffSkill),Shield(ShieldSkill),Projectile{attack:AttackSkill,flight:crate::ProjectileRule},Treatment(TreatmentSkill)}
impl BattleSkill{pub fn id(self)->u16{match self{Self::Attack(s)=>s.profile.skill,Self::Buff(s)=>s.id,Self::Shield(s)=>s.id,Self::Projectile{attack,..}=>attack.profile.skill,Self::Treatment(s)=>s.id}}}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct TreatmentSkill{pub id:u16,pub timing_ms:infinite_core::CadenceTiming,pub resource_cost:u32}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct TimedTreatment{pub at_ms:u64,pub command_sequence:u64,pub source:infinite_core::EntityId,pub target:infinite_core::EntityId,pub skill:u16,pub outcome:infinite_core::TreatmentOutcome}
