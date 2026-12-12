//! One fixed simulation interval with lazy, monotonic sub-tick integration.
//! Trusted game logic can inspect only the participants of a timed action.
//! Unrelated actors are integrated once when the interval is sealed.
use infinite_core::{GridPosition,Tick};
use crate::{ControlToken,MovementRuntime,RuntimeError,StepReport};

pub const INTERVAL_MICROS:u32=50_000;
pub const MAX_FRAME_CUTS:u16=1024;
pub const MAX_FRAME_QUERIES:u32=16_384;

/// Borrowed only inside `step_with`. No mutable World or client clock is exposed.
/// A callback error is its own return value: the outer runtime still seals the
/// interval once. Retrying the whole step would advance simulation again.
pub struct MovementFrame<'a>{
    pub(crate) runtime:&'a mut MovementRuntime,
    pub(crate) report:StepReport,
    offset:u32,
}
impl<'a> MovementFrame<'a>{
    pub(crate) fn new(runtime:&'a mut MovementRuntime,report:StepReport)->Self{Self{runtime,report,offset:0}}
    /// End tick of this interval; offset zero is the preceding tick boundary.
    pub fn tick(&self)->Tick{self.runtime.tick()}
    pub fn offset_micros(&self)->u32{self.offset}
    pub fn advance_to(&mut self,offset:u32)->Result<(),RuntimeError>{
        if offset<self.offset||offset>INTERVAL_MICROS{return Err(RuntimeError::IntervalTime);}
        if offset==self.offset{return Ok(());}
        if self.report.interval_cuts==MAX_FRAME_CUTS{return Err(RuntimeError::IntervalBudget);}
        self.report.interval_cuts+=1;self.offset=offset;let _=self.runtime.world.advance_shield_milliseconds((self.tick().0-1)*50+u64::from(offset/1000));Ok(())
    }
    /// Integrates this actor only up to the current event time. Repeated reads
    /// at that time cannot earn more movement or navigation work.
    pub fn position(&mut self,token:ControlToken)->Result<GridPosition,RuntimeError>{
        if self.report.interval_queries==MAX_FRAME_QUERIES{return Err(RuntimeError::IntervalBudget);}
        self.report.interval_queries+=1;
        let current_tick=self.tick().0;
        let a=self.runtime.actors.get_mut(&token.id).ok_or(RuntimeError::UnknownController)?;
        if a.epoch!=token.epoch{return Err(RuntimeError::Epoch);}
        MovementRuntime::integrate_actor(&mut self.runtime.world,current_tick,a,self.offset,&mut self.report)?;
        Ok(self.runtime.world.position(a.entity)?)
    }
    /// Integrate only active moving controllers up to the current sub-frame offset,
    /// avoiding `O(total_actors)` BTreeMap scans when materializing AoE/projectile queries.
    pub(crate) fn materialize_moving_actors(&mut self)->Result<usize,RuntimeError>{
        let count=self.runtime.moving_controllers.len();
        let next_queries=self.report.interval_queries.saturating_add(count as u32);
        if next_queries>MAX_FRAME_QUERIES{return Err(RuntimeError::IntervalBudget);}
        self.report.interval_queries=next_queries;
        let current_tick=self.tick().0;
        let offset=self.offset;
        for idx in 0..count{
            let id=self.runtime.moving_controllers[idx];
            if let Some(a)=self.runtime.actors.get_mut(&id){
                MovementRuntime::integrate_actor(&mut self.runtime.world,current_tick,a,offset,&mut self.report)?;
            }
        }
        Ok(count)
    }
    /// Trusted instantaneous cancellation after motion up to this event time.
    /// Pending network commands are retired by the existing epoch-scoped revoke
    /// operation; a later, newly admitted command may start movement again.
    pub fn stop(&mut self,token:ControlToken)->Result<(),RuntimeError>{
        self.position(token)?;self.runtime.revoke(token)
    }
    pub(crate) fn finish(mut self)->Result<StepReport,RuntimeError>{
        let current_tick=self.tick().0;
        let mut cursor=0;
        let mut waiting=0usize;
        while cursor<self.runtime.moving_controllers.len(){
            let id=self.runtime.moving_controllers[cursor];
            let settle={
                let a=self.runtime.actors.get_mut(&id).ok_or(RuntimeError::UnknownController)?;
                MovementRuntime::integrate_actor(&mut self.runtime.world,current_tick,a,INTERVAL_MICROS,&mut self.report)?;
                if a.interval_moved{self.report.moved+=1;}
                let end_pos=self.runtime.world.position(a.entity)?;
                let end_rev=self.runtime.world.motion_revision(a.entity)?;
                a.record_history_sample(current_tick*50,end_rev,end_pos,a.interval_moved);
                if a.phase==crate::Phase::Waiting{waiting+=1;}
                let settled_route=a.intent.goal().is_some()
                    &&matches!(a.phase,crate::Phase::Arrived|crate::Phase::Failed|crate::Phase::Blocked|crate::Phase::Cancelled)
                    &&!a.nav_queued;
                let done=(matches!(a.intent,crate::Input::Stop|crate::Input::Direction{x:0,y:0})||settled_route)
                    &&a.catchup_backlog_us==0
                    &&a.prefix_legs.is_empty()
                    &&self.runtime.world.movement_status(a.entity)?!=infinite_core::MovementStatus::Moving;
                if done{
                    a.vel_x_per_s=0;
                    a.vel_y_per_s=0;
                    if a.idle_since_tick.is_none(){
                        a.idle_since_tick=Some(current_tick);
                    }
                }
                done
            };
            if settle{
                self.runtime.remove_moving_controller(id);
            }else{
                cursor+=1;
            }
        }
        let _=self.runtime.world.advance_shield_milliseconds(current_tick*50);
        self.report.pending=self.runtime.commands.len();
        self.report.waiting=waiting;
        Ok(self.report)
    }
}
