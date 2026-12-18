//! Control admission is trusted application policy; the runtime owns action
//! interruption and the one movement multiplier, without rewriting base speed.
use super::*;
use infinite_core::{ControlKind,ControlSpec,EffectApplication};

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum ControlInterruption{
    /// Interrupt movement and uncommitted windups; already emitted work stays.
    Pending,
    /// Application-specific hostile control also withdraws source-owned
    /// projectiles and attached damage statuses. It does not dispel self buffs.
    OwnedAttacks,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct HitControl{pub spec:ControlSpec,pub interruption:ControlInterruption}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum ControlFailure{Effect(infinite_core::EffectError),FeedbackCapacity}
#[derive(Clone,Copy,Debug)]
pub struct HitControlFeedback{
    pub source:EntityId,pub target:EntityId,pub at_ms:u64,pub rule:HitControl,
    pub result:Result<EffectApplication,ControlFailure>,
}
pub(crate) fn sync_speed(runtime:&mut MovementRuntime,target:EntityId,at:u64){
    let Some(token)=runtime.control_for(target)else{return;};
    let state=runtime.world.control_state_milliseconds(target,at).expect("runtime millisecond controls");
    runtime.actors.get_mut(&token.id).expect("bound target").control_bps=state.move_bps;
}
fn interrupted_intent(runtime:&mut MovementRuntime,fighters:&mut BTreeMap<u64,Fighter>,followers:&mut BTreeMap<TargetKey,Vec<u64>>,id:u64,monster:bool){
    if let Some(f)=fighters.get_mut(&id){
        f.charge=None;
        f.buffered_move=None;
    }
    if let Some(a)=runtime.actors.get_mut(&id){
        a.charge_bps=10_000;
    }
    // A sub-frame control can end before AI ever samples `controlled=true`.
    // Keep its desired target so unchanged decisions can resume execution.
    if monster{let f=fighters.get_mut(&id).unwrap();f.route=None;f.route_request=None;f.phase=BattlePhase::Cooling;}
    else{clear_target(fighters,followers,id,BattlePhase::Cancelled);let f=fighters.get_mut(&id).unwrap();f.retired_sequence=f.last.map_or(0,|(_,r)|r.sequence);}
}
impl BattleRuntime{
    /// Immediate trusted control operations must not consume output already
    /// promised to pending casts, flights and the configured effect cohort.
    pub(super) fn control_timeline_room(&self,count:usize)->Result<(),BattleError>{
        let promised=if self.actions.bounded_admission(){self.actions.action_work(&self.movement,0,0,0)?.timeline}else{0};
        self.timeline_room(count+promised)
    }
    pub fn bind_hit_control(&mut self,token:ControlToken,skill:u16,rule:HitControl)->Result<(),BattleError>{
        if self.actions.control_rules.contains_key(&(token.id,skill)){self.bound_entity(token)?;return Err(BattleError::Configuration);}
        self.set_hit_control(token,skill,rule)
    }
    /// Update a learned attack's control for subsequent casts. Pending casts keep their admitted rule.
    pub fn set_hit_control(&mut self,token:ControlToken,skill:u16,rule:HitControl)->Result<(),BattleError>{
        self.bound_entity(token)?;
        if !rule.spec.valid()||!self.books.get(&token.id).is_some_and(|book|book.iter().any(|s|s.id()==skill&&matches!(s,crate::BattleSkill::Attack(_)|crate::BattleSkill::Projectile{..}))){return Err(BattleError::Configuration);}
        self.actions.control_rules.insert((token.id,skill),rule);Ok(())
    }
    pub fn hit_control_feedback(&self)->&[HitControlFeedback]{&self.actions.control_feedback}
    pub fn control_retained_payload_bytes(&self)->usize{
        self.actions.control_feedback.capacity()*std::mem::size_of::<HitControlFeedback>()
            +self.actions.control_rules.len()*std::mem::size_of::<((u64,u16),HitControl)>()
    }
    /// Boundary-time trusted application, independent from the hit policy.
    /// Accepted cooldown/resource charges are never refunded by hard control.
    pub fn apply_control(&mut self,source:EntityId,target:ControlToken,spec:ControlSpec,policy:ControlInterruption)->Result<EffectApplication,BattleError>{
        self.apply_control_with_policy(source,target,spec,policy,&infinite_core::OpenInteractions)
    }
    pub fn apply_control_with_policy<P:infinite_core::InteractionPolicy+?Sized>(&mut self,source:EntityId,target:ControlToken,spec:ControlSpec,policy:ControlInterruption,interaction_policy:&P)->Result<EffectApplication,BattleError>{
        self.actions.prepare_effect_interval(&mut self.movement)?;
        let entity=self.bound_entity(target)?;self.check_effect_entities(source,entity)?;
        if !spec.valid(){return Err(infinite_core::EffectError::InvalidEffect.into());}
        let at=self.movement.tick().0.checked_mul(50).ok_or(BattleError::Configuration)?;
        at.checked_add(u64::from(spec.duration_ms.get())).ok_or(BattleError::Configuration)?;
        self.control_timeline_room(2)?;
        let mut owned=vec![];
        if spec.kind!=ControlKind::Slow&&policy==ControlInterruption::OwnedAttacks{
            self.movement.world.hit_statuses_from(entity,&mut owned);self.actions.check_effect_room(owned.len())?;
        }
        let bps=Some(interaction_policy.debuff_duration_bps(self.movement.world(),source,entity));
        let applied=self.movement.world.apply_control_milliseconds_with_bps(source,entity,spec,at,bps)?;
        if spec.kind!=ControlKind::Slow{
            cancel_action(&mut self.actions,&self.fighters,&mut self.timeline,target,Tick(at))?;
            self.movement.revoke(target)?;let monster=self.movement.world.ai_state(entity).is_ok();interrupted_intent(&mut self.movement,&mut self.fighters,&mut self.followers,target.id,monster);
            if monster{self.movement.world.set_ai_control_until(entity,Tick(applied.expires_at.0.div_ceil(50)))?;}
            if policy==ControlInterruption::OwnedAttacks{
                self.actions.flights.cancel_owner(&mut self.movement.world,target);
                for id in owned{self.cancel_effect(id)?;}
            }
        }
        record_applied(&self.movement.world,&mut self.timeline,applied,Tick(at));
        sync_speed(&mut self.movement,entity,at);self.component_dirty.insert(target.id);Ok(applied)
    }
}

/// Runs after the hit observation, at the same materialized event position.
/// All output/query capacity was reserved before the interval began.
pub(super) fn react(frame:&mut crate::MovementFrame<'_>,actions:&mut AttackActions,fighters:&mut BTreeMap<u64,Fighter>,followers:&mut BTreeMap<TargetKey,Vec<u64>>,timeline:&mut Vec<CombatFeedback>,notice:&HitControlFeedback){
    let Ok(applied)=notice.result else{return;};let Some(token)=frame.runtime.control_for(notice.target)else{record_applied(&frame.runtime.world,timeline,applied,Tick(notice.at_ms));return;};
    if notice.rule.spec.kind!=ControlKind::Slow{
        cancel_action(actions,fighters,timeline,token,Tick(notice.at_ms)).expect("bound control target");
        frame.stop(token).expect("reserved hit-control stop");let monster=frame.runtime.world.ai_state(notice.target).is_ok();interrupted_intent(frame.runtime,fighters,followers,token.id,monster);
        if monster{frame.runtime.world.set_ai_control_until(notice.target,Tick(applied.expires_at.0.div_ceil(50))).expect("registered control target");}
    }
    record_applied(&frame.runtime.world,timeline,applied,Tick(notice.at_ms));
    sync_speed(frame.runtime,notice.target,notice.at_ms);
}

fn record_applied(world:&infinite_core::World,timeline:&mut Vec<CombatFeedback>,applied:EffectApplication,at:Tick){
    let state=world.effect_state(applied.id).expect("just accepted control remains live");
    let infinite_core::EffectStateKind::Control{kind,move_bps}=state.kind else{unreachable!("control application identity")};
    timeline.push(CombatFeedback{tick:at,attacker:state.source,target:state.target,kind:CombatFeedbackKind::ControlApplied{effect:state.id,kind,move_bps,expires_at:state.expires_at}});
}

pub(super) fn record_end(timeline:&mut Vec<CombatFeedback>,event:&infinite_core::EffectEvent)->bool{
    let infinite_core::EffectEventKind::ControlEnded{kind,reason}=event.kind else{return false;};
    timeline.push(CombatFeedback{tick:event.scheduled_at,attacker:event.source,target:event.target,kind:CombatFeedbackKind::ControlEnded{effect:event.id,kind,reason}});true
}

impl AttackActions{
    pub(crate) fn notify_control<P:infinite_core::InteractionPolicy+?Sized>(&mut self,frame:&mut crate::MovementFrame<'_>,hit:TimedImpact,rule:Option<HitControl>,lease:Option<infinite_core::EffectWorkLease>,policy:&P,observer:&mut impl FnMut(&mut crate::MovementFrame<'_>,crate::attack_actions::ActionObservation<'_>,&mut Self,&P)){
        let Some(rule)=rule else{return;};
        if hit.outcome.health.before.current==hit.outcome.health.after.current||!frame.runtime.world.health(hit.target).is_ok_and(|h|!h.is_depleted()){return;}
        let kind=if hit.projectile{infinite_core::InteractionKind::Projectile{skill:hit.skill}}else{infinite_core::InteractionKind::Direct{skill:hit.skill}};
        if !policy.permits(frame.runtime.world(),frame.interaction(hit.attacker,hit.target,kind)){return;}
        let at_ms=(hit.tick.0-1)*50+u64::from(hit.offset_micros/1000);let mut owned=vec![];
        if rule.spec.kind!=ControlKind::Slow&&rule.interruption==ControlInterruption::OwnedAttacks{frame.runtime.world.hit_statuses_from(hit.target,&mut owned);}
        let end=frame.tick().0*50;
        let reserved=frame.runtime.world.effect_work_through_milliseconds(end).expect("bounded effect interval");
        let raw_bps=policy.debuff_duration_bps(frame.runtime.world(),hit.attacker,hit.target);
        let new_expiry=if raw_bps==0{
            0
        }else{
            let scaled_ms=((u64::from(rule.spec.duration_ms.get())*u64::from(raw_bps)+5_000)/10_000).max(1);
            usize::from(at_ms.saturating_add(scaled_ms)<=end)
        };
        let bps=Some(raw_bps);
        let result=if self.check_effect_room(owned.len()+reserved+new_expiry).is_err(){Err(ControlFailure::FeedbackCapacity)}else{
            match lease{
                Some(lease)=>frame.runtime.world.apply_reserved_control_milliseconds_with_bps(lease,hit.attacker,hit.target,rule.spec,at_ms,bps),
                None=>frame.runtime.world.apply_control_milliseconds_with_bps(hit.attacker,hit.target,rule.spec,at_ms,bps),
            }.map_err(ControlFailure::Effect)
        };
        if result.is_ok(){
            if rule.spec.kind!=ControlKind::Slow&&rule.interruption==ControlInterruption::OwnedAttacks{
                if let Some(token)=frame.runtime.control_for(hit.target){self.flights.cancel_owner(&mut frame.runtime.world,token);}
                for id in owned{let event=frame.runtime.world.cancel_effect_milliseconds(id,at_ms).expect("preflighted source status");self.record_effect(event);}
            }
        }
        let notice=HitControlFeedback{source:hit.attacker,target:hit.target,at_ms,rule,result};
        observer(frame,crate::attack_actions::ActionObservation::Control(&notice),self,policy);self.control_feedback.push(notice);
    }
}
