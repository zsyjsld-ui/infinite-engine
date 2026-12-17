//! Committed integer flight groups on the shared millisecond combat clock.
//! Target positions are sampled at the authoritative 50ms boundary.
use std::{collections::{BTreeMap, VecDeque}, num::NonZeroU32};
use infinite_core::*;
use crate::{ControlToken, ImpactError, ImpactLog, MovementFrame, TimedImpact};
use crate::ability::DamageSnapshot;
mod homing;
pub(crate) use homing::AimSelection;
use homing::{Homing, HomingPhase};

pub const MAX_RUNTIME_PROJECTILES: usize = 256;
pub const MAX_VOLLEY_PELLETS: usize = 21;
const BLAST_PRESENTATION_MS: u64 = 300;
// Short first-hit flights can finish before an observer's next acknowledged
// snapshot. Retain only the bounded presentation proxy during that gap.
const SHORT_FLIGHT_PRESENTATION_MS: u64 = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectileMode {
    First, Pierce, Explosion { radius: NonZeroU32 },
    /// A point cast locks one eligible actor and steers toward that same lifetime.
    Homing,
    /// A targeted cast keeps its admitted actor. The finite travel budget is independent of the start range.
    EntityHoming { travel_range: NonZeroU32 },
    /// Each pellet damages at most this many targets in path order, then travels to its endpoint.
    PierceLimited { max_targets: std::num::NonZeroU8 },
    /// Sweeps a world-axis-aligned ellipse between ticks. The rule's radius is
    /// its horizontal half-width. Targets must lie between the full path ends.
    PierceEllipse { half_height: NonZeroU32 },
    /// A committed radial effect centered on the owner's position at its deadline.
    OwnerPulse { radius: NonZeroU32, delay_ms: std::num::NonZeroU16 },
}
impl ProjectileMode {
    fn blast_radius(self) -> Option<NonZeroU32> {
        match self { Self::Explosion{radius} | Self::OwnerPulse{radius,..} => Some(radius), _ => None }
    }
}
/// Trusted integer rotation basis; (1000, 577) is approximately +30 degrees.
/// The rotated direction is normalized back to the admitted travel distance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pellet { pub delay_ms: u16, pub cosine: i16, pub sine: i16 }
impl Pellet { pub const STRAIGHT: Self = Self { delay_ms: 0, cosine: 1000, sine: 0 }; }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProjectileVolley {
    pub count: u8,
    pub pellets: [Pellet; MAX_VOLLEY_PELLETS],
    pub max_hits_per_target: u8,
}
impl Default for ProjectileVolley {
    fn default() -> Self { Self { count: 1, pellets: [Pellet::STRAIGHT; MAX_VOLLEY_PELLETS], max_hits_per_target: 1 } }
}
impl ProjectileVolley {
    pub fn burst(count: u8, interval_ms: u16, max_hits_per_target: u8) -> Option<Self> {
        if count == 0 || usize::from(count) > MAX_VOLLEY_PELLETS { return None; }
        let mut volley = Self { count, max_hits_per_target, ..Self::default() };
        for i in 0..usize::from(count) { volley.pellets[i].delay_ms = interval_ms.checked_mul(i as u16)?; }
        volley.valid().then_some(volley)
    }
    fn valid(self) -> bool {
        self.count > 0 && usize::from(self.count) <= MAX_VOLLEY_PELLETS
            && self.max_hits_per_target > 0 && self.max_hits_per_target <= self.count
            && self.pellets[..usize::from(self.count)].iter().all(|p| p.delay_ms <= 10_000 && (p.cosine != 0 || p.sine != 0))
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProjectileRule {
    pub speed_per_second: NonZeroU32, pub radius: u32, pub target_mask: u32,
    pub mode: ProjectileMode, pub volley: ProjectileVolley,
    pub extend_to_range: bool,
    /// Clamp out-of-range point casts to the nearest point on their aim ray.
    pub clamp_point_to_range: bool,
    /// A linear sweep only hits targets whose centers project onto the distance traveled this tick.
    pub strict_ends: bool,
    /// Optional application sprite identifier in the projectile component key.
    pub presentation_id: u16,
    /// Retain the terminal component of first-hit or limited piercing flights that finish between snapshots.
    pub retain_short_flights: bool,
    /// On an actor hit the terminal record can still show the original visual path to the aim.
    pub present_to_aim_on_hit: bool,
    /// For point and direction casts, spend the resource only when the flight is created.
    pub pay_on_aimed_launch: bool,
    /// A charged fan selects a centered subset of its registered simultaneous directions.
    pub uncharged_fan_count: Option<std::num::NonZeroU8>,
}
impl ProjectileRule {
    pub fn single(speed_per_second: NonZeroU32, radius: u32, target_mask: u32) -> Self {
        Self { speed_per_second, radius, target_mask, mode: ProjectileMode::First, volley: ProjectileVolley::default(), extend_to_range: false, clamp_point_to_range: false, strict_ends: false, presentation_id: 0, retain_short_flights: false, present_to_aim_on_hit: false, pay_on_aimed_launch: false, uncharged_fan_count: None }
    }
    pub(crate) fn valid(self) -> bool {
        self.target_mask != 0 && self.radius <= 4096 && self.speed_per_second.get() <= 1_000_000
            && self.volley.valid() && self.uncharged_fan_count.is_none_or(|minimum| {
                let pellets=&self.volley.pellets[..usize::from(self.volley.count)];
                minimum.get()<=self.volley.count && pellets.iter().all(|p| p.delay_ms==0)
                    && pellets.windows(2).all(|p| {
                        (i32::from(p[0].cosine)+i32::from(p[1].cosine)).abs()>=2
                            || (i32::from(p[0].sine)+i32::from(p[1].sine)).abs()>=2
                    })
            }) && self.mode.blast_radius().is_none_or(|r| !self.extend_to_range && r.get() <= 4096)
            && match self.mode {
                ProjectileMode::Homing | ProjectileMode::EntityHoming { .. } => self.volley == ProjectileVolley::default()
                    && !self.extend_to_range && !self.clamp_point_to_range && self.uncharged_fan_count.is_none(),
                ProjectileMode::PierceEllipse { half_height } => self.radius > 0 && half_height.get() <= 4096,
                _ => true,
            }
            && (!matches!(self.mode,ProjectileMode::OwnerPulse{..}) || self.volley == ProjectileVolley::default())
    }
    pub(crate) fn for_charge(mut self, held_ms: u64, full_ms: u64) -> Self {
        let Some(minimum)=self.uncharged_fan_count.take() else { return self };
        let maximum=self.volley.count;
        let count=minimum.get()+(u64::from(maximum-minimum.get())*held_ms.min(full_ms)/full_ms) as u8;
        let original=self.volley.pellets;
        for (i,pellet) in self.volley.pellets[..usize::from(count)].iter_mut().enumerate() {
            let index=usize::from(maximum-count)+2*i;
            let left=original[index/2];
            *pellet=if index%2==0 { left } else {
                let right=original[index/2+1];
                let middle=|a:i16,b:i16| ((i32::from(a)+i32::from(b))/2) as i16;
                Pellet { delay_ms:0, cosine:middle(left.cosine,right.cosine), sine:middle(left.sine,right.sine) }
            };
        }
        self.volley.count=count;
        self.volley.max_hits_per_target=self.volley.max_hits_per_target.min(count);
        self
    }
    pub(crate) fn hit_budget(self, targets: usize) -> usize {
        match self.mode {
            ProjectileMode::First | ProjectileMode::Homing | ProjectileMode::EntityHoming { .. } => usize::from(self.volley.count),
            ProjectileMode::PierceLimited { max_targets } => (usize::from(self.volley.count) * usize::from(max_targets.get()))
                .min(usize::from(self.volley.max_hits_per_target) * targets),
            _ => usize::from(self.volley.max_hits_per_target) * targets,
        }
    }
}
struct Cast {
    application: Option<ApplicationCastSnapshot>,
    references: usize, damaging: usize, limit: u8, hits: Vec<(EntityId, u8)>,
    // Generation-aware lifetime admission, retained after effect work transfers.
    // Removing a target never returns its place to a still-damaging cast.
    target_capacity: usize, targets: Vec<(u32,u32)>,
    effect_lease:Option<EffectWorkLease>,status:Option<HitStatus>,control:Option<crate::HitControl>
}
struct Flight {
    homing: Option<Homing>,
    ended: bool, exploded: bool, cast: u64, proxy: EntityId, owner: EntityId,
    token: ControlToken, from: GridPosition, to: GridPosition, position: GridPosition,
    start: u64, end: u64, rule: ProjectileRule, require_sight: bool, ordinal: u8, skill:u16, flags:u8,
    damage: NonZeroU32, formula: Option<DamageSnapshot>, status:Option<HitStatus>,control:Option<crate::HitControl>, seen: Vec<EntityId>,
    effect_lease:Option<EffectWorkLease>,
}
pub(crate) struct Flights {
    // Completed projections own no collision, damage, cast, or gameplay capacity.
    finished: VecDeque<(u64, ControlToken, EntityId)>,
    items: Vec<Flight>, casts: BTreeMap<u64, Cast>, next_cast: u64,
    segment: Vec<CombatSegmentHit>,
    area: Vec<CombatQueryHit>, planned: Vec<(EntityId, NonZeroU32)>,
    pub outcomes: Vec<(TimedImpact,Option<HitStatus>,Option<crate::HitControl>,Option<EffectWorkLease>)>,
}
impl Flights {
    pub fn new() -> Self {
        Self { items: Vec::new(), casts: BTreeMap::new(), next_cast: 1, finished: VecDeque::new(),
            segment: Vec::new(), area: Vec::new(), planned: Vec::new(), outcomes: Vec::new() }
    }
    pub fn len(&self) -> usize { self.items.len() }
    pub fn has_damaging_flight(&self,owner:EntityId,skill:u16)->bool {
        self.items.iter().any(|p|p.owner==owner && p.skill==skill && !p.exploded && !p.ended)
    }
    pub fn has_finished(&self) -> bool { !self.finished.is_empty() }
    fn retire_oldest(&mut self, world: &mut World) {
        if let Some((_, _, proxy)) = self.finished.pop_front() {
            world.despawn_spatial_component(proxy).expect("owned terminal projection");
        }
    }
    pub fn expire_finished(&mut self, world: &mut World, now: u64) {
        while self.finished.front().is_some_and(|entry| entry.0 <= now) {
            self.retire_oldest(world);
        }
    }
    pub fn hit_reservation(&self, targets: usize) -> usize {
        self.items.iter().filter(|p| !p.exploded).map(|p| match p.rule.mode {
            ProjectileMode::First | ProjectileMode::Homing | ProjectileMode::EntityHoming { .. } => 1,
            ProjectileMode::PierceLimited { max_targets } => usize::from(max_targets.get()).saturating_sub(p.seen.len()).min(targets),
            _ => targets,
        }).sum()
    }
    pub fn retained_bytes(&self) -> usize {
        self.items.capacity()*std::mem::size_of::<Flight>()
            + self.finished.capacity()*std::mem::size_of::<(u64, ControlToken, EntityId)>()
            + self.outcomes.capacity()*std::mem::size_of::<(TimedImpact,Option<HitStatus>,Option<crate::HitControl>,Option<EffectWorkLease>)>()
            + self.segment.capacity()*std::mem::size_of::<CombatSegmentHit>() + self.area.capacity()*std::mem::size_of::<CombatQueryHit>()
            + self.planned.capacity()*std::mem::size_of::<(EntityId,NonZeroU32)>()
            + self.items.iter().map(|p|p.seen.capacity()*std::mem::size_of::<EntityId>()).sum::<usize>()
            + self.casts.values().map(|c|std::mem::size_of::<Cast>()+c.hits.capacity()*std::mem::size_of::<(EntityId,u8)>()+c.targets.capacity()*std::mem::size_of::<(u32,u32)>()).sum::<usize>()
    }
    pub fn launch(&mut self, frame: &mut MovementFrame<'_>, token: ControlToken, target: EntityId,
        range: u32, require_sight: bool, skill:u16, flags:u8, rule: ProjectileRule, damage: NonZeroU32, formula: Option<DamageSnapshot>, application:Option<ApplicationCastSnapshot>,status:Option<HitStatus>,control:Option<crate::HitControl>,effect_lease:Option<EffectWorkLease>,target_capacity:usize,targets:&BTreeMap<(u32,u32),(u32,u64)>) -> Result<(), ImpactError> {
        let from = frame.position(token)?;
        let target_token = frame.runtime.control_for(target).ok_or(ImpactError::TargetUnavailable)?;
        let aim = frame.position(target_token)?;
        if !frame.runtime.world.health(target).is_ok_and(|h| !h.is_depleted()) { return Err(ImpactError::TargetUnavailable); }
        let range = match rule.mode {
            ProjectileMode::EntityHoming { travel_range } => travel_range.get(),
            _ => range,
        };
        let lock = matches!(rule.mode, ProjectileMode::Homing | ProjectileMode::EntityHoming { .. })
            .then(|| Homing::new(target, target_token, from, range));
        self.launch_from_point(frame, token, from, aim, lock, range, require_sight, true, skill, flags, rule, damage, formula, application, status, control, effect_lease, target_capacity, targets)
    }
    pub fn launch_at_point(&mut self, frame: &mut MovementFrame<'_>, token: ControlToken, aim: GridPosition,
        range: u32, require_sight: bool, check_endpoint_sight: bool, skill: u16, flags:u8, rule: ProjectileRule, damage: NonZeroU32, formula: Option<DamageSnapshot>, application: Option<ApplicationCastSnapshot>, status: Option<HitStatus>, control: Option<crate::HitControl>, effect_lease: Option<EffectWorkLease>, target_capacity: usize, targets: &BTreeMap<(u32,u32),(u32,u64)>) -> Result<(), ImpactError> {
        let from = frame.position(token)?;
        self.launch_from_point(frame, token, from, aim, None, range, require_sight, check_endpoint_sight, skill, flags, rule, damage, formula, application, status, control, effect_lease, target_capacity, targets)
    }
    fn launch_from_point(&mut self, frame: &mut MovementFrame<'_>, token: ControlToken, from: GridPosition, aim: GridPosition, homing: Option<Homing>,
        range: u32, require_sight: bool, check_endpoint_sight: bool, skill: u16, flags:u8, rule: ProjectileRule, damage: NonZeroU32, formula: Option<DamageSnapshot>, application: Option<ApplicationCastSnapshot>, status: Option<HitStatus>, control: Option<crate::HitControl>, effect_lease: Option<EffectWorkLease>, target_capacity: usize, targets: &BTreeMap<(u32,u32),(u32,u64)>) -> Result<(), ImpactError> {
        let owner = frame.runtime.view(token.id)?.entity;
        let aim = if matches!(rule.mode, ProjectileMode::OwnerPulse { .. }) { from } else { aim };
        if !within_attack_range(from, aim, range) { return Err(ImpactError::OutOfRange); }
        if require_sight && check_endpoint_sight && !frame.runtime.world.collision_map().unwrap().segment_is_clear(from, aim) { return Err(ImpactError::Occluded); }
        let aim = if rule.extend_to_range {
            let (dx, dy) = if aim == from { (1i64, 0i64) } else { (i64::from(aim.x) - i64::from(from.x), i64::from(aim.y) - i64::from(from.y)) };
            let length = if aim == from { 1u64 } else { distance(from, aim).max(1) };
            GridPosition { x:i32::try_from(i64::from(from.x)+dx*i64::from(range)/length as i64).map_err(|_|ImpactError::OutOfRange)?, y:i32::try_from(i64::from(from.y)+dy*i64::from(range)/length as i64).map_err(|_|ImpactError::OutOfRange)? }
        } else {aim};
        let start = (frame.tick().0-1)*50 + u64::from(frame.offset_micros()/1000);
        let cast = self.next_cast;
        let next = cast.checked_add(1).ok_or(ImpactError::TimeOrder)?;
        // All pellet endpoints and deadlines are checked before allocating any spatial projection.
        let mut endpoints = [(from, 0u64, 0u64); MAX_VOLLEY_PELLETS];
        for (i, output) in endpoints[..usize::from(rule.volley.count)].iter_mut().enumerate() {
            let pellet = rule.volley.pellets[i];
            let to = rotate(from, aim, pellet)?;
            let duration = match rule.mode {
                ProjectileMode::OwnerPulse{delay_ms,..} => u64::from(delay_ms.get()),
                _ => distance(from,to).saturating_mul(1000).div_ceil(u64::from(rule.speed_per_second.get())).max(1),
            };
            let activation = start.checked_add(u64::from(pellet.delay_ms)).ok_or(ImpactError::TimeOrder)?;
            let end = activation.checked_add(duration).and_then(|e|e.checked_add(BLAST_PRESENTATION_MS)).ok_or(ImpactError::TimeOrder)? - BLAST_PRESENTATION_MS;
            *output = (to, activation, end);
        }
        self.next_cast = next;
        self.casts.insert(cast, Cast { application, references: usize::from(rule.volley.count), damaging:usize::from(rule.volley.count), limit: rule.volley.max_hits_per_target, hits: Vec::new(),target_capacity,targets:if target_capacity>0{targets.keys().copied().collect()}else{Vec::new()},effect_lease,status,control });
        for (i, &(to, start, end)) in endpoints[..usize::from(rule.volley.count)].iter().enumerate() {
            let mut flight = Flight { homing, ended: false, exploded: false, cast, proxy: EntityId { index: 0, generation: 0 }, owner, token,
                from, to, position: from, start, end, rule, require_sight, skill, flags, ordinal: i as u8, damage, formula, status, control, effect_lease,seen: Vec::new() };
            let world = &mut frame.runtime.world;
            while !self.finished.is_empty() && (world.spatial_component_count() >= MAX_SPATIAL_PROJECTIONS || world.component_count() >= MAX_COMPONENT_RECORDS) {
                self.retire_oldest(world);
            }
            flight.proxy = spawn_projection(world, &flight);
            self.items.push(flight);
        }
        Ok(())
    }
    pub fn cancel_owner(&mut self, world: &mut World, token: ControlToken) {
        self.finished.retain(|&(_, owner, proxy)| {
            if owner != token { return true; }
            world.despawn_spatial_component(proxy).expect("owned terminal projection");
            false
        });
        let casts = &mut self.casts;
        let finished = &mut self.finished;
        self.items.retain_mut(|p| {
            if p.token != token { return true; }
            if let Some(lock) = &mut p.homing {
                lock.phase = HomingPhase::OwnerLost;
                let sample = lock.sampled.unwrap_or(p.start);
                world.set_spatial_component(p.proxy,p.position,flight_record(p,0)).expect("owned homing projection");
                let expires = world.tick().0.saturating_mul(50).max(sample).saturating_add(SHORT_FLIGHT_PRESENTATION_MS);
                finished.push_back((finished.back().map_or(expires, |(time,_,_)| expires.max(*time)),token,p.proxy));
            } else {
                world.despawn_spatial_component(p.proxy).expect("owned flight projection");
            }
            let cast=casts.get_mut(&p.cast).unwrap();cast.references-=1;
            if !p.exploded{cast.damaging-=1;}
            false
        });
        while self.finished.len() > MAX_RUNTIME_PROJECTILES { self.retire_oldest(world); }
        // Control may cancel flights while their already settled outcomes are
        // still being transferred. Keep group ownership until that cohort ends.
        if self.outcomes.is_empty(){self.release_finished(world);}
    }
    fn release_finished(&mut self,world:&mut World){
        self.casts.retain(|_,cast|{if cast.references!=0{return true;}crate::attack_actions::effect_reservation::release_remaining(world,cast.effect_lease);false});
    }
    pub fn finish_outcomes(&mut self,world:&mut World){self.outcomes.clear();self.release_finished(world);}
    /// Includes already hit/despawned generations and paid, not-yet-born actors.
    /// Caller checks before any effect lease or eligibility mutation.
    pub fn check_target_generations(&self,targets:&[EntityId],future:usize)->Result<(),EffectError>{
        for cast in self.casts.values().filter(|c|c.damaging>0&&c.target_capacity>0){
            let extra=targets.iter().filter(|e|cast.targets.binary_search(&(e.index,e.generation)).is_err()).count();
            if extra+future>cast.target_capacity-cast.targets.len(){return Err(EffectError::WorkCapacity);}
        }
        Ok(())
    }
    pub fn commit_target_generations(&mut self,targets:&[EntityId]){
        if targets.is_empty(){return;}
        for cast in self.casts.values_mut().filter(|c|c.damaging>0&&c.target_capacity>0){
            for e in targets{let key=(e.index,e.generation);if let Err(index)=cast.targets.binary_search(&key){cast.targets.insert(index,key);}}
            debug_assert!(cast.targets.len()<=cast.target_capacity);
        }
    }
    pub fn effect_target_extensions(&self,target:EntityId,output:&mut Vec<(EffectWorkLease,Vec<EffectSlotClaim>)>){
        for cast in self.casts.values().filter(|cast|cast.damaging!=0){if let Some(lease)=cast.effect_lease{output.push((lease,crate::attack_actions::effect_reservation::claims(target,cast.status,cast.control)));}}
    }
    pub fn step<P:InteractionPolicy+?Sized>(&mut self, frame: &mut MovementFrame<'_>, area_resolver: &mut crate::area_attack::AreaResolver, log: &mut ImpactLog, policy:&mut P) {
        self.outcomes.clear();
        if self.items.is_empty() { return; }
        let now = (frame.tick().0-1)*50 + u64::from(frame.offset_micros()/1000);
        // Delayed launches and travelling point bombs need no target snapshot.
        // Sync the shared incremental spatial frame only when this phase can actually query a target.
        let query_due=self.items.iter().any(|p|!p.exploded&&now>p.start&&(p.rule.mode.blast_radius().is_none()||now>=p.end));
        if query_due {
            area_resolver.sync_spatial(frame).expect("reserved flight sampling");
        }
        let targets = &area_resolver.targets;
        let spatial_frame = &area_resolver.frame;
        let mut budget = CombatQueryBudget::new(u32::MAX);
        for p in &mut self.items {
            let mut terminal_position = None;
            let gone = frame.runtime.control_for(p.owner) != Some(p.token);
            if let Some(mut lock) = p.homing {
                if now <= p.start && !gone { continue; }
                let (at, mut phase) = if gone || !frame.runtime.world.health(p.owner).is_ok_and(|h| !h.is_depleted()) {
                    (p.position, HomingPhase::OwnerLost)
                } else { lock.tick(frame, p, targets, now, policy) };
                if phase == HomingPhase::Hit {
                    let damage = resolve(p, frame.runtime.world(), lock.target);
                    let snapshot = self.casts[&p.cast].application;
                    let impact = snapshot.as_ref().map(|snapshot| CastImpact { snapshot, scale_per_mille: 1000, ordinal: 0 });
                    match frame.apply_committed_cast_impact(p.owner, lock.target, damage, p.skill, p.flags, impact, log, policy) {
                        Ok(hit) => self.outcomes.push((hit, p.status, p.control, p.effect_lease)),
                        Err(ImpactError::PolicyDenied) => phase = HomingPhase::TargetLost,
                        Err(error) => panic!("reserved homing impact: {error:?}"),
                    }
                }
                lock.phase = phase;
                lock.sampled = Some(now);
                p.homing = Some(lock);
                p.position = at;
                p.ended = phase != HomingPhase::Flying;
                if p.ended { terminal_position = Some((at, false)); }
                else { update_projection(&mut frame.runtime.world, p); }
            } else if p.exploded {
                if gone || now >= p.end + BLAST_PRESENTATION_MS { p.ended = true; }
            } else if gone { p.ended = true; }
            else if now > p.start {
                if now >= p.end && matches!(p.rule.mode, ProjectileMode::OwnerPulse { .. }) {
                    p.to = frame.position(p.token).expect("live owner of committed pulse");
                }
                let elapsed = now.saturating_sub(p.start).min(p.end-p.start);
                let point = |a:i32,b:i32| (i64::from(a)+(i64::from(b)-i64::from(a))*elapsed as i64/(p.end-p.start)as i64)as i32;
                let to = GridPosition { x:point(p.from.x,p.to.x), y:point(p.from.y,p.to.y) };
                let world = frame.runtime.world();
                let cast = &self.casts[&p.cast];
                let eligible = |h:CombatQueryHit| targets.get(&(h.entity.index,h.entity.generation)).is_some_and(|(mask,_)|mask&p.rule.target_mask!=0)
                    && world.health(h.entity).is_ok_and(|h|!h.is_depleted())
                    && policy.permits_cast(world,frame.interaction(p.owner,h.entity,InteractionKind::Projectile{skill:p.skill}),p.flags)
                    && (p.formula.is_none() || world.combat_attributes(h.entity).is_ok())
                    && !p.seen.contains(&h.entity)
                    && cast.hits.iter().find(|(e,_)|*e==h.entity).is_none_or(|(_,n)|*n<cast.limit);
                let query = CombatSegmentQuery { sweep:SegmentSweep { from:p.position,to,radius:p.rule.radius,strict_ends:p.rule.strict_ends },exclude:Some(p.owner),sight_origin:p.require_sight.then_some(p.from) };
                let context = CombatQueryContext::new(spatial_frame,world.collision_map());
                self.planned.clear();
                let mut first_contact = to;
                match p.rule.mode {
                    ProjectileMode::First | ProjectileMode::Pierce | ProjectileMode::PierceLimited { .. } | ProjectileMode::PierceEllipse { .. }
                        if p.rule.strict_ends && p.position == to => {}
                    ProjectileMode::PierceLimited { max_targets } if p.seen.len() >= usize::from(max_targets.get()) => {}
                    ProjectileMode::First => {
                        if let Some(hit) = context.first_segment(query,&mut budget,eligible).expect("bounded admitted sweep") {
                            if p.rule.retain_short_flights {
                                let dx = i128::from(to.x) - i128::from(p.position.x);
                                let dy = i128::from(to.y) - i128::from(p.position.y);
                                let length_sq = (dx*dx + dy*dy).max(1);
                                first_contact = GridPosition {
                                    x: (i128::from(p.position.x) + dx*i128::from(hit.along)/length_sq) as i32,
                                    y: (i128::from(p.position.y) + dy*i128::from(hit.along)/length_sq) as i32,
                                };
                            }
                            self.planned.push((hit.hit.entity,resolve(p,world,hit.hit.entity)));
                        }
                    }
                    ProjectileMode::Pierce | ProjectileMode::PierceLimited { .. } | ProjectileMode::PierceEllipse { .. } => {
                        let mut query = query;
                        let height = match p.rule.mode {
                            ProjectileMode::PierceEllipse { half_height } => Some(half_height.get()),
                            _ => None,
                        };
                        if let Some(height) = height { query.sweep.radius = query.sweep.radius.max(height); }
                        context.collect_segment(query, &mut budget, &mut self.segment, |hit| {
                            height.is_none_or(|h| swept_ellipse_contains(p.from, p.to, p.position, to, hit.position, p.rule.radius, h))
                                && eligible(hit)
                        }).expect("bounded piercing sweep");
                        for hit in &self.segment { self.planned.push((hit.hit.entity,resolve(p,world,hit.hit.entity))); }
                    }
                    ProjectileMode::Explosion { radius } | ProjectileMode::OwnerPulse { radius, .. } if now >= p.end => {
                        // Preserve legacy radial damage, without a new per-target wall rule.
                        context.collect(CombatArea::Circle { center:p.to,radius:radius.get() }.into_blast_query(p.owner),&mut budget,&mut self.area,eligible).expect("bounded blast query");
                        self.area.sort_unstable_by_key(|h|(targets[&(h.entity.index,h.entity.generation)].1,h.entity.index,h.entity.generation));
                        for hit in &self.area { self.planned.push((hit.entity,resolve(p,world,hit.entity))); }
                    }
                    _ => {}
                }
                let blocked = p.require_sight && !world.collision_map().unwrap().segment_is_clear(p.position,to);
                let mut accepted=false;
                // A blocked rotated trajectory stops without an early explosion.
                if p.rule.mode.blast_radius().is_none() || !blocked {
                    for &(target,damage) in &self.planned {
                        let ordinal = match p.rule.mode {
                            ProjectileMode::PierceLimited { max_targets } => {
                                if p.seen.len() >= usize::from(max_targets.get()) {break;}
                                p.seen.len() as u32
                            }
                            _ => u32::from(p.ordinal),
                        };
                        let application=self.casts[&p.cast].application;
                        let context=application.as_ref().map(|snapshot|CastImpact{snapshot,scale_per_mille:1000,ordinal});
                        let event=match frame.apply_committed_cast_impact(p.owner,target,damage,p.skill,p.flags,context,log,policy){
                            Ok(event)=>event,Err(ImpactError::PolicyDenied)=>continue,
                            Err(error)=>panic!("reserved flight impact: {error:?}"),
                        };accepted=true;
                        self.outcomes.push((event,p.status,p.control,p.effect_lease));p.seen.push(target);
                        let cast=self.casts.get_mut(&p.cast).unwrap();
                        if let Some((_,count))=cast.hits.iter_mut().find(|(e,_)|*e==target){*count+=1;}else{cast.hits.push((target,1));}
                    }
                }
                if p.rule.mode.blast_radius().is_some() && now>=p.end && !blocked {
                    self.casts.get_mut(&p.cast).unwrap().damaging-=1;
                    p.exploded=true;p.end=now;p.position=p.to;
                    update_projection(&mut frame.runtime.world,p);
                } else if blocked || now>=p.end || (p.rule.mode==ProjectileMode::First && accepted) {
                    p.ended=true;
                    // Cover flights that can pass entirely within the observer's
                    // recovery window, including delayed volleys.
                    if p.rule.retain_short_flights && matches!(p.rule.mode, ProjectileMode::First | ProjectileMode::PierceLimited { .. })
                        && now.min(p.end)-p.start <= SHORT_FLIGHT_PRESENTATION_MS {
                        let hit_actor=!blocked && p.rule.mode==ProjectileMode::First && accepted;
                        let at=if blocked {p.position} else if hit_actor {first_contact} else {p.to};
                        terminal_position=Some((at,hit_actor && p.rule.present_to_aim_on_hit));
                    }
                }
                else {p.position=to;frame.runtime.world.set_spatial_component_position(p.proxy,to).expect("owned flight projection");}
            }
            if p.ended {
                let world=&mut frame.runtime.world;
                if let Some((at,keep_aim))=terminal_position {
                    if !keep_aim {
                        p.to=at;
                        p.end=p.end.min(now);
                    }
                    world.set_spatial_component(p.proxy,at,flight_record(p,2)).expect("owned terminal projection");
                    self.finished.push_back((now.saturating_add(SHORT_FLIGHT_PRESENTATION_MS),p.token,p.proxy));
                    if self.finished.len()>MAX_RUNTIME_PROJECTILES {
                        let (_,_,proxy)=self.finished.pop_front().unwrap();
                        world.despawn_spatial_component(proxy).expect("owned terminal projection");
                    }
                } else {
                    world.despawn_spatial_component(p.proxy).expect("owned flight projection");
                }
                let cast=self.casts.get_mut(&p.cast).unwrap();cast.references-=1;if !p.exploded{cast.damaging-=1;}
            }
        }
        self.items.retain(|p|!p.ended);
    }
}
trait BlastQueryHelper { fn into_blast_query(self, owner: EntityId) -> CombatQuery; }
impl BlastQueryHelper for CombatArea {
    fn into_blast_query(self, owner: EntityId) -> CombatQuery {
        CombatQuery { area: self, exclude: Some(owner), sight_origin: None }
    }
}
fn resolve(p:&Flight,world:&World,target:EntityId)->NonZeroU32 {
    p.formula.map_or(p.damage,|f|f.resolve(world.combat_attributes(target).expect("eligible attributes")).expect("validated formula"))
}
fn distance(a:GridPosition,b:GridPosition)->u64 {
    let dx=i128::from(b.x)-i128::from(a.x);let dy=i128::from(b.y)-i128::from(a.y);let sq=(dx*dx+dy*dy)as u128;
    let floor=sq.isqrt();(floor+u128::from(floor*floor<sq))as u64
}
fn rotate(from:GridPosition,aim:GridPosition,p:Pellet)->Result<GridPosition,ImpactError> {
    if p.sine==0 && p.cosine>0 {return Ok(aim);}
    let dx=i64::from(aim.x)-i64::from(from.x);let dy=i64::from(aim.y)-i64::from(from.y);
    let x=i128::from(dx)*i128::from(p.cosine)-i128::from(dy)*i128::from(p.sine);
    let y=i128::from(dx)*i128::from(p.sine)+i128::from(dy)*i128::from(p.cosine);
    let norm=((x*x+y*y)as u128).isqrt();if norm==0{return Ok(aim);}
    let length=i128::from(distance(from,aim));
    let x=i128::from(from.x)+x*length/norm as i128;let y=i128::from(from.y)+y*length/norm as i128;
    Ok(GridPosition{x:i32::try_from(x).map_err(|_|ImpactError::OutOfRange)?,y:i32::try_from(y).map_err(|_|ImpactError::OutOfRange)?})
}
fn swept_ellipse_contains(origin: GridPosition, end: GridPosition, from: GridPosition, to: GridPosition,
                          target: GridPosition, width: u32, height: u32) -> bool {
    // Clip against the ends of the entire cast, not the ends of each tick.
    let delta = |a: i32, b: i32| i128::from(a) - i128::from(b);
    let axis = (delta(end.x, origin.x), delta(end.y, origin.y));
    let along = delta(target.x, origin.x) * axis.0 + delta(target.y, origin.y) * axis.1;
    if along < 0 || along > axis.0 * axis.0 + axis.1 * axis.1 { return false; }
    // In ellipse space the swept body is a unit-radius capsule.
    let scaled = |q: GridPosition| ((f64::from(q.x) - f64::from(from.x)) / f64::from(width),
                                   (f64::from(q.y) - f64::from(from.y)) / f64::from(height));
    let (dx, dy) = scaled(to);
    let (tx, ty) = scaled(target);
    let length_sq = dx * dx + dy * dy;
    let t = if length_sq > 0.0 { ((tx * dx + ty * dy) / length_sq).clamp(0.0, 1.0) } else { 0.0 };
    (tx - t * dx).powi(2) + (ty - t * dy).powi(2) <= 1.0 + 1e-12
}

fn flight_record(p:&Flight, phase:u32) -> ComponentRecord {
    if let Some(lock) = p.homing { return lock.record(p); }
    let (mode,radius)=match p.rule.mode {ProjectileMode::First=>(0,0),ProjectileMode::Pierce|ProjectileMode::PierceLimited{..}|ProjectileMode::PierceEllipse{..}=>(1,0),
        ProjectileMode::Homing | ProjectileMode::EntityHoming { .. }=>unreachable!("tracking flight requires a lock"),
        ProjectileMode::Explosion{radius}|ProjectileMode::OwnerPulse{radius,..}=>(2,radius.get())};
    let words=[2,p.owner.index,p.owner.generation,p.from.x as u32,p.from.y as u32,p.to.x as u32,p.to.y as u32,p.start as u32,(p.start>>32)as u32,p.end as u32,(p.end>>32)as u32,p.rule.radius,mode,radius,phase,u32::from(p.ordinal)];
    ComponentRecord{key:ComponentKey{kind:ComponentKind::Projectile,instance:u32::from(p.rule.presentation_id)},scope:ComponentScope::Nearby,fields:ComponentFields::from_words(&words).unwrap()}
}
fn spawn_projection(world:&mut World,p:&Flight) -> EntityId {
    world.spawn_spatial_component(p.position,flight_record(p,0)).expect("bounded flight component")
}
fn update_projection(world:&mut World,p:&Flight) {
    world.set_spatial_component(p.proxy,p.position,flight_record(p,1)).expect("bounded flight component");
}

#[cfg(test)]
mod charged_fan_tests {
    use super::*;
    #[test]
    fn floor_count_and_center_directions_at_even_and_odd_sizes() {
        let mut rule=ProjectileRule::single(NonZeroU32::MIN,1,1);
        rule.volley=ProjectileVolley::burst(8,0,4).unwrap();
        rule.uncharged_fan_count=std::num::NonZeroU8::new(4);
        for (i,pellet) in rule.volley.pellets[..8].iter_mut().enumerate() {
            pellet.sine=(2*i as i16-7)*10;
        }
        assert!(rule.valid());
        for (held,count,outer) in [(0,4,30),(249,4,30),(250,5,40),(999,7,60),(1000,8,70),(5000,8,70)] {
            let fan=rule.for_charge(held,1000);
            assert_eq!(fan.volley.count,count);
            assert_eq!(fan.volley.max_hits_per_target,4);
            let rays=&fan.volley.pellets[..usize::from(count)];
            assert_eq!((rays[0].sine,rays.last().unwrap().sine),(-outer,outer));
            assert!(rays.windows(2).all(|r|r[1].sine-r[0].sine==20));
        }
        assert_eq!(ProjectileVolley::burst(21,0,7).unwrap().count,21);
        assert!(ProjectileVolley::burst(22,0,7).is_none());
    }
}
