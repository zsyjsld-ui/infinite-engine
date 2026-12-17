use super::*;
use crate::MovementRuntime;

pub(crate) struct AimSelection {
    pub owner: EntityId,
    pub point: GridPosition,
    pub range: u32,
    pub mask: u32,
    pub skill: u16,
    pub flags: u8,
    pub sight: bool,
    pub at_ms: u64,
    pub needs_attributes: bool,
}

impl AimSelection {
    pub fn closest(&self, runtime: &MovementRuntime, targets: &BTreeMap<(u32,u32),(u32,u64)>,
                   policy: &(impl InteractionPolicy + ?Sized)) -> Result<EntityId, ImpactError> {
        let world = runtime.world();
        let origin = world.position(self.owner).map_err(crate::RuntimeError::from)?;
        let mut best = None;
        for (&(index, generation), &(mask, _)) in targets {
            let entity = EntityId { index, generation };
            if entity == self.owner || mask & self.mask == 0 || runtime.control_for(entity).is_none() { continue; }
            let Ok(pos) = world.position(entity) else { continue };
            let interaction = Interaction { source: self.owner, target: entity,
                kind: InteractionKind::Projectile { skill: self.skill }, time: InteractionTime::Milliseconds(self.at_ms) };
            if !within_attack_range(origin, pos, self.range)
                || !world.health(entity).is_ok_and(|health| !health.is_depleted())
                || (self.needs_attributes && world.combat_attributes(entity).is_err())
                || (self.sight && !world.collision_map().expect("runtime map").segment_is_clear(origin, pos))
                || !policy.permits_cast(world, interaction, self.flags) { continue; }
            let dx = i128::from(pos.x) - i128::from(self.point.x);
            let dy = i128::from(pos.y) - i128::from(self.point.y);
            let score = dx * dx + dy * dy;
            if best.is_none_or(|(distance, current)| score < distance
                || (score == distance && policy.prefer_aim_target(world, entity, current))) {
                best = Some((score, entity));
            }
        }
        best.map(|(_, entity)| entity).ok_or(ImpactError::TargetUnavailable)
    }
}

#[repr(u32)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HomingPhase { Flying = 0, Hit = 2, TargetLost = 3, Range = 4, OwnerLost = 5, Blocked = 6 }

const SCALE: i64 = 65536;
#[derive(Clone, Copy)]
pub(super) struct Homing {
    pub target: EntityId,
    pub token: ControlToken,
    pub range: u32,
    pub phase: HomingPhase,
    pub sampled: Option<u64>,
    x: i64,
    y: i64,
    spent: u64,
}
impl Homing {
    pub fn new(target: EntityId, token: ControlToken, origin: GridPosition, range: u32) -> Self {
        Self { target, token, range, x: i64::from(origin.x) * SCALE, y: i64::from(origin.y) * SCALE,
            spent: 0, phase: HomingPhase::Flying, sampled: None }
    }
    fn advance(&mut self, target: GridPosition, elapsed_ms: u64, speed: NonZeroU32) -> (GridPosition, HomingPhase) {
        // Keep cumulative arc length and fractional position across changes of heading.
        let limit = u64::from(self.range) * SCALE as u64;
        let budget = (u128::from(elapsed_ms) * u128::from(speed.get()) * SCALE as u128 / 1000)
            .min(u128::from(limit)) as u64;
        let step = budget - self.spent;
        let dx = i128::from(i64::from(target.x) * SCALE - self.x);
        let dy = i128::from(i64::from(target.y) * SCALE - self.y);
        let squared = (dx * dx + dy * dy) as u128;
        let root = squared.isqrt();
        let distance = root + u128::from(root * root < squared);
        if distance <= u128::from(step) { return (target, HomingPhase::Hit); }
        self.x += (dx * i128::from(step) / distance as i128) as i64;
        self.y += (dy * i128::from(step) / distance as i128) as i64;
        self.spent = budget;
        let grid = |v: i64| (v + SCALE/2).div_euclid(SCALE) as i32;
        (GridPosition { x: grid(self.x), y: grid(self.y) },
            if budget == limit { HomingPhase::Range } else { HomingPhase::Flying })
    }
    pub fn tick(&mut self, frame: &MovementFrame<'_>, flight: &Flight,
                targets: &BTreeMap<(u32,u32),(u32,u64)>, now: u64,
                policy: &(impl InteractionPolicy + ?Sized)) -> (GridPosition, HomingPhase) {
        let world = frame.runtime.world();
        let permitted = frame.runtime.control_for(self.target) == Some(self.token)
            && targets.get(&(self.target.index, self.target.generation)).is_some_and(|(mask,_)| mask & flight.rule.target_mask != 0)
            && world.health(self.target).is_ok_and(|h| !h.is_depleted())
            && (flight.formula.is_none() || world.combat_attributes(self.target).is_ok())
            && policy.permits_cast(world, frame.interaction(flight.owner, self.target,
                InteractionKind::Projectile { skill: flight.skill }), flight.flags);
        if !permitted { return (flight.position, HomingPhase::TargetLost); }
        let target = world.position(self.target).expect("materialized target");
        let (to, phase) = self.advance(target, now-flight.start, flight.rule.speed_per_second);
        if flight.require_sight && !world.collision_map().expect("runtime map").segment_is_clear(flight.position, to) {
            (flight.position, HomingPhase::Blocked)
        } else { (to, phase) }
    }

    pub fn record(self, p: &Flight) -> ComponentRecord {
        let sample = self.sampled.unwrap_or(p.start);
        let words = [3, p.owner.index, p.owner.generation, p.from.x as u32, p.from.y as u32,
            p.position.x as u32, p.position.y as u32, p.start as u32, (p.start >> 32) as u32,
            sample as u32, (sample >> 32) as u32, self.target.index, self.target.generation,
            p.rule.speed_per_second.get(), self.phase as u32, self.range];
        ComponentRecord { key: ComponentKey { kind: ComponentKind::Projectile, instance: u32::from(p.rule.presentation_id) },
            scope: ComponentScope::Nearby, fields: ComponentFields::from_words(&words).unwrap() }
    }
}
