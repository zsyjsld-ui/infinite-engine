//! Integer absorption and resource-backed shields on the shared damage path.
use std::num::{NonZeroU16, NonZeroU32};
use crate::{EntityId, HealthError, HealthOutcome, ResourceCommand,
    ResourceError, ResourceOutcome, Tick, TickQueue, TickQueueError, TickTaskId, World};

pub const MAX_ACTIVE_SHIELDS: usize = 65_536;
pub const MAX_SHIELD_WORK: usize = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ShieldBreakFloor {
    #[default] Disabled,
    Any,
    /// Only a depleted mana shield can save the owner. That hit settles the
    /// remaining spendable mana down to the reserve, including exact exhaustion.
    ManaOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShieldProfile {
    Absorb { capacity: NonZeroU32 },
    /// Resource cost per damage = numerator / denominator. Credit survives
    /// between hits, so many small integer hits cost the same as one large hit.
    Mana { numerator: NonZeroU16, denominator: NonZeroU16, minimum_resource: NonZeroU32 },
    /// The resource funds at most half of each incoming hit, rounded down.
    SplitMana { numerator: NonZeroU16, denominator: NonZeroU16, minimum_resource: NonZeroU32 },
}
impl ShieldProfile {
    pub fn accepts_resource(self, current: u32) -> bool {
        match self {
            Self::Absorb { .. } => true,
            Self::Mana { minimum_resource, .. } => current >= minimum_resource.get(),
            Self::SplitMana { minimum_resource, .. } => current > minimum_resource.get(),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShieldSpec {
    pub source: EntityId, pub target: EntityId,
    pub duration: Option<NonZeroU16>, pub profile: ShieldProfile,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShieldState {
    pub source: EntityId, pub profile: ShieldProfile,
    /// Capacity of the effective fixed shield when granted, before absorption.
    pub initial_capacity: Option<NonZeroU32>,
    pub expires_at: Option<Tick>, pub prepaid_units: u16,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShieldError {
    InvalidEntity, Health(HealthError), Resource(ResourceError), AlreadyShielded,
    InsufficientResource, CapacityExhausted, TimeOverflow, InvalidWorkLimit,
    Queue(TickQueueError), Timebase,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShieldExpired { pub target: EntityId, pub state: ShieldState, pub scheduled_at: Tick }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShieldReport { pub expired: usize, pub overdue: Option<Tick> }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DamageOutcome {
    pub health: HealthOutcome, pub absorbed: u32, pub resource: Option<ResourceOutcome>,
    pub shield_before: Option<ShieldState>, pub shield_after: Option<ShieldState>,
}
#[derive(Clone, Copy)]
struct Record { state: ShieldState, task: Option<TickTaskId> }
pub(crate) struct ShieldColumns {
    states: Vec<Option<Record>>, deadlines: TickQueue<EntityId>, active: usize, milliseconds: Option<u64>,
    break_survival_floor: Vec<ShieldBreakFloor>,
}
impl Default for ShieldColumns {
    fn default() -> Self {
        Self {
            states: Vec::new(),
            deadlines: TickQueue::new(MAX_ACTIVE_SHIELDS).unwrap(),
            active: 0,
            milliseconds: None,
            break_survival_floor: Vec::new(),
        }
    }
}
impl ShieldColumns {
    pub(crate) fn next_due(&self)->Option<Tick>{self.deadlines.peek().map(|t|t.due)}
    pub(crate) fn simulation_due(&self,tick_ms:u64)->Option<Tick>{self.next_due().map(|due|if self.milliseconds.is_some(){Tick(due.0/tick_ms)}else{due})}
    pub(crate) fn spawn(&mut self) {
        self.states.push(None);
        if !self.break_survival_floor.is_empty() {
            self.break_survival_floor.push(ShieldBreakFloor::Disabled);
        }
    }
    pub(crate) fn row_capacity_bytes(&self) -> usize {
        self.states.capacity() * std::mem::size_of::<Option<Record>>()
            + self.deadlines.capacity_bytes()
            + self.break_survival_floor.capacity() * std::mem::size_of::<ShieldBreakFloor>()
    }
    pub(crate) fn despawn(&mut self, row: usize) {
        self.remove(row);
        self.states.swap_remove(row);
        if !self.break_survival_floor.is_empty() {
            self.break_survival_floor.swap_remove(row);
        }
    }
    fn remove(&mut self, row: usize) -> Option<ShieldState> {
        let record = self.states.get_mut(row)?.take()?;
        if let Some(id) = record.task { self.deadlines.cancel(id); }
        self.active -= 1; Some(record.state)
    }
    /// Latch resource invalidation immediately, before a later restore can
    /// reactivate a shield that already fell below its threshold.
    pub(crate) fn resource_changed(&mut self, row: usize, current: u32) {
        if self.states[row].is_some_and(|r| !r.state.profile.accepts_resource(current) || matches!(r.state.profile,
            ShieldProfile::Mana { minimum_resource, .. } if current < minimum_resource.get()
                || (current == minimum_resource.get() && r.state.prepaid_units == 0
                    && self.break_survival_floor.get(row) == Some(&ShieldBreakFloor::ManaOnly)))) {
            self.remove(row);
        }
    }
    pub(crate) fn died(&mut self, row: usize) { self.remove(row); }
}
impl World {
    /// Opt an empty shield owner into the runtime's monotonic millisecond clock.
    pub fn use_millisecond_shields(&mut self, now:u64)->Result<(),ShieldError>{
        if self.shields.milliseconds.is_none()&&self.shields.active!=0{return Err(ShieldError::Timebase);}
        if self.shields.milliseconds.is_some_and(|old|now<old){return Err(ShieldError::Timebase);}
        self.shields.milliseconds=Some(now);Ok(())
    }
    pub fn advance_shield_milliseconds(&mut self,now:u64)->Result<(),ShieldError>{
        let old=self.shields.milliseconds.ok_or(ShieldError::Timebase)?;if now<old{return Err(ShieldError::Timebase);}self.shields.milliseconds=Some(now);Ok(())
    }
    fn shield_now(&self)->Tick{self.shields.milliseconds.map_or(self.tick(),Tick)}
    pub fn check_shield_milliseconds(&self,spec:ShieldSpec,duration:Option<NonZeroU32>)->Result<(),ShieldError>{
        if self.shields.milliseconds.is_none(){return Err(ShieldError::Timebase);}self.check_shield_at_mode(spec,duration.map(NonZeroU32::get),false)?;Ok(())
    }
    pub fn check_shield_refresh_milliseconds(&self,spec:ShieldSpec,duration:Option<NonZeroU32>)->Result<(),ShieldError>{
        if self.shields.milliseconds.is_none(){return Err(ShieldError::Timebase);}self.check_shield_at_mode(spec,duration.map(NonZeroU32::get),true)?;Ok(())
    }
    pub fn grant_shield_milliseconds(&mut self,spec:ShieldSpec,duration:Option<NonZeroU32>)->Result<ShieldState,ShieldError>{
        self.check_shield_milliseconds(spec,duration)?;self.grant_shield_at_mode(spec,duration.map(NonZeroU32::get),false)
    }
    pub fn grant_or_refresh_shield_milliseconds(&mut self,spec:ShieldSpec,duration:Option<NonZeroU32>)->Result<ShieldState,ShieldError>{
        self.check_shield_refresh_milliseconds(spec,duration)?;self.grant_shield_at_mode(spec,duration.map(NonZeroU32::get),true)
    }
    pub fn resolve_shields_milliseconds(&mut self,limit:usize,output:&mut Vec<ShieldExpired>)->Result<ShieldReport,ShieldError>{
        if self.shields.milliseconds.is_none(){return Err(ShieldError::Timebase);}self.resolve_shields_at(limit,output)
    }
    /// Configure optional `1 HP` survival protection on the exact hit that breaks a live shield.
    pub fn set_shield_break_survival_floor(&mut self, entity: EntityId, survive_at_one_hp: bool) -> Result<(), ShieldError> {
        self.set_shield_break_floor_mode(entity, if survive_at_one_hp { ShieldBreakFloor::Any } else { ShieldBreakFloor::Disabled })
    }
    pub fn set_shield_break_floor_mode(&mut self, entity: EntityId, mode: ShieldBreakFloor) -> Result<(), ShieldError> {
        let row = self.dense_index(entity).map_err(|_| ShieldError::InvalidEntity)?;
        if mode != ShieldBreakFloor::Disabled && self.shields.break_survival_floor.is_empty() {
            self.shields.break_survival_floor.resize(self.shields.states.len(), ShieldBreakFloor::Disabled);
        }
        if let Some(slot) = self.shields.break_survival_floor.get_mut(row) {
            *slot = mode;
        }
        Ok(())
    }
    pub fn shield_break_survival_floor(&self, entity: EntityId) -> Result<bool, ShieldError> {
        Ok(self.shield_break_floor_mode(entity)? != ShieldBreakFloor::Disabled)
    }
    pub fn shield_break_floor_mode(&self, entity: EntityId) -> Result<ShieldBreakFloor, ShieldError> {
        let row = self.dense_index(entity).map_err(|_| ShieldError::InvalidEntity)?;
        Ok(self.shields.break_survival_floor.get(row).copied().unwrap_or_default())
    }
    fn live_shield(&self, row: usize) -> Option<ShieldState> {
        let state = self.shields.states.get(row).and_then(|v| *v)?.state;
        // Grant validates health/resource; every mutating path latches their
        // invalidation immediately. Reads need only test the logical deadline.
        if state.expires_at.is_some_and(|at| at <= self.shield_now()) { return None; }
        Some(state)
    }
    pub fn shield(&self, entity: EntityId) -> Result<Option<ShieldState>, ShieldError> {
        let row = self.dense_index(entity).map_err(|_| ShieldError::InvalidEntity)?;
        Ok(self.live_shield(row))
    }
    /// Eligibility (profession/map/PvP) and converting overheal to capacity are
    /// application rules. An effective existing shield is not silently refreshed.
    pub fn grant_shield(&mut self, spec: ShieldSpec) -> Result<ShieldState, ShieldError> {
        if self.shields.milliseconds.is_some(){return Err(ShieldError::Timebase);}self.grant_shield_at_mode(spec,spec.duration.map(|d|u32::from(d.get())),false)
    }
    pub fn grant_or_refresh_shield(&mut self, spec: ShieldSpec) -> Result<ShieldState, ShieldError> {
        if self.shields.milliseconds.is_some(){return Err(ShieldError::Timebase);}self.grant_shield_at_mode(spec,spec.duration.map(|d|u32::from(d.get())),true)
    }
    fn check_shield_at_mode(&self,spec:ShieldSpec,duration:Option<u32>,allow_refresh:bool)->Result<Option<Tick>,ShieldError>{
        self.dense_index(spec.source).map_err(|_| ShieldError::InvalidEntity)?;
        let row = self.dense_index(spec.target).map_err(|_| ShieldError::InvalidEntity)?;
        if self.health.read(row).map_err(ShieldError::Health)?.is_depleted() { return Err(ShieldError::Health(HealthError::Depleted)); }
        if !matches!(spec.profile, ShieldProfile::Absorb { .. }) {
            if !spec.profile.accepts_resource(self.resource.read(row).map_err(ShieldError::Resource)?.current) { return Err(ShieldError::InsufficientResource); }
        }
        if !allow_refresh && self.live_shield(row).is_some() { return Err(ShieldError::AlreadyShielded); }
        let expires_at = duration.map(|d| self.shield_now().0.checked_add(u64::from(d)).map(Tick).ok_or(ShieldError::TimeOverflow)).transpose()?;
        let old = self.shields.states[row];
        if old.is_none() && self.shields.active == MAX_ACTIVE_SHIELDS { return Err(ShieldError::CapacityExhausted); }
        let old_task = old.and_then(|r| r.task);
        if expires_at.is_some() && old_task.is_none() { self.shields.deadlines.check_schedule().map_err(ShieldError::Queue)?; }
        Ok(expires_at)
    }
    fn grant_shield_at_mode(&mut self,spec:ShieldSpec,duration:Option<u32>,allow_refresh:bool)->Result<ShieldState,ShieldError>{
        let candidate_expires=self.check_shield_at_mode(spec,duration,allow_refresh)?;
        let row=self.dense_index(spec.target).unwrap();
        let live=self.live_shield(row);
        let (profile,expires_at,prepaid_units)=if allow_refresh{
            if let Some(existing)=live{
                let merged_expires=match(existing.expires_at,candidate_expires){
                    (None,_)|(_,None)=>None,
                    (Some(a),Some(b))=>Some(a.max(b)),
                };
                match(existing.profile,spec.profile){
                    (ShieldProfile::Absorb{capacity:old_cap},ShieldProfile::Absorb{capacity:new_cap})=>
                        (ShieldProfile::Absorb{capacity:old_cap.max(new_cap)},merged_expires,0),
                    (ShieldProfile::Mana{numerator:on,denominator:od,..},ShieldProfile::Mana{numerator:nn,denominator:nd,..}) |
                    (ShieldProfile::SplitMana{numerator:on,denominator:od,..},ShieldProfile::SplitMana{numerator:nn,denominator:nd,..})
                        if on==nn&&od==nd => (spec.profile,merged_expires,existing.prepaid_units),
                    (_,new_profile)=>(new_profile,candidate_expires,0),
                }
            }else{(spec.profile,candidate_expires,0)}
        }else{(spec.profile,candidate_expires,0)};
        let old=self.shields.states[row];let old_task=old.and_then(|r|r.task);
        let task = match (expires_at, old_task) {
            (Some(due), Some(id)) => { self.shields.deadlines.reschedule(id, due).unwrap(); Some(id) },
            (Some(due), None) => Some(self.shields.deadlines.schedule(due, spec.target).expect("preflighted shield deadline")),
            (None, Some(id)) => { self.shields.deadlines.cancel(id); None },
            (None, None) => None,
        };
        let initial_capacity = match spec.profile {
            ShieldProfile::Absorb { capacity } => match live {
                Some(existing) if matches!(existing.profile, ShieldProfile::Absorb { capacity: remaining } if remaining >= capacity)
                    => existing.initial_capacity,
                _ => Some(capacity),
            },
            _ => None,
        };
        let state = ShieldState { source: spec.source, profile, initial_capacity, expires_at, prepaid_units };
        self.shields.states[row] = Some(Record { state, task });
        if old.is_none() { self.shields.active += 1; } Ok(state)
    }
    pub fn clear_shield(&mut self, entity: EntityId) -> Result<Option<ShieldState>, ShieldError> {
        let row = self.dense_index(entity).map_err(|_| ShieldError::InvalidEntity)?; Ok(self.shields.remove(row))
    }
    /// Expired shields never absorb even if this notification phase is delayed.
    pub fn resolve_shields(&mut self, limit: usize, output: &mut Vec<ShieldExpired>) -> Result<ShieldReport, ShieldError> {
        if self.shields.milliseconds.is_some(){return Err(ShieldError::Timebase);}self.resolve_shields_at(limit,output)
    }
    fn resolve_shields_at(&mut self, limit:usize,output:&mut Vec<ShieldExpired>)->Result<ShieldReport,ShieldError>{
        if limit > MAX_SHIELD_WORK { return Err(ShieldError::InvalidWorkLimit); }
        output.clear(); output.reserve(limit);
        while output.len() < limit {
            let Some(task) = self.shields.deadlines.pop_due(self.shield_now()) else { break; };
            let row = self.dense_index(task.value).expect("despawn removes shield deadline");
            let state = self.shields.remove(row).expect("deadline owns shield");
            output.push(ShieldExpired { target: task.value, state, scheduled_at: task.due });
        }
        Ok(ShieldReport { expired: output.len(), overdue: self.shields.deadlines.peek().map(|t| t.due).filter(|t| *t <= self.shield_now()) })
    }
    /// Final mitigated integer damage, BEFORE clamping to current health. All
    /// basic/area/periodic hits use this path. Raw HealthCommand stays an explicit
    /// already-settled health edit and therefore intentionally bypasses shields.
    pub fn apply_damage(&mut self, target: EntityId, amount: u32) -> Result<DamageOutcome, HealthError> {
        let row = self.dense_index(target).map_err(|_| HealthError::InvalidEntity)?;
        self.damage_at(row, amount)
    }
    pub(crate) fn damage_at(&mut self, row: usize, amount: u32) -> Result<DamageOutcome, HealthError> {
        let before = self.health.read(row)?;
        if before.is_depleted() { return Err(HealthError::Depleted); }
        let shield_before = self.shields.states[row].map(|r| r.state);
        let live_before = self.live_shield(row);
        let floor_mode = self.shields.break_survival_floor.get(row).copied().unwrap_or_default();
        let mut absorbed = 0; let mut resource = None;
        if let Some(mut state) = live_before {
            match state.profile {
                ShieldProfile::Absorb { capacity } => {
                    absorbed = amount.min(capacity.get());
                    if let Some(capacity) = NonZeroU32::new(capacity.get() - absorbed) {
                        state.profile = ShieldProfile::Absorb { capacity }; self.shields.states[row].as_mut().unwrap().state = state;
                    } else { self.shields.remove(row); }
                },
                ShieldProfile::Mana { numerator, denominator, minimum_resource } |
                ShieldProfile::SplitMana { numerator, denominator, minimum_resource } => {
                    let current = self.resource.read(row).expect("mana shield retains resource").current;
                    let spendable = current.saturating_sub(minimum_resource.get());
                    let n = u64::from(numerator.get()); let d = u64::from(denominator.get()); let credit = u64::from(state.prepaid_units);
                    let split = matches!(state.profile, ShieldProfile::SplitMana { .. });
                    let target = if split { amount / 2 } else { amount };
                    let available = u64::from(spendable)*d+credit;
                    let capacity = available/n;
                    absorbed = u64::from(target).min(capacity) as u32;
                    let units = u64::from(absorbed)*n;
                    let exhausted = if split { target > 0 && u64::from(target) >= capacity }
                        else { amount > 0 && u64::from(amount)*n >= available };
                    let settle_reserve = split || floor_mode == ShieldBreakFloor::ManaOnly;
                    let cost = if settle_reserve && exhausted {
                        spendable
                    } else { units.saturating_sub(credit).div_ceil(d) as u32 };
                    state.prepaid_units = (u64::from(cost)*d+credit-units) as u16;
                    self.shields.states[row].as_mut().unwrap().state = state;
                    if cost != 0 { resource = Some(self.resource_at(row, ResourceCommand::Spend(cost)).expect("bounded mana charge")); }
                    if absorbed < target || (settle_reserve && exhausted) { self.shields.remove(row); }
                },
            }
        } else { self.shields.remove(row); }
        let shield_broke = live_before.is_some() && self.shields.states[row].is_none();
        let survive_floor = live_before.is_some_and(|s| !matches!(s.profile, ShieldProfile::SplitMana { .. })
            && (floor_mode == ShieldBreakFloor::Any || (floor_mode == ShieldBreakFloor::ManaOnly && matches!(s.profile, ShieldProfile::Mana { .. }))));
        let mut hp_damage = amount - absorbed;
        if shield_broke && survive_floor && before.current >= 1 && hp_damage >= before.current {
            hp_damage = before.current - 1;
        }
        let health = self.health.damage_validated(row, before, hp_damage);
        if health.depleted() { self.shields.died(row); self.ai.died(row); self.lifecycle.died(row,self.tick()); self.population.release(row,self.tick()); }
        Ok(DamageOutcome { health, absorbed, resource, shield_before, shield_after: self.shields.states[row].map(|r| r.state) })
    }
    pub(crate) fn resource_at(&mut self, row: usize, command: ResourceCommand) -> Result<ResourceOutcome, ResourceError> {
        let outcome = self.resource.apply(row, command)?;
        self.shields.resource_changed(row, outcome.after.current); Ok(outcome)
    }
}
