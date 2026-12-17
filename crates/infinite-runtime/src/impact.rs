//! Trusted post-formula impact settlement at a shared movement event time.
//! This is not a player attack command: faction, skill/cadence and multi-target
//! selection belong to the action owner before invoking this primitive.
use std::num::NonZeroU32;
use infinite_core::{Interaction,InteractionKind,InteractionTime,InteractionOutcome,InteractionPolicy,OpenInteractions,DamageOutcome,EntityId,HealthError,HealthOutcome,ResourceOutcome,Tick,within_attack_range};
use crate::{ControlToken,MovementFrame,RuntimeError,MAX_FRAME_QUERIES};

pub const MAX_IMPACT_EVENTS:usize=8192;
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Impact{
    pub attacker:ControlToken,
    pub target:EntityId,
    pub range:u32,
    pub damage:NonZeroU32,
    pub require_sight:bool,
}
/// Compact damage journal. Current shield state is projected from World;
/// retaining complete before/after shield profiles in every hit is unnecessary.
/// The standalone core DamageExchange still exposes the complete transition.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct ImpactDamage{
    pub health:HealthOutcome,pub absorbed:u32,pub resource:Option<ResourceOutcome>,
}
impl From<DamageOutcome> for ImpactDamage{
    fn from(outcome:DamageOutcome)->Self{Self{health:outcome.health,absorbed:outcome.absorbed,resource:outcome.resource}}
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct TimedImpact{
    /// Map-local event order, independent of render frames and transport ACKs.
    pub sequence:u64,
    /// This interval's end tick, with offset from its preceding boundary.
    pub tick:Tick,
    pub offset_micros:u32,
    pub attacker:EntityId,
    pub target:EntityId,
    pub outcome:ImpactDamage,
    pub skill:u16,
    pub projectile:bool,
    /// One nonrecursive reaction; the original target is its source. Kept in
    /// this bounded record so both hits can precede both death notifications.
    pub reflected:Option<ImpactDamage>,
    /// Actual capped source gains after reflection; snapshot state is final,
    /// while damage event remaining-HP still describes its historical hit.
    pub recovered:infinite_core::HitRecovery,
    /// Optional application quote for the already reserved on-hit attachment.
    /// Captured before HP mutation, including deferred projectile cohorts.
    pub hit_status_damage:Option<NonZeroU32>,
    /// Optional multi-channel damage breakdown (physical / elemental / poison / true).
    pub breakdown:Option<infinite_core::DamageBreakdown>,
    /// Target resource (mana/stamina) burned on this hit.
    pub burned_resource:u32,
    /// Optional collision-checked knockback/pull displacement settled on living target.
    pub displaced:Option<infinite_core::HitDisplacementOutcome>,
    /// True if the knockback displacement also requested interrupting uncommitted casts.
    pub displaced_interrupt:bool,
}
#[derive(Debug)]
pub enum ImpactError{
    InvalidCapacity,Full,SequenceExhausted,TimeOrder,SelfTarget,
    AttackerUnavailable,TargetUnavailable,OutOfRange,Occluded,PolicyDenied,
    Runtime(RuntimeError),Health(HealthError),Area(crate::AreaError),Attribute(infinite_core::AttributeError),ZeroDamage,
    DamageRejected,Exchange(infinite_core::DamageExchangeError),Resource(infinite_core::ResourceError),
}
impl From<infinite_core::AttributeError> for ImpactError{fn from(e:infinite_core::AttributeError)->Self{Self::Attribute(e)}}
impl From<RuntimeError> for ImpactError{fn from(e:RuntimeError)->Self{Self::Runtime(e)}}
impl From<HealthError> for ImpactError{fn from(e:HealthError)->Self{Self::Health(e)}}
/// Reusable bounded journal. The owner captures these ordered outcomes before
/// clearing; clearing never resets the sequence or grants permission to replay.
pub struct ImpactLog{events:Vec<TimedImpact>,limit:usize,next:u64,last:Option<(u64,u32)>}
impl ImpactLog{
    pub fn new(limit:usize)->Result<Self,ImpactError>{
        Self::build(limit, true)
    }
    pub(crate) fn build(limit: usize, reserve: bool) -> Result<Self, ImpactError> {
        if limit==0||limit>MAX_IMPACT_EVENTS{return Err(ImpactError::InvalidCapacity);}
        Ok(Self{events:Vec::with_capacity(if reserve { limit } else { 0 }),limit,next:1,last:None})
    }
    pub fn events(&self)->&[TimedImpact]{&self.events}
    pub fn clear(&mut self){self.events.clear();}
    pub fn remaining(&self)->usize{self.limit-self.events.len()}
    pub fn retained_payload_bytes(&self)->usize{self.events.capacity()*std::mem::size_of::<TimedImpact>()}
    pub(crate) fn check_batch(&self,tick:Tick,count:usize)->Result<(),ImpactError>{
        if count==0{return Ok(());}
        if self.remaining()<count{return Err(ImpactError::Full);}
        self.check(tick,0)?;
        self.next.checked_add(count as u64).ok_or(ImpactError::SequenceExhausted)?;
        Ok(())
    }
    fn check(&self,tick:Tick,offset:u32)->Result<(),ImpactError>{
        if self.events.len()==self.limit{return Err(ImpactError::Full);}
        self.next.checked_add(1).ok_or(ImpactError::SequenceExhausted)?;
        if self.last.is_some_and(|last|last>(tick.0,offset)){return Err(ImpactError::TimeOrder);}
        Ok(())
    }
}
impl MovementFrame<'_>{
    /// A committed cast may outlive source death. The flight owner has already
    /// selected the actual first eligible swept target and verified generation.
    pub(crate) fn apply_committed_cast_impact<P:InteractionPolicy+?Sized>(&mut self,attacker:EntityId,target:EntityId,damage:NonZeroU32,skill:u16,flags:u8,cast:Option<infinite_core::CastImpact<'_>>,log:&mut ImpactLog,policy:&mut P)->Result<TimedImpact,ImpactError>{
        let tick=self.tick();let offset=self.offset_micros();log.check(tick,offset)?;
        let attacker_pos=self.runtime.world.position(attacker).map_err(RuntimeError::from)?;let token=self.runtime.control_for(target).ok_or(ImpactError::TargetUnavailable)?;
        let target_pos=self.position(token)?;
        let interaction=self.interaction(attacker,target,InteractionKind::Projectile{skill});
        if !policy.permits_cast(self.runtime.world(),interaction,flags){return Err(ImpactError::PolicyDenied);}
        let (quote,breakdown)=policy.resolve_hit_damage(self.runtime.world(),interaction,cast,damage).map_err(|_|ImpactError::DamageRejected)?;
        let damage=quote.damage;
        let damage=match cast{Some(c)=>policy.prepare_cast_damage(self.runtime.world(),interaction,c,damage),None=>policy.prepare_damage(self.runtime.world(),interaction,damage)}.map_err(|_|ImpactError::DamageRejected)?;
        let source=self.runtime.control_for(attacker);
        if policy.may_reflect(){if let Some(source)=source{self.position(source)?;}}
        let (outcome,reflected)=self.settle_impact(interaction,damage,cast,policy)?;
        let (recovered,burned_resource,displaced,displaced_interrupt)=self.settle_impact_side_effects(interaction,attacker_pos,target_pos,token,cast,outcome,breakdown,policy);
        policy.committed_cast(self.runtime.world(),interaction,cast,InteractionOutcome::Damage(outcome));
        if let Some(reflected_outcome)=reflected{
            let reflected_interaction=Interaction{source:interaction.target,target:interaction.source,time:interaction.time,kind:interaction.kind};
            policy.committed(self.runtime.world(),reflected_interaction,InteractionOutcome::Damage(reflected_outcome));
        }
        let reflected=reflected.map(Into::into);
        let event=TimedImpact{sequence:log.next,tick,offset_micros:offset,attacker,target,outcome:outcome.into(),skill,projectile:true,reflected,recovered,hit_status_damage:quote.hit_status_damage,breakdown,burned_resource,displaced,displaced_interrupt};log.events.push(event);log.next+=1;log.last=Some((tick.0,offset));if outcome.health.depleted(){self.runtime.revoke(token)?;}if reflected.is_some_and(|r|r.health.depleted()){if let Some(source)=source{self.runtime.revoke(source)?;}}Ok(event)
    }
    /// Uses both participants' positions at this exact event time. Preflight
    /// output/query capacity and identities before changing health or movement.
    /// Caller must not use this targeted primitive for a first-hit projectile
    /// until the sweep has selected its actual target, or as an area selector.
    pub fn apply_impact(&mut self,hit:Impact,log:&mut ImpactLog)->Result<TimedImpact,ImpactError>{
        self.apply_impact_with_policy(hit,0,log,&mut OpenInteractions)
    }
    pub(crate) fn interaction(&self,source:EntityId,target:EntityId,kind:InteractionKind)->Interaction{
        Interaction{source,target,kind,time:InteractionTime::Milliseconds((self.tick().0-1)*50+u64::from(self.offset_micros()/1000))}
    }
    pub fn apply_impact_with_policy<P:InteractionPolicy+?Sized>(&mut self,hit:Impact,skill:u16,log:&mut ImpactLog,policy:&mut P)->Result<TimedImpact,ImpactError>{
        self.apply_cast_impact(hit,skill,0,None,log,policy)
    }
    pub(crate) fn apply_cast_impact<P:InteractionPolicy+?Sized>(&mut self,hit:Impact,skill:u16,flags:u8,cast:Option<infinite_core::CastImpact<'_>>,log:&mut ImpactLog,policy:&mut P)->Result<TimedImpact,ImpactError>{
        let tick=self.tick();let offset=self.offset_micros();log.check(tick,offset)?;
        if self.report.interval_queries>MAX_FRAME_QUERIES-2{return Err(RuntimeError::IntervalBudget.into());}
        let actor=self.runtime.actors.get(&hit.attacker.id).ok_or(ImpactError::AttackerUnavailable)?;
        if actor.epoch!=hit.attacker.epoch{return Err(RuntimeError::Epoch.into());}
        let attacker=actor.entity;
        if attacker==hit.target{return Err(ImpactError::SelfTarget);}
        let target=self.runtime.control_for(hit.target).ok_or(ImpactError::TargetUnavailable)?;
        if self.runtime.world.health(attacker)?.is_depleted(){return Err(ImpactError::AttackerUnavailable);}
        if self.runtime.world.health(hit.target)?.is_depleted(){return Err(ImpactError::TargetUnavailable);}
        let from=self.position(hit.attacker)?;let to=self.position(target)?;
        let map=self.runtime.world.collision_map().expect("runtime map");
        let live_range=within_attack_range(from,to,hit.range);
        let live_sight=!hit.require_sight||map.segment_is_clear(from,to);
        if !live_sight{return Err(ImpactError::Occluded);}
        if !live_range{
            let now_ms=(tick.0-1)*50+u64::from(offset/1000);
            let rewound=self.runtime.historical_target_matches(hit.attacker.id,hit.target,now_ms,|hist_pos|{
                within_attack_range(from,hist_pos,hit.range)
                    &&(!hit.require_sight||map.segment_is_clear(from,hist_pos))
            });
            if rewound.is_none(){
                return Err(ImpactError::OutOfRange);
            }
        }
        let interaction=self.interaction(attacker,hit.target,InteractionKind::Direct{skill});
        if !policy.permits_cast(self.runtime.world(),interaction,flags){return Err(ImpactError::PolicyDenied);}
        let (quote,breakdown)=policy.resolve_hit_damage(self.runtime.world(),interaction,cast,hit.damage).map_err(|_|ImpactError::DamageRejected)?;
        let raw=quote.damage;
        let damage=match cast{Some(c)=>policy.prepare_cast_damage(self.runtime.world(),interaction,c,raw),None=>policy.prepare_damage(self.runtime.world(),interaction,raw)}.map_err(|_|ImpactError::DamageRejected)?;
        let (outcome,reflected)=self.settle_impact(interaction,damage,cast,policy)?;
        let (recovered,burned_resource,displaced,displaced_interrupt)=self.settle_impact_side_effects(interaction,from,to,target,cast,outcome,breakdown,policy);
        policy.committed_cast(self.runtime.world(),interaction,cast,InteractionOutcome::Damage(outcome));
        if let Some(reflected_outcome)=reflected{
            let reflected_interaction=Interaction{source:interaction.target,target:interaction.source,time:interaction.time,kind:interaction.kind};
            policy.committed(self.runtime.world(),reflected_interaction,InteractionOutcome::Damage(reflected_outcome));
        }
        let reflected=reflected.map(Into::into);
        let event=TimedImpact{sequence:log.next,tick,offset_micros:offset,attacker,target:hit.target,outcome:outcome.into(),skill,projectile:false,reflected,recovered,hit_status_damage:quote.hit_status_damage,breakdown,burned_resource,displaced,displaced_interrupt};
        log.events.push(event);log.next+=1;log.last=Some((tick.0,offset));
        if outcome.health.depleted(){
            // Target is already integrated to this time; no second query,
            // no remaining-interval movement and no stale queued destination.
            self.runtime.revoke(target)?;
        }
        if reflected.is_some_and(|r|r.health.depleted()){self.runtime.revoke(hit.attacker)?;}
        Ok(event)
    }
    fn settle_impact_side_effects<P:InteractionPolicy+?Sized>(
        &mut self,
        i:Interaction,
        attacker_pos:infinite_core::GridPosition,
        target_pos:infinite_core::GridPosition,
        target_tok:ControlToken,
        cast:Option<infinite_core::CastImpact<'_>>,
        primary:DamageOutcome,
        breakdown:Option<infinite_core::DamageBreakdown>,
        policy:&P,
    )->(infinite_core::HitRecovery,u32,Option<infinite_core::HitDisplacementOutcome>,bool){
        let ext=policy.resolve_hit_side_effects(self.runtime.world(),i,cast,primary,breakdown);
        let burned_resource=if ext.target_resource_burn>0&&!primary.health.after.is_depleted(){
            self.runtime.world.burn_resource_living(i.target,ext.target_resource_burn).unwrap_or(0)
        }else{
            0
        };
        let mut req_recovery=ext.source_recovery;
        if burned_resource>0&&ext.burn_to_source_bps>0{
            let bonus=((u64::from(burned_resource)*u64::from(ext.burn_to_source_bps)+5_000)/10_000)
                .min(u64::from(u32::MAX)) as u32;
            req_recovery.resource=req_recovery.resource.saturating_add(bonus);
        }
        let recovered=if (req_recovery.health>0||req_recovery.resource>0)
            &&self.runtime.world.health(i.source).is_ok_and(|h|!h.is_depleted())
            &&policy.permits_hit_recovery(self.runtime.world(),i)
        {
            self.runtime.world.recover_living(i.source,req_recovery).expect("validated living source")
        }else{
            infinite_core::HitRecovery::default()
        };
        let (displaced,displaced_interrupt)=if let Some(disp)=ext.displacement{
            if disp.distance>0&&!primary.health.after.is_depleted(){
                let (dx,dy)=if disp.direction_x!=0||disp.direction_y!=0{
                    (disp.direction_x,disp.direction_y)
                }else{
                    let rx=target_pos.x.saturating_sub(attacker_pos.x);
                    let ry=target_pos.y.saturating_sub(attacker_pos.y);
                    if rx!=0||ry!=0{
                        (rx,ry)
                    }else{
                        let (fx,fy)=self.runtime.world.entity_facing(i.source).unwrap_or((0,1));
                        (i32::from(fx),i32::from(fy))
                    }
                };
                match self.runtime.world.displace_entity_sliding(i.target,dx,dy,disp.distance){
                    Ok(out) if out.after!=out.before=>{
                        if let Some(a)=self.runtime.actors.get_mut(&target_tok.id){
                            a.pending=None;
                            a.intent=crate::Input::Stop;
                            a.phase=crate::Phase::Cancelled;
                            a.processed=a.received;
                            a.remainder=Default::default();
                        }
                        (Some(out),disp.interrupt_cast)
                    }
                    Ok(out)=>(Some(out),false),
                    Err(_)=>(None,false),
                }
            }else{
                (None,false)
            }
        }else{
            (None,false)
        };
        (recovered,burned_resource,displaced,displaced_interrupt)
    }
    fn settle_impact<P:InteractionPolicy+?Sized>(&mut self,i:Interaction,damage:NonZeroU32,cast:Option<infinite_core::CastImpact<'_>>,policy:&P)->Result<(DamageOutcome,Option<DamageOutcome>),ImpactError>{
        if !policy.may_reflect(){return Ok((self.runtime.world.apply_damage(i.target,damage.get())?,None));}
        let exchange=self.runtime.world.apply_damage_exchange(i.source,i.target,damage,|world,primary|match cast{Some(c)=>policy.reflected_cast_damage(world,i,c,primary),None=>policy.reflected_damage(world,i,primary)}).map_err(ImpactError::Exchange)?;
        Ok((exchange.primary,exchange.reflected))
    }
}
