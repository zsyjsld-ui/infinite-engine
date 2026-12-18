//! Atomic trusted restoration, resource charge and optional shield grant.
//! Selection, permissions, profession formulas and cadence remain with callers.
use std::num::NonZeroU32;
use crate::*;
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct TreatmentShield { pub profile:ShieldProfile,pub duration_ms:Option<NonZeroU32> }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Treatment { pub source:EntityId,pub target:EntityId,pub amount:u32,pub resource_cost:u32,pub shield:Option<TreatmentShield> }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct TreatmentOutcome { pub health:HealthOutcome,pub resource:Option<ResourceOutcome>,pub shield:Option<ShieldState> }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum TreatmentError { Health(HealthError),Resource(ResourceError),Shield(ShieldError) }
impl From<HealthError> for TreatmentError{fn from(e:HealthError)->Self{Self::Health(e)}}
impl From<ResourceError> for TreatmentError{fn from(e:ResourceError)->Self{Self::Resource(e)}}
impl From<ShieldError> for TreatmentError{fn from(e:ShieldError)->Self{Self::Shield(e)}}
#[derive(Clone,Copy,Debug)]
pub struct ApplicationTreatmentRequest { pub source:EntityId,pub skill:u16,pub at_ms:u64,pub resource_cost:u32,pub requested_target:Option<EntityId> }
#[derive(Clone,Copy,Debug)]
pub struct ApplicationTreatment { pub target:EntityId,pub amount:u32,pub shield:Option<TreatmentShield> }
/// Exact restoration and output position, prepared before cadence/resource
/// mutation. Application bookkeeping must not infer this from a later frame.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct TreatmentCommit {
    pub source:EntityId,pub target:EntityId,pub skill:u16,pub command_sequence:u64,
    pub at_ms:u64,pub timeline_index:usize,pub amount:u32,pub remaining:u32,
}
impl World {
    /// No mutation. Valid only until the next World mutation; not a reservation
    /// token. apply_treatment repeats these checks under exclusive ownership.
    pub fn check_treatment(&self,spec:Treatment)->Result<(),TreatmentError>{
        if self.health(spec.source)?.is_depleted()||self.health(spec.target)?.is_depleted(){return Err(HealthError::Depleted.into());}
        if spec.resource_cost>0&&self.resource(spec.source)?.current<spec.resource_cost{return Err(ResourceError::Insufficient.into());}
        if let Some(shield)=spec.shield{
            if spec.source==spec.target && !matches!(shield.profile, ShieldProfile::Absorb { .. })
                && !shield.profile.accepts_resource(self.resource(spec.target)?.current.saturating_sub(spec.resource_cost)) {
                return Err(ShieldError::InsufficientResource.into());
            }
            self.check_shield_refresh_milliseconds(ShieldSpec{source:spec.source,target:spec.target,duration:None,profile:shield.profile},shield.duration_ms)?;
        }
        Ok(())
    }
    pub fn apply_treatment(&mut self,spec:Treatment)->Result<TreatmentOutcome,TreatmentError>{
        self.check_treatment(spec)?;
        let resource=if spec.resource_cost>0{Some(self.apply_resource(spec.source,ResourceCommand::Spend(spec.resource_cost)).expect("exclusive treatment cost preflight"))}else{None};
        let row=self.dense_index(spec.target).expect("checked treatment target");
        let health=self.health.apply(row,HealthCommand::Heal{entity:spec.target,amount:spec.amount}).expect("exclusive living treatment target");
        let shield=spec.shield.map(|shield|self.grant_or_refresh_shield_milliseconds(ShieldSpec{source:spec.source,target:spec.target,duration:None,profile:shield.profile},shield.duration_ms).expect("exclusive treatment shield preflight"));
        Ok(TreatmentOutcome{health,resource,shield})
    }
}
