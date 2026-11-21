//! Conservative lifetime reservations for effect output, independent of phase.
//! This bounds the outstanding cohort only. The runtime must also account for
//! output already emitted in its interval, scheduled casts, queries and events.
use super::*;
use std::collections::BTreeMap;
use super::slot_admission::{LeaseSlotClaims, SlotKey};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectWorkReservation {
    pub window_ms: NonZeroU32,
    pub limit: NonZeroU32,
    pub reserved: usize,
    /// Future on-hit work held by accepted actions, separate from live effects.
    pub held: usize,
    pub interval: Option<EffectWorkInterval>,
    /// Protect one early cancellation output per live target-wide status.
    pub status_cancellation: bool,
    /// Included in reserved, also protected after this interval's pulses fire.
    pub cancellation_reserved: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectWorkInterval {
    pub start_ms: u64,
    pub end_ms: u64,
    pub emitted: usize,
}

/// World-local, generation-checked handle. Exhaustion or release retires it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectWorkLease(TickTaskId);
impl EffectWorkLease {
    pub(super) fn key(self) -> (u32, u32) { (self.0.index, self.0.generation) }
}

pub(super) struct EffectWorkBudget {
    state: EffectWorkReservation,
    leases: TickQueue<usize>,
    pub slot_claims: BTreeMap<(u32, u32), LeaseSlotClaims>,
    pub slot_owners: BTreeMap<SlotKey, usize>,
    pub slot_claim_count: usize,
}

impl EffectWorkReservation {
    fn cancellation_cost(self,effect:Effect)->usize{
        usize::from(self.status_cancellation&&effect.target_status&&matches!(effect.payload,Payload::Periodic{..}))
    }
    fn cost(self, effect: Effect) -> usize {
        let scheduled=match effect.payload {
            Payload::Periodic { interval, remaining, .. } => {
                // Includes both endpoints, covering zero-delay boundary work.
                (u64::from(self.window_ms.get()) / u64::from(interval.get()) + 1)
                    .min(u64::from(remaining)) as usize
            }
            Payload::Buff(_) | Payload::Control { .. } => 1,
        };scheduled+self.cancellation_cost(effect)
    }
    fn interval_cost(self,effect:Effect,due:Tick,end:Tick)->usize{
        due_cost(effect,due,end)+self.cancellation_cost(effect)
    }
}

impl EffectColumns {
    fn due_work(&self, end: Tick) -> usize {
        let mut work = self.work.as_ref().map_or(0,|w|w.state.cancellation_reserved);
        self.queue.visit_due(end, |task| work += due_cost(task.value, task.due, end));
        work
    }

    pub(super) fn check_work(&self, old: Option<(Effect, Tick)>, new: Effect, due: Tick) -> Result<(), EffectError> {
        if let Some(budget) = &self.work {
            let work = budget.state;
            let retained = work.reserved + work.held - old.map_or(0, |(effect, _)| work.cost(effect));
            if work.cost(new) > work.limit.get() as usize - retained {
                return Err(EffectError::WorkCapacity);
            }
            if let Some(interval) = work.interval {
                if due.0 < interval.start_ms { return Err(EffectError::Timebase); }
                let end = Tick(interval.end_ms);
                let remaining = self.due_work(end) - old.map_or(0, |(effect, at)| work.interval_cost(effect, at, end));
                if interval.emitted + remaining + work.held + work.interval_cost(new, due, end) > work.limit.get() as usize {
                    return Err(EffectError::WorkCapacity);
                }
            }
        }
        Ok(())
    }

    pub(super) fn check_effect_output_time(&self, now: Tick) -> Result<(), EffectError> {
        if let Some(interval) = self.work.as_ref().and_then(|work| work.state.interval) {
            if now.0 < interval.start_ms || now.0 > interval.end_ms { return Err(EffectError::Timebase); }
        }
        Ok(())
    }

    pub(super) fn check_cancel_work(&self, effect: Effect, due: Tick) -> Result<(), EffectError> {
        if let Some(budget) = &self.work {
            if let Some(interval) = budget.state.interval {
                let end = Tick(interval.end_ms);
                let remaining = self.due_work(end) - budget.state.interval_cost(effect, due, end);
                if interval.emitted + remaining + budget.state.held + 1 > budget.state.limit.get() as usize {
                    return Err(EffectError::WorkCapacity);
                }
            }
        }
        Ok(())
    }

    pub(super) fn record_effect_output(&mut self, count: usize) {
        if let Some(budget) = &mut self.work {
            if let Some(interval) = &mut budget.state.interval {
                interval.emitted += count;
                debug_assert!(interval.emitted <= budget.state.limit.get() as usize);
            }
        }
    }

    pub(super) fn commit_work(&mut self, old: Option<Effect>, new: Option<Effect>) {
        if let Some(budget) = &mut self.work {
            let work = &mut budget.state;
            let old_cost = old.map_or(0, |effect| work.cost(effect));
            let new_cost = new.map_or(0, |effect| work.cost(effect));
            work.reserved = work.reserved - old_cost + new_cost;
            work.cancellation_reserved=work.cancellation_reserved-old.map_or(0,|e|work.cancellation_cost(e))+new.map_or(0,|e|work.cancellation_cost(e));
            debug_assert!(work.reserved + work.held <= work.limit.get() as usize);
        }
    }
}

fn due_cost(effect: Effect, due: Tick, end: Tick) -> usize {
    if due > end { return 0; }
    match effect.payload {
        Payload::Periodic { interval, remaining, .. } => {
            ((end.0 - due.0) / u64::from(interval.get()) + 1).min(u64::from(remaining)) as usize
        }
        Payload::Buff(_) | Payload::Control { .. } => 1,
    }
}

impl World {
    /// Enable admission only at an empty millisecond queue boundary. Runtime
    /// owners must also reserve output already emitted in their current frame,
    /// future on-hit effects and other output domains before enabling this;
    /// a late failure must not discard an accepted hit.
    pub fn configure_effect_work_limit(
        &mut self,
        window_ms: NonZeroU32,
        limit: NonZeroU32,
    ) -> Result<(), EffectError> {
        self.configure_effect_work(window_ms,limit,false)
    }

    /// Include source-wide hostile-control/session cancellation in both the
    /// lifetime and current-interval budget. Ordinary periodic effects retain
    /// their existing envelope. Configuration is atomic at an empty boundary.
    pub fn configure_effect_work_limit_with_status_cancellation(&mut self,window_ms:NonZeroU32,limit:NonZeroU32)->Result<(),EffectError>{
        self.configure_effect_work(window_ms,limit,true)
    }

    fn configure_effect_work(&mut self,window_ms:NonZeroU32,limit:NonZeroU32,status_cancellation:bool)->Result<(),EffectError>{
        self.effect_time(Some(0))?;
        if limit.get() as usize > MAX_EFFECT_WORK || !self.effects.queue.is_empty()
            || self.effects.work.as_ref().is_some_and(|work| !work.leases.is_empty()) {
            return Err(EffectError::InvalidWorkLimit);
        }
        if self.effects.work.as_ref().is_some_and(|work| work.state.interval.is_some()) {
            return Err(EffectError::InvalidWorkLimit);
        }
        let state = EffectWorkReservation { window_ms, limit, reserved: 0, held: 0, interval: None,status_cancellation,cancellation_reserved:0 };
        if let Some(work) = &mut self.effects.work {
            // Preserve queue generations across empty-world reconfiguration.
            work.state = state;
        } else {
            self.effects.work = Some(EffectWorkBudget {
                state, leases: TickQueue::new(MAX_EFFECT_WORK).expect("bounded effect leases"),
                slot_claims: BTreeMap::new(), slot_owners: BTreeMap::new(), slot_claim_count: 0,
            });
        }
        Ok(())
    }

    pub fn effect_work_reservation(&self) -> Option<EffectWorkReservation> {
        self.effects.work.as_ref().map(|work| work.state)
    }

    /// Begin one output interval after the previous interval has been drained.
    /// Reopening/resetting it cannot erase work already emitted. The owner must
    /// capture existing output before advancing this boundary.
    pub fn begin_effect_work_interval(&mut self, start_ms: u64) -> Result<(), EffectError> {
        let state = self.effect_work_reservation().ok_or(EffectError::InvalidWorkLimit)?;
        let end_ms = start_ms.checked_add(u64::from(state.window_ms.get())).ok_or(EffectError::TimeOverflow)?;
        if let Some(old) = state.interval {
            if start_ms < old.end_ms { return Err(EffectError::Timebase); }
            if self.effects.queue.peek().is_some_and(|task| task.due.0 <= old.end_ms) {
                return Err(EffectError::WorkCapacity);
            }
        }
        if self.effects.queue.peek().is_some_and(|task| task.due.0 < start_ms) { return Err(EffectError::Timebase); }
        self.effects.work.as_mut().unwrap().state.interval = Some(EffectWorkInterval { start_ms, end_ms, emitted: 0 });
        Ok(())
    }

    /// Reserve future effect output before charging an action, including room
    /// against output already emitted in the current interval. This unscoped
    /// form does not reserve target slots, queries or other event types.
    pub fn reserve_effect_work(&mut self, amount: NonZeroU32) -> Result<EffectWorkLease, EffectError> {
        self.check_effect_work_capacity(amount)?;
        let amount=amount.get()as usize;
        let work = self.effects.work.as_mut().unwrap();
        let id = work.leases.schedule(Tick(u64::MAX), amount).map_err(EffectError::Queue)?;
        work.state.held += amount;
        Ok(EffectWorkLease(id))
    }

    /// Read-only quote, not a reservation. A caller must keep exclusive world
    /// ownership through the immediate operation or acquire a retained lease.
    pub fn check_effect_work_capacity(&self, amount: NonZeroU32) -> Result<(), EffectError> {
        let state = self.effect_work_reservation().ok_or(EffectError::InvalidWorkLimit)?;
        let amount = amount.get() as usize;
        if amount > state.limit.get() as usize - state.reserved - state.held {
            return Err(EffectError::WorkCapacity);
        }
        if let Some(interval) = state.interval {
            if interval.emitted + self.effects.due_work(Tick(interval.end_ms)) + state.held + amount > state.limit.get() as usize {
                return Err(EffectError::WorkCapacity);
            }
        }
        Ok(())
    }

    pub fn remaining_effect_work(&self, lease: EffectWorkLease) -> Result<usize, EffectError> {
        self.effects.work.as_ref().and_then(|work| work.leases.get(lease.0))
            .map(|task| task.value).ok_or(EffectError::InvalidReservation)
    }

    /// Cancelled casts and misses return their untransferred remainder once.
    pub fn release_effect_work(&mut self, lease: EffectWorkLease) -> Result<usize, EffectError> {
        let work = self.effects.work.as_mut().ok_or(EffectError::InvalidReservation)?;
        let amount = work.leases.cancel(lease.0).ok_or(EffectError::InvalidReservation)?.value;
        work.state.held -= amount;
        work.release_slot_claims(lease.0);
        Ok(amount)
    }

    /// Worst target-wide status refresh, including retention of a stronger
    /// existing status's shorter interval. All hit-status intervals are >=250ms.
    pub fn hit_status_work_requirement(&self) -> Result<NonZeroU32, EffectError> {
        let state = self.effect_work_reservation().ok_or(EffectError::InvalidWorkLimit)?;
        let cost = (u64::from(state.window_ms.get()) / 250 + 1).min(u64::from(u16::MAX))+u64::from(state.status_cancellation);
        Ok(NonZeroU32::new(cost as u32).expect("positive status envelope"))
    }

    fn transfer_effect_work<T>(
        &mut self,
        lease: EffectWorkLease,
        amount: usize,
        apply: impl FnOnce(&mut Self) -> Result<T, EffectError>,
    ) -> Result<T, EffectError> {
        let remaining = self.remaining_effect_work(lease)?;
        if amount > remaining { return Err(EffectError::WorkCapacity); }
        self.effects.work.as_mut().unwrap().state.held -= amount;
        let result = apply(self);
        let work = self.effects.work.as_mut().expect("effect application keeps budget");
        if result.is_err() {
            work.state.held += amount;
        } else if remaining == amount {
            work.leases.cancel(lease.0).expect("exclusive reservation transfer");
            work.release_slot_claims(lease.0);
        } else {
            work.leases.replace_value(lease.0, remaining - amount).expect("exclusive reservation transfer");
        }
        result
    }

    pub fn apply_reserved_hit_status_milliseconds(
        &mut self, lease: EffectWorkLease, source: EntityId, target: EntityId,
        status: HitStatus, now_ms: u64,
    ) -> Result<EffectApplication, EffectError> {
        self.apply_reserved_hit_status_milliseconds_with_bps(lease, source, target, status, now_ms, None)
    }

    pub fn apply_reserved_hit_status_milliseconds_with_bps(
        &mut self, lease: EffectWorkLease, source: EntityId, target: EntityId,
        status: HitStatus, now_ms: u64, override_bps: Option<u16>,
    ) -> Result<EffectApplication, EffectError> {
        self.check_reserved_effect_target(lease, EffectSlotClaim { target, slot: EffectTargetSlot::Status(status.key) })?;
        let amount = self.hit_status_work_requirement()?.get() as usize;
        self.transfer_effect_work(lease, amount, |world| {
            world.apply_hit_status_milliseconds_with_bps(source, target, status, now_ms, override_bps)
        })
    }

    pub fn apply_reserved_control_milliseconds(
        &mut self, lease: EffectWorkLease, source: EntityId, target: EntityId,
        spec: ControlSpec, now_ms: u64,
    ) -> Result<EffectApplication, EffectError> {
        self.apply_reserved_control_milliseconds_with_bps(lease, source, target, spec, now_ms, None)
    }

    pub fn apply_reserved_control_milliseconds_with_bps(
        &mut self, lease: EffectWorkLease, source: EntityId, target: EntityId,
        spec: ControlSpec, now_ms: u64, override_bps: Option<u16>,
    ) -> Result<EffectApplication, EffectError> {
        let slot = if spec.kind == ControlKind::Slow { EffectTargetSlot::Slow } else { EffectTargetSlot::HardControl };
        self.check_reserved_effect_target(lease, EffectSlotClaim { target, slot })?;
        self.transfer_effect_work(lease, 1, |world| {
            world.apply_control_milliseconds_with_bps(source, target, spec, now_ms, override_bps)
        })
    }

    /// Retained payload capacity, excluding B-tree node/allocator metadata,
    /// process RSS and the actual target effects.
    pub fn effect_work_lease_capacity_bytes(&self) -> usize {
        self.effects.work.as_ref().map_or(0, |work| {
            work.leases.capacity_bytes()
                + work.slot_claims.values().map(|claims| claims.keys.len() * std::mem::size_of::<SlotKey>()).sum::<usize>()
                + work.slot_claims.len() * std::mem::size_of::<((u32, u32), LeaseSlotClaims)>()
                + work.slot_owners.len() * std::mem::size_of::<(SlotKey, usize)>()
        })
    }
}
