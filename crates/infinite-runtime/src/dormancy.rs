//! Deadline-safe map dormancy. A host may skip simulation only while it has no
//! connection/output/IO obligation; callers supply those obligations explicitly.
use super::BattleRuntime;
use infinite_core::{MapWork,MapSleepError,Tick};
use crate::{Input,Phase};

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct RuntimeActivity{
    pub continuous:bool,pub pending:bool,
    /// Last safe idle boundary before due work. Resume ordinary steps here;
    /// milliseconds inside an interval retain their original execution time.
    pub wake_tick:Option<Tick>,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum RuntimeSleepError{Clock,State(MapSleepError)}
impl BattleRuntime{
    pub fn activity(&self,app:MapWork)->RuntimeActivity{
        let core=self.movement.world.map_activity(app);let now=self.movement.tick();
        let pending=core.pending||!self.movement.commands.is_empty()||!self.movement.navigation.is_empty()
            ||!self.timeline.is_empty()||!self.impacts.events().is_empty()||!self.actions.resolutions().is_empty()||!self.actions.effect_events().is_empty()
            ||self.life.as_ref().is_some_and(|l|!l.events.is_empty());
        let continuous=core.continuous||self.actions.pending()!=0||self.actions.flights.len()!=0||self.actions.flights.has_finished()
            ||self.active.iter().any(|id|self.fighters[id].target.is_some())
            ||self.movement.actors.values().any(|a|match a.intent{
                Input::Stop|Input::KeepAlive=>false,
                Input::RouteGoal(_)=>!matches!(a.phase,Phase::Arrived|Phase::Failed|Phase::Cancelled),
                _=>true,
            });
        RuntimeActivity{continuous,pending,wake_tick:core.next_due.map(|due|Tick(due.0.saturating_sub(1).max(now.0)))}
    }
    /// Revalidates all live state. This neither resolves nor drops events and
    /// cannot skip through a due phase. Network sends remain the host's task.
    pub fn sleep_until(&mut self,target:Tick,app:MapWork)->Result<RuntimeActivity,RuntimeSleepError>{
        let now=self.movement.tick();let state=self.activity(app);
        let fail=|e|RuntimeSleepError::State(e);
        if target<now{return Err(fail(MapSleepError::Past));}
        if target==now{return Ok(state);}
        let ms=target.0.checked_mul(50).ok_or(RuntimeSleepError::Clock)?;
        if state.continuous{return Err(fail(MapSleepError::Continuous));}
        if state.pending{return Err(fail(MapSleepError::Pending));}
        if let Some(due)=state.wake_tick{if target>due{return Err(fail(MapSleepError::Deadline{due}));}}
        self.movement.world.skip_idle_to(target,app).map_err(fail)?;
        self.movement.world.advance_shield_milliseconds(ms).expect("aligned runtime shield clock");
        Ok(self.activity(app))
    }
}
