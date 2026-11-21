//! Ownership of future effect reservations across windups and flight groups.
use super::*;
use infinite_core::{EffectSlotClaim, EffectTargetSlot, EffectWorkLease, World};

pub(crate) fn release_remaining(world: &mut World, lease: Option<EffectWorkLease>) {
    if let Some(lease) = lease {
        // A fully transferred lease is already retired by the effect owner.
        if world.remaining_effect_work(lease).is_ok() {
            world.release_effect_work(lease).expect("owned effect reservation");
        }
    }
}

pub(crate) fn claims(target: EntityId, status: Option<infinite_core::HitStatus>, control: Option<crate::HitControl>) -> Vec<EffectSlotClaim> {
    let mut claims = Vec::with_capacity(usize::from(status.is_some()) + usize::from(control.is_some()));
    if let Some(status) = status { claims.push(EffectSlotClaim { target, slot: EffectTargetSlot::Status(status.key) }); }
    if let Some(control) = control {
        let slot = if control.spec.kind == infinite_core::ControlKind::Slow { EffectTargetSlot::Slow } else { EffectTargetSlot::HardControl };
        claims.push(EffectSlotClaim { target, slot });
    }
    claims
}

impl AttackActions {
    /// Opt in to effects and action-work admission. Host reliable-output and
    /// application-owned commitments still need their own admission gates.
    pub fn configure_effect_work_limit(&mut self, runtime: &mut MovementRuntime, limit: NonZeroU32) -> Result<(), AttackActionError> {
        self.flush_effect_releases(&mut runtime.world);
        if !self.queue.is_empty() || self.flights.len() != 0 || self.future_targets!=0 { return Err(AttackActionError::Busy); }
        if runtime.actors.len()>self.capacity{return Err(AttackActionError::Capacity);}
        runtime.world.use_millisecond_effects()?;
        runtime.world.configure_effect_work_limit_with_status_cancellation(NonZeroU32::new(50).unwrap(), limit)?;
        self.bounded_admission=true;
        Ok(())
    }

    pub(crate) fn flush_effect_releases(&mut self, world: &mut World) {
        for lease in self.effect_releases.drain(..) { release_remaining(world, Some(lease)); }
    }

    pub(crate) fn prepare_effect_interval(&mut self, runtime: &mut MovementRuntime) -> Result<(), AttackActionError> {
        self.flush_effect_releases(&mut runtime.world);
        if let Some(work) = runtime.world.effect_work_reservation() {
            let start = runtime.tick().0.checked_mul(50).ok_or(AttackActionError::Time)?;
            if work.interval.is_none_or(|interval| interval.start_ms != start) {
                runtime.world.begin_effect_work_interval(start)?;
            }
        }
        Ok(())
    }

    pub(super) fn reserve_cast_effects(
        &self, runtime: &mut MovementRuntime, target: EntityId, area: Option<AreaRule>,
        flight: Option<crate::ProjectileRule>, broad_aim: bool, status: Option<infinite_core::HitStatus>, control: Option<crate::HitControl>,
    ) -> Result<Option<EffectWorkLease>, AttackActionError> {
        if runtime.world.effect_work_reservation().is_none() || (status.is_none() && control.is_none()) { return Ok(None); }
        let per_hit = if status.is_some() { runtime.world.hit_status_work_requirement()?.get() as usize } else { 0 }
            + usize::from(control.is_some());
        // A stable configured bound, not the number currently in range.
        let hits = flight.map_or(if area.is_some() { self.capacity } else { 1 }, |rule| rule.hit_budget(self.capacity));
        let work = hits.checked_mul(per_hit).and_then(|n| u32::try_from(n).ok()).and_then(NonZeroU32::new).ok_or(AttackActionError::Capacity)?;
        let shape = area.is_some() || flight.is_some() || broad_aim;
        let mut targets = Vec::new();
        if shape {
            if let Some(area) = &self.area {
                for &(index, generation) in area.targets.keys() {
                    targets.extend(claims(EntityId { index, generation }, status, control));
                }
            }
        } else { targets.extend(claims(target, status, control)); }
        let maximum = (if shape { self.capacity } else { 1 }) * (usize::from(status.is_some()) + usize::from(control.is_some()));
        let lease=runtime.world.reserve_effect_work_for_targets(work, NonZeroU32::new(maximum as u32).unwrap(), &targets)?;
        if self.future_targets>0{
            let mut templates=self.future_target_templates(runtime);
            if shape{templates.push((lease,claims(target,status,control).into_iter().map(|claim|claim.slot).collect()));}
            let borrowed:Vec<_>=templates.iter().map(|(lease,slots)|(*lease,slots.as_slice())).collect();
            if let Err(error)=runtime.world.check_effect_work_new_targets(self.future_targets,&borrowed){
                release_remaining(&mut runtime.world,Some(lease));return Err(error.into());
            }
        }
        Ok(Some(lease))
    }

    fn target_extensions(&self,runtime:&MovementRuntime,target:EntityId)->Vec<(EffectWorkLease,Vec<EffectSlotClaim>)>{
        let mut extensions = Vec::new();
        for actor in self.actors.values() {
            if let Some(pending) = actor.pending.and_then(|id| self.queue.get(id)).map(|task| task.value) {
                if pending.area.is_some() || pending.flight.is_some() {
                    if let Some(lease) = pending.effect_lease { extensions.push((lease, claims(target, pending.status, pending.control))); }
                }
            }
        }
        self.flights.effect_target_extensions(target, &mut extensions);
        extensions.retain(|(lease, _)| runtime.world.remaining_effect_work(*lease).is_ok());
        extensions
    }

    pub(super) fn extend_effect_targets_batch(&self,runtime:&mut MovementRuntime,targets:&[EntityId])->Result<(),AttackActionError>{
        if runtime.world.effect_work_reservation().is_none(){return Ok(());}
        let Some(&first)=targets.first()else{return Ok(());};
        let mut extensions=self.target_extensions(runtime,first);
        let count=extensions.iter().map(|(_,claims)|claims.len()).sum::<usize>().checked_mul(targets.len()).ok_or(infinite_core::EffectError::WorkCapacity)?;
        if count>infinite_core::MAX_ACTIVE_EFFECTS{return Err(infinite_core::EffectError::WorkCapacity.into());}
        for (_,claims) in &mut extensions{
            let slots:Vec<_>=claims.iter().map(|claim|claim.slot).collect();
            for &target in &targets[1..]{claims.extend(slots.iter().map(|&slot|EffectSlotClaim{target,slot}));}
        }
        let borrowed: Vec<_> = extensions.iter().map(|(lease, claims)| (*lease, claims.as_slice())).collect();
        runtime.world.extend_effect_work_targets_batch(&borrowed)?;
        Ok(())
    }

    pub(crate) fn check_new_area_targets(&mut self,runtime:&mut MovementRuntime,count:usize)->Result<(),AttackActionError>{
        self.flush_effect_releases(&mut runtime.world);
        let current=self.area.as_ref().map_or(0,|a|a.targets.len());
        if count+self.future_targets>self.capacity.saturating_sub(current){return Err(AreaError::Capacity.into());}
        if self.bounded_admission && count > 0 {
            let next_targets=(current+self.future_targets+count).max(1).min(self.capacity);
            let next_actors=(runtime.actors.len().max(current)+self.future_targets+count).max(1).min(self.capacity);
            let work=self.action_work_for_bounds(runtime,next_actors,next_targets,0,0,0)?;
            self.check_action_work(work)?;
        }
        self.check_future_target_work(runtime,count)
    }
    fn future_target_templates(&self,runtime:&MovementRuntime)->Vec<(EffectWorkLease,Vec<EffectTargetSlot>)>{
        // Only the slot kinds are used by the empty-entity quote, never this ID.
        let extensions=self.target_extensions(runtime,EntityId{index:u32::MAX,generation:0});
        extensions.into_iter().map(|(lease,claims)|(lease,claims.into_iter().map(|claim|claim.slot).collect::<Vec<_>>())).collect()
    }
    pub(super) fn check_future_target_work(&self,runtime:&MovementRuntime,additional:usize)->Result<(),AttackActionError>{
        self.flights.check_target_generations(&[],self.future_targets+additional)?;
        if runtime.world.effect_work_reservation().is_none(){return Ok(());}
        let templates=self.future_target_templates(runtime);
        let borrowed:Vec<_>=templates.iter().map(|(lease,slots)|(*lease,slots.as_slice())).collect();
        runtime.world.check_effect_work_new_targets(self.future_targets+additional,&borrowed)?;Ok(())
    }
    pub(crate) fn reserve_future_target(&mut self,runtime:&mut MovementRuntime)->Result<(),AttackActionError>{
        self.check_new_area_targets(runtime,1)?;self.future_targets+=1;Ok(())
    }
    pub(crate) fn release_future_target(&mut self){
        self.future_targets=self.future_targets.checked_sub(1).expect("owned future target ticket");
    }
    pub(crate) fn restore_future_target(&mut self){
        // Only rollback of a failed synchronous materialization; no unrelated
        // action/effect can intervene between release and restoration.
        self.future_targets+=1;
    }
}
