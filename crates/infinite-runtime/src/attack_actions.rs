//! Bounded, trusted single-target and area windups on the movement clock.
//! This executor is not a wire handler or a committed projectile owner.
//! Admission/cancellation receipts must be journaled by the application before
//! acknowledging commands. Runtime input and action sequences remain separate.
use std::{collections::{BTreeMap, BTreeSet},num::NonZeroU32};
use infinite_core::{ActionCadence,CadenceGrace,CadenceTiming,CadenceError,EntityId,
    Tick,TickQueue,TickTaskId,TickQueueError,within_attack_range};
use crate::{ControlToken,MovementRuntime,StepReport,RuntimeError,Impact,ImpactError,
    ImpactLog,TimedImpact,MAX_FRAME_CUTS,AreaRule,AreaError};
use crate::area_attack::{AreaResolver,key};
use infinite_core::{InteractionPolicy,InteractionKind,OpenInteractions};
use crate::{AttackSkill,ability::DamageSnapshot};

// Rules sort by controller, then skill. Limit retirement to this controller's
// contiguous keys, including the highest possible guest handle and skill.
pub(crate) fn snapshot_rules<T: Copy>(
    rules: &BTreeMap<(u64, u16), T>, id: u64,
) -> Box<[(u16, T)]> {
    rules.range((id, 0)..=(id, u16::MAX))
        .map(|(&(_, skill), &rule)| (skill, rule))
        .collect()
}

pub(crate) fn remove_rules<T>(rules: &mut BTreeMap<(u64, u16), T>, id: u64) {
    while let Some((&key, _)) = rules.range((id, 0)..=(id, u16::MAX)).next() {
        rules.remove(&key);
    }
}

#[test]
fn retiring_extreme_controller_handles_preserves_neighbor_rules() {
    let mut rules = BTreeMap::from([
        ((0, 0), 1), ((1, 1), 2), ((u64::MAX - 1, u16::MAX), 3),
        ((u64::MAX, 0), 4), ((u64::MAX, u16::MAX), 5),
    ]);
    let saved = snapshot_rules(&rules, u64::MAX);
    assert_eq!(&*saved, &[(0, 4), (u16::MAX, 5)]);
    remove_rules(&mut rules, u64::MAX);
    remove_rules(&mut rules, 0);
    remove_rules(&mut rules, 7);
    assert_eq!(rules, BTreeMap::from([((1, 1), 2), ((u64::MAX - 1, u16::MAX), 3)]));
}

pub(crate) mod effect_reservation;
mod work_admission;

/// Server-owned resolved values; never deserialize this from an untrusted peer.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct TargetedAttack{
    pub skill:u16,pub timing_ms:CadenceTiming,pub windup_ms:u32,
    pub range:u32,pub damage:NonZeroU32,pub require_sight:bool,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct AttackReceipt{pub sequence:u64,pub accepted_ms:u64,pub due_ms:u64}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum AttackAdmission{Accepted(AttackReceipt),Duplicate(AttackReceipt)}
#[derive(Debug)]
pub enum AttackActionError{
    Capacity,FlightFull,UnknownActor,Identity,Sequence,Busy,Cooldown,Time,OutputFull,Effect(infinite_core::EffectError),
    Runtime(RuntimeError),Impact(ImpactError),Cadence(CadenceError),Queue(TickQueueError),Area(AreaError),Resource(infinite_core::ResourceError),
}
impl From<infinite_core::EffectError> for AttackActionError{fn from(e:infinite_core::EffectError)->Self{Self::Effect(e)}}
impl From<infinite_core::ResourceError> for AttackActionError{fn from(e:infinite_core::ResourceError)->Self{Self::Resource(e)}}
impl From<AreaError> for AttackActionError{fn from(e:AreaError)->Self{Self::Area(e)}}
impl From<RuntimeError> for AttackActionError{fn from(e:RuntimeError)->Self{Self::Runtime(e)}}
impl From<ImpactError> for AttackActionError{fn from(e:ImpactError)->Self{Self::Impact(e)}}
impl From<TickQueueError> for AttackActionError{fn from(e:TickQueueError)->Self{Self::Queue(e)}}
impl From<CadenceError> for AttackActionError{fn from(e:CadenceError)->Self{Self::Cadence(e)}}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) enum CastAim{
    Entity(EntityId),
    Point(infinite_core::GridPosition),
    Direction{dx:i16,dy:i16},
}
fn ray_endpoint(from:infinite_core::GridPosition,dx:i64,dy:i64,range:u32)->Result<infinite_core::GridPosition,ImpactError>{
    if dx==0&&dy==0{return Err(ImpactError::OutOfRange);}
    let len_sq=i128::from(dx)*i128::from(dx)+i128::from(dy)*i128::from(dy);
    // A floor-rounded length can put the endpoint outside the very range
    // checked again at launch. Keep fractional precision for short diagonals.
    let square = (len_sq as u128) << 32;
    let floor = square.isqrt();
    let length = (floor + u128::from(floor * floor != square)) as i128;
    let scale = i128::from(range) << 16;
    let x = i128::from(from.x) + i128::from(dx) * scale / length;
    let y = i128::from(from.y) + i128::from(dy) * scale / length;
    Ok(infinite_core::GridPosition{
        x:i32::try_from(x).map_err(|_|ImpactError::OutOfRange)?,
        y:i32::try_from(y).map_err(|_|ImpactError::OutOfRange)?,
    })
}

fn bounded_point(
    from: infinite_core::GridPosition, point: infinite_core::GridPosition, range: u32,
    flight: Option<crate::ProjectileRule>,
) -> Result<infinite_core::GridPosition, ImpactError> {
    if within_attack_range(from, point, range) {
        return Ok(point);
    }
    if !flight.is_some_and(|rule| rule.clamp_point_to_range) {
        return Err(ImpactError::OutOfRange);
    }
    ray_endpoint(from, i64::from(point.x) - i64::from(from.x),
        i64::from(point.y) - i64::from(from.y), range)
}

#[cfg(test)]
mod ray_endpoint_tests {
    use super::*;
    #[test]
    fn directional_endpoints_survive_the_projectile_range_check() {
        let from = infinite_core::GridPosition { x: 53_000, y: -19_000 };
        for (dx, dy) in [(32765, 6), (1, 1), (-1, -1), (6, -32765), (0, -1)] {
            let to = ray_endpoint(from, i64::from(dx), i64::from(dy), 6400).unwrap();
            assert!(within_attack_range(from, to, 6400));
            assert!(!within_attack_range(from, to, 6398));
        }
    }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
struct Request{aim:CastAim,flags:u8,profile:TargetedAttack,area:Option<AreaRule>,skill:Option<AttackSkill>,flight:Option<crate::ProjectileRule>,charge_bps:Option<u16>}
#[derive(Clone,Copy)]
struct Pending{aim:CastAim,flags:u8,auto_attack:bool,skill:u16,token:ControlToken,entity:EntityId,receipt:AttackReceipt,hit:Impact,area:Option<AreaRule>,damage:Option<DamageSnapshot>,application:Option<infinite_core::ApplicationCastSnapshot>,flight:Option<crate::ProjectileRule>,launch_cost:u32,status:Option<infinite_core::HitStatus>,control:Option<crate::HitControl>,effect_lease:Option<infinite_core::EffectWorkLease>}
// Auto attacks follow the fighter's chase target. A one-shot or woven skill
// may instead lock another entity, or have no chase target at all.
type ExplicitLock = (crate::area_attack::TargetKey, u64);
impl Pending {
    fn explicit_lock(&self) -> Option<ExplicitLock> {
        match self.aim {
            CastAim::Entity(target) if !self.auto_attack => Some((key(target), self.token.id)),
            _ => None,
        }
    }
}

struct Actor{
    token:ControlToken,entity:EntityId,cadence:ActionCadence,pending:Option<TickTaskId>,
    last:Option<(Request,AttackReceipt)>,
}
impl Actor {
    fn admitted_cadence(&self,profile:TargetedAttack,now:u64,flights:&crate::flights::Flights,policy:&(impl InteractionPolicy+?Sized))->Option<bool>{
        let ready=self.cadence.readiness(profile.skill,profile.timing_ms,Tick(now));
        if !ready.recovery { return None; }
        if policy.requires_previous_flight_settled(self.entity,profile.skill) && flights.has_damaging_flight(self.entity,profile.skill) { return None; }
        if ready.cooldown { return Some(false); }
        (profile.timing_ms.recovery.is_some_and(|(_,duration)|duration>0)
            && self.cadence.last_skill()==Some(profile.skill)
            && policy.permits_early_repeat(self.entity,profile.skill)).then_some(true)
    }
}
#[derive(Debug)]
pub struct AttackResolution{
    pub attacker:ControlToken,pub target:EntityId,pub request:AttackReceipt,pub result:Result<TimedImpact,ImpactError>,
}
pub(crate) enum ActionObservation<'a>{Control(&'a crate::HitControlFeedback),Attack(&'a AttackResolution),Effect(&'a infinite_core::EffectEvent),Flight(&'a TimedImpact)}
pub struct AttackActions{
    bounded_admission:bool,
    future_targets:usize,
    effect_releases:Vec<infinite_core::EffectWorkLease>,
    pub(crate) reaction_queries:bool,
    pub(crate) control_rules:BTreeMap<(u64,u16),crate::HitControl>,pub(crate) control_feedback:Vec<crate::HitControlFeedback>,
    pub(crate) status_rules:BTreeMap<(u64,u16),infinite_core::HitStatus>,pub(crate) status_feedback:Vec<crate::HitStatusFeedback>,
    pub(crate) flights:crate::flights::Flights,flight_rules:BTreeMap<u64,crate::ProjectileRule>,
    capacity:usize,grace:CadenceGrace,actors:BTreeMap<u64,Actor>,
    explicit_locks: BTreeSet<ExplicitLock>,
    queue:TickQueue<Pending>,resolved:Vec<AttackResolution>,
    hit_capacity:usize,area:Option<AreaResolver>,
    effects:Vec<infinite_core::EffectEvent>,effect_scratch:Vec<infinite_core::EffectEvent>,combat_scratch:Vec<infinite_core::CombatEvent>,effect_targets:Vec<EntityId>,
}
impl AttackActions{
    pub fn new(capacity:usize,grace:CadenceGrace)->Result<Self,AttackActionError>{
        Self::with_hit_capacity(capacity,grace,capacity)
    }
    pub fn with_hit_capacity(capacity:usize,grace:CadenceGrace,hit_capacity:usize)->Result<Self,AttackActionError>{
        Self::build(capacity, grace, hit_capacity, true)
    }
    pub(crate) fn retained_work_bytes(&self) -> usize {
        self.resolved.capacity() * std::mem::size_of::<AttackResolution>()
            + (self.effects.capacity() + self.effect_scratch.capacity()) * std::mem::size_of::<infinite_core::EffectEvent>()
            + self.combat_scratch.capacity() * std::mem::size_of::<infinite_core::CombatEvent>()
            + self.effect_targets.capacity() * std::mem::size_of::<EntityId>()
    }
    pub(crate) fn build(capacity: usize, grace: CadenceGrace, hit_capacity: usize, reserve: bool) -> Result<Self, AttackActionError> {
        // At most one distinct event cut per pending windup, even in worst case.
        if capacity==0||capacity>usize::from(MAX_FRAME_CUTS)||hit_capacity<capacity||hit_capacity>crate::MAX_IMPACT_EVENTS{return Err(AttackActionError::Capacity);}
        // One transient slot lets an accepted replacement get its own deadline
        // order before retiring the old auto hit, even with all actors casting.
        let queue = TickQueue::new(capacity + 1)?;
        Ok(Self{bounded_admission:false,future_targets:0,effect_releases:Vec::new(),control_rules:BTreeMap::new(),control_feedback:Vec::new(),reaction_queries:false,status_rules:BTreeMap::new(),status_feedback:Vec::new(),flights:crate::flights::Flights::new(),flight_rules:BTreeMap::new(),capacity,grace,actors:BTreeMap::new(),explicit_locks:BTreeSet::new(),queue,resolved:Vec::with_capacity(if reserve { hit_capacity } else { 0 }),hit_capacity,area:None,effects:Vec::new(),effect_scratch:Vec::new(),combat_scratch:Vec::new(),effect_targets:Vec::new()})
    }
    /// Trusted, generation-aware target eligibility and stable application order.
    /// A zero mask removes eligibility; live health is always checked at impact.
    pub fn set_area_target(&mut self,runtime:&mut MovementRuntime,entity:EntityId,mask:u32,order:u64)->Result<(),AttackActionError>{
        self.set_area_targets(runtime,&[(entity,mask,order)])
    }
    /// All target masks and all affected cast leases change together.
    pub fn set_area_targets(&mut self,runtime:&mut MovementRuntime,targets:&[(EntityId,u32,u64)])->Result<(),AttackActionError>{
        self.flush_effect_releases(&mut runtime.world);
        if targets.is_empty(){return Ok(());}
        if targets.len()>self.capacity{return Err(AreaError::Capacity.into());}
        let mut unique=std::collections::BTreeSet::new();let mut size=self.area.as_ref().map_or(0,|a|a.targets.len());let mut additions=Vec::new();
        for &(entity,mask,_) in targets{
            if !unique.insert(key(entity)){return Err(AreaError::InvalidRule.into());}
            let exists=self.area.as_ref().is_some_and(|a|a.targets.contains_key(&key(entity)));
            if mask==0{size-=usize::from(exists);}else{
                if runtime.control_for(entity).is_none(){return Err(ImpactError::TargetUnavailable.into());}
                size+=usize::from(!exists);additions.push(entity);
            }
        }
        if size+self.future_targets>self.capacity{return Err(AreaError::Capacity.into());}
        let fresh=additions.iter().filter(|entity|self.area.as_ref().is_none_or(|a|!a.targets.contains_key(&key(**entity)))).count();
        if self.bounded_admission && fresh > 0 {
            let next_targets = size.max(1).saturating_add(self.future_targets).min(self.capacity);
            let next_actors = runtime.actors.len().max(size).max(1).saturating_add(self.future_targets).min(self.capacity);
            let work = self.action_work_for_bounds(runtime, next_actors, next_targets, 0, 0, 0)?;
            self.check_action_work(work)?;
        }
        if self.future_targets>0{self.check_future_target_work(runtime,fresh)?;}
        if additions.is_empty()&&self.area.is_none(){return Ok(());}
        self.flights.check_target_generations(&additions,self.future_targets)?;
        self.extend_effect_targets_batch(runtime,&additions)?;
        self.flights.commit_target_generations(&additions);
        let area=self.area.get_or_insert_with(AreaResolver::new);
        for &(entity,mask,order) in targets{if mask==0{area.targets.remove(&key(entity));}else{area.targets.insert(key(entity),(mask,order));}}Ok(())
    }
    pub(crate) fn active_target_bound(&self)->usize{
        self.area.as_ref().map_or(1,|a|a.targets.len().max(1)).saturating_add(self.future_targets).min(self.capacity)
    }
    pub(crate) fn active_actor_bound(&self,runtime:&MovementRuntime)->usize{
        runtime.actors.len().max(1).saturating_add(self.future_targets).min(self.capacity)
    }
    pub(crate) fn area_reservation(&self)->usize{self.active_target_bound()}
    pub(crate) fn bounded_admission(&self)->bool{self.bounded_admission}
    pub(crate) fn area_eligible(&self,target:EntityId,rule:AreaRule)->bool{self.area.as_ref().is_some_and(|r|r.targets.get(&key(target)).is_some_and(|&(mask,_)|mask&rule.target_mask!=0))}
    pub(crate) fn pending_hit_reservation(&self)->usize{self.actors.values().filter_map(|a|a.pending.and_then(|p|self.queue.get(p))).map(|p|if let Some(f)=p.value.flight{f.hit_budget(self.area_reservation())}else if p.value.area.is_some(){self.area_reservation()}else{1}).sum()}
    /// Rebinding a new session to the same entity cancels its uncommitted cast
    /// but retains cooldown. A recycled entity starts a fresh ledger.
    pub fn bind(&mut self,runtime:&MovementRuntime,token:ControlToken)->Result<(),AttackActionError>{
        let view=runtime.view(token.id)?;
        if view.epoch!=token.epoch{return Err(AttackActionError::Identity);}
        if let Some(actor)=self.actors.get(&token.id){
            if actor.token==token&&actor.entity==view.entity{return Ok(());}
            self.cancel(actor.token)?;
            let actor = self.actors.get_mut(&token.id).unwrap();
            if actor.entity!=view.entity{actor.cadence=ActionCadence::new(self.grace);}
            actor.token=token;actor.entity=view.entity;actor.last=None;
        }else{
            if self.actors.len()==self.capacity{return Err(AttackActionError::Capacity);}
            self.actors.insert(token.id,Actor{token,entity:view.entity,cadence:ActionCadence::new(self.grace),pending:None,last:None});
        }
        Ok(())
    }
    pub(crate) fn snapshot_cadence(&self, token:ControlToken)->Result<ActionCadence,AttackActionError>{
        let actor=self.actors.get(&token.id).ok_or(AttackActionError::UnknownActor)?;
        if actor.token!=token{return Err(AttackActionError::Identity);}
        Ok(actor.cadence.clone())
    }
    pub(crate) fn player_cadence(&mut self, token:ControlToken)->Result<&mut ActionCadence,AttackActionError>{
        let actor=self.actors.get_mut(&token.id).ok_or(AttackActionError::UnknownActor)?;
        if actor.token!=token{return Err(AttackActionError::Identity);}
        Ok(&mut actor.cadence)
    }
    /// Only remove a despawned entity. Live reconnects must retain their ledger.
    pub fn remove_despawned(&mut self,runtime:&MovementRuntime,id:u64)->Result<(),AttackActionError>{
        let actor=self.actors.get(&id).ok_or(AttackActionError::UnknownActor)?;
        if runtime.control_for(actor.entity).is_some(){return Err(AttackActionError::Identity);}
        self.cancel(actor.token)?;
        let actor=self.actors.remove(&id).unwrap();
        remove_rules(&mut self.control_rules, id);
        self.flight_rules.remove(&id);
        remove_rules(&mut self.status_rules, id);
        if let Some(area)=&mut self.area{area.targets.remove(&key(actor.entity));}Ok(())
    }
    pub(crate) fn set_flight(&mut self,token:ControlToken,rule:Option<crate::ProjectileRule>){if let Some(rule)=rule{self.area.get_or_insert_with(AreaResolver::new);self.flight_rules.insert(token.id,rule);}else{self.flight_rules.remove(&token.id);}}
    pub(crate) fn flight_hit_reservation(&self)->usize{self.flights.hit_reservation(self.area_reservation())}
    pub(crate) fn rule_hit_reservation(&self,token:ControlToken)->usize{self.flight_rules.get(&token.id).map_or(1,|f|f.hit_budget(self.area_reservation()))}
    fn pending_flight_slots(&self)->usize{self.actors.values().filter_map(|a|a.pending.and_then(|p|self.queue.get(p))).filter_map(|p|p.value.flight).map(|f|usize::from(f.volley.count)).sum()}
    pub(crate) fn cadence_ready(&self,token:ControlToken,profile:TargetedAttack,now:u64,policy:&(impl InteractionPolicy+?Sized))->bool{
        self.actors.get(&token.id).is_some_and(|actor|actor.admitted_cadence(profile,now,&self.flights,policy).is_some())
    }
    pub(crate) fn flight_requirement(&self,token:ControlToken)->Option<(usize,usize)>{self.flight_rules.get(&token.id).map(|f|(usize::from(f.volley.count),f.hit_budget(self.area_reservation())))}
    pub(crate) fn flight_admission_budget(&self,runtime:&MovementRuntime,log:&ImpactLog,other:usize,extra_cuts:usize,reflect:bool)->Result<(usize,usize),AttackActionError>{
        if self.flight_rules.is_empty(){return Ok((0,0));}
        let reserved=self.pending_hit_reservation()+self.flight_hit_reservation()+other;
        let effects=runtime.world().effect_work_through_milliseconds(runtime.tick().0.checked_mul(50).and_then(|n|n.checked_add(50)).ok_or(AttackActionError::Time)?)?;
        let cuts=self.actors.values().filter_map(|a|a.pending.and_then(|p|self.queue.get(p)))
            .filter(|p|p.value.area.is_some() || p.value.flight.is_some_and(|f|f.mode==crate::ProjectileMode::Homing))
            .map(|p|p.due.0).collect::<std::collections::BTreeSet<_>>().len();
        let reaction=usize::from(self.reaction_queries);
        let control=usize::from(!self.control_rules.is_empty());let short=control;
        let per_hit=2+reaction*(1+usize::from(reflect))+control+(1+reaction)*short;
        let fixed=(cuts+extra_cuts+1)*runtime.actors.len()+self.capacity+(1+reaction)*effects+per_hit*reserved;
        let query_hits=(crate::MAX_FRAME_QUERIES as usize).saturating_sub(fixed)/per_hit;
        let effect_hits=if short==0{usize::MAX}else{infinite_core::MAX_EFFECT_WORK.saturating_sub(self.effects.len()+effects+reserved)};
        Ok((crate::MAX_RUNTIME_PROJECTILES.saturating_sub(self.flights.len()+self.pending_flight_slots()),self.hit_capacity.saturating_sub(self.resolved.len()+reserved).min(log.remaining().saturating_sub(reserved)).min(query_hits).min(effect_hits)))
    }
    pub(crate) fn locked_casters(&self, target: EntityId) -> impl Iterator<Item = u64> + '_ {
        let k = key(target);
        self.explicit_locks.range((k, 0)..=(k, u64::MAX)).map(|&(_, id)| id)
    }
    pub fn pending(&self)->usize{self.queue.len()}
    pub fn pending_receipt(&self,token:ControlToken)->Option<AttackReceipt>{
        let actor=self.actors.get(&token.id)?;if actor.token!=token{return None;}
        self.queue.get(actor.pending?).map(|t|t.value.receipt)
    }
    pub(crate) fn pending_entity_windup(&self,token:ControlToken)->Option<(EntityId,AttackReceipt)>{
        let actor=self.actors.get(&token.id)?;if actor.token!=token{return None;}
        let task=self.queue.get(actor.pending?)?;
        let CastAim::Entity(target)=task.value.aim else{return None;};
        Some((target,task.value.receipt))
    }
    // An unknown cast must keep its public telegraph. Only a direct
    // basic attack without secondary effects is safe to summarize.
    pub(crate) fn basic_windup(&self, token:ControlToken)->bool {
        let Some(actor)=self.actors.get(&token.id) else {return false;};
        if actor.token!=token {return false;}
        actor.pending.and_then(|p|self.queue.get(p)).is_some_and(|task| {
            let p=&task.value;
            p.auto_attack && p.skill==0 && matches!(p.aim,CastAim::Entity(_))
                && p.area.is_none() && p.flight.is_none() && p.status.is_none() && p.control.is_none()
        })
    }
    pub(crate) fn pending_is_auto_attack(&self,token:ControlToken)->bool{
        let Some(actor)=self.actors.get(&token.id)else{return false;};
        if actor.token!=token{return false;}
        actor.pending.and_then(|p|self.queue.get(p)).is_some_and(|t|t.value.auto_attack)
    }
    // Count the replacement instead of both hits in output and flight budgets.
    // Keep the task in the queue so rejection preserves equal-deadline ordering.
    // The original link is restored before any boundary effects are resolved.
    pub(crate) fn quote_replacing_auto<T>(
        &mut self, token: ControlToken, quote: impl FnOnce(&Self) -> T,
    ) -> T {
        if !self.pending_is_auto_attack(token) { return quote(self); }
        let old = self.actors.get_mut(&token.id).unwrap().pending.take();
        let result = quote(self);
        self.actors.get_mut(&token.id).unwrap().pending = old;
        result
    }

    pub(crate) fn admit_replacing_auto(
        &mut self, runtime: &mut MovementRuntime, token: ControlToken,
        admit: impl FnOnce(&mut Self, &mut MovementRuntime) -> Result<AttackAdmission, AttackActionError>,
    ) -> Result<AttackAdmission, AttackActionError> {
        if !self.pending_is_auto_attack(token) { return admit(self, runtime); }
        let id = self.actors.get_mut(&token.id).unwrap().pending.take().unwrap();
        let mut old = self.queue.get(id).expect("pending auto attack").value;
        // An unreleased windup still owns its entire effect allowance. Lend it
        // to the new cast; no stepping or target changes occur during admission.
        let leased = old.effect_lease.is_some();
        effect_reservation::release_remaining(&mut runtime.world, old.effect_lease.take());
        let result = admit(self, runtime);
        if matches!(result, Ok(AttackAdmission::Accepted(_))) {
            self.queue.cancel(id).expect("reserved auto attack");
        } else {
            if leased {
                // A rejected cast released any provisional claims. Rebuild the
                // previous claims from the same snapshot and eligible targets.
                old.effect_lease = match self.reserve_cast_effects(runtime, old.hit.target,
                    old.area, old.flight, false, old.status, old.control) {
                    Ok(lease) => lease,
                    Err(error) => {
                        self.queue.cancel(id);
                        return Err(error);
                    }
                };
                self.queue.replace_value(id, old).expect("reserved auto attack");
            }
            self.actors.get_mut(&token.id).unwrap().pending = Some(id);
        }
        result
    }
    pub fn resolutions(&self)->&[AttackResolution]{&self.resolved}
    /// Call only after the application has captured all results for delivery.
    pub fn clear_resolutions(&mut self){self.resolved.clear();self.effects.clear();self.status_feedback.clear();self.control_feedback.clear();}
    pub fn effect_events(&self)->&[infinite_core::EffectEvent]{&self.effects}
    pub(crate) fn record_effect(&mut self,event:infinite_core::EffectEvent){self.effects.push(event);}
    pub(crate) fn check_effect_room(&self,count:usize)->Result<(),AttackActionError>{if self.effects.len()+count>infinite_core::MAX_EFFECT_WORK{Err(AttackActionError::OutputFull)}else{Ok(())}}
    /// Process one shared deadline after its targets have been materialized.
    /// Core maintains acceptance order and resolves each expired buff before
    /// the next effect. Death observers run before any attack at this deadline.
    pub(crate) fn resolve_effect_batch<P:InteractionPolicy+?Sized>(&mut self,runtime:&mut MovementRuntime,now:u64,limit:usize,policy:&mut P)->usize{
        self.combat_scratch.clear();
        let report=runtime.world.resolve_effects_milliseconds_with_policy(now,limit.min(infinite_core::MAX_EFFECT_WORK-self.effects.len()),&mut self.effect_scratch,&mut self.combat_scratch,policy).expect("millisecond effects preflight");
        assert!(report.blocked.is_none()&&(report.overdue.is_none()||report.processed==limit),"owned bounded effect queue");
        self.effects.extend_from_slice(&self.effect_scratch);report.processed
    }
    fn resolve_single_effect<P:InteractionPolicy+?Sized>(&mut self,runtime:&mut MovementRuntime,now:u64,policy:&mut P)->infinite_core::EffectEvent{
        self.combat_scratch.clear();
        let report=runtime.world.resolve_effects_milliseconds_with_policy(now,1,&mut self.effect_scratch,&mut self.combat_scratch,policy).expect("effect timebase");
        assert!(report.blocked.is_none()&&report.processed==1,"reserved effect");
        let event=self.effect_scratch[0];Self::stop_effect_target(runtime,&event);self.effects.push(event);event
    }
    pub(crate) fn batch_event(&self,index:usize)->infinite_core::EffectEvent{self.effect_scratch[index]}
    pub(crate) fn stop_effect_target(runtime:&mut MovementRuntime,event:&infinite_core::EffectEvent){
        // The effect participant has already been integrated to this deadline.
        // Updating the multiplier now only affects its remaining interval.
        if matches!(event.kind,infinite_core::EffectEventKind::Health{outcome,..} if outcome.depleted()){
            runtime.world.clear_depleted_hit_statuses(event.target).expect("settled effect target");
            if let Some(token)=runtime.control_for(event.target){
                if let Some(a)=runtime.actors.get_mut(&token.id){a.charge_bps=10_000;}
                runtime.revoke(token).expect("live effect target");
            }
        }
        crate::battle::control::sync_speed(runtime,event.target,event.scheduled_at.0);
    }
    pub(crate) fn skill_deadlines(&self,token:ControlToken,id:u16,timing:CadenceTiming)->(u64,u64,Option<AttackReceipt>){
        let a=&self.actors[&token.id];let cd=a.cadence.cooldowns().iter().find(|d|d.key==id).map_or(0,|d|d.ready.0);
        let recovery=timing.recovery.and_then(|(key,_)|a.cadence.recoveries().iter().find(|d|d.key==key)).map_or(0,|d|d.ready.0);
        let pending=a.pending.and_then(|p|self.queue.get(p)).filter(|p|p.value.hit.attacker==token&&p.value.skill==id).map(|p|p.value.receipt);(cd,recovery,pending)
    }
    pub(crate) fn check_instant(&self,runtime:&MovementRuntime,token:ControlToken,skill:u16,timing:CadenceTiming,cost:u32,allow_auto_interrupt:bool)->Result<(),AttackActionError>{
        let a=self.actors.get(&token.id).ok_or(AttackActionError::UnknownActor)?;
        if a.token!=token{return Err(AttackActionError::Identity);}
        if let Some(p)=a.pending{
            let is_auto=self.queue.get(p).is_some_and(|t|t.value.auto_attack);
            if !allow_auto_interrupt||!is_auto{return Err(AttackActionError::Busy);}
        }
        if runtime.world.health(a.entity).map_err(ImpactError::from)?.is_depleted(){return Err(ImpactError::AttackerUnavailable.into());}
        if cost>0&&runtime.world.resource(a.entity)?.current<cost{return Err(infinite_core::ResourceError::Insufficient.into());}
        let now=Tick(runtime.tick().0.checked_mul(50).ok_or(AttackActionError::Time)?);let ready=a.cadence.readiness(skill,timing,now);
        if !ready.cooldown||!ready.recovery{return Err(AttackActionError::Cooldown);}
        Ok(())
    }
    /// Caller preflights effect mutation. No separate cooldown ledger is created.
    pub(crate) fn accept_instant(&mut self,runtime:&mut MovementRuntime,token:ControlToken,skill:u16,timing:CadenceTiming,cost:u32)->Result<(),AttackActionError>{
        let a=self.actors.get_mut(&token.id).ok_or(AttackActionError::UnknownActor)?;
        if a.token!=token{return Err(AttackActionError::Identity);}if a.pending.is_some(){return Err(AttackActionError::Busy);}
        if runtime.world.health(a.entity).map_err(ImpactError::from)?.is_depleted(){return Err(ImpactError::AttackerUnavailable.into());}
        if cost>0&&runtime.world.resource(a.entity)?.current<cost{return Err(infinite_core::ResourceError::Insufficient.into());}
        let now=Tick(runtime.tick().0.checked_mul(50).ok_or(AttackActionError::Time)?);let ready=a.cadence.readiness(skill,timing,now);
        if !ready.cooldown||!ready.recovery{return Err(AttackActionError::Cooldown);}a.cadence.accept_authorized(skill,timing,now)?;
        if cost>0{runtime.world.apply_resource(a.entity,infinite_core::ResourceCommand::Spend(cost)).expect("exclusive cost preflight");}Ok(())
    }
    pub fn queue_capacity_bytes(&self)->usize{self.queue.capacity_bytes()}
    /// Payload capacity only, excluding allocator/B-tree node metadata.
    pub fn area_capacity_bytes(&self)->usize{self.area.as_ref().map_or(0,AreaResolver::retained_payload_bytes)}
    /// Admit at a sealed world boundary, after application target/faction/formula
    /// authorization. Range and optional sight are rechecked at impact time.
    pub fn submit(&mut self,runtime:&mut MovementRuntime,token:ControlToken,sequence:u64,target:EntityId,profile:TargetedAttack)->Result<AttackAdmission,AttackActionError>{
        let flight=self.flight_rules.get(&token.id).copied();
        self.submit_shape(runtime,token,sequence,CastAim::Entity(target),profile,None,None,flight,true,0,None,&OpenInteractions)
    }
    pub fn submit_area(&mut self,runtime:&mut MovementRuntime,token:ControlToken,sequence:u64,target:EntityId,profile:TargetedAttack,area:AreaRule)->Result<AttackAdmission,AttackActionError>{
        area.validate()?;
        let flight=self.flight_rules.get(&token.id).copied();
        self.submit_shape(runtime,token,sequence,CastAim::Entity(target),profile,Some(area),None,flight,true,0,None,&OpenInteractions)
    }
    pub fn submit_skill(&mut self,runtime:&mut MovementRuntime,token:ControlToken,sequence:u64,target:EntityId,skill:AttackSkill)->Result<AttackAdmission,AttackActionError>{
        self.submit_with_policy(runtime,token,sequence,target,skill.profile,skill.area,Some(skill),&OpenInteractions)
    }
    pub(crate) fn submit_with_policy<P:InteractionPolicy+?Sized>(&mut self,runtime:&mut MovementRuntime,token:ControlToken,sequence:u64,target:EntityId,profile:TargetedAttack,area:Option<AreaRule>,skill:Option<AttackSkill>,policy:&P)->Result<AttackAdmission,AttackActionError>{
        let flight=self.flight_rules.get(&token.id).copied();
        self.submit_aimed_with_policy(runtime,token,sequence,CastAim::Entity(target),profile,area,skill,flight,true,0,None,policy)
    }
    pub(crate) fn submit_aimed_with_policy<P:InteractionPolicy+?Sized>(&mut self,runtime:&mut MovementRuntime,token:ControlToken,sequence:u64,aim:CastAim,profile:TargetedAttack,area:Option<AreaRule>,skill:Option<AttackSkill>,flight:Option<crate::ProjectileRule>,auto_attack:bool,flags:u8,charge_bps:Option<u16>,policy:&P)->Result<AttackAdmission,AttackActionError>{
        if let Some(area)=area{area.validate()?;}
        if flight.is_some()||area.is_some()||!matches!(aim,CastAim::Entity(_)){
            self.area.get_or_insert_with(AreaResolver::new);
        }
        self.submit_shape(runtime,token,sequence,aim,profile,area,skill,flight,auto_attack,flags,charge_bps,policy)
    }
    fn submit_shape<P:InteractionPolicy+?Sized>(&mut self,runtime:&mut MovementRuntime,token:ControlToken,sequence:u64,aim:CastAim,profile:TargetedAttack,area:Option<AreaRule>,skill:Option<AttackSkill>,flight:Option<crate::ProjectileRule>,auto_attack:bool,flags:u8,charge_bps:Option<u16>,policy:&P)->Result<AttackAdmission,AttackActionError>{
        self.prepare_effect_interval(runtime)?;
        let actor=self.actors.get(&token.id).ok_or(AttackActionError::UnknownActor)?;
        if actor.token!=token||runtime.control_for(actor.entity)!=Some(token){return Err(AttackActionError::Identity);}
        let request=Request{aim,flags,profile,area,skill,flight,charge_bps};
        if let Some((last,receipt))=actor.last{
            if sequence==receipt.sequence&&request==last{return Ok(AttackAdmission::Duplicate(receipt));}
            if sequence<=receipt.sequence{return Err(AttackActionError::Sequence);}
        }
        if sequence==0{return Err(AttackActionError::Sequence);}
        if actor.pending.is_some(){return Err(AttackActionError::Busy);}
        let world=runtime.world();
        if world.health(actor.entity).map_err(ImpactError::from)?.is_depleted(){return Err(ImpactError::AttackerUnavailable.into());}
        let from=world.position(actor.entity).map_err(RuntimeError::from)?;
        let homing = flight.filter(|r| r.mode == crate::ProjectileMode::Homing);
        if flight.is_some_and(|r| matches!(r.mode, crate::ProjectileMode::EntityHoming { .. }))
            && !matches!(aim, CastAim::Entity(_)) {
            return Err(ImpactError::TargetUnavailable.into());
        }
        if homing.is_some() && !matches!(aim, CastAim::Point(_)) {
            return Err(ImpactError::TargetUnavailable.into());
        }
        let (representative_target,damage)=match aim{
            CastAim::Entity(target)=>{
                if let Some(rule)=area{if !self.area.as_ref().is_some_and(|r|r.targets.get(&key(target)).is_some_and(|&(mask,_)|mask&rule.target_mask!=0)){return Err(ImpactError::TargetUnavailable.into());}}
                if actor.entity==target{return Err(ImpactError::SelfTarget.into());}
                if runtime.control_for(target).is_none(){return Err(ImpactError::TargetUnavailable.into());}
                if world.health(target).map_err(ImpactError::from)?.is_depleted(){return Err(ImpactError::TargetUnavailable.into());}
                let to=world.position(target).map_err(RuntimeError::from)?;
                let map=world.collision_map().expect("runtime map");
                let now_ms=runtime.tick().0.saturating_mul(50);
                let live_range=within_attack_range(from,to,profile.range);
                let live_sight=!profile.require_sight||map.segment_is_clear(from,to);
                if !live_sight{return Err(ImpactError::Occluded.into());}
                if !live_range{
                    let rewound=runtime.historical_target_matches(token.id,target,now_ms,|hist_pos|{
                        within_attack_range(from,hist_pos,profile.range)
                            &&(!profile.require_sight||map.segment_is_clear(from,hist_pos))
                    });
                    if rewound.is_none(){
                        return Err(ImpactError::OutOfRange.into());
                    }
                }
                let snap=if let Some(formula)=skill.and_then(|s|s.physical){
                    let s=DamageSnapshot::new(world.combat_attributes(actor.entity).map_err(ImpactError::from)?,formula)?;
                    s.resolve(world.combat_attributes(target).map_err(ImpactError::from)?)?;Some(s)
                }else{None};
                (target,snap)
            }
            CastAim::Point(point)=>{
                let target = if let Some(rule) = homing {
                    let selection = crate::flights::AimSelection { owner: actor.entity, point, range: profile.range,
                        mask: rule.target_mask, skill: profile.skill, flags, sight: profile.require_sight,
                        at_ms: runtime.tick().0.checked_mul(50).ok_or(AttackActionError::Time)?,
                        needs_attributes: skill.is_some_and(|s| s.physical.is_some()) };
                    selection.closest(runtime, &self.area.as_ref().ok_or(ImpactError::TargetUnavailable)?.targets, policy)?
                } else {
                    let point = bounded_point(from, point, profile.range, flight)?;
                    if profile.require_sight&&!world.collision_map().expect("runtime map").segment_is_clear(from,point){return Err(ImpactError::Occluded.into());}
                    actor.entity
                };
                let snap=if let Some(formula)=skill.and_then(|s|s.physical){
                    Some(DamageSnapshot::new(world.combat_attributes(actor.entity).map_err(ImpactError::from)?,formula)?)
                }else{None};
                (target,snap)
            }
            CastAim::Direction{dx,dy}=>{
                if dx==0&&dy==0{return Err(RuntimeError::Direction.into());}
                let _=ray_endpoint(from,i64::from(dx),i64::from(dy),profile.range)?;
                let snap=if let Some(formula)=skill.and_then(|s|s.physical){
                    Some(DamageSnapshot::new(world.combat_attributes(actor.entity).map_err(ImpactError::from)?,formula)?)
                }else{None};
                (actor.entity,snap)
            }
        };
        let now=runtime.tick().0.checked_mul(50).ok_or(AttackActionError::Time)?;
        let cast_request=infinite_core::ApplicationCastRequest{source:actor.entity,target:representative_target,skill:profile.skill,sequence,accepted_ms:now};
        let base_cost=skill.map_or(0,|s|s.resource_cost);
        let cost=policy.cast_resource_cost(cast_request,base_cost);
        if cost!=0 && world.resource(actor.entity)?.current<cost{return Err(infinite_core::ResourceError::Insufficient.into());}
        let due=now.checked_add(u64::from(profile.windup_ms)).ok_or(AttackActionError::Time)?;
        let early_repeat=actor.admitted_cadence(profile,now,&self.flights,policy).ok_or(AttackActionError::Cooldown)?;
        if self.bounded_admission{self.check_cast_work(runtime,area,flight)?;}
        if flight.is_some(){
        let flight_slots=self.pending_flight_slots();let flight_hits=self.pending_hit_reservation()+self.flight_hit_reservation();let flight_new=flight.map_or(0,|f|f.hit_budget(self.area_reservation()));
        if flight.is_some_and(|f|self.flights.len()+flight_slots+usize::from(f.volley.count)>crate::MAX_RUNTIME_PROJECTILES||flight_hits+flight_new>self.hit_capacity){return Err(AttackActionError::FlightFull);}
        }
        self.queue.check_schedule()?;
        let status=self.status_rules.get(&(token.id,profile.skill)).copied();let control=self.control_rules.get(&(token.id,profile.skill)).copied();
        let broad_aim=!matches!(aim,CastAim::Entity(_));
        let effect_lease=self.reserve_cast_effects(runtime,representative_target,area,flight,broad_aim,status,control)?;
        let captured=match charge_bps {
            Some(ratio)=>policy.snapshot_charged_cast(runtime.world(),cast_request,early_repeat,ratio),
            None=>policy.snapshot_cast_with_cadence(runtime.world(),cast_request,early_repeat),
        };
        let application=match captured{
            Ok(snapshot) if snapshot.is_none()||damage.is_none()=>snapshot,
            // There is only one raw formula owner per cast. Failure releases
            // this uncharged admission's reservation, not another cast's work.
            _=>{effect_reservation::release_remaining(&mut runtime.world,effect_lease);return Err(ImpactError::DamageRejected.into());},
        };
        let actor=self.actors.get_mut(&token.id).expect("validated owner");
        if let Err(error)=actor.cadence.accept_authorized(profile.skill,profile.timing_ms,Tick(now)){
            effect_reservation::release_remaining(&mut runtime.world,effect_lease);return Err(error.into());
        }
        let receipt=AttackReceipt{sequence,accepted_ms:now,due_ms:due};
        let hit=Impact{attacker:token,target:representative_target,range:profile.range,damage:profile.damage,require_sight:profile.require_sight};
        let aimed_launch_payment = !matches!(aim, CastAim::Entity(_))
            && flight.is_some_and(|rule| rule.pay_on_aimed_launch);
        let charged_point_release = charge_bps.is_some() && flight.is_some()
            && profile.windup_ms != 0 && matches!(aim, CastAim::Point(_));
        let launch_cost=if homing.is_some() || aimed_launch_payment || charged_point_release {
            cost
        } else {
            if cost!=0 {runtime.world.apply_resource(actor.entity,infinite_core::ResourceCommand::Spend(cost)).expect("exclusive resource preflight");}
            0
        };
        let pending=Pending{aim,flags,auto_attack,skill:profile.skill,token,entity:actor.entity,receipt,hit,area,damage,application,flight,launch_cost,status,control,effect_lease};
        let task=self.queue.schedule(Tick(due),pending).expect("exclusive preflight");
        if let Some(lock) = pending.explicit_lock() { self.explicit_locks.insert(lock); }
        actor.pending=Some(task);actor.last=Some((request,receipt));
        policy.cast_resource_committed(cast_request,base_cost,cost);
        Ok(AttackAdmission::Accepted(receipt))
    }
    /// Trusted boundary cancellation. It never refunds cooldown or erases replay
    /// protection, and is not itself a network command acknowledgement.
    pub fn cancel(&mut self,token:ControlToken)->Result<Option<AttackReceipt>,AttackActionError>{
        self.cancel_with_aim(token).map(|opt|opt.map(|(r,_)|r))
    }
    pub(crate) fn cancel_with_aim(&mut self,token:ControlToken)->Result<Option<(AttackReceipt,CastAim)>,AttackActionError>{
        let actor=self.actors.get_mut(&token.id).ok_or(AttackActionError::UnknownActor)?;
        if actor.token!=token{return Err(AttackActionError::Identity);}
        Ok(actor.pending.take().and_then(|task|self.queue.cancel(task)).map(|task|{
            if let Some(lock) = task.value.explicit_lock() { self.explicit_locks.remove(&lock); }
            if let Some(lease)=task.value.effect_lease{self.effect_releases.push(lease);}
            (task.value.receipt,task.value.aim)
        }))
    }
    /// Owns one complete interval. Conservatively reserves output for every
    /// pending action before advancing time, including future deadlines. Thus
    /// pressure is explicit and cannot partially consume a world interval.
    pub fn step(&mut self,runtime:&mut MovementRuntime,log:&mut ImpactLog)->Result<StepReport,AttackActionError>{
        self.step_with_policy(runtime,log,&mut OpenInteractions)
    }
    pub fn step_with_policy<P:InteractionPolicy+?Sized>(&mut self,runtime:&mut MovementRuntime,log:&mut ImpactLog,policy:&mut P)->Result<StepReport,AttackActionError>{
        self.step_observed(runtime,log,policy,|_,_,_,_:&P|())
    }
    pub(crate) fn check_step(&self,runtime:&MovementRuntime,log:&ImpactLog,extra:usize,extra_cuts:usize,reflect:bool)->Result<usize,AttackActionError>{
        let start=runtime.tick().0.checked_mul(50).ok_or(AttackActionError::Time)?;
        let end=start.checked_add(50).ok_or(AttackActionError::Time)?;
        let effects=runtime.world().effect_work_through_milliseconds(end)?;
        if runtime.world().next_effect_milliseconds()?.is_some_and(|e|e.next_due.0<start){return Err(AttackActionError::Time);}
        if self.queue.peek().is_some_and(|task|task.due.0<start){return Err(AttackActionError::Time);}
        if self.bounded_admission{
            let work=self.action_work(runtime,extra,extra_cuts,0)?;
            self.check_action_work(work)?;
            // Current journals must be captured between intervals. The work
            // limit includes effects transferred from future hit leases.
            self.check_effect_room(effects)?;
            log.check_batch(Tick(runtime.tick().0.checked_add(1).ok_or(AttackActionError::Time)?),work.hits)?;
            return Ok(effects);
        }
        let hits=self.pending_hit_reservation()+extra+self.flight_hit_reservation();
        let control=usize::from(!self.control_rules.is_empty());let short=control;
        let effects=effects+short*hits;self.check_effect_room(effects)?;
        if self.resolved.len()+hits>self.hit_capacity||(control!=0&&self.control_feedback.len()+hits>self.hit_capacity){return Err(AttackActionError::OutputFull);}
        // Worst-case materialization per distinct area deadline, plus two
        // participant reads per hit and one stop per possible follower.
        let cuts=self.actors.values().filter_map(|a|a.pending.and_then(|p|self.queue.get(p))).filter(|p|p.value.area.is_some()).map(|p|p.due.0).collect::<std::collections::BTreeSet<_>>().len();
        let reaction=usize::from(self.reaction_queries);
        // Immediate NPC retargeting may stop one participant per hit/effect.
        if (cuts+extra_cuts+usize::from(self.flights.len()+self.queue.len()+extra>0))*runtime.actors.len()+(2+reaction*(1+usize::from(reflect))+control)*hits+self.capacity+(1+reaction)*effects>crate::MAX_FRAME_QUERIES as usize{return Err(AttackActionError::OutputFull);}
        log.check_batch(Tick(runtime.tick().0.checked_add(1).ok_or(AttackActionError::Time)?),hits)?;Ok(effects)
    }
    pub(crate) fn step_observed<P:InteractionPolicy+?Sized>(&mut self,runtime:&mut MovementRuntime,log:&mut ImpactLog,policy:&mut P,mut observer:impl FnMut(&mut crate::MovementFrame<'_>,ActionObservation<'_>,&mut Self,&P))->Result<StepReport,AttackActionError>{
        self.prepare_effect_interval(runtime)?;
        let reflect=policy.may_reflect();
        let effect_work=self.check_step(runtime,log,0,0,reflect)?;
        let start=runtime.tick().0*50;let end=start+50;
        if let Some(area)=&mut self.area{area.begin_step();}
        let mut area_budget=infinite_core::CombatQueryBudget::new(u32::MAX);
        let (report,())=runtime.step_with(|frame|{
            self.flights.expire_finished(&mut frame.runtime.world,end);
            loop{
                let effect=frame.runtime.world().next_effect_milliseconds().expect("timebase preflight").filter(|e|e.next_due.0<=end);
                let attack=self.queue.peek().filter(|task|task.due.0<=end).copied();
                if let Some(effect)=effect.filter(|e|attack.is_none_or(|a|e.next_due<=a.due)){
                    frame.advance_to(((effect.next_due.0-start)*1000)as u32).expect("bounded effect deadline");
                    if effect_work<128{
                        if let Some(token)=frame.runtime.control_for(effect.target){frame.position(token).expect("reserved effect participant");}
                        let event=self.resolve_single_effect(frame.runtime,effect.next_due.0,policy);observer(frame,ActionObservation::Effect(&event),self,&*policy);continue;
                    }
                    frame.runtime.world().effect_targets_through_milliseconds(effect.next_due.0,&mut self.effect_targets).expect("effect timebase");
                    for target in &self.effect_targets{if let Some(token)=frame.runtime.control_for(*target){frame.position(token).expect("reserved effect participant");}}
                    let count=self.resolve_effect_batch(frame.runtime,effect.next_due.0,infinite_core::MAX_EFFECT_WORK,policy);
                    for index in 0..count{let event=self.batch_event(index);Self::stop_effect_target(frame.runtime,&event);observer(frame,ActionObservation::Effect(&event),self,&*policy);}continue;
                }
                let Some(task)=attack else{break;};
                frame.advance_to(((task.due.0-start)*1000)as u32).expect("bounded monotonic deadlines");
                self.queue.pop_due(Tick(end));
                if let Some(actor)=self.actors.get_mut(&task.value.token.id){actor.pending=None;}
                let pending=task.value;
                if let Some(lock) = pending.explicit_lock() { self.explicit_locks.remove(&lock); }
                let invalid=frame.runtime.control_for(pending.entity)!=Some(pending.token)||frame.runtime.world().health(pending.entity).is_ok_and(|h|h.is_depleted());
                if pending.flight.is_none()||invalid{if let Some(lease)=pending.effect_lease{self.effect_releases.push(lease);}}
                let kind=if pending.flight.is_some(){InteractionKind::Projectile{skill:pending.skill}}else{InteractionKind::Direct{skill:pending.skill}};
                if !matches!(pending.aim,CastAim::Entity(_)){
                    if invalid{
                        let resolution=AttackResolution{attacker:pending.token,target:pending.hit.target,request:pending.receipt,result:Err(ImpactError::AttackerUnavailable)};
                        observer(frame,ActionObservation::Attack(&resolution),self,&*policy);self.resolved.push(resolution);continue;
                    }
                    let aim_point=match pending.aim{
                        CastAim::Point(p) if pending.flight.is_some_and(|rule| rule.clamp_point_to_range) =>
                            frame.position(pending.token).map_err(ImpactError::from)
                                .and_then(|from| bounded_point(from, p, pending.hit.range, pending.flight)),
                        CastAim::Point(p)=>Ok(p),
                        CastAim::Direction{dx,dy}=>frame.position(pending.token).map_err(ImpactError::from).and_then(|from|ray_endpoint(from,i64::from(dx),i64::from(dy),pending.hit.range)),
                        CastAim::Entity(_)=>unreachable!(),
                    };
                    let aim_point=match aim_point{
                        Ok(p)=>p,
                        Err(error)=>{
                            if pending.flight.is_some(){if let Some(lease)=pending.effect_lease{self.effect_releases.push(lease);}}
                            let resolution=AttackResolution{attacker:pending.token,target:pending.hit.target,request:pending.receipt,result:Err(error)};
                            observer(frame,ActionObservation::Attack(&resolution),self,&*policy);self.resolved.push(resolution);continue;
                        }
                    };
                    if let Some(rule)=pending.flight{
                        let area=self.area.get_or_insert_with(AreaResolver::new);
                        let result=(||{
                            if pending.launch_cost!=0 && frame.runtime.world.resource(pending.entity).map_err(ImpactError::Resource)?.current<pending.launch_cost {
                                return Err(ImpactError::Resource(infinite_core::ResourceError::Insufficient));
                            }
                            let capacity=if self.bounded_admission{self.capacity}else{0};
                            if rule.mode == crate::ProjectileMode::Homing {
                                area.sync_spatial(frame).map_err(ImpactError::Area)?;
                                let lock = crate::flights::AimSelection { owner: pending.entity, point: aim_point, range: pending.hit.range,
                                    mask: rule.target_mask, skill: pending.skill, flags: pending.flags, sight: pending.hit.require_sight,
                                    at_ms: task.due.0, needs_attributes: pending.damage.is_some() }
                                    .closest(frame.runtime, &area.targets, policy)?;
                                self.flights.launch(frame,pending.token,lock,pending.hit.range,pending.hit.require_sight,pending.skill,pending.flags,rule,pending.hit.damage,pending.damage,pending.application,pending.status,pending.control,pending.effect_lease,capacity,&area.targets)?;
                            } else {
                                self.flights.launch_at_point(frame,pending.token,aim_point,pending.hit.range,pending.hit.require_sight,matches!(pending.aim,CastAim::Point(_)),pending.skill,pending.flags,rule,pending.hit.damage,pending.damage,pending.application,pending.status,pending.control,pending.effect_lease,capacity,&area.targets)?;
                            }
                            if pending.launch_cost!=0 {
                                frame.runtime.world.apply_resource(pending.entity,infinite_core::ResourceCommand::Spend(pending.launch_cost)).expect("exclusive launch cost preflight");
                            }
                            Ok(())
                        })();
                        if let Err(error)=result{
                            if let Some(lease)=pending.effect_lease{self.effect_releases.push(lease);}
                            let resolution=AttackResolution{attacker:pending.token,target:pending.hit.target,request:pending.receipt,result:Err(error)};
                            observer(frame,ActionObservation::Attack(&resolution),self,&*policy);self.resolved.push(resolution);
                        }
                        continue;
                    }
                    if let Some(rule)=pending.area{
                        let area=self.area.get_or_insert_with(AreaResolver::new);
                        match area.collect_at_point(frame,pending.token,aim_point,pending.hit.range,pending.hit.require_sight,rule,&mut area_budget,pending.skill,pending.flags,policy){
                            Ok(impact_reach)=>{
                                let count=area.hits.len();
                                for index in 0..count{
                                    let selected=self.area.as_ref().unwrap();
                                    let target=selected.hits[index].entity;
                                    let scale=selected.impact_scale(rule,index);
                                    let context=pending.application.as_ref().map(|snapshot|infinite_core::CastImpact{snapshot,scale_per_mille:scale,ordinal:index as u32});
                                    let result=resolve_damage(frame,&pending,target).and_then(|damage|frame.apply_cast_impact(Impact{target,range:impact_reach,damage:AreaRule::scaled_damage(damage,scale),require_sight:false,..pending.hit},pending.skill,pending.flags,context,log,policy));
                                    let resolution=AttackResolution{attacker:pending.token,target,request:pending.receipt,result};
                                    if let Ok(hit)=&resolution.result{crate::battle::hit_status::apply(&mut frame.runtime.world,*hit,pending.status,pending.effect_lease,policy,&mut self.status_feedback);}
                                    observer(frame,ActionObservation::Attack(&resolution),self,&*policy);if let Ok(hit)=&resolution.result{self.notify_control(frame,*hit,pending.control,pending.effect_lease,policy,&mut observer);}self.resolved.push(resolution);
                                    if reflect&&self.resolved.last().unwrap().result.as_ref().is_ok_and(|hit|hit.reflected.is_some_and(|r|r.health.depleted())){break;}
                                }
                            }
                            Err(e)=>{
                                let resolution=AttackResolution{attacker:pending.token,target:pending.hit.target,request:pending.receipt,result:Err(ImpactError::Area(e))};
                                observer(frame,ActionObservation::Attack(&resolution),self,&*policy);self.resolved.push(resolution);
                            }
                        }
                        continue;
                    }
                    let origin=frame.position(pending.token).expect("validated caster");
                    let (seg_from,seg_to,sweep_radius)=match pending.aim{
                        CastAim::Direction{..}=>(origin,aim_point,96),
                        CastAim::Point(p)=>(p,p,128.min(pending.hit.range.max(1))),
                        CastAim::Entity(_)=>unreachable!(),
                    };
                    let area=self.area.get_or_insert_with(AreaResolver::new);
                    match area.first_along_segment(frame,pending.token,seg_from,seg_to,sweep_radius,pending.hit.require_sight,&mut area_budget,pending.skill,pending.flags,policy){
                        Ok(Some(target))=>{
                            let context=pending.application.as_ref().map(|snapshot|infinite_core::CastImpact{snapshot,scale_per_mille:1000,ordinal:0});
                            let result=resolve_damage(frame,&pending,target).and_then(|damage|frame.apply_cast_impact(Impact{target,range:pending.hit.range.saturating_add(sweep_radius),damage,require_sight:false,..pending.hit},pending.skill,pending.flags,context,log,policy));
                            let resolution=AttackResolution{attacker:pending.token,target,request:pending.receipt,result};
                            if let Ok(hit)=&resolution.result{crate::battle::hit_status::apply(&mut frame.runtime.world,*hit,pending.status,pending.effect_lease,policy,&mut self.status_feedback);}
                            observer(frame,ActionObservation::Attack(&resolution),self,&*policy);if let Ok(hit)=&resolution.result{self.notify_control(frame,*hit,pending.control,pending.effect_lease,policy,&mut observer);}self.resolved.push(resolution);
                        }
                        Ok(None)=>{}
                        Err(e)=>{
                            let resolution=AttackResolution{attacker:pending.token,target:pending.hit.target,request:pending.receipt,result:Err(ImpactError::Area(e))};
                            observer(frame,ActionObservation::Attack(&resolution),self,&*policy);self.resolved.push(resolution);
                        }
                    }
                    continue;
                }
                // Direct hits are checked after materializing positions in apply_impact.
                // Only locked area/flight selection needs this earlier gate.
                if !invalid&&(pending.area.is_some()||pending.flight.is_some())&&!policy.permits_cast(frame.runtime.world(),frame.interaction(pending.entity,pending.hit.target,kind),pending.flags){
                    if pending.flight.is_some(){if let Some(lease)=pending.effect_lease{self.effect_releases.push(lease);}}
                    let resolution=AttackResolution{attacker:pending.token,target:pending.hit.target,request:pending.receipt,result:Err(ImpactError::PolicyDenied)};
                    observer(frame,ActionObservation::Attack(&resolution),self,&*policy);self.resolved.push(resolution);continue;
                }
                if let Some(rule)=pending.flight.filter(|_|!invalid){
                    let result=self.flights.launch(frame,pending.token,pending.hit.target,pending.hit.range,pending.hit.require_sight,pending.skill,pending.flags,rule,pending.hit.damage,pending.damage,pending.application,pending.status,pending.control,pending.effect_lease,if self.bounded_admission{self.capacity}else{0},&self.area.as_ref().expect("flight target registry").targets);
                    if let Err(error)=result{if let Some(lease)=pending.effect_lease{self.effect_releases.push(lease);}let resolution=AttackResolution{attacker:pending.token,target:pending.hit.target,request:pending.receipt,result:Err(error)};
                    observer(frame,ActionObservation::Attack(&resolution),self,&*policy);if let Ok(hit)=&resolution.result{self.notify_control(frame,*hit,pending.control,pending.effect_lease,policy,&mut observer);}self.resolved.push(resolution);}continue;
                }
                if pending.area.is_some()&&!invalid&&(frame.runtime.control_for(pending.hit.target).is_none()||!frame.runtime.world().health(pending.hit.target).is_ok_and(|h|!h.is_depleted())||!self.area_eligible(pending.hit.target,pending.area.unwrap())){
                    let resolution=AttackResolution{attacker:pending.token,target:pending.hit.target,request:pending.receipt,result:Err(ImpactError::TargetUnavailable)};
                    observer(frame,ActionObservation::Attack(&resolution),self,&*policy);if let Ok(hit)=&resolution.result{self.notify_control(frame,*hit,pending.control,pending.effect_lease,policy,&mut observer);}self.resolved.push(resolution);continue;
                }
                if let Some(rule)=pending.area.filter(|_|!invalid){
                    let area=self.area.as_mut().expect("area admitted with resolver");
                    let selected = if pending.flags == 0 {
                        area.collect(frame,pending.token,pending.hit.target,pending.hit.range,pending.hit.require_sight,rule,&mut area_budget,pending.skill,policy)
                    } else {
                        area.collect_with_flags(frame,pending.token,pending.hit.target,pending.hit.range,pending.hit.require_sight,rule,&mut area_budget,pending.skill,pending.flags,policy)
                    };
                    if selected.is_ok()&&!area.hits.is_empty(){
                        let count=area.hits.len();
                        let splash_extra=match rule.shape{crate::AreaShape::GroundCircle{radius}|crate::AreaShape::GroundNearest{radius,..}=>radius.get(),_=>0};
                        for index in 0..count{
                            let selected=self.area.as_ref().unwrap();
                            let target=selected.hits[index].entity;
                            let scale=selected.impact_scale(rule,index);
                            let context=pending.application.as_ref().map(|snapshot|infinite_core::CastImpact{snapshot,scale_per_mille:scale,ordinal:index as u32});
                            let result=resolve_damage(frame,&pending,target).and_then(|damage|frame.apply_cast_impact(Impact{target,range:pending.hit.range.saturating_add(splash_extra),damage:match rule.shape {
                                crate::AreaShape::GroundNearest { .. } => AreaRule::scaled_damage(damage,scale),
                                _ => rule.damage(damage,count),
                            },..pending.hit},pending.skill,pending.flags,context,log,policy));
                            let resolution=AttackResolution{attacker:pending.token,target,request:pending.receipt,result};
                            if let Ok(hit)=&resolution.result{crate::battle::hit_status::apply(&mut frame.runtime.world,*hit,pending.status,pending.effect_lease,policy,&mut self.status_feedback);}
                    observer(frame,ActionObservation::Attack(&resolution),self,&*policy);if let Ok(hit)=&resolution.result{self.notify_control(frame,*hit,pending.control,pending.effect_lease,policy,&mut observer);}self.resolved.push(resolution);
                            // The observer has already emitted both damages and
                            // retired the dead source. This released cast has no
                            // further hits or windups to cancel on other targets.
                            if reflect&&self.resolved.last().unwrap().result.as_ref().is_ok_and(|hit|hit.reflected.is_some_and(|r|r.health.depleted())){break;}
                        }
                        continue;
                    }
                    let error=selected.err().map_or(ImpactError::OutOfRange,ImpactError::Area);
                    let resolution=AttackResolution{attacker:pending.token,target:pending.hit.target,request:pending.receipt,result:Err(error)};
                    observer(frame,ActionObservation::Attack(&resolution),self,&*policy);if let Ok(hit)=&resolution.result{self.notify_control(frame,*hit,pending.control,pending.effect_lease,policy,&mut observer);}self.resolved.push(resolution);
                }else{
                    let context=pending.application.as_ref().map(|snapshot|infinite_core::CastImpact{snapshot,scale_per_mille:1000,ordinal:0});
                    let result=if invalid{Err(ImpactError::AttackerUnavailable)}else{resolve_damage(frame,&pending,pending.hit.target).and_then(|damage|frame.apply_cast_impact(Impact{damage,..pending.hit},pending.skill,pending.flags,context,log,policy))};
                    let resolution=AttackResolution{attacker:pending.token,target:pending.hit.target,request:pending.receipt,result};
                    if let Ok(hit)=&resolution.result{crate::battle::hit_status::apply(&mut frame.runtime.world,*hit,pending.status,pending.effect_lease,policy,&mut self.status_feedback);}
                    observer(frame,ActionObservation::Attack(&resolution),self,&*policy);if let Ok(hit)=&resolution.result{self.notify_control(frame,*hit,pending.control,pending.effect_lease,policy,&mut observer);}self.resolved.push(resolution);
                }
            }
            if self.flights.len()>0{
                frame.advance_to(50_000).expect("reserved flight cut");
                let area=self.area.get_or_insert_with(AreaResolver::new);
                self.flights.step(frame,area,log,policy);
                for i in 0..self.flights.outcomes.len(){let (hit,status,control,lease)=self.flights.outcomes[i];crate::battle::hit_status::apply(&mut frame.runtime.world,hit,status,lease,policy,&mut self.status_feedback);observer(frame,ActionObservation::Flight(&hit),self,&*policy);self.notify_control(frame,hit,control,lease,policy,&mut observer);}
            }
            self.flights.finish_outcomes(&mut frame.runtime.world);
        })?;
        self.flush_effect_releases(&mut runtime.world);
        Ok(report)
    }
}
fn resolve_damage(frame:&crate::MovementFrame<'_>,pending:&Pending,target:EntityId)->Result<NonZeroU32,ImpactError>{
    match pending.damage{Some(snapshot)=>snapshot.resolve(frame.runtime.world().combat_attributes(target)?),None=>Ok(pending.hit.damage)}
}
