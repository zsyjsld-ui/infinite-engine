//! Target-slot promises held by future on-hit work. Actual and promised keys
//! share the per-entity bound; duplicate promises share one physical slot.
use super::*;
use super::admission::EffectWorkBudget;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EffectTargetSlot { Status(u16), Slow, HardControl }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectSlotClaim { pub target: EntityId, pub slot: EffectTargetSlot }

pub(super) type SlotKey = (u32, u32, EffectTargetSlot);
pub(super) struct LeaseSlotClaims {
    pub keys: Box<[SlotKey]>,
    pub limit: usize,
}

fn key(claim: EffectSlotClaim) -> SlotKey {
    (claim.target.index, claim.target.generation, claim.slot)
}
fn effect_slot(effect: Effect) -> Option<EffectTargetSlot> {
    match effect.payload {
        Payload::Control { kind: ControlKind::Slow, .. } => Some(EffectTargetSlot::Slow),
        Payload::Control { .. } => Some(EffectTargetSlot::HardControl),
        Payload::Periodic { .. } if effect.target_status => Some(EffectTargetSlot::Status(effect.key)),
        _ => None,
    }
}

impl EffectWorkBudget {
    pub(super) fn release_slot_claims(&mut self, id: TickTaskId) {
        if let Some(claims) = self.slot_claims.remove(&(id.index, id.generation)) {
            self.slot_claim_count -= claims.keys.len();
            for key in claims.keys.iter() {
                let count = self.slot_owners.get_mut(key).expect("owned slot promise");
                *count -= 1;
                if *count == 0 { self.slot_owners.remove(key); }
            }
        }
    }
}

impl EffectColumns {
    fn has_slot(&self, row: usize, slot: EffectTargetSlot) -> bool {
        self.targets[row].iter().any(|id| {
            self.queue.get(*id).is_some_and(|task| effect_slot(task.value) == Some(slot))
        })
    }

    fn absent_promised_slots(&self, row: usize, target: EntityId) -> usize {
        let Some(work) = &self.work else { return 0; };
        work.slot_owners.range(
            (target.index, target.generation, EffectTargetSlot::Status(0))
                ..=(target.index, target.generation, EffectTargetSlot::HardControl)
        ).filter(|((_, _, slot), _)| !self.has_slot(row, *slot)).count()
    }

    pub(super) fn check_new_slot(&self, row: usize, effect: Effect) -> Result<(), EffectError> {
        let used = self.targets[row].len() + self.absent_promised_slots(row, effect.target);
        let promised = effect_slot(effect).is_some_and(|slot| self.work.as_ref().is_some_and(|work| {
            work.slot_owners.contains_key(&(effect.target.index, effect.target.generation, slot))
        }));
        if used + usize::from(!promised) > MAX_EFFECTS_PER_ENTITY { return Err(EffectError::PerEntityLimit); }
        Ok(())
    }
}

impl World {
    /// Read-only quote for a synchronous birth of distinct, empty entities.
    /// The caller must not mutate leases or add effects between this quote and
    /// extending those same leases with the newly created generation IDs.
    pub fn check_effect_work_new_targets(&self,count:usize,templates:&[(EffectWorkLease,&[EffectTargetSlot])])->Result<(),EffectError>{
        if count>MAX_ACTIVE_EFFECTS||templates.len()>MAX_EFFECT_WORK{return Err(EffectError::WorkCapacity);}
        let work=self.effects.work.as_ref().ok_or(EffectError::InvalidWorkLimit)?;
        let mut planned=std::collections::BTreeMap::<(u32,u32),std::collections::BTreeSet<EffectTargetSlot>>::new();
        let mut inputs=0usize;
        for &(lease,slots) in templates{
            inputs=inputs.checked_add(slots.len()).ok_or(EffectError::WorkCapacity)?;
            if inputs>MAX_ACTIVE_EFFECTS{return Err(EffectError::WorkCapacity);}
            self.remaining_effect_work(lease)?;planned.entry(lease.key()).or_default().extend(slots.iter().copied());
        }
        let mut total=0usize;let mut union=std::collections::BTreeSet::new();
        for (lease,slots) in planned{
            let original=work.slot_claims.get(&lease).ok_or(EffectError::InvalidReservation)?;
            let extra=count.checked_mul(slots.len()).ok_or(EffectError::WorkCapacity)?;
            if extra>original.limit-original.keys.len(){return Err(EffectError::WorkCapacity);}
            total=total.checked_add(extra).ok_or(EffectError::WorkCapacity)?;union.extend(slots);
        }
        if total>MAX_ACTIVE_EFFECTS-work.slot_claim_count{return Err(EffectError::WorkCapacity);}
        if count>0&&union.len()>MAX_EFFECTS_PER_ENTITY{return Err(EffectError::PerEntityLimit);}
        Ok(())
    }
    fn normalize_effect_claims(&self, claims: &[EffectSlotClaim]) -> Result<Vec<SlotKey>, EffectError> {
        // Temporary input and retained directories are both explicitly bounded.
        if claims.len() > MAX_ACTIVE_EFFECTS { return Err(EffectError::WorkCapacity); }
        let mut keys: Vec<_> = claims.iter().copied().map(key).collect();
        keys.sort_unstable();
        keys.dedup();
        for &(index, generation, _) in &keys {
            self.dense_index(EntityId { index, generation }).map_err(|_| EffectError::InvalidEntity)?;
        }
        Ok(keys)
    }

    fn check_additional_effect_claims(&self, keys: &[SlotKey]) -> Result<(), EffectError> {
        let work = self.effects.work.as_ref().ok_or(EffectError::InvalidWorkLimit)?;
        if work.slot_claim_count + keys.len() > MAX_ACTIVE_EFFECTS { return Err(EffectError::WorkCapacity); }
        let mut cursor = 0;
        while cursor < keys.len() {
            let (index, generation, _) = keys[cursor];
            let target = EntityId { index, generation };
            let row = self.dense_index(target).map_err(|_| EffectError::InvalidEntity)?;
            let mut extra = 0;
            while cursor < keys.len() && keys[cursor].0 == index && keys[cursor].1 == generation {
                let candidate = keys[cursor];
                if !work.slot_owners.contains_key(&candidate) && !self.effects.has_slot(row, candidate.2) { extra += 1; }
                cursor += 1;
            }
            if self.effects.targets[row].len() + self.effects.absent_promised_slots(row, target) + extra > MAX_EFFECTS_PER_ENTITY {
                return Err(EffectError::PerEntityLimit);
            }
        }
        Ok(())
    }

    /// Reserve a complete potential target set before accepting a cast. Future
    /// target additions must extend the same promise before becoming eligible.
    /// Work and candidate-slot counts are separate: a first-hit projectile may
    /// hit only one of many candidates. Both limits are explicit and bounded.
    pub fn reserve_effect_work_for_targets(
        &mut self, amount: NonZeroU32, maximum_claims: NonZeroU32, claims: &[EffectSlotClaim],
    ) -> Result<EffectWorkLease, EffectError> {
        let keys = self.normalize_effect_claims(claims)?;
        let limit = maximum_claims.get() as usize;
        if limit > MAX_ACTIVE_EFFECTS || keys.len() > limit { return Err(EffectError::WorkCapacity); }
        self.check_additional_effect_claims(&keys)?;
        let lease = self.reserve_effect_work(amount)?;
        let work = self.effects.work.as_mut().unwrap();
        work.slot_claim_count += keys.len();
        for &key in &keys { *work.slot_owners.entry(key).or_insert(0) += 1; }
        work.slot_claims.insert(lease.key(), LeaseSlotClaims { keys: keys.into_boxed_slice(), limit });
        Ok(lease)
    }

    /// Atomic extension within the original target-slot quote.
    pub fn extend_effect_work_targets(&mut self, lease: EffectWorkLease, claims: &[EffectSlotClaim]) -> Result<(), EffectError> {
        self.extend_effect_work_targets_batch(&[(lease, claims)])
    }

    /// Reserve every affected cast's target slots before publishing a new
    /// eligible entity. Failure changes no lease or promise directory. Runtime
    /// must separately check target capacity and other work/output dimensions.
    pub fn extend_effect_work_targets_batch(
        &mut self, extensions: &[(EffectWorkLease, &[EffectSlotClaim])],
    ) -> Result<(), EffectError> {
        if extensions.len() > MAX_EFFECT_WORK { return Err(EffectError::WorkCapacity); }
        let mut inputs = 0usize;
        let mut planned = std::collections::BTreeMap::<(u32,u32), Vec<SlotKey>>::new();
        for &(lease, claims) in extensions {
            inputs = inputs.checked_add(claims.len()).ok_or(EffectError::WorkCapacity)?;
            if inputs > MAX_ACTIVE_EFFECTS { return Err(EffectError::WorkCapacity); }
            self.remaining_effect_work(lease)?;
            let normalized = self.normalize_effect_claims(claims)?;
            planned.entry(lease.key()).or_default().extend(normalized);
        }
        let work = self.effects.work.as_ref().ok_or(EffectError::InvalidWorkLimit)?;
        let mut total = 0;
        let mut union = Vec::new();
        for (lease, extra) in &mut planned {
            extra.sort_unstable();
            extra.dedup();
            let original = work.slot_claims.get(lease).ok_or(EffectError::InvalidReservation)?;
            extra.retain(|key| original.keys.binary_search(key).is_err());
            if original.keys.len() + extra.len() > original.limit { return Err(EffectError::WorkCapacity); }
            total += extra.len();
            union.extend_from_slice(extra);
        }
        if work.slot_claim_count + total > MAX_ACTIVE_EFFECTS { return Err(EffectError::WorkCapacity); }
        union.sort_unstable();
        union.dedup();
        self.check_additional_effect_claims(&union)?;
        let work = self.effects.work.as_mut().unwrap();
        for (lease, extra) in planned {
            if extra.is_empty() { continue; }
            let record = work.slot_claims.get_mut(&lease).unwrap();
            let mut merged = Vec::with_capacity(record.keys.len() + extra.len());
            merged.extend_from_slice(&record.keys);
            merged.extend_from_slice(&extra);
            merged.sort_unstable();
            record.keys = merged.into_boxed_slice();
            for key in extra { *work.slot_owners.entry(key).or_insert(0) += 1; }
        }
        work.slot_claim_count += total;
        Ok(())
    }

    pub(super) fn check_reserved_effect_target(&self, lease: EffectWorkLease, claim: EffectSlotClaim) -> Result<(), EffectError> {
        self.remaining_effect_work(lease)?;
        if let Some(claims) = self.effects.work.as_ref().unwrap().slot_claims.get(&lease.key()) {
            if claims.keys.binary_search(&key(claim)).is_err() { return Err(EffectError::InvalidReservation); }
        }
        Ok(())
    }

    /// (Total lease references, distinct generation-aware target-slot keys).
    pub fn effect_slot_reservation_counts(&self) -> (usize, usize) {
        self.effects.work.as_ref().map_or((0, 0), |work| (work.slot_claim_count, work.slot_owners.len()))
    }
}
