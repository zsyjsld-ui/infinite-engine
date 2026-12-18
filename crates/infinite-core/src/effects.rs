//! Scheduled periodic effects and source-owned additive attribute buffs.
use std::num::{NonZeroU16,NonZeroU32};
use crate::{Interaction,InteractionKind,InteractionTime,InteractionOutcome,InteractionPolicy,OpenInteractions};
use crate::tick_queue::TickEdit;
use crate::{AttributeError,CombatEvent,CombatEventKind,EntityId,HealthCommand,HealthError,
    HealthOutcome,ResourceCommand,ResourceError,ResourceOutcome,Tick,TickQueue,TickQueueError,
    TickTaskId,World,ATTRIBUTE_COUNT,MAX_ACTIVE_COMBATANTS};
mod control;
mod admission;
mod slot_admission;
pub use admission::{EffectWorkReservation, EffectWorkLease, EffectWorkInterval};
pub use slot_admission::{EffectSlotClaim, EffectTargetSlot};
pub use control::{ControlKind,ControlSpec,ControlState};
pub const MAX_ACTIVE_EFFECTS:usize=65_536;
pub const MAX_EFFECTS_PER_ENTITY:usize=64;
pub const MAX_EFFECT_WORK:usize=4096;
#[derive(Clone,Copy,Debug,PartialEq,Eq,Hash)]
pub struct EffectId(pub TickTaskId);
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum PeriodicKind { Damage, Heal, RestoreResource, DrainResource }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum PeriodicRefresh { Replace, StrongerOrExtend }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct PeriodicEffect {
    pub source:EntityId,pub target:EntityId,pub key:u16,pub kind:PeriodicKind,
    pub amount:NonZeroU32,pub first_delay:u16,pub interval:NonZeroU16,
    pub pulses:NonZeroU16,pub refresh:PeriodicRefresh,
}
#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub struct BuffModifiers { pub flat:[i32;ATTRIBUTE_COUNT],pub rate:[i32;ATTRIBUTE_COUNT] }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct AttributeBuff { pub source:EntityId,pub target:EntityId,pub key:u16,pub duration:NonZeroU16,pub modifiers:BuffModifiers }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum EffectDisposition { Added,Replaced,Extended }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct EffectApplication { pub id:EffectId,pub expires_at:Tick,pub disposition:EffectDisposition }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum EffectStateKind { Control{kind:ControlKind,move_bps:u16},Periodic{kind:PeriodicKind,amount:NonZeroU32,interval:NonZeroU16,remaining:u16},Buff(BuffModifiers) }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct EffectState { pub id:EffectId,pub source:EntityId,pub target:EntityId,pub key:u16,pub next_due:Tick,pub expires_at:Tick,pub kind:EffectStateKind }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum EffectEnd { Completed,Expired,Manual,SourceGone,TargetDepleted,ResourceDepleted,StateUnavailable,PolicyDenied }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum EffectEventKind {
    Health{kind:PeriodicKind,outcome:HealthOutcome},Resource(ResourceOutcome),Ended(EffectEnd),
    /// Retains the authoritative control family after its queue entry is gone.
    /// Required by ordered feedback; an expired component snapshot cannot tell
    /// a consumer which control ended or distinguish it from an ordinary buff.
    ControlEnded{kind:ControlKind,reason:EffectEnd},
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct EffectEvent { pub id:EffectId,pub source:EntityId,pub target:EntityId,pub key:u16,pub scheduled_at:Tick,pub kind:EffectEventKind,pub ended:Option<EffectEnd> }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum EffectError { InvalidEntity,InvalidEffect,KindConflict,PerEntityLimit,TimeOverflow,
    InvalidWorkLimit,WorkCapacity,InvalidReservation,CombatEventCapacity,TargetDepleted,Timebase,Immune,InvalidDurationScale,Attribute(AttributeError),Health(HealthError),Resource(ResourceError),Queue(TickQueueError) }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct EffectReport { pub tick:Tick,pub processed:usize,pub pulses:usize,pub ended:usize,pub overdue:Option<Tick>,pub blocked:Option<EffectError> }
#[derive(Clone,Copy)]
enum Payload { Control{kind:ControlKind,move_bps:u16},Periodic{kind:PeriodicKind,amount:NonZeroU32,interval:NonZeroU16,remaining:u16},Buff(BuffModifiers) }
#[derive(Clone,Copy)]
struct Effect { target_status:bool,source:EntityId,target:EntityId,key:u16,expires:Tick,payload:Payload }
pub const MAX_DEBUFF_DURATION_BPS: u16 = 20_000;
pub(crate) struct EffectColumns { queue:TickQueue<Effect>,controls:Vec<[Option<TickTaskId>;2]>,targets:Vec<Vec<TickTaskId>>,debuff_duration_bps:Vec<u16>,batch:Vec<TickTaskId>,edits:Vec<TickEdit<Effect>>,batching:bool,milliseconds:bool,attribute_changes:Vec<crate::AttributeChange>,work:Option<admission::EffectWorkBudget> }
impl Default for EffectColumns{fn default()->Self{Self{queue:TickQueue::new(MAX_ACTIVE_EFFECTS).unwrap(),controls:Vec::new(),targets:Vec::new(),debuff_duration_bps:Vec::new(),batch:Vec::new(),edits:Vec::new(),batching:false,milliseconds:false,attribute_changes:Vec::new(),work:None}}}
impl EffectColumns {
    pub(crate) fn next_due(&self)->Option<Tick>{self.queue.peek().map(|t|t.due)}
    pub(crate) fn units_per_step(&self,tick_ms:u32)->u32 {if self.milliseconds {tick_ms} else {1}}
    pub(crate) fn simulation_due(&self,tick_ms:u64)->Option<Tick>{self.next_due().map(|due|if self.milliseconds{Tick(due.0/tick_ms)}else{due})}
    pub(crate) fn spawn(&mut self){self.targets.push(Vec::new());self.controls.push([None;2]);if !self.debuff_duration_bps.is_empty(){self.debuff_duration_bps.push(10_000);}}
    pub(crate) fn has_target_effects(&self,row:usize)->bool{!self.targets[row].is_empty()}
    pub(crate) fn despawn(&mut self, row: usize) {
        self.controls.swap_remove(row);
        if !self.debuff_duration_bps.is_empty(){self.debuff_duration_bps.swap_remove(row);}
        for id in self.targets.swap_remove(row) {
            let old = self.queue.cancel(id).expect("owned effect").value;
            self.commit_work(Some(old), None);
        }
    }
    fn find(&self,row:usize,source:EntityId,key:u16)->Option<TickTaskId>{self.targets[row].iter().copied().find(|id|self.queue.get(*id).is_some_and(|t|!t.value.target_status&&t.value.source==source&&t.value.key==key))}
    fn preflight_new(&self,row:usize,effect:Effect)->Result<(),EffectError>{self.check_new_slot(row,effect)?;self.queue.check_schedule().map_err(EffectError::Queue)}
    fn remove(&mut self, row: usize, id: TickTaskId) {
        if self.work.is_some() {
            let old = self.queue.get(id).expect("owned effect").value;
            self.commit_work(Some(old), None);
        }
        for slot in &mut self.controls[row] {
            if *slot == Some(id) { *slot = None; }
        }
        if self.batching { self.edits.push(TickEdit::Cancel(id)); }
        else { self.queue.cancel(id); }
        let index = self.targets[row].iter().position(|value| *value == id).expect("owned effect");
        self.targets[row].swap_remove(index);
    }
    // A damage pulse normally observes a dead target at its deadline. A fast
    // revive can otherwise hide the entire dead interval from the scheduler.
    // Leave source-owned buffs and independent resource/healing tasks intact.
    pub(crate) fn retire_prior_life_damage(&mut self, row: usize) {
        for index in (0..self.targets[row].len()).rev() {
            let id = self.targets[row][index];
            let effect = self.queue.get(id).expect("owned effect").value;
            if matches!(effect.payload, Payload::Periodic { kind: PeriodicKind::Damage, .. }) {
                self.remove(row, id);
            }
        }
    }

    fn repeat(&mut self, id: TickTaskId, due: Tick, value: Effect) {
        if self.work.is_some() {
            let old = self.queue.get(id).expect("owned effect").value;
            self.commit_work(Some(old), Some(value));
        }
        if self.batching { self.edits.push(TickEdit::Replace(id, due, value)); }
        else {
            self.queue.replace_value(id, value).unwrap();
            self.queue.reschedule(id, due).unwrap();
        }
    }
}
fn last_due(first:Tick,interval:NonZeroU16,pulses:u16)->Result<Tick,EffectError>{first.0.checked_add(u64::from(interval.get())*u64::from(pulses-1)).map(Tick).ok_or(EffectError::TimeOverflow)}
fn event(id:TickTaskId,e:Effect,due:Tick,kind:EffectEventKind,ended:Option<EffectEnd>)->EffectEvent{
    let kind=match (e.payload,kind){
        (Payload::Control{kind,..},EffectEventKind::Ended(reason))=>EffectEventKind::ControlEnded{kind,reason},
        (_,kind)=>kind,
    };
    EffectEvent{id:EffectId(id),source:e.source,target:e.target,key:e.key,scheduled_at:due,kind,ended}
}
impl World {
    /// A runtime may opt an empty effect queue into its explicit millisecond
    /// event clock. Simulation-tick APIs then reject instead of mixing units.
    pub fn use_millisecond_effects(&mut self)->Result<(),EffectError>{
        if !self.effects.milliseconds&&!self.effects.queue.is_empty(){return Err(EffectError::Timebase);}
        self.effects.milliseconds=true;Ok(())
    }
    fn effect_time(&self,ms:Option<u64>)->Result<Tick,EffectError>{
        if self.effects.milliseconds!=ms.is_some(){return Err(EffectError::Timebase);}Ok(ms.map_or(self.tick(),Tick))
    }
    pub fn next_effect_milliseconds(&self)->Result<Option<EffectState>,EffectError>{
        if self.effects.queue.is_empty(){return Ok(None);}self.effect_time(Some(0))?;
        self.effects.queue.peek().map(|t|self.effect_state(EffectId(t.id))).transpose()
    }
    /// Counts only the due heap prefix plus repeats through end_ms. This is a
    /// conservative reservation; target death may remove future pulses sooner.
    pub fn effect_work_through_milliseconds(&self,end_ms:u64)->Result<usize,EffectError>{
        if self.effects.queue.is_empty(){return Ok(0);}self.effect_time(Some(end_ms))?;let mut work=0;
        self.effects.queue.visit_due(Tick(end_ms),|t|{work+=match t.value.payload{Payload::Buff(_)|Payload::Control{..}=>1,Payload::Periodic{interval,remaining,..}=>((end_ms-t.due.0)/u64::from(interval.get())+1).min(u64::from(remaining))as usize};});Ok(work)
    }
    /// Target materialization before a same-time batch; duplicates are allowed
    /// to avoid sorting and are included in the runtime's query reservation.
    pub fn effect_targets_through_milliseconds(&self,now_ms:u64,output:&mut Vec<EntityId>)->Result<(),EffectError>{
        self.effect_time(Some(now_ms))?;output.clear();self.effects.queue.visit_due(Tick(now_ms),|t|output.push(t.value.target));Ok(())
    }
    fn effect_target(&self,source:EntityId,target:EntityId)->Result<usize,EffectError>{
        self.dense_index(source).map_err(|_|EffectError::InvalidEntity)?;let row=self.dense_index(target).map_err(|_|EffectError::InvalidEntity)?;
        if self.health.read(row).map_err(EffectError::Health)?.is_depleted(){return Err(EffectError::TargetDepleted);}Ok(row)
    }
    /// Key namespace is (source generation, target generation, key). Distinct
    /// keys/sources coexist. A dead but existing source may retain periodic work,
    /// matching the legacy source-presence rule; target death stops it.
    pub fn apply_periodic(&mut self,spec:PeriodicEffect)->Result<EffectApplication,EffectError>{
        let now=self.effect_time(None)?;self.apply_periodic_at(spec,now)
    }
    pub fn apply_periodic_milliseconds(&mut self,spec:PeriodicEffect,now_ms:u64)->Result<EffectApplication,EffectError>{
        let now=self.effect_time(Some(now_ms))?;self.apply_periodic_at(spec,now)
    }
    fn apply_periodic_at(&mut self,spec:PeriodicEffect,now:Tick)->Result<EffectApplication,EffectError>{self.apply_periodic_scoped(spec,now,false,None)}
    fn apply_periodic_scoped(&mut self,spec:PeriodicEffect,now:Tick,target_status:bool,expiry:Option<Tick>)->Result<EffectApplication,EffectError>{
        let row=self.effect_target(spec.source,spec.target)?;
        if matches!(spec.kind,PeriodicKind::RestoreResource|PeriodicKind::DrainResource){self.resource.read(row).map_err(EffectError::Resource)?;}
        let first=Tick(now.0.checked_add(u64::from(spec.first_delay)).ok_or(EffectError::TimeOverflow)?);
        let expires=expiry.unwrap_or(last_due(first,spec.interval,spec.pulses.get())?);
        let replacement=Effect{target_status,source:spec.source,target:spec.target,key:spec.key,expires,payload:Payload::Periodic{kind:spec.kind,amount:spec.amount,interval:spec.interval,remaining:spec.pulses.get()}};
        if let Some(id)=if target_status{self.effects.targets[row].iter().copied().find(|id|self.effects.queue.get(*id).is_some_and(|t|t.value.target_status&&matches!(t.value.payload,Payload::Periodic{..})&&t.value.key==spec.key))}else{self.effects.find(row,spec.source,spec.key)}{
            let old=*self.effects.queue.get(id).unwrap();let Payload::Periodic{kind,amount,interval,remaining}=old.value.payload else{return Err(EffectError::KindConflict);};
            if kind!=spec.kind{return Err(EffectError::KindConflict);}
            if spec.refresh==PeriodicRefresh::StrongerOrExtend&&amount>spec.amount&&old.value.expires>now{
                let target_expires=old.value.expires.max(expires);
                let remaining=if expiry.is_some()||spec.interval<interval{
                    let max_pulses=if target_expires>=old.due{
                        let count=1+(target_expires.0-old.due.0)/u64::from(interval.get());
                        u16::try_from(count).map_err(|_|EffectError::InvalidEffect)?
                    }else{
                        remaining
                    };
                    remaining.max(max_pulses)
                }else{
                    remaining.max(spec.pulses.get())
                };
                let final_due=last_due(old.due,interval,remaining)?;
                let extended=Effect{expires:target_expires.max(final_due),payload:Payload::Periodic{kind,amount,interval,remaining},..old.value};
                self.effects.check_work(Some((old.value,old.due)),extended,old.due)?;
                self.effects.commit_work(Some(old.value),Some(extended));
                self.effects.queue.replace_value(id,extended).unwrap();return Ok(EffectApplication{id:EffectId(id),expires_at:extended.expires,disposition:EffectDisposition::Extended});
            }
            self.effects.check_work(Some((old.value,old.due)),replacement,first)?;
            self.effects.commit_work(Some(old.value),Some(replacement));
            self.effects.queue.replace_value(id,replacement).unwrap();self.effects.queue.reschedule(id,first).unwrap();
            Ok(EffectApplication{id:EffectId(id),expires_at:expires,disposition:EffectDisposition::Replaced})
        }else{
            self.effects.preflight_new(row,replacement)?;self.effects.check_work(None,replacement,first)?;
            let id=self.effects.queue.schedule(first,replacement).map_err(EffectError::Queue)?;self.effects.commit_work(None,Some(replacement));self.effects.targets[row].push(id);
            Ok(EffectApplication{id:EffectId(id),expires_at:expires,disposition:EffectDisposition::Added})
        }
    }
    /// Buff modifiers own a separate aggregate from equipment/application values.
    /// Refreshing the same source/key replaces its contribution, never multiplies it.
    pub fn apply_buff(&mut self,spec:AttributeBuff)->Result<EffectApplication,EffectError>{
        let now=self.effect_time(None)?;self.apply_buff_at(spec,now,u32::from(spec.duration.get()))
    }
    pub fn apply_buff_milliseconds(&mut self,spec:AttributeBuff,now_ms:u64)->Result<EffectApplication,EffectError>{
        let now=self.effect_time(Some(now_ms))?;self.apply_buff_at(spec,now,u32::from(spec.duration.get()))
    }
    /// Explicit long millisecond duration; legacy tick/u16 APIs are unchanged.
    pub fn check_buff_milliseconds(&self,spec:AttributeBuff,now_ms:u64,duration:NonZeroU32)->Result<(),EffectError>{
        let now=self.effect_time(Some(now_ms))?;let expires=Tick(now.0.checked_add(u64::from(duration.get())).ok_or(EffectError::TimeOverflow)?);
        let row=self.effect_target(spec.source,spec.target)?;self.attributes.check_effect(row).map_err(EffectError::Attribute)?;
        let value=Effect{target_status:false,source:spec.source,target:spec.target,key:spec.key,expires,payload:Payload::Buff(spec.modifiers)};
        if let Some(id)=self.effects.find(row,spec.source,spec.key){let old=*self.effects.queue.get(id).unwrap();if !matches!(old.value.payload,Payload::Buff(_)){return Err(EffectError::KindConflict);}self.effects.check_work(Some((old.value,old.due)),value,expires)?;}
        else{self.effects.preflight_new(row,value)?;self.effects.check_work(None,value,expires)?;}Ok(())
    }
    pub fn apply_long_buff_milliseconds(&mut self,spec:AttributeBuff,now_ms:u64,duration:NonZeroU32)->Result<EffectApplication,EffectError>{
        self.check_buff_milliseconds(spec,now_ms,duration)?;self.apply_buff_at(spec,Tick(now_ms),duration.get())
    }
    fn apply_buff_at(&mut self,spec:AttributeBuff,now:Tick,duration:u32)->Result<EffectApplication,EffectError>{
        let row=self.effect_target(spec.source,spec.target)?;let expires=Tick(now.0.checked_add(u64::from(duration)).ok_or(EffectError::TimeOverflow)?);
        let replacement=Effect{target_status:false,source:spec.source,target:spec.target,key:spec.key,expires,payload:Payload::Buff(spec.modifiers)};
        if let Some(id)=self.effects.find(row,spec.source,spec.key){
            let task=*self.effects.queue.get(id).unwrap();let Payload::Buff(old)=task.value.payload else{return Err(EffectError::KindConflict);};
            self.effects.check_work(Some((task.value,task.due)),replacement,expires)?;
            if old!=spec.modifiers{self.attributes.prepare_effect(row,spec.target).map_err(EffectError::Attribute)?;self.attributes.adjust_effect(row,old.flat,old.rate,-1);self.attributes.adjust_effect(row,spec.modifiers.flat,spec.modifiers.rate,1);}
            self.effects.queue.replace_value(id,replacement).unwrap();self.effects.queue.reschedule(id,expires).unwrap();
            Ok(EffectApplication{id:EffectId(id),expires_at:expires,disposition:EffectDisposition::Replaced})
        }else{
            self.effects.preflight_new(row,replacement)?;self.effects.check_work(None,replacement,expires)?;self.attributes.prepare_effect(row,spec.target).map_err(EffectError::Attribute)?;
            let id=self.effects.queue.schedule(expires,replacement).expect("preflighted queue");self.effects.commit_work(None,Some(replacement));self.effects.targets[row].push(id);self.attributes.adjust_effect(row,spec.modifiers.flat,spec.modifiers.rate,1);
            Ok(EffectApplication{id:EffectId(id),expires_at:expires,disposition:EffectDisposition::Added})
        }
    }
    pub fn cancel_effect(&mut self,id:EffectId)->Result<EffectEvent,EffectError>{
        let now=self.effect_time(None)?;self.cancel_effect_at(id,now)
    }
    pub fn cancel_effect_milliseconds(&mut self,id:EffectId,now_ms:u64)->Result<EffectEvent,EffectError>{
        let now=self.effect_time(Some(now_ms))?;self.cancel_effect_at(id,now)
    }
    fn cancel_effect_at(&mut self,id:EffectId,now:Tick)->Result<EffectEvent,EffectError>{
        let task=*self.effects.queue.get(id.0).ok_or(EffectError::InvalidEffect)?;let e=task.value;let row=self.dense_index(e.target).map_err(|_|EffectError::InvalidEntity)?;
        self.effects.check_effect_output_time(now)?;self.effects.check_cancel_work(e,task.due)?;
        if let Payload::Buff(modifiers)=e.payload{self.attributes.prepare_effect(row,e.target).map_err(EffectError::Attribute)?;self.attributes.adjust_effect(row,modifiers.flat,modifiers.rate,-1);}
        self.effects.remove(row,id.0);self.effects.record_effect_output(1);Ok(event(id.0,e,now,EffectEventKind::Ended(EffectEnd::Manual),Some(EffectEnd::Manual)))
    }
    pub fn active_effects(&self)->usize{self.effects.queue.len()}
    /// Retained element capacities, excluding allocator metadata and World columns.
    pub fn effect_capacity_bytes(&self)->usize{
        self.effects.queue.capacity_bytes()+self.effects.controls.capacity()*std::mem::size_of::<[Option<TickTaskId>;2]>()+self.effects.targets.capacity()*std::mem::size_of::<Vec<TickTaskId>>()
            +self.effects.targets.iter().map(|v|v.capacity()*std::mem::size_of::<TickTaskId>()).sum::<usize>()
            +self.effects.batch.capacity()*std::mem::size_of::<TickTaskId>()+self.effects.edits.capacity()*std::mem::size_of::<TickEdit<Effect>>()+self.effects.attribute_changes.capacity()*std::mem::size_of::<crate::AttributeChange>()
    }
    pub fn effect_state(&self,id:EffectId)->Result<EffectState,EffectError>{
        let t=self.effects.queue.get(id.0).ok_or(EffectError::InvalidEffect)?;let e=t.value;
        let kind=match e.payload{Payload::Control{kind,move_bps}=>EffectStateKind::Control{kind,move_bps},Payload::Buff(m)=>EffectStateKind::Buff(m),Payload::Periodic{kind,amount,interval,remaining}=>EffectStateKind::Periodic{kind,amount,interval,remaining}};
        Ok(EffectState{id,source:e.source,target:e.target,key:e.key,next_due:t.due,expires_at:e.expires,kind})
    }
    /// Bounded target-local enumeration, suitable for component snapshots.
    pub fn entity_effects(&self,entity:EntityId,output:&mut Vec<EffectId>)->Result<(),EffectError>{
        let row=self.dense_index(entity).map_err(|_|EffectError::InvalidEntity)?;output.clear();
        if let Some(ids)=self.effects.targets.get(row){output.extend(ids.iter().copied().map(EffectId));}
        Ok(())
    }
    pub(crate) fn entity_effect_slice(&self,entity:EntityId)->Result<&[TickTaskId],EffectError>{
        let row=self.dense_index(entity).map_err(|_|EffectError::InvalidEntity)?;
        Ok(self.effects.targets.get(row).map_or(&[],Vec::as_slice))
    }
    /// Same-tick draining is explicit. Output is cleared; combat feedback is
    /// appended. A capacity/dirty-attribute block leaves the next task intact.
    /// Catch-up keeps each original scheduled tick and never skips a pulse.
    pub fn resolve_effects(&mut self,limit:usize,output:&mut Vec<EffectEvent>,combat:&mut Vec<CombatEvent>)->Result<EffectReport,EffectError>{
        self.resolve_effects_with_policy(limit,output,combat,&mut OpenInteractions)
    }
    pub fn resolve_effects_milliseconds(&mut self,now_ms:u64,limit:usize,output:&mut Vec<EffectEvent>,combat:&mut Vec<CombatEvent>)->Result<EffectReport,EffectError>{
        self.resolve_effects_milliseconds_with_policy(now_ms,limit,output,combat,&mut OpenInteractions)
    }
    pub fn resolve_effects_with_policy<P:InteractionPolicy+?Sized>(&mut self,limit:usize,output:&mut Vec<EffectEvent>,combat:&mut Vec<CombatEvent>,policy:&mut P)->Result<EffectReport,EffectError>{
        let now=self.effect_time(None)?;self.resolve_effects_at(now,limit,output,combat,policy)
    }
    pub fn resolve_effects_milliseconds_with_policy<P:InteractionPolicy+?Sized>(&mut self,now_ms:u64,limit:usize,output:&mut Vec<EffectEvent>,combat:&mut Vec<CombatEvent>,policy:&mut P)->Result<EffectReport,EffectError>{
        let now=self.effect_time(Some(now_ms))?;self.resolve_effects_at(now,limit,output,combat,policy)
    }
    fn resolve_effects_at<P:InteractionPolicy+?Sized>(&mut self,now:Tick,limit:usize,output:&mut Vec<EffectEvent>,combat:&mut Vec<CombatEvent>,policy:&mut P)->Result<EffectReport,EffectError>{
        if limit>MAX_EFFECT_WORK{return Err(EffectError::InvalidWorkLimit);}if combat.len()>MAX_ACTIVE_COMBATANTS{return Err(EffectError::CombatEventCapacity);}
        self.effects.check_effect_output_time(now)?;
        output.clear();output.reserve(limit);let mut report=EffectReport{tick:now,processed:0,pulses:0,ended:0,overdue:None,blocked:None};
        self.effects.batching=self.effects.queue.current_batch(now,limit,&mut self.effects.batch);
        while report.processed<limit{
            let next=if self.effects.batching{self.effects.batch.get(report.processed).and_then(|id|self.effects.queue.get(*id))}else{self.effects.queue.peek()};
            let Some(task)=next.copied().filter(|t|t.due<=now)else{break;};let e=task.value;let row=self.dense_index(e.target).expect("despawn removes target effects");
            if let Payload::Buff(modifiers)=e.payload{
                if let Err(error)=self.attributes.prepare_effect(row,e.target){report.blocked=Some(EffectError::Attribute(error));break;}
                self.attributes.adjust_effect(row,modifiers.flat,modifiers.rate,-1);self.effects.remove(row,task.id);
                output.push(event(task.id,e,task.due,EffectEventKind::Ended(EffectEnd::Expired),Some(EffectEnd::Expired)));report.processed+=1;report.ended+=1;
                if self.effects.milliseconds{let mut changes=std::mem::take(&mut self.effects.attribute_changes);self.resolve_attributes(&mut changes);self.effects.attribute_changes=changes;}
                continue;
            }
            if matches!(e.payload,Payload::Control{..}){
                self.effects.remove(row,task.id);output.push(event(task.id,e,task.due,EffectEventKind::Ended(EffectEnd::Expired),Some(EffectEnd::Expired)));report.processed+=1;report.ended+=1;continue;
            }
            let Payload::Periodic{kind,amount,interval,remaining}=e.payload else{unreachable!()};
            let interaction=Interaction{source:e.source,target:e.target,
                time:if self.effects.milliseconds{InteractionTime::Milliseconds(task.due.0)}else{InteractionTime::SimulationTick(task.due)},
                kind:InteractionKind::Periodic{effect:EffectId(task.id),key:e.key,kind}};
            let end=if self.dense_index(e.source).is_err(){Some(EffectEnd::SourceGone)}else{match self.health.read(row){Err(_)=>Some(EffectEnd::StateUnavailable),Ok(h)if h.is_depleted()=>Some(EffectEnd::TargetDepleted),_=>None}}.or_else(||(!policy.permits(self,interaction)).then_some(EffectEnd::PolicyDenied));
            if let Some(reason)=end{self.effects.remove(row,task.id);output.push(event(task.id,e,task.due,EffectEventKind::Ended(reason),Some(reason)));report.processed+=1;report.ended+=1;continue;}
            // Re-evaluate mitigation at the pulse deadline, without replacing
            // the scheduled raw amount. Periodic damage never reflects.
            let settled_amount=if kind==PeriodicKind::Damage{
                match policy.prepare_damage(self,interaction,amount){Ok(value)=>value,Err(_)=>{
                    self.effects.remove(row,task.id);output.push(event(task.id,e,task.due,EffectEventKind::Ended(EffectEnd::PolicyDenied),Some(EffectEnd::PolicyDenied)));report.processed+=1;report.ended+=1;continue;
                }}
            }else{amount};
            if kind==PeriodicKind::Damage&&combat.len()==MAX_ACTIVE_COMBATANTS{report.blocked=Some(EffectError::CombatEventCapacity);break;}
            let (outcome,depleted)=match kind{
                PeriodicKind::Damage|PeriodicKind::Heal=>{
                    let health=if kind==PeriodicKind::Damage{{let outcome=self.damage_at(row,settled_amount.get()).expect("live configured target");policy.committed(self,interaction,InteractionOutcome::Damage(outcome));outcome.health}}else{self.health.apply(row,HealthCommand::Heal{entity:e.target,amount:amount.get()}).expect("live configured target")};
                    if kind==PeriodicKind::Damage{let next_ready=self.attack_state(e.source).expect("live source handle").next_ready;combat.push(CombatEvent{attacker:e.source,target:e.target,kind:CombatEventKind::Hit{health,next_ready}});}
                    (EffectEventKind::Health{kind,outcome:health},health.after.is_depleted())
                },
                PeriodicKind::RestoreResource=>(EffectEventKind::Resource(self.resource_at(row,ResourceCommand::Restore(amount.get())).expect("configured resource retained")),false),
                PeriodicKind::DrainResource=>{let available=self.resource.read(row).expect("configured resource retained").current;(EffectEventKind::Resource(self.resource_at(row,ResourceCommand::Spend(available.min(amount.get()))).expect("saturating resource drain")),false)},
            };
            match outcome{
                EffectEventKind::Health{kind:PeriodicKind::Heal,outcome}=>policy.committed(self,interaction,InteractionOutcome::Health(outcome)),
                EffectEventKind::Resource(outcome)=>policy.committed(self,interaction,InteractionOutcome::Resource(outcome)),
                _=>{}
            }
            let ended=if depleted{Some(EffectEnd::TargetDepleted)}else if kind==PeriodicKind::DrainResource&&self.resource.read(row).unwrap().current==0{Some(EffectEnd::ResourceDepleted)}else if remaining==1{Some(EffectEnd::Completed)}else{None};
            if ended.is_some(){self.effects.remove(row,task.id);report.ended+=1;}else{
                self.effects.repeat(task.id,Tick(task.due.0+u64::from(interval.get())),Effect{payload:Payload::Periodic{kind,amount,interval,remaining:remaining-1},..e});
            }
            output.push(event(task.id,e,task.due,outcome,ended));report.processed+=1;report.pulses+=1;
        }
        if self.effects.batching{self.effects.queue.apply_batch(&self.effects.edits);self.effects.edits.clear();self.effects.batching=false;}
        self.effects.record_effect_output(report.processed);
        report.overdue=self.effects.queue.peek().map(|t|t.due).filter(|t|*t<=now);Ok(report)
    }
}


/// Trusted per-pulse damage, fixed by the application or quoted at impact.
/// Live eligibility and damage preparation still run at each pulse.
/// Key is target-wide: two sources cannot stack the same status family.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct HitStatus {
    pub key:u16,
    pub damage:NonZeroU32,
    pub interval_ms:NonZeroU16,
    pub duration_ms:NonZeroU32,
}
impl HitStatus {
    pub fn valid(self)->bool {
        self.interval_ms.get()>=250 && self.duration_ms.get()/u32::from(self.interval_ms.get())<=u32::from(u16::MAX)
    }
}
impl World {
    /// Configure target-specific incoming negative-status duration multiplier in basis points
    /// (`10_000` = 1.0x default, `5_000` = 0.5x boss tenacity, `0` = complete debuff immunity).
    /// Lazily allocates column storage only when non-default values are configured.
    pub fn set_debuff_duration_bps(&mut self,entity:EntityId,bps:u16)->Result<(),EffectError>{
        if bps>MAX_DEBUFF_DURATION_BPS{return Err(EffectError::InvalidDurationScale);}
        let row=self.dense_index(entity).map_err(|_|EffectError::InvalidEntity)?;
        if bps==10_000&&self.effects.debuff_duration_bps.is_empty(){return Ok(());}
        if self.effects.debuff_duration_bps.is_empty(){
            self.effects.debuff_duration_bps.resize(self.effects.targets.len(),10_000);
        }
        self.effects.debuff_duration_bps[row]=bps;
        Ok(())
    }
    pub fn debuff_duration_bps(&self,entity:EntityId)->Result<u16,EffectError>{
        let row=self.dense_index(entity).map_err(|_|EffectError::InvalidEntity)?;
        Ok(self.effects.debuff_duration_bps.get(row).copied().unwrap_or(10_000))
    }
    pub(crate) fn scale_debuff_duration_with_bps(bps:u16,duration_ms:NonZeroU32)->Result<Option<NonZeroU32>,EffectError>{
        if bps>MAX_DEBUFF_DURATION_BPS{return Err(EffectError::InvalidDurationScale);}
        if bps==0{return Ok(None);}
        if bps==10_000{return Ok(Some(duration_ms));}
        let scaled=(u64::from(duration_ms.get())*u64::from(bps)+5_000)/10_000;
        let clamped=u32::try_from(scaled.max(1)).map_err(|_|EffectError::TimeOverflow)?;
        Ok(NonZeroU32::new(clamped))
    }
    pub(crate) fn scale_debuff_duration_at(&self,row:usize,duration_ms:NonZeroU32)->Result<Option<NonZeroU32>,EffectError>{
        let bps=self.effects.debuff_duration_bps.get(row).copied().unwrap_or(10_000);
        Self::scale_debuff_duration_with_bps(bps,duration_ms)
    }
    pub fn scale_debuff_duration_ms(&self,target:EntityId,duration_ms:NonZeroU32)->Result<Option<NonZeroU32>,EffectError>{
        let row=self.dense_index(target).map_err(|_|EffectError::InvalidEntity)?;
        self.scale_debuff_duration_at(row,duration_ms)
    }
    pub fn apply_hit_status_milliseconds(&mut self,source:EntityId,target:EntityId,status:HitStatus,now_ms:u64)->Result<EffectApplication,EffectError>{
        self.apply_hit_status_milliseconds_with_bps(source,target,status,now_ms,None)
    }
    pub fn apply_hit_status_milliseconds_with_bps(&mut self,source:EntityId,target:EntityId,status:HitStatus,now_ms:u64,override_bps:Option<u16>)->Result<EffectApplication,EffectError>{
        if !status.valid(){return Err(EffectError::InvalidEffect);}
        let now=self.effect_time(Some(now_ms))?;
        let row=self.effect_target(source,target)?;
        let scaled_duration=match override_bps{
            Some(bps)=>Self::scale_debuff_duration_with_bps(bps,status.duration_ms)?,
            None=>self.scale_debuff_duration_at(row,status.duration_ms)?,
        }.ok_or(EffectError::Immune)?;
        let expires=Tick(now_ms.checked_add(u64::from(scaled_duration.get())).ok_or(EffectError::TimeOverflow)?);
        let pulses=NonZeroU16::new((scaled_duration.get()/u32::from(status.interval_ms.get())).max(1) as u16).unwrap();
        let first_delay=status.interval_ms.get().min(scaled_duration.get().min(u32::from(u16::MAX)) as u16).max(1);
        self.apply_periodic_scoped(PeriodicEffect{source,target,key:status.key,kind:PeriodicKind::Damage,amount:status.damage,first_delay,interval:status.interval_ms,pulses,refresh:PeriodicRefresh::StrongerOrExtend},now,true,Some(expires))
    }
    /// Session removal is rare; enumerate only status tasks, never cancel buffs
    /// or source-scoped periodic application effects with coincident keys.
    pub fn hit_statuses_from(&self,source:EntityId,output:&mut Vec<EffectId>){
        output.clear();
        for ids in &self.effects.targets {for &id in ids {if self.effects.queue.get(id).is_some_and(|t|t.value.target_status&&matches!(t.value.payload,Payload::Periodic{..})&&t.value.source==source){output.push(EffectId(id));}}}
    }
}

impl World {
    /// Death is the termination signal for attached damage statuses. The combat
    /// owner already publishes the ordered death and the changed component set;
    /// no future pulse or separate synthetic cancellation hit is emitted.
    pub fn clear_depleted_hit_statuses(&mut self,target:EntityId)->Result<usize,EffectError>{
        let row=self.dense_index(target).map_err(|_|EffectError::InvalidEntity)?;
        if !self.health.read(row).map_err(EffectError::Health)?.is_depleted(){return Ok(0);}
        let mut index=0;let mut removed=0;
        while index<self.effects.targets[row].len(){
            let id=self.effects.targets[row][index];
            if self.effects.queue.get(id).is_some_and(|t|t.value.target_status){self.effects.remove(row,id);removed+=1;}else{index+=1;}
        }
        Ok(removed)
    }
}
