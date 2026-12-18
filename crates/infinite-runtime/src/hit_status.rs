//! Trusted on-hit attachment. Accepted casts retain the status snapshot even
//! when the owner subsequently selects another skill.
use infinite_core::{EntityId,HitStatus,EffectApplication,EffectError,World};
use crate::{BattleRuntime,BattleError,ControlToken,TimedImpact};

#[derive(Debug)]
pub struct HitStatusFeedback {
    pub source:EntityId,
    pub target:EntityId,
    pub at_ms:u64,
    pub key:u16,
    /// A full effect queue is explicit to the host; an already settled direct
    /// hit is not rolled back and no panic or unbounded retry queue is created.
    pub result:Result<EffectApplication,EffectError>,
}

pub(crate) fn apply<P:infinite_core::InteractionPolicy+?Sized>(world:&mut World,hit:TimedImpact,status:Option<HitStatus>,lease:Option<infinite_core::EffectWorkLease>,policy:&P,output:&mut Vec<HitStatusFeedback>){
    // Both sides can die in the same exchange. Clear each target's poison
    // and hard controls before a revival can reuse that entity generation.
    if hit.reflected.is_some_and(|r| r.health.depleted()) {
        world.clear_depleted_hit_statuses(hit.attacker).expect("settled attacker");
    }
    if hit.outcome.health.depleted(){world.clear_depleted_hit_statuses(hit.target).expect("settled target");return;}
    let Some(mut status)=status else{return;};
    if hit.outcome.health.before.current==hit.outcome.health.after.current{return;}
    // Flights settle as one end-of-step cohort. A later pellet may already have
    // killed this target; never attach a fresh status to that dead generation.
    if !world.health(hit.target).is_ok_and(|h|!h.is_depleted()){return;}
    if let Some(damage)=hit.hit_status_damage{status.damage=damage;}
    let at_ms=(hit.tick.0-1)*50+u64::from(hit.offset_micros/1000);
    let bps=Some(policy.debuff_duration_bps(world,hit.attacker,hit.target));
    let result=match lease{
        Some(lease)=>world.apply_reserved_hit_status_milliseconds_with_bps(lease,hit.attacker,hit.target,status,at_ms,bps),
        None=>world.apply_hit_status_milliseconds_with_bps(hit.attacker,hit.target,status,at_ms,bps),
    };
    output.push(HitStatusFeedback{source:hit.attacker,target:hit.target,at_ms,key:status.key,result});
}

impl BattleRuntime {
    /// Immutable per granted skill and actor; clients cannot supply status data.
    pub fn bind_hit_status(&mut self,token:ControlToken,skill:u16,status:HitStatus)->Result<(),BattleError>{
        self.bound_entity(token)?;
        if !status.valid()||self.actions.status_rules.contains_key(&(token.id,skill))||!self.books.get(&token.id).is_some_and(|book|book.iter().any(|s|s.id()==skill&&matches!(s,crate::BattleSkill::Attack(_)|crate::BattleSkill::Projectile{..}))){
            return Err(BattleError::Configuration);
        }
        self.movement.world.use_millisecond_effects()?;
        self.actions.status_rules.insert((token.id,skill),status);Ok(())
    }
    pub fn hit_status_feedback(&self)->&[HitStatusFeedback]{&self.actions.status_feedback}
    pub(super) fn cancel_owned_hit_statuses(&mut self,token:ControlToken)->Result<(),BattleError>{
        let source=self.bound_entity(token)?;
        let mut ids=Vec::new();self.movement.world.hit_statuses_from(source,&mut ids);
        self.actions.check_effect_room(ids.len())?;
        for id in ids{self.cancel_effect(id)?;}
        Ok(())
    }
}
