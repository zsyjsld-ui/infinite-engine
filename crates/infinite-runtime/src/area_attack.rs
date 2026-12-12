//! Trusted area selection at the same sub-tick time as movement and impacts.
//! Rules and target masks are application-owned; no client supplies damage.
use std::{collections::BTreeMap, num::NonZeroU32};
use infinite_core::{CombatArea, CombatQuery, CombatQueryBudget, CombatQueryContext,
    CombatQueryError, CombatQueryHit, EntityId, GridPosition, SpatialFrame};
use crate::{ControlToken, MovementFrame, RuntimeError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AreaShape {
    Circle,
    ForwardHalf,
    /// Ground-targeted splash circle centered on the aimed point `aim` with explicit splash `radius`
    /// (while `TargetedAttack::range` bounds maximum cast distance from caster to `aim`).
    GroundCircle { radius: NonZeroU32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AreaRule {
    pub shape: AreaShape,
    pub target_mask: u32,
    /// Per-target multiplier for 1, 2, 3, or 4+ selected targets. All targets
    /// in a cast use the same band, chosen before any of its damage commits.
    pub scale_per_mille: [u16; 4],
    /// Used only when attacker and locked target occupy the exact same point.
    pub overlap_direction: GridPosition,
}

#[derive(Debug)]
pub enum AreaError { InvalidRule, Capacity, Query(CombatQueryError), Runtime(RuntimeError) }

pub(crate) type TargetKey = (u32, u32);
pub(crate) fn key(id: EntityId) -> TargetKey { (id.index, id.generation) }
#[derive(Clone,Copy)]
struct RankedHit { hit:CombatQueryHit, rank:(bool,u128,u64,TargetKey) }

pub(crate) struct AreaResolver {
    pub targets: BTreeMap<TargetKey, (u32, u64)>,
    pub frame: SpatialFrame,
    stamp: Option<(u64, u32)>,
    pub hits: Vec<CombatQueryHit>,
    ranked:Vec<RankedHit>,
}

impl AreaResolver {
    pub fn new() -> Self {
        Self { targets: BTreeMap::new(), frame: SpatialFrame::new(NonZeroU32::new(4096).unwrap()),
            stamp: None, hits: Vec::new(),ranked:Vec::new() }
    }
    pub fn begin_step(&mut self) { self.stamp = None; }
    pub fn retained_payload_bytes(&self)->usize{
        self.frame.retained_payload_capacity_bytes()
            +self.hits.capacity()*std::mem::size_of::<CombatQueryHit>()
            +self.targets.len()*std::mem::size_of::<(TargetKey,(u32,u64))>()
            +self.ranked.capacity()*std::mem::size_of::<RankedHit>()
    }

    /// Incrementally materialize active movers up to the current sub-frame offset and update
    /// only moved spatial buckets once per `(tick, offset_micros)` across both AoE and flights.
    pub fn sync_spatial(&mut self, frame: &mut MovementFrame<'_>) -> Result<(), AreaError> {
        let stamp = (frame.tick().0, frame.offset_micros());
        if self.stamp != Some(stamp) {
            frame.materialize_moving_actors().map_err(AreaError::Runtime)?;
            self.frame.capture_incremental(frame.runtime.world()).map_err(|e| AreaError::Query(CombatQueryError::Spatial(e)))?;
            self.stamp = Some(stamp);
        }
        Ok(())
    }

    pub fn collect<P:infinite_core::InteractionPolicy+?Sized>(&mut self, frame: &mut MovementFrame<'_>, attacker: ControlToken,
        locked: EntityId, radius: u32, sight: bool, rule: AreaRule,
        budget: &mut CombatQueryBudget, skill:u16, policy:&P) -> Result<(), AreaError>
    {
        self.sync_spatial(frame)?;
        let actor = frame.runtime.view(attacker.id).map_err(AreaError::Runtime)?;
        let origin = actor.position;
        let aim = frame.runtime.world().position(locked).map_err(RuntimeError::from).map_err(AreaError::Runtime)?;
        let (center, splash_radius, sight_from) = match rule.shape {
            AreaShape::GroundCircle { radius: r } => (aim, r.get(), sight.then_some(aim)),
            AreaShape::Circle | AreaShape::ForwardHalf => (origin, radius, sight.then_some(origin)),
        };
        let mut direction = (i64::from(aim.x)-i64::from(origin.x), i64::from(aim.y)-i64::from(origin.y));
        if direction == (0, 0) { direction = (i64::from(rule.overlap_direction.x), i64::from(rule.overlap_direction.y)); }
        let world = frame.runtime.world();
        let targets = &self.targets;
        CombatQueryContext::new(&self.frame, world.collision_map()).collect(CombatQuery {
            area: CombatArea::Circle { center, radius: splash_radius }, exclude: Some(actor.entity),
            sight_origin: sight_from,
        }, budget, &mut self.hits, |hit| {
            let Some(&(mask, _)) = targets.get(&key(hit.entity)) else { return false; };
            mask & rule.target_mask != 0 && frame.runtime.control_for(hit.entity).is_some()
                && world.health(hit.entity).is_ok_and(|h| !h.is_depleted())
                && policy.permits(world,frame.interaction(actor.entity,hit.entity,infinite_core::InteractionKind::Direct{skill}))
                && (matches!(rule.shape, AreaShape::Circle | AreaShape::GroundCircle { .. }) || hit.entity == locked
                    || (i128::from(hit.position.x)-i128::from(origin.x))*i128::from(direction.0)
                        + (i128::from(hit.position.y)-i128::from(origin.y))*i128::from(direction.1) >= 0)
        }).map_err(AreaError::Query)?;
        self.ranked.clear();
        self.ranked.extend(self.hits.iter().map(|&hit| {
            let dx = i128::from(hit.position.x)-i128::from(center.x);
            let dy = i128::from(hit.position.y)-i128::from(center.y);
            RankedHit{hit,rank:(hit.entity != locked, (dx*dx+dy*dy)as u128, targets[&key(hit.entity)].1, key(hit.entity))}
        }));
        self.ranked.sort_unstable_by_key(|hit|hit.rank);
        self.hits.clear();self.hits.extend(self.ranked.iter().map(|h|h.hit));
        Ok(())
    }

    /// Ground-point or directional AoE selection (`CastPoint` / `CastDirection`) without requiring a locked entity.
    pub fn collect_at_point<P:infinite_core::InteractionPolicy+?Sized>(&mut self, frame: &mut MovementFrame<'_>, attacker: ControlToken,
        aim: GridPosition, radius: u32, sight: bool, rule: AreaRule,
        budget: &mut CombatQueryBudget, skill: u16, policy: &P) -> Result<u32, AreaError>
    {
        self.sync_spatial(frame)?;
        let actor = frame.runtime.view(attacker.id).map_err(AreaError::Runtime)?;
        let origin = actor.position;
        let (center, splash_radius, sight_from, impact_reach) = match rule.shape {
            AreaShape::GroundCircle { radius: r } => (aim, r.get(), sight.then_some(aim), radius.saturating_add(r.get())),
            AreaShape::Circle => (aim, radius, sight.then_some(aim), radius.saturating_mul(2)),
            AreaShape::ForwardHalf => (origin, radius, sight.then_some(origin), radius),
        };
        let mut direction = (i64::from(aim.x) - i64::from(origin.x), i64::from(aim.y) - i64::from(origin.y));
        if direction == (0, 0) { direction = (i64::from(rule.overlap_direction.x), i64::from(rule.overlap_direction.y)); }
        let world = frame.runtime.world();
        let targets = &self.targets;
        CombatQueryContext::new(&self.frame, world.collision_map()).collect(CombatQuery {
            area: CombatArea::Circle { center, radius: splash_radius },
            exclude: Some(actor.entity),
            sight_origin: sight_from,
        }, budget, &mut self.hits, |hit| {
            let Some(&(mask, _)) = targets.get(&key(hit.entity)) else { return false; };
            mask & rule.target_mask != 0 && frame.runtime.control_for(hit.entity).is_some()
                && world.health(hit.entity).is_ok_and(|h| !h.is_depleted())
                && policy.permits(world, frame.interaction(actor.entity, hit.entity, infinite_core::InteractionKind::Direct { skill }))
                && (rule.shape != AreaShape::ForwardHalf
                    || (i128::from(hit.position.x) - i128::from(origin.x)) * i128::from(direction.0)
                        + (i128::from(hit.position.y) - i128::from(origin.y)) * i128::from(direction.1) >= 0)
        }).map_err(AreaError::Query)?;
        let now_ms = (frame.tick().0 - 1) * 50 + u64::from(frame.offset_micros() / 1000);
        if frame.runtime.rewind_budget_ms(attacker.id, None, now_ms) > 0 {
            let map = world.collision_map();
            for idx in 0..frame.runtime.moving_controllers.len() {
                let cid = frame.runtime.moving_controllers[idx];
                let Some(cand_actor) = frame.runtime.actors.get(&cid) else { continue; };
                let cand_entity = cand_actor.entity;
                if cand_entity == actor.entity || self.hits.iter().any(|h| h.entity == cand_entity) {
                    continue;
                }
                let Some(&(mask, _)) = targets.get(&key(cand_entity)) else { continue; };
                if mask & rule.target_mask == 0
                    || !world.health(cand_entity).is_ok_and(|h| !h.is_depleted())
                    || !policy.permits(world, frame.interaction(actor.entity, cand_entity, infinite_core::InteractionKind::Direct { skill }))
                {
                    continue;
                }
                if let Some(hist_pos) = frame.runtime.historical_target_matches(attacker.id, cand_entity, now_ms, |p| {
                    infinite_core::within_attack_range(center, p, splash_radius)
                        && sight_from.is_none_or(|sf| map.is_none_or(|m| m.segment_is_clear(sf, p)))
                        && (rule.shape != AreaShape::ForwardHalf
                            || (i128::from(p.x) - i128::from(origin.x)) * i128::from(direction.0)
                                + (i128::from(p.y) - i128::from(origin.y)) * i128::from(direction.1)
                                >= 0)
                }) {
                    if self.hits.len() < infinite_core::MAX_COMBAT_QUERY_HITS {
                        self.hits.push(CombatQueryHit { entity: cand_entity, position: hist_pos });
                    }
                }
            }
        }
        self.ranked.clear();
        self.ranked.extend(self.hits.iter().map(|&hit| {
            let dx = i128::from(hit.position.x) - i128::from(center.x);
            let dy = i128::from(hit.position.y) - i128::from(center.y);
            RankedHit { hit, rank: (true, (dx * dx + dy * dy) as u128, targets[&key(hit.entity)].1, key(hit.entity)) }
        }));
        self.ranked.sort_unstable_by_key(|hit| hit.rank);
        self.hits.clear();
        self.hits.extend(self.ranked.iter().map(|h| h.hit));
        Ok(impact_reach)
    }

    /// Select the first eligible enemy along a directional ray (`CastDirection` single-target thrust)
    /// or near a ground point (`CastPoint` single-target snap).
    pub fn first_along_segment<P:infinite_core::InteractionPolicy+?Sized>(
        &mut self,
        frame: &mut MovementFrame<'_>,
        attacker: ControlToken,
        from: GridPosition,
        to: GridPosition,
        sweep_radius: u32,
        sight: bool,
        budget: &mut CombatQueryBudget,
        skill: u16,
        policy: &P,
    ) -> Result<Option<EntityId>, AreaError> {
        self.sync_spatial(frame)?;
        let actor = frame.runtime.view(attacker.id).map_err(AreaError::Runtime)?;
        let world = frame.runtime.world();
        let targets = &self.targets;
        let query = infinite_core::CombatSegmentQuery {
            sweep: infinite_core::SegmentSweep { from, to, radius: sweep_radius, strict_ends: false },
            exclude: Some(actor.entity),
            sight_origin: sight.then_some(from),
        };
        let found = CombatQueryContext::new(&self.frame, world.collision_map())
            .first_segment(query, budget, |hit| {
                let has_target_entry = targets.is_empty() || targets.get(&key(hit.entity)).is_some_and(|&(mask, _)| mask != 0);
                has_target_entry
                    && frame.runtime.control_for(hit.entity).is_some()
                    && world.health(hit.entity).is_ok_and(|h| !h.is_depleted())
                    && policy.permits(world, frame.interaction(actor.entity, hit.entity, infinite_core::InteractionKind::Direct { skill }))
            })
            .map_err(AreaError::Query)?;
        if let Some(s) = found {
            return Ok(Some(s.hit.entity));
        }
        let now_ms = (frame.tick().0 - 1) * 50 + u64::from(frame.offset_micros() / 1000);
        if frame.runtime.rewind_budget_ms(attacker.id, None, now_ms) > 0 {
            let map = world.collision_map();
            let sweep = query.sweep;
            let mut best: Option<((u64, u128, TargetKey), EntityId)> = None;
            for idx in 0..frame.runtime.moving_controllers.len() {
                let cid = frame.runtime.moving_controllers[idx];
                let Some(cand_actor) = frame.runtime.actors.get(&cid) else { continue; };
                let cand_entity = cand_actor.entity;
                if cand_entity == actor.entity {
                    continue;
                }
                let has_target_entry = targets.is_empty() || targets.get(&key(cand_entity)).is_some_and(|&(mask, _)| mask != 0);
                if !has_target_entry
                    || !world.health(cand_entity).is_ok_and(|h| !h.is_depleted())
                    || !policy.permits(world, frame.interaction(actor.entity, cand_entity, infinite_core::InteractionKind::Direct { skill }))
                {
                    continue;
                }
                let mut matched_rank: Option<(u64, u128)> = None;
                let _ = frame.runtime.historical_target_matches(attacker.id, cand_entity, now_ms, |p| {
                    if sight && map.is_some_and(|m| !m.segment_is_clear(from, p)) {
                        return false;
                    }
                    if let Some(rk) = sweep.rank_point(p) {
                        matched_rank = Some(rk);
                        true
                    } else {
                        false
                    }
                });
                if let Some((along, dist_scaled)) = matched_rank {
                    let cand_key = (along, dist_scaled, key(cand_entity));
                    if best.is_none_or(|(b_key, _)| cand_key < b_key) {
                        best = Some((cand_key, cand_entity));
                    }
                }
            }
            if let Some((_, ent)) = best {
                return Ok(Some(ent));
            }
        }
        Ok(None)
    }
}

impl AreaRule {
    pub(crate) fn validate(self) -> Result<(), AreaError> {
        if self.target_mask == 0 || self.scale_per_mille.iter().any(|&v| v == 0 || v > 1000)
            || self.overlap_direction == (GridPosition { x: 0, y: 0 }) { return Err(AreaError::InvalidRule); }
        Ok(())
    }
    pub(crate) fn damage(self, base: NonZeroU32, count: usize) -> NonZeroU32 {
        let scale = u64::from(self.scale_per_mille[count.min(4)-1]);
        // Non-negative round-half-up; an authorized positive hit stays >= 1.
        NonZeroU32::new(((u64::from(base.get())*scale+500)/1000).max(1) as u32).unwrap()
    }
}
