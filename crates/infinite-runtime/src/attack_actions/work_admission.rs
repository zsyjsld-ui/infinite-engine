//! Conservative work retained by pending casts and committed flights.
//! Target growth cannot enlarge it: all area/sweep bounds use actor capacity.
use super::*;

#[derive(Clone,Copy)]
pub(crate) struct ActionWork{pub hits:usize,pub timeline:usize,queries:usize}

impl AttackActions{
    pub(crate) fn action_work_for_bounds(&self,runtime:&MovementRuntime,actors:usize,targets:usize,extra_hits:usize,extra_areas:usize,extra_flights:usize)->Result<ActionWork,AttackActionError>{
        let effects=runtime.world.effect_work_reservation().ok_or(AttackActionError::Capacity)?.limit.get() as usize;
        let pending_hits:usize=self.actors.values().filter_map(|a|a.pending.and_then(|p|self.queue.get(p))).map(|p|if let Some(f)=p.value.flight{f.hit_budget(targets)}else if p.value.area.is_some(){targets}else{1}).sum();
        let hits=pending_hits+self.flights.hit_reservation(targets)+extra_hits;
        let mut areas=extra_areas;let mut launches=extra_flights;
        for actor in self.actors.values(){
            if let Some(p)=actor.pending.and_then(|id|self.queue.get(id)){
                areas+=usize::from(p.value.area.is_some() || p.value.flight.is_some_and(|f|f.mode==crate::ProjectileMode::Homing));
                launches+=usize::from(p.value.flight.is_some());
            }
        }
        // Two participant reads, two possible injury reactions (reflection),
        // one hit-control stop. Death/follower stops are bounded by live actors.
        // Each area may materialize the cohort; flights sample once at end.
        // Keep the entire configured effect quota so future due-time overlap,
        // new effects, AI enablement and policy reflection cannot steal queries.
        let flight_samples=usize::from(self.flights.len()+launches>0);
        let queries=(areas+flight_samples)*actors+2*launches+5*hits+actors+2*effects;
        // Primary hit, optional reflection, and applied control per hit.
        let timeline=5*actors+3*hits+effects;
        Ok(ActionWork{hits,timeline,queries})
    }

    pub(crate) fn action_work(&self,runtime:&MovementRuntime,extra_hits:usize,extra_areas:usize,extra_flights:usize)->Result<ActionWork,AttackActionError>{
        self.action_work_for_bounds(runtime,self.active_actor_bound(runtime),self.active_target_bound(),extra_hits,extra_areas,extra_flights)
    }

    pub(super) fn check_action_work(&self,work:ActionWork)->Result<(),AttackActionError>{
        if self.resolved.len()+work.hits>self.hit_capacity
            ||self.control_feedback.len()+work.hits>self.hit_capacity
            ||work.queries>crate::MAX_FRAME_QUERIES as usize{return Err(AttackActionError::OutputFull);}
        Ok(())
    }

    pub(crate) fn cast_work(&self,runtime:&MovementRuntime,area:Option<AreaRule>,flight:Option<crate::ProjectileRule>)->Result<ActionWork,AttackActionError>{
        let targets=self.active_target_bound();
        let hits=flight.map_or(if area.is_some(){targets}else{1},|f|f.hit_budget(targets));
        let selects_at_release=area.is_some() || flight.is_some_and(|f|f.mode==crate::ProjectileMode::Homing);
        self.action_work(runtime,hits,usize::from(selects_at_release),usize::from(flight.is_some()))
    }

    pub(super) fn check_cast_work(&self,runtime:&MovementRuntime,area:Option<AreaRule>,flight:Option<crate::ProjectileRule>)->Result<(),AttackActionError>{
        self.check_action_work(self.cast_work(runtime,area,flight)?)
    }

    pub(crate) fn cast_rule(&self,token:ControlToken)->Option<crate::ProjectileRule>{self.flight_rules.get(&token.id).copied()}
}
