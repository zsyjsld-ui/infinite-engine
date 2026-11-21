//! One primary damage and at most one nonrecursive reflected damage.
//! Eligibility, damage formulas and event capacity belong to the trusted caller.
use std::num::NonZeroU32;
use crate::{DamageOutcome,EntityId,HealthError,World};

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum DamageExchangeError{SelfTarget,Source(HealthError),Target(HealthError)}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct DamageExchange{
    pub source:EntityId,pub target:EntityId,pub primary:DamageOutcome,
    pub reflected:Option<DamageOutcome>,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum DamageExchangeEvent{
    Damage{source:EntityId,target:EntityId,outcome:DamageOutcome,reflected:bool},
    Depleted{entity:EntityId,source:EntityId},
}
impl DamageExchange{
    pub const MAX_EVENTS:usize=4;
    /// Fixed authoritative order: primary damage, reflected damage, original
    /// target death, then original source death. No event buffer allocation.
    /// A pre-existing source death is never emitted again.
    pub fn visit(&self,mut emit:impl FnMut(DamageExchangeEvent)){
        emit(DamageExchangeEvent::Damage{source:self.source,target:self.target,outcome:self.primary,reflected:false});
        if let Some(outcome)=self.reflected{emit(DamageExchangeEvent::Damage{source:self.target,target:self.source,outcome,reflected:true});}
        if self.primary.health.depleted(){emit(DamageExchangeEvent::Depleted{entity:self.target,source:self.source});}
        if self.reflected.is_some_and(|r|r.health.depleted()){emit(DamageExchangeEvent::Depleted{entity:self.source,source:self.target});}
    }
}
impl World{
    /// Both identities and configured health are checked before either shield,
    /// resource or HP changes. The reflection calculator is invoked at most
    /// once, with read-only settled world state, even if the reflector died.
    /// Its returned integer damage reuses normal shields but is never fed back
    /// into the calculator. A dead original source cannot receive more damage.
    /// Callers must reserve output for MAX_EVENTS before invoking this method.
    pub fn apply_damage_exchange(&mut self,source:EntityId,target:EntityId,amount:NonZeroU32,
        reflect:impl FnOnce(&World,DamageOutcome)->u32)->Result<DamageExchange,DamageExchangeError>{
        if source==target{return Err(DamageExchangeError::SelfTarget);}
        let source_row=self.dense_index(source).map_err(|_|DamageExchangeError::Source(HealthError::InvalidEntity))?;
        let target_row=self.dense_index(target).map_err(|_|DamageExchangeError::Target(HealthError::InvalidEntity))?;
        let source_health=self.health.read(source_row).map_err(DamageExchangeError::Source)?;
        let target_health=self.health.read(target_row).map_err(DamageExchangeError::Target)?;
        if target_health.is_depleted(){return Err(DamageExchangeError::Target(HealthError::Depleted));}
        let primary=self.damage_at(target_row,amount.get()).expect("validated exchange target");
        let reflected=if source_health.is_depleted(){None}else{
            let amount=reflect(self,primary);
            (amount!=0).then(||self.damage_at(source_row,amount).expect("validated exchange source"))
        };
        Ok(DamageExchange{source,target,primary,reflected})
    }
}
