//! Committed integer flight groups on the shared millisecond combat clock.
//! Target positions are sampled at the authoritative 50ms boundary.
use std::{collections::BTreeMap, num::NonZeroU32};
use infinite_core::*;
use crate::{ControlToken, ImpactError, ImpactLog, MovementFrame, TimedImpact};
use crate::ability::DamageSnapshot;

pub const MAX_RUNTIME_PROJECTILES: usize = 256;
pub const MAX_VOLLEY_PELLETS: usize = 16;
const BLAST_PRESENTATION_MS: u64 = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectileMode { First, Pierce, Explosion { radius: NonZeroU32 } }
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
}
impl ProjectileRule {
    pub fn single(speed_per_second: NonZeroU32, radius: u32, target_mask: u32) -> Self {
        Self { speed_per_second, radius, target_mask, mode: ProjectileMode::First, volley: ProjectileVolley::default(), extend_to_range: false }
    }
    pub(crate) fn valid(self) -> bool {
        self.target_mask != 0 && self.radius <= 4096 && self.speed_per_second.get() <= 1_000_000
            && self.volley.valid() && !(self.extend_to_range && matches!(self.mode,ProjectileMode::Explosion{..})) && !matches!(self.mode, ProjectileMode::Explosion { radius } if radius.get() > 4096)
    }
    pub(crate) fn hit_budget(self, targets: usize) -> usize {
        match self.mode {
            ProjectileMode::First => usize::from(self.volley.count),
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
    ended: bool, exploded: bool, cast: u64, proxy: EntityId, owner: EntityId,
    token: ControlToken, from: GridPosition, to: GridPosition, position: GridPosition,
    start: u64, end: u64, rule: ProjectileRule, ordinal: u8, skill:u16,
    damage: NonZeroU32, formula: Option<DamageSnapshot>, status:Option<HitStatus>,control:Option<crate::HitControl>, seen: Vec<EntityId>,
    effect_lease:Option<EffectWorkLease>,
}
pub(crate) struct Flights {
    items: Vec<Flight>, casts: BTreeMap<u64, Cast>, next_cast: u64,
    segment: Vec<CombatSegmentHit>,
    area: Vec<CombatQueryHit>, planned: Vec<(EntityId, NonZeroU32)>,
    pub outcomes: Vec<(TimedImpact,Option<HitStatus>,Option<crate::HitControl>,Option<EffectWorkLease>)>,
}
impl Flights {
    pub fn new() -> Self {
        Self { items: Vec::new(), casts: BTreeMap::new(), next_cast: 1,
            segment: Vec::new(), area: Vec::new(), planned: Vec::new(), outcomes: Vec::new() }
    }
    pub fn len(&self) -> usize { self.items.len() }
    pub fn hit_reservation(&self, targets: usize) -> usize {
        self.items.iter().filter(|p| !p.exploded).map(|p| match p.rule.mode { ProjectileMode::First => 1, _ => targets }).sum()
    }
    pub fn retained_bytes(&self) -> usize {
        self.items.capacity()*std::mem::size_of::<Flight>()
            + self.outcomes.capacity()*std::mem::size_of::<(TimedImpact,Option<HitStatus>,Option<crate::HitControl>,Option<EffectWorkLease>)>()
            + self.segment.capacity()*std::mem::size_of::<CombatSegmentHit>() + self.area.capacity()*std::mem::size_of::<CombatQueryHit>()
            + self.planned.capacity()*std::mem::size_of::<(EntityId,NonZeroU32)>()
            + self.items.iter().map(|p|p.seen.capacity()*std::mem::size_of::<EntityId>()).sum::<usize>()
            + self.casts.values().map(|c|std::mem::size_of::<Cast>()+c.hits.capacity()*std::mem::size_of::<(EntityId,u8)>()+c.targets.capacity()*std::mem::size_of::<(u32,u32)>()).sum::<usize>()
    }
    pub fn launch(&mut self, frame: &mut MovementFrame<'_>, token: ControlToken, target: EntityId,
        range: u32, skill:u16, rule: ProjectileRule, damage: NonZeroU32, formula: Option<DamageSnapshot>, application:Option<ApplicationCastSnapshot>,status:Option<HitStatus>,control:Option<crate::HitControl>,effect_lease:Option<EffectWorkLease>,target_capacity:usize,targets:&BTreeMap<(u32,u32),(u32,u64)>) -> Result<(), ImpactError> {
        let from = frame.position(token)?;
        let target_token = frame.runtime.control_for(target).ok_or(ImpactError::TargetUnavailable)?;
        let aim = frame.position(target_token)?;
        if !frame.runtime.world.health(target).is_ok_and(|h| !h.is_depleted()) { return Err(ImpactError::TargetUnavailable); }
        self.launch_from_point(frame, token, from, aim, range, true, skill, rule, damage, formula, application, status, control, effect_lease, target_capacity, targets)
    }
    pub fn launch_at_point(&mut self, frame: &mut MovementFrame<'_>, token: ControlToken, aim: GridPosition,
        range: u32, require_sight: bool, skill: u16, rule: ProjectileRule, damage: NonZeroU32, formula: Option<DamageSnapshot>, application: Option<ApplicationCastSnapshot>, status: Option<HitStatus>, control: Option<crate::HitControl>, effect_lease: Option<EffectWorkLease>, target_capacity: usize, targets: &BTreeMap<(u32,u32),(u32,u64)>) -> Result<(), ImpactError> {
        let from = frame.position(token)?;
        self.launch_from_point(frame, token, from, aim, range, require_sight, skill, rule, damage, formula, application, status, control, effect_lease, target_capacity, targets)
    }
    fn launch_from_point(&mut self, frame: &mut MovementFrame<'_>, token: ControlToken, from: GridPosition, aim: GridPosition,
        range: u32, require_sight: bool, skill: u16, rule: ProjectileRule, damage: NonZeroU32, formula: Option<DamageSnapshot>, application: Option<ApplicationCastSnapshot>, status: Option<HitStatus>, control: Option<crate::HitControl>, effect_lease: Option<EffectWorkLease>, target_capacity: usize, targets: &BTreeMap<(u32,u32),(u32,u64)>) -> Result<(), ImpactError> {
        let owner = frame.runtime.view(token.id)?.entity;
        if !within_attack_range(from, aim, range) { return Err(ImpactError::OutOfRange); }
        if require_sight && !frame.runtime.world.collision_map().unwrap().segment_is_clear(from, aim) { return Err(ImpactError::Occluded); }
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
            let duration = distance(from,to).saturating_mul(1000).div_ceil(u64::from(rule.speed_per_second.get())).max(1);
            let activation = start.checked_add(u64::from(pellet.delay_ms)).ok_or(ImpactError::TimeOrder)?;
            let end = activation.checked_add(duration).and_then(|e|e.checked_add(BLAST_PRESENTATION_MS)).ok_or(ImpactError::TimeOrder)? - BLAST_PRESENTATION_MS;
            *output = (to, activation, end);
        }
        self.next_cast = next;
        self.casts.insert(cast, Cast { application, references: usize::from(rule.volley.count), damaging:usize::from(rule.volley.count), limit: rule.volley.max_hits_per_target, hits: Vec::new(),target_capacity,targets:if target_capacity>0{targets.keys().copied().collect()}else{Vec::new()},effect_lease,status,control });
        for (i, &(to, start, end)) in endpoints[..usize::from(rule.volley.count)].iter().enumerate() {
            let mut flight = Flight { ended: false, exploded: false, cast, proxy: EntityId { index: 0, generation: 0 }, owner, token,
                from, to, position: from, start, end, rule, skill, ordinal: i as u8, damage, formula, status, control, effect_lease,seen: Vec::new() };
            flight.proxy = spawn_projection(&mut frame.runtime.world, &flight);
            self.items.push(flight);
        }
        Ok(())
    }
    pub fn cancel_owner(&mut self, world: &mut World, token: ControlToken) {
        let casts = &mut self.casts;
        self.items.retain(|p| {
            if p.token != token { return true; }
            world.despawn_spatial_component(p.proxy).expect("owned flight projection");
            let cast=casts.get_mut(&p.cast).unwrap();cast.references-=1;
            if !p.exploded{cast.damaging-=1;}
            false
        });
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
        let query_due=self.items.iter().any(|p|!p.exploded&&now>p.start&&(!matches!(p.rule.mode,ProjectileMode::Explosion{..})||now>=p.end));
        if query_due {
            area_resolver.sync_spatial(frame).expect("reserved flight sampling");
        }
        let targets = &area_resolver.targets;
        let spatial_frame = &area_resolver.frame;
        let mut budget = CombatQueryBudget::new(u32::MAX);
        for p in &mut self.items {
            let gone = frame.runtime.control_for(p.owner) != Some(p.token);
            if p.exploded {
                if gone || now >= p.end + BLAST_PRESENTATION_MS { p.ended = true; }
            } else if gone { p.ended = true; }
            else if now > p.start {
                let elapsed = now.saturating_sub(p.start).min(p.end-p.start);
                let point = |a:i32,b:i32| (i64::from(a)+(i64::from(b)-i64::from(a))*elapsed as i64/(p.end-p.start)as i64)as i32;
                let to = GridPosition { x:point(p.from.x,p.to.x), y:point(p.from.y,p.to.y) };
                let world = frame.runtime.world();
                let cast = &self.casts[&p.cast];
                let eligible = |h:CombatQueryHit| targets.get(&(h.entity.index,h.entity.generation)).is_some_and(|(mask,_)|mask&p.rule.target_mask!=0)
                    && world.health(h.entity).is_ok_and(|h|!h.is_depleted())
                    && policy.permits(world,frame.interaction(p.owner,h.entity,InteractionKind::Projectile{skill:p.skill}))
                    && (p.formula.is_none() || world.combat_attributes(h.entity).is_ok())
                    && !p.seen.contains(&h.entity)
                    && cast.hits.iter().find(|(e,_)|*e==h.entity).is_none_or(|(_,n)|*n<cast.limit);
                let query = CombatSegmentQuery { sweep:SegmentSweep { from:p.position,to,radius:p.rule.radius,strict_ends:false },exclude:Some(p.owner),sight_origin:Some(p.from) };
                let context = CombatQueryContext::new(spatial_frame,world.collision_map());
                self.planned.clear();
                match p.rule.mode {
                    ProjectileMode::First => {
                        if let Some(hit) = context.first_segment(query,&mut budget,eligible).expect("bounded admitted sweep") {
                            self.planned.push((hit.hit.entity,resolve(p,world,hit.hit.entity)));
                        }
                    }
                    ProjectileMode::Pierce => {
                        context.collect_segment(query,&mut budget,&mut self.segment,eligible).expect("bounded piercing sweep");
                        for hit in &self.segment { self.planned.push((hit.hit.entity,resolve(p,world,hit.hit.entity))); }
                    }
                    ProjectileMode::Explosion { radius } if now >= p.end => {
                        // Preserve legacy radial damage, without a new per-target wall rule.
                        context.collect(CombatArea::Circle { center:p.to,radius:radius.get() }.into_blast_query(p.owner),&mut budget,&mut self.area,eligible).expect("bounded blast query");
                        self.area.sort_unstable_by_key(|h|(targets[&(h.entity.index,h.entity.generation)].1,h.entity.index,h.entity.generation));
                        for hit in &self.area { self.planned.push((hit.entity,resolve(p,world,hit.entity))); }
                    }
                    _ => {}
                }
                let blocked = !world.collision_map().unwrap().segment_is_clear(p.position,to);
                let mut accepted=false;
                // A blocked rotated trajectory stops without an early explosion.
                if !matches!(p.rule.mode,ProjectileMode::Explosion{..}) || !blocked {
                    for &(target,damage) in &self.planned {
                        let application=self.casts[&p.cast].application;
                        let context=application.as_ref().map(|snapshot|CastImpact{snapshot,scale_per_mille:1000,ordinal:u32::from(p.ordinal)});
                        let event=match frame.apply_committed_cast_impact(p.owner,target,damage,p.skill,context,log,policy){
                            Ok(event)=>event,Err(ImpactError::PolicyDenied)=>continue,
                            Err(error)=>panic!("reserved flight impact: {error:?}"),
                        };accepted=true;
                        self.outcomes.push((event,p.status,p.control,p.effect_lease));p.seen.push(target);
                        let cast=self.casts.get_mut(&p.cast).unwrap();
                        if let Some((_,count))=cast.hits.iter_mut().find(|(e,_)|*e==target){*count+=1;}else{cast.hits.push((target,1));}
                    }
                }
                if matches!(p.rule.mode,ProjectileMode::Explosion{..}) && now>=p.end && !blocked {
                    self.casts.get_mut(&p.cast).unwrap().damaging-=1;
                    p.exploded=true;p.end=now;p.position=p.to;
                    update_projection(&mut frame.runtime.world,p);
                } else if blocked || now>=p.end || (p.rule.mode==ProjectileMode::First && accepted) { p.ended=true; }
                else {p.position=to;frame.runtime.world.set_spatial_component_position(p.proxy,to).expect("owned flight projection");}
            }
            if p.ended {frame.runtime.world.despawn_spatial_component(p.proxy).expect("owned flight projection");let cast=self.casts.get_mut(&p.cast).unwrap();cast.references-=1;if !p.exploded{cast.damaging-=1;}}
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
fn flight_record(p:&Flight) -> ComponentRecord {
    let (mode,radius)=match p.rule.mode {ProjectileMode::First=>(0,0),ProjectileMode::Pierce=>(1,0),ProjectileMode::Explosion{radius}=>(2,radius.get())};
    let words=[2,p.owner.index,p.owner.generation,p.from.x as u32,p.from.y as u32,p.to.x as u32,p.to.y as u32,p.start as u32,(p.start>>32)as u32,p.end as u32,(p.end>>32)as u32,p.rule.radius,mode,radius,u32::from(p.exploded),u32::from(p.ordinal)];
    ComponentRecord{key:ComponentKey{kind:ComponentKind::Projectile,instance:0},scope:ComponentScope::Nearby,fields:ComponentFields::from_words(&words).unwrap()}
}
fn spawn_projection(world:&mut World,p:&Flight) -> EntityId {
    world.spawn_spatial_component(p.position,flight_record(p)).expect("bounded flight component")
}
fn update_projection(world:&mut World,p:&Flight) {
    world.set_spatial_component(p.proxy,p.position,flight_record(p)).expect("bounded flight component");
}
