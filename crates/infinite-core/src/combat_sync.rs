//! Vital snapshots and ordered combat feedback, independent of motion wire v1.
use std::{collections::VecDeque,num::NonZeroU32};
use crate::{CombatEndReason,CombatEvent,CombatEventKind,EntityId,GridPosition,HealthState,
    SpatialFrame,SyncError,SyncHeader,Tick,ViewRect,World,MAX_ACTIVE_COMBATANTS,MAX_SYNC_ENTITIES};
use crate::sync::{key,VisibleRows};

pub const MAX_COMBAT_EVENTS_PER_PACKET:usize=256;
pub const MAX_PENDING_COMBAT_EVENTS:usize=16_384;
/// IC v1-v5 use simulation ticks. Explicit IC v6-v9 use elapsed simulation
/// milliseconds for its header, feedback and windup deadlines. IS is unchanged.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum CombatTimebase{SimulationTicks,Milliseconds}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct WindupView { pub target:EntityId,pub started_at:Tick,pub hit_at:Tick }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct VitalState { pub entity:EntityId,pub health:Option<HealthState>,pub windup:Option<WindupView> }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum CombatFeedbackKind {
    WindupStarted { started_at:Tick,hit_at:Tick },
    WindupCancelled { started_at:Tick },
    Hit { damage:u32,remaining:u32 },
    /// A committed reaction, never a new cast or windup release.
    ReflectedHit { damage:u32,remaining:u32 },
    /// Successful instant treatment, including a full-HP/overflow-shield cast.
    /// Resource cost remains owner-private; amount is actual restored HP.
    Treatment { skill:u16,amount:u32,remaining:u32 },
    /// Authoritative merged control state; the same effect identity denotes a refresh.
    ControlApplied { effect:crate::EffectId,kind:crate::ControlKind,move_bps:u16,expires_at:Tick },
    ControlEnded { effect:crate::EffectId,kind:crate::ControlKind,reason:crate::EffectEnd },
    Ended(CombatEndReason),
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct CombatFeedback { pub tick:Tick,pub attacker:EntityId,pub target:EntityId,pub kind:CombatFeedbackKind }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct CombatSyncConfig { pub pending_events:usize,pub events_per_packet:usize }
/// Counts from one successfully committed observation, before packet encoding.
#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub struct CombatObserveReport {
    pub captured_events:usize,
    pub queued_events:usize,
    pub filtered_events:usize,
    pub skipped_blocks:usize,
    pub checked_events:usize,
}
impl Default for CombatSyncConfig {
    fn default()->Self{Self{pending_events:4096,events_per_packet:MAX_COMBAT_EVENTS_PER_PACKET}}
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum CombatSyncError { State(SyncError),InvalidConfig,FrameGap,EventBackpressure,UnsupportedFeedback }
impl From<SyncError> for CombatSyncError { fn from(error:SyncError)->Self{Self::State(error)} }

/// Capture once after this tick's commands and combat phase. Use the returned
/// motion_frame for motion replication too: one spatial capture per World tick.
/// Dense component rows share the spatial frame's world iteration order.
pub struct CombatFrame {
    shared:shared::Views,
    milliseconds:bool,
    spatial:SpatialFrame, serial:u64, tick:Option<Tick>,
    states:Vec<CapturedVital>,events:Vec<CapturedFeedback>,event_blocks:Vec<Option<ViewRect>>,
}
#[derive(Clone,Copy)]
struct CapturedVital { state:VitalState,windup_target:Option<GridPosition>, basic:bool }
#[derive(Clone)]
struct CapturedFeedback { feedback:CombatFeedback,bounds:Option<ViewRect>,control_source:Option<GridPosition> }
// Preserve capture order. Blocks only reject spatially unrelated work; they
// never sort, combine, or discard individual visible combat feedback.
const EVENT_BLOCK_SIZE:usize=32;
pub(crate) fn valid_control(kind:crate::ControlKind,move_bps:u16)->bool{
    if kind==crate::ControlKind::Slow{(1..=10_000).contains(&move_bps)}else{move_bps==0}
}
impl CombatFrame {
    pub(crate) fn serial(&self)->u64{self.serial}
    pub(crate) fn frozen_copy(&self)->Self{Self{shared:Default::default(),milliseconds:self.milliseconds,spatial:self.spatial.frozen_copy(),serial:self.serial,tick:self.tick,states:self.states.clone(),events:self.events.clone(),event_blocks:self.event_blocks.clone()}}
    pub fn new(cell_size:NonZeroU32)->Self{Self{shared:Default::default(),milliseconds:false,spatial:SpatialFrame::new(cell_size),serial:0,tick:None,states:Vec::new(),events:Vec::new(),event_blocks:Vec::new()}}
    pub fn new_milliseconds(cell_size:NonZeroU32)->Self{let mut frame=Self::new(cell_size);frame.milliseconds=true;frame}
    pub fn timebase(&self)->CombatTimebase{if self.milliseconds{CombatTimebase::Milliseconds}else{CombatTimebase::SimulationTicks}}
    /// Retained element capacities, not allocator metadata or process RSS.
    pub fn retained_payload_capacity_bytes(&self)->usize{self.shared.retained()+self.spatial.retained_payload_capacity_bytes()+self.states.capacity()*std::mem::size_of::<CapturedVital>()+self.events.capacity()*std::mem::size_of::<CapturedFeedback>()+self.event_blocks.capacity()*std::mem::size_of::<Option<ViewRect>>()}
    /// Classify only the current pending cast, once per world capture.
    /// Unclassified windups remain visible at full detail.
    pub fn classify_basic_windups(&mut self, mut basic:impl FnMut(EntityId)->bool) {
        for row in &mut self.states {
            row.basic=row.state.windup.is_some() && basic(row.state.entity);
        }
    }
    pub fn motion_frame(&self)->&SpatialFrame{&self.spatial}
    pub fn capture(&mut self,world:&World,events:&[CombatEvent])->Result<(),SyncError>{
        if self.milliseconds{return Err(SyncError::Malformed);}
        self.capture_impl(world,events,None)
    }
    /// Trusted external action owner. All Tick wrappers in these arguments are
    /// explicitly milliseconds, never World ticks. Windups must be sorted by
    /// entity identity; validate everything before advancing the shared capture.
    pub fn capture_milliseconds(&mut self,world:&World,windups:&[(EntityId,WindupView)],events:&[CombatFeedback])->Result<(),SyncError>{
        if !self.milliseconds{return Err(SyncError::Malformed);}
        let now=world.tick().0.checked_mul(u64::from(world.tick_ms().get())).ok_or(SyncError::LimitExceeded)?;
        if windups.len()>MAX_ACTIVE_COMBATANTS||events.len()>MAX_PENDING_COMBAT_EVENTS{return Err(SyncError::LimitExceeded);}
        let mut previous=None;
        for &(entity,w) in windups{
            if previous.is_some_and(|old|old>=key(entity))||world.position(entity).is_err()||world.position(w.target).is_err()||w.started_at.0>now||w.hit_at<w.started_at{return Err(SyncError::Malformed);}
            previous=Some(key(entity));
        }
        let mut last=self.tick.unwrap_or(Tick(0));
        for event in events{
            if event.tick<last||event.tick.0>now{return Err(SyncError::Malformed);}
            if event.attacker==event.target&&matches!(event.kind,CombatFeedbackKind::ReflectedHit{..}){return Err(SyncError::Malformed);}
            match event.kind{
                CombatFeedbackKind::WindupStarted{started_at,hit_at}if started_at!=event.tick||hit_at<started_at=>return Err(SyncError::Malformed),
                CombatFeedbackKind::WindupCancelled{started_at}if started_at>event.tick=>return Err(SyncError::Malformed),
                CombatFeedbackKind::ControlApplied{kind,move_bps,expires_at,..}if !valid_control(kind,move_bps)||expires_at<=event.tick=>return Err(SyncError::Malformed),
                CombatFeedbackKind::Treatment{amount,remaining,..}if remaining==0||amount>remaining=>return Err(SyncError::Malformed),
                _=>{},
            }last=event.tick;
        }
        self.capture_impl(world,&[],Some((windups,events)))
    }
    fn capture_impl(&mut self,world:&World,events:&[CombatEvent],external:Option<(&[(EntityId,WindupView)],&[CombatFeedback])>)->Result<(),SyncError>{
        if world.len()>MAX_SYNC_ENTITIES||events.len()>MAX_ACTIVE_COMBATANTS{return Err(SyncError::LimitExceeded);}
        let now=if self.milliseconds{Tick(world.tick().0.checked_mul(u64::from(world.tick_ms().get())).ok_or(SyncError::LimitExceeded)?)}else{world.tick()};
        if self.tick.is_some_and(|t|now<=t){return Err(SyncError::StaleTick);}
        let serial=self.serial.checked_add(1).ok_or(SyncError::LimitExceeded)?;
        self.spatial.capture_adaptive(world)?;
        self.shared.clear();
        // Stationary actors can still take damage or change their windup. Read
        // these columns every frame in the same immutable world's dense order.
        self.states.clear();
        for (row, motion) in world.motion_states().enumerate() {
            let entity = motion.entity;
            let windup = if let Some((windups, _)) = external {
                windups.binary_search_by_key(&key(entity), |&(id, _)| key(id)).ok().map(|i| windups[i].1)
            } else {
                world.combat.windup_at(row).map(|w| WindupView {
                    target: w.target, started_at: w.started_at, hit_at: w.hit_at,
                })
            };
            let windup_target = windup.and_then(|w| world.position(w.target).ok());
            let state = VitalState { entity, health: world.health.read(row).ok(), windup };
            self.states.push(CapturedVital { state, windup_target, basic:false });
        }
        self.events.clear();
        for event in events{
            let kind=match event.kind{
                CombatEventKind::WindupStarted{windup,..}=>CombatFeedbackKind::WindupStarted{started_at:windup.started_at,hit_at:windup.hit_at},
                CombatEventKind::WindupCancelled{windup}=>CombatFeedbackKind::WindupCancelled{started_at:windup.started_at},
                CombatEventKind::Hit{health,..}=>CombatFeedbackKind::Hit{damage:health.before.current.saturating_sub(health.after.current),remaining:health.after.current},
                CombatEventKind::Ended(reason)=>CombatFeedbackKind::Ended(reason),
            };
            // Validate both generations once per frame. An event is visible
            // exactly when this rectangle fits inside the recipient's view.
            let bounds=world.position(event.attacker).ok().zip(world.position(event.target).ok()).map(|(a,b)|ViewRect{
                min:GridPosition{x:a.x.min(b.x),y:a.y.min(b.y)},max:GridPosition{x:a.x.max(b.x),y:a.y.max(b.y)},
            });
            self.events.push(CapturedFeedback{feedback:CombatFeedback{tick:world.tick(),attacker:event.attacker,target:event.target,kind},bounds,control_source:None});
        }
        if let Some((_,events))=external{for &feedback in events{
            let source=world.position(feedback.attacker).ok();let target=world.position(feedback.target).ok();
            let control=matches!(feedback.kind,CombatFeedbackKind::ControlApplied{..}|CombatFeedbackKind::ControlEnded{..}|CombatFeedbackKind::Treatment{..});
            let bounds=if control{target.map(|p|ViewRect{min:p,max:p})}else{source.zip(target).map(|(a,b)|ViewRect{min:GridPosition{x:a.x.min(b.x),y:a.y.min(b.y)},max:GridPosition{x:a.x.max(b.x),y:a.y.max(b.y)}})};
            self.events.push(CapturedFeedback{feedback,bounds,control_source:if control{source}else{None}});
        }}
        self.event_blocks.clear();
        for block in self.events.chunks(EVENT_BLOCK_SIZE){
            let mut bounds:Option<ViewRect>=None;
            for event in block{if let Some(b)=event.bounds{
                bounds=Some(bounds.map_or(b,|a|ViewRect{
                    min:GridPosition{x:a.min.x.min(b.min.x),y:a.min.y.min(b.min.y)},
                    max:GridPosition{x:a.max.x.max(b.max.x),y:a.max.y.max(b.max.y)},
                }));
            }}
            self.event_blocks.push(bounds);
        }
        self.serial=serial;self.tick=Some(now);Ok(())
    }
}

#[derive(Clone,Copy)]
pub(crate) struct VitalChange { before:u16,after:u16 }
// Snapshot rows, not entity slots. These indices are consumed by the encoder
// before either snapshot can change; every prepare rebuilds the list.
const _:()=assert!(crate::MAX_VISIBLE_ENTITIES<u16::MAX as usize);
impl VitalChange {
    fn new(before:Option<usize>,after:Option<usize>)->Self{
        Self{before:before.map_or(u16::MAX,|i|i as u16),after:after.map_or(u16::MAX,|i|i as u16)}
    }
    pub(crate) fn resolve<'a>(&self,baseline:&'a[VitalState],latest:&'a[VitalState])->(EntityId,Option<&'a VitalState>,Option<&'a VitalState>){
        let before=(self.before!=u16::MAX).then(||&baseline[usize::from(self.before)]);
        let after=(self.after!=u16::MAX).then(||&latest[usize::from(self.after)]);
        (before.or(after).unwrap().entity,before,after)
    }
}
mod interest;
mod shared;
pub(crate) use shared::EventBytes;

/// One recipient. observe MUST run on every captured frame, including while an
/// older packet awaits ACK. prepare may drain feedback over several packets.
pub struct CombatSyncSender {
    encoded:Option<std::sync::Arc<EventBytes>>,
    contacts:interest::Contacts,
    pub(crate) conserve_observers:bool,
    pub(crate) spread_observers:bool,
    milliseconds:bool,reactions:bool,controls:bool,treatments:bool,
    compact:bool,batched:bool,shielded:bool,
    stream:u64,config:CombatSyncConfig,observed:u64,tick:Tick,last_observed:Option<Tick>,
    issued:u64,confirmed:u64,initialized:bool,
    baseline:Vec<VitalState>,latest:Vec<VitalState>,staged:Vec<VitalState>,
    visible:VisibleRows,candidate:Vec<VitalState>,feedback:Vec<CombatFeedback>,
    queued:VecDeque<CombatFeedback>,changes:Vec<VitalChange>,packet:Vec<u8>,
    baseline_observed:u64,pending:Option<(SyncHeader,usize,u64,bool)>,
}
impl CombatSyncSender {
    pub fn retained_payload_capacity_bytes(&self)->usize{
        (self.baseline.capacity()+self.latest.capacity()+self.staged.capacity()+self.candidate.capacity())*std::mem::size_of::<VitalState>()
        +(self.feedback.capacity()+self.queued.capacity())*std::mem::size_of::<CombatFeedback>()
        +self.changes.capacity()*std::mem::size_of::<VitalChange>()+self.packet.capacity()+self.visible.retained_payload_capacity_bytes()
    }
    pub fn new(stream:u64,config:CombatSyncConfig)->Result<Self,CombatSyncError>{
        if config.pending_events==0||config.pending_events>MAX_PENDING_COMBAT_EVENTS||config.events_per_packet==0
            ||config.events_per_packet>MAX_COMBAT_EVENTS_PER_PACKET||config.events_per_packet>config.pending_events{return Err(CombatSyncError::InvalidConfig);}
        Ok(Self{encoded:None,contacts:interest::Contacts::default(),conserve_observers:false,spread_observers:false,milliseconds:false,reactions:false,controls:false,treatments:false,compact:false,batched:false,shielded:false,stream,config,observed:0,tick:Tick(0),last_observed:None,issued:0,confirmed:0,initialized:false,
            baseline:Vec::new(),latest:Vec::new(),staged:Vec::new(),visible:VisibleRows::default(),candidate:Vec::new(),feedback:Vec::new(),
            queued:VecDeque::new(),changes:Vec::new(),packet:Vec::new(),baseline_observed:0,pending:None})
    }
    /// IC v2 requires a v2-capable peer. `new` retains legacy IC v1 output.
    /// Reserve its bounded maximum packet at construction, outside tick work.
    /// This costs about 263 KiB per recipient and prevents later packet growth
    /// when a new view or a wider integer exceeds an earlier packet's size.
    pub fn new_compact(stream:u64,config:CombatSyncConfig)->Result<Self,CombatSyncError>{
        let mut sender=Self::new(stream,config)?;sender.compact=true;
        sender.packet=Vec::with_capacity(crate::MAX_COMBAT_SYNC_PACKET_BYTES);Ok(sender)
    }
    /// Explicit IC v3 opt-in: requires a peer that decodes packet-local event
    /// reuse. Existing v1/v2 constructors retain their wire formats.
    pub fn new_batched(stream:u64,config:CombatSyncConfig)->Result<Self,CombatSyncError>{
        let mut sender=Self::new_compact(stream,config)?;sender.batched=true;Ok(sender)
    }
    /// IC v4 uses v3 layout and permits zero-health-loss and self-inflicted hits.
    /// Requires an explicitly v4-capable peer; existing constructors stay v1–v3.
    pub fn new_shielded(stream:u64,config:CombatSyncConfig)->Result<Self,CombatSyncError>{
        let mut sender=Self::new_batched(stream,config)?;sender.shielded=true;Ok(sender)
    }
    /// IC v6: v4 compact layout with explicit elapsed-millisecond timestamps.
    /// Requires new_milliseconds frame and receiver; no implicit conversion.
    pub fn new_milliseconds(stream:u64,config:CombatSyncConfig)->Result<Self,CombatSyncError>{let mut sender=Self::new_shielded(stream,config)?;sender.milliseconds=true;Ok(sender)}
    /// IC v7: millisecond combat with explicit reaction provenance.
    pub fn new_reactions_milliseconds(stream:u64,config:CombatSyncConfig)->Result<Self,CombatSyncError>{let mut sender=Self::new_milliseconds(stream,config)?;sender.reactions=true;Ok(sender)}
    /// IC v8 adds reliable control transitions, including sub-frame lifetimes.
    pub fn new_controls_milliseconds(stream:u64,config:CombatSyncConfig)->Result<Self,CombatSyncError>{let mut sender=Self::new_reactions_milliseconds(stream,config)?;sender.controls=true;Ok(sender)}
    /// IC v9: explicit treatments in the same reliable ordered stream.
    pub fn new_treatments_milliseconds(stream:u64,config:CombatSyncConfig)->Result<Self,CombatSyncError>{let mut sender=Self::new_controls_milliseconds(stream,config)?;sender.treatments=true;Ok(sender)}
    pub fn observe(&mut self,frame:&CombatFrame,view:ViewRect)->Result<(),CombatSyncError>{
        self.observe_report(frame,view).map(|_|())
    }
    /// Same atomic enqueue contract as observe, with visibility work counters.
    /// A failed observation can be retried on this frame; no report is committed.
    pub fn observe_report(&mut self,frame:&CombatFrame,view:ViewRect)->Result<CombatObserveReport,CombatSyncError>{
        self.observe_with_inflight(frame,view,0)
    }
    pub(crate) fn observe_with_inflight(&mut self,frame:&CombatFrame,view:ViewRect,inflight:usize)->Result<CombatObserveReport,CombatSyncError>{
        self.observe_view(frame,view,inflight,None,&[])
    }
    // The bool says whether this frame releases the sampled health. Keep
    // the actual frame immutable for spectators and independent recipients.
    pub(crate) fn observe_view(&mut self,frame:&CombatFrame,view:ViewRect,inflight:usize,
        owner:Option<EntityId>, samples:&[(EntityId,bool)])->Result<CombatObserveReport,CombatSyncError>{
        self.observe_interested(frame,view,inflight,owner,samples,None)
    }
    pub(crate) fn observe_interested(&mut self,frame:&CombatFrame,view:ViewRect,inflight:usize,
        owner:Option<EntityId>,samples:&[(EntityId,bool)], priorities:Option<&[EntityId]>)
        ->Result<CombatObserveReport,CombatSyncError>{
        if self.milliseconds!=frame.milliseconds{return Err(CombatSyncError::UnsupportedFeedback);}
        let tick=frame.tick.ok_or(SyncError::NoFrame)?;
        if self.observed!=0&&self.observed.checked_add(1)!=Some(frame.serial){return Err(CombatSyncError::FrameGap);}
        if self.last_observed.is_some_and(|old|tick<=old){return Err(SyncError::StaleTick.into());}
        let mut report=CombatObserveReport{captured_events:frame.events.len(),..CombatObserveReport::default()};
        let share=self.treatments && frame.shared.eligible(frame);
        let mut public=if share {frame.shared.find(view)} else {None};
        if let Some(p)=public {
            frame.spatial.validate_view(view)?;
            self.feedback.clone_from(&p.feedback);
            self.candidate.clone_from(&p.states);
        } else {
            self.gather(frame,view,&mut report)?;
            if share {public=frame.shared.publish(frame,view,self);}
        }
        // All personal filters below can only remove events, never reorder
        // or rewrite them. Apply them after the visibility/redaction pass.
        if !samples.is_empty() {
            self.feedback.retain(|e| owner==Some(e.attacker) || owner==Some(e.target)
                || e.attacker==e.target || !matches!(e.kind,CombatFeedbackKind::Hit{damage:1..,remaining:1..})
                || !samples.iter().any(|s|s.0==e.target));
            for state in &mut self.candidate {
                let entity=state.entity;
                if owner==Some(entity) || !samples.iter().any(|&(id,due)|id==entity && !due) {continue;}
                if let Ok(i)=self.latest.binary_search_by_key(&key(entity),|v|key(v.entity)) {
                    if let (Some(old),Some(hp))=(self.latest[i].health,state.health) {
                        if hp.current > 0 && hp.current < old.current && hp.maximum==old.maximum {
                            state.health=Some(old);
                        }
                    }
                }
            }
        }
        let contacts=self.project(frame,owner,priorities,samples,public.map(|p|p.rows.as_slice()));
        if self.queued.len()+self.feedback.len()+inflight>self.config.pending_events{return Err(CombatSyncError::EventBackpressure);}
        // An exact, complete, unmodified event section fits this packet.
        // Never splice across earlier queued events, chunking or another tick.
        self.encoded=public.filter(|p|self.queued.is_empty() && self.feedback.len()==p.feedback.len()
            && (4..=self.config.events_per_packet).contains(&self.feedback.len()))
            .map(|p|p.encoded.get_or_init(Default::default).clone());
        self.contacts=contacts;
        self.queued.extend(self.feedback.iter().copied());
        std::mem::swap(&mut self.latest,&mut self.candidate);
        self.observed=frame.serial;self.last_observed=Some(tick);self.tick=tick;
        report.queued_events=self.feedback.len();report.filtered_events=report.captured_events-report.queued_events;Ok(report)
    }

    fn gather(&mut self,frame:&CombatFrame,view:ViewRect,report:&mut CombatObserveReport)->Result<(),CombatSyncError>{
        frame.spatial.collect_rows_cached(view,&mut self.visible)?;
        self.feedback.clear();
        for (block,bounds) in frame.events.chunks(EVENT_BLOCK_SIZE).zip(&frame.event_blocks){
            let Some(b)=bounds else{report.skipped_blocks+=1;continue;};
            if b.max.x<view.min.x||b.max.y<view.min.y||b.min.x>view.max.x||b.min.y>view.max.y{
                report.skipped_blocks+=1;continue;
            }
            for event in block{
                report.checked_events+=1;
                if event.bounds.is_some_and(|b|view.contains(b.min)&&view.contains(b.max)){
                    if !self.reactions&&matches!(event.feedback.kind,CombatFeedbackKind::ReflectedHit{..}){return Err(CombatSyncError::UnsupportedFeedback);}
                    if !self.controls&&matches!(event.feedback.kind,CombatFeedbackKind::ControlApplied{..}|CombatFeedbackKind::ControlEnded{..}){return Err(CombatSyncError::UnsupportedFeedback);}
                    if !self.treatments&&matches!(event.feedback.kind,CombatFeedbackKind::Treatment{..}){return Err(CombatSyncError::UnsupportedFeedback);}
                    if !self.shielded&&matches!(event.feedback.kind,CombatFeedbackKind::Hit{damage,..} if damage==0||event.feedback.attacker==event.feedback.target){return Err(CombatSyncError::UnsupportedFeedback);}
                    let mut feedback=event.feedback;
                    // Controls/treatments describe the visible target. Their source may
                    // have departed or be hidden; don't leak that identity.
                    if matches!(feedback.kind,CombatFeedbackKind::ControlApplied{..}|CombatFeedbackKind::ControlEnded{..}|CombatFeedbackKind::Treatment{..})&&!event.control_source.is_some_and(|p|view.contains(p)){feedback.attacker=feedback.target;}
                    self.feedback.push(feedback);
                }
            }
        }
        self.candidate.clear();
        for &(entity,row) in &self.visible.rows{
            let captured=frame.states[row];let mut state=captured.state;
            debug_assert_eq!(state.entity,entity);
            if !captured.windup_target.is_some_and(|p|view.contains(p)){state.windup=None;}
            self.candidate.push(state);
        }
        Ok(())
    }
    // The committed observation already excludes sources outside the view.
    pub(crate) fn personal_feedback(&self, owner: EntityId) -> bool {
        self.feedback.iter().any(|e| e.attacker == owner || e.target == owner)
    }

    pub(crate) fn incoming_sources(&self, owner: Option<EntityId>) -> impl Iterator<Item = EntityId> + '_ {
        self.feedback.iter().filter_map(move |e| {
            use CombatFeedbackKind::*;
            (Some(e.target) == owner && matches!(e.kind,
                WindupStarted {..} | Hit {..} | ReflectedHit {..} | ControlApplied {..}
            )).then_some(e.attacker)
        })
    }

    // Called only after a successful observe. Keep all accepted feedback
    // ordered. Delay packet preparation only for unrelated routine actions.
    pub(crate) fn crowd_priority(&self,owner:EntityId,samples:&[(EntityId,bool)])->(bool,Option<EntityId>,bool){
        let mut focus=None;
        let mut changed_view=self.latest.len()!=self.candidate.len();
        let mut urgent=self.contacts.urgent || !self.initialized || changed_view
            || self.queued.len() >= self.config.events_per_packet/2;
        for e in &self.feedback {
            if e.attacker==owner || e.target==owner {
                urgent=true;
                if e.attacker!=e.target {
                    focus=Some(if e.attacker==owner {e.target} else {e.attacker});
                }
            } else if matches!(e.kind,CombatFeedbackKind::ControlApplied{..}|CombatFeedbackKind::ControlEnded{..}
                |CombatFeedbackKind::Treatment{..}|CombatFeedbackKind::ReflectedHit{..}|CombatFeedbackKind::Hit{remaining:0,..}) {
                urgent=true;
            }
        }
        for (v,old) in self.latest.iter().zip(&self.candidate) {
            changed_view |= v.entity!=old.entity;
            if changed_view || v.health.map(|h|(h.maximum,h.current==0))!=old.health.map(|h|(h.maximum,h.current==0))
                || v.entity==owner && v!=old {urgent=true;}
            if v.health!=old.health && samples.iter().any(|&(id,due)|due && id==v.entity) {urgent=true;}
            if v.entity==owner {
                if let Some(w)=v.windup {focus=Some(w.target);}
            }
        }
        (urgent,focus,changed_view)
    }
    pub(crate) fn in_view(&self,id:EntityId)->bool{
        self.latest.binary_search_by_key(&key(id),|v|key(v.entity)).is_ok()
    }
    pub(crate) fn has_unpublished_changes(&self)->bool{
        self.observed!=self.baseline_observed || !self.queued.is_empty()
    }
    pub(crate) fn observed_entities(&self)->usize{self.latest.len()}
    pub fn queued_events(&self)->usize{self.queued.len()}
    pub fn pending_packet(&self)->Option<&[u8]>{self.pending.map(|_|self.packet.as_slice())}
    pub fn pending_header(&self)->Option<SyncHeader>{self.pending.map(|p|p.0)}
    pub(crate) fn pending_event_count(&self)->usize{self.pending.map_or(0,|p|p.1)}
    // Only the window owner may call this after retaining the exact packet and
    // event count. Advances the encoding baseline, not the transport ACK frontier.
    pub(crate) fn stage_inflight(&mut self){
        let h=self.pending_header().expect("prepared window packet");let mut ack=[0u8;20];ack[..4].copy_from_slice(b"CA\x01\x00");ack[4..12].copy_from_slice(&h.stream.to_le_bytes());ack[12..].copy_from_slice(&h.sequence.to_le_bytes());self.acknowledge_packet(&ack).unwrap();
    }
    pub fn prepare(&mut self)->Result<Option<&[u8]>,CombatSyncError>{
        if self.pending.is_some(){return Err(SyncError::WaitingForAck.into());}
        if self.observed==0{return Err(SyncError::NoFrame.into());}
        self.changes.clear();let(mut old,mut new)=(0,0);
        // After ACK, remaining event chunks use the same snapshot. Compare it
        // again only after another successful observe (or an explicit reset).
        while self.baseline_observed!=self.observed&&(old<self.baseline.len()||new<self.latest.len()){
            let a=self.baseline.get(old);let b=self.latest.get(new);
            let (before,after)=match(a,b){
                (Some(a),Some(b))if a.entity==b.entity=>{old+=1;new+=1;if a==b{continue;}(Some(old-1),Some(new-1))},
                (Some(a),Some(b))if key(a.entity)<key(b.entity)=>{old+=1;(Some(old-1),None)},
                (Some(_),None)=>{old+=1;(Some(old-1),None)},
                (_,Some(_))=>{new+=1;(None,Some(new-1))},
                (None,None)=>break,
            };
            self.changes.push(VitalChange::new(before,after));
        }
        if self.initialized&&self.changes.is_empty()&&self.queued.is_empty(){self.baseline_observed=self.observed;return Ok(None);}
        let sequence=self.issued.checked_add(1).ok_or(SyncError::LimitExceeded)?;
        let header=SyncHeader{stream:self.stream,sequence,base:self.confirmed,tick:self.tick,reset:!self.initialized};
        self.feedback.clear();self.feedback.extend(self.queued.iter().take(self.config.events_per_packet).copied());
        if self.treatments{crate::combat_sync_wire::encode_treatments_milliseconds(header,&self.changes,&self.baseline,&self.latest,&self.feedback,&mut self.packet,self.encoded.take().as_deref());}
        else if self.controls{crate::combat_sync_wire::encode_controls_milliseconds(header,&self.changes,&self.baseline,&self.latest,&self.feedback,&mut self.packet);}
        else if self.reactions{crate::combat_sync_wire::encode_reactions_milliseconds(header,&self.changes,&self.baseline,&self.latest,&self.feedback,&mut self.packet);}
        else if self.milliseconds{crate::combat_sync_wire::encode_milliseconds(header,&self.changes,&self.baseline,&self.latest,&self.feedback,&mut self.packet);}
        else if self.batched{crate::combat_sync_wire::encode_batched(header,&self.changes,&self.baseline,&self.latest,&self.feedback,&mut self.packet);if self.shielded{self.packet[2]=4;}}
        else if self.compact{crate::combat_sync_wire::encode_compact(header,&self.changes,&self.baseline,&self.latest,&self.feedback,&mut self.packet);}
        else{crate::combat_sync_wire::encode(header,&self.changes,&self.baseline,&self.latest,&self.feedback,&mut self.packet);}
        let stage=!self.initialized||!self.changes.is_empty();
        if stage{self.staged.clear();self.staged.extend_from_slice(&self.latest);}
        self.issued=sequence;self.pending=Some((header,self.feedback.len(),self.observed,stage));Ok(Some(&self.packet))
    }
    pub fn acknowledge_packet(&mut self,bytes:&[u8])->Result<(),CombatSyncError>{
        let(stream,sequence)=crate::combat_sync_wire::decode_ack(bytes)?;
        if stream!=self.stream{return Err(SyncError::WrongStream.into());}
        if self.initialized&&sequence==self.confirmed{return Ok(());}
        let(header,count,observed,stage)=self.pending.ok_or(SyncError::OutOfOrder)?;
        if sequence!=header.sequence{return Err(SyncError::OutOfOrder.into());}
        if stage{std::mem::swap(&mut self.baseline,&mut self.staged);}
        self.baseline_observed=observed;
        drop(self.queued.drain(..count));self.confirmed=sequence;self.initialized=true;self.pending=None;Ok(())
    }
    /// Never discard an unacknowledged event packet. Retry exact bytes first;
    /// disconnected sessions require a fresh stream and explicit event-loss policy.
    pub fn request_full(&mut self)->Result<(),CombatSyncError>{
        if self.pending.is_some(){return Err(SyncError::WaitingForAck.into());}
        self.initialized=false;self.confirmed=0;self.baseline.clear();self.baseline_observed=0;Ok(())
    }
}

#[cfg(test)]
mod raid_tests {
    use super::*;
    use CombatFeedbackKind::*;
    #[test]
    fn observer_only_projects_nonlethal_hits_and_holds_hp_without_touching_capture() {
        let mut world=World::default();
        let a=world.spawn(GridPosition::default()).unwrap();
        let boss=world.spawn(GridPosition{x:3,y:0}).unwrap();
        let bystander=world.spawn(GridPosition{x:1,y:0}).unwrap();
        world.configure_health(boss,100,NonZeroU32::new(100).unwrap()).unwrap();
        let view=ViewRect{min:GridPosition::default(),max:GridPosition{x:4,y:4}};
        let mut frame=CombatFrame::new_milliseconds(NonZeroU32::new(16).unwrap());
        let mut sender=CombatSyncSender::new_treatments_milliseconds(1,CombatSyncConfig::default()).unwrap();
        world.advance_tick().unwrap();
        frame.capture_milliseconds(&world,&[],&[]).unwrap();
        sender.observe(&frame,view).unwrap();
        let event=|kind|CombatFeedback{tick:Tick(100),attacker:a,target:boss,kind};
        let hit=event(Hit{damage:30,remaining:70});
        world.advance_tick().unwrap();
        frame.capture_milliseconds(&world,&[],&[hit]).unwrap();
        let hp=|s:&CombatSyncSender|s.latest.iter().find(|v|v.entity==boss).unwrap().health.unwrap().current;
        let set=|f:&mut CombatFrame,n|f.states.iter_mut().find(|v|v.state.entity==boss)
            .unwrap().state.health.as_mut().unwrap().current=n;
        set(&mut frame,70);
        sender.observe_view(&frame,view,0,Some(bystander),&[(boss,false)]).unwrap();
        assert_eq!((sender.queued_events(),hp(&sender)),(0,100));
        for owner in [a,boss] {
            let mut peer=CombatSyncSender::new_treatments_milliseconds(2,CombatSyncConfig::default()).unwrap();
            peer.observe_view(&frame,view,0,Some(owner),&[(boss,false)]).unwrap();
            assert_eq!(hp(&peer),70);
            assert_eq!(peer.queued.front(),Some(&hit));
        }
        world.advance_tick().unwrap();
        let events=[event(Hit{damage:0,remaining:70}),event(ReflectedHit{damage:10,remaining:60}),
            event(Treatment{skill:3,amount:10,remaining:70}),event(Hit{damage:70,remaining:0})];
        frame.capture_milliseconds(&world,&[],&events).unwrap();
        set(&mut frame,0);
        sender.observe_view(&frame,view,0,Some(bystander),&[(boss,false)]).unwrap();
        assert_eq!(hp(&sender),0);
        assert_eq!(sender.queued,events);
    }
}
