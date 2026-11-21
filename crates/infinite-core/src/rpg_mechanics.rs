//! Deterministic integer gameplay primitives for classic Warcraft III-style custom RPG modes:
//! - **Hero Defense** (*Defense of Athena* / *Guard JianGe*): `WaveDirector` & `VipCoreState`;
//! - **Tower Defense & Chain Projectiles** (*Element TD* / *Gem TD* / *Legion TD*): `TargetPriority`,
//!   `select_priority_target`, and `plan_chain_bounces`;
//! - **MOBA & Asymmetric Survival** (*DotA* / *3C* / *Troll & Elves*): server-authoritative
//!   `FactionVisionFilter` (Fog-of-War + True Sight) and `LaneWaypointCursor`;
//! - **Party Brawl** (*Warlock* / *Pudge Wars*): `ArenaHazardZone` shrinking hazard ring.

use crate::{EntityId, GridPosition};

pub const MAX_FACTIONS: usize = 8;
pub const MAX_CHAIN_BOUNCES: usize = 32;
pub const MAX_LANE_WAYPOINTS: usize = 64;

#[inline]
fn dist_squared(a: GridPosition, b: GridPosition) -> u128 {
    let dx = i128::from(a.x) - i128::from(b.x);
    let dy = i128::from(a.y) - i128::from(b.y);
    (dx * dx + dy * dy) as u128
}

// ============================================================================
// 1. Hero Defense: Multi-Wave Spawner & VIP Base / Fortification Glyph
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaveSpec {
    pub wave_number: u16,
    pub prep_duration_ms: u32,
    pub total_spawns: u16,
    pub spawn_interval_ms: u32,
    /// Maximum duration after final spawn before the next wave starts automatically.
    pub clear_timeout_ms: u32,
    pub is_boss_wave: bool,
    /// Maximum early-clear bonus currency/score when cleared immediately.
    pub max_early_bonus: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WavePhase {
    Preparation { wave_index: usize, remaining_ms: u32 },
    Spawning {
        wave_index: usize,
        spawned: u16,
        total: u16,
        next_spawn_in_ms: u32,
        clear_remaining_ms: u32,
    },
    Clearing { wave_index: usize, remaining_ms: u32 },
    Victory,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WaveStepOutcome {
    pub wave_started: Option<u16>,
    pub spawns_due: u16,
    pub is_boss_wave: bool,
    pub timed_out_into_next_wave: bool,
    pub all_waves_completed: bool,
}

/// Deterministic wave state machine for Hero Defense & Tower Defense modes.
#[derive(Clone, Debug)]
pub struct WaveDirector {
    waves: Vec<WaveSpec>,
    phase: WavePhase,
}

impl WaveDirector {
    pub fn new(waves: Vec<WaveSpec>) -> Self {
        let phase = match waves.first() {
            Some(first) => WavePhase::Preparation {
                wave_index: 0,
                remaining_ms: first.prep_duration_ms,
            },
            None => WavePhase::Victory,
        };
        Self { waves, phase }
    }

    pub fn phase(&self) -> WavePhase {
        self.phase
    }

    /// Advance wave timers by `dt_ms` and return how many monsters should spawn this step.
    pub fn advance(&mut self, mut dt_ms: u32) -> WaveStepOutcome {
        let mut out = WaveStepOutcome::default();
        while dt_ms > 0 {
            match self.phase {
                WavePhase::Victory => {
                    out.all_waves_completed = true;
                    break;
                }
                WavePhase::Preparation { wave_index, remaining_ms } => {
                    if dt_ms < remaining_ms {
                        self.phase = WavePhase::Preparation {
                            wave_index,
                            remaining_ms: remaining_ms - dt_ms,
                        };
                        break;
                    }
                    dt_ms -= remaining_ms;
                    let spec = self.waves[wave_index];
                    out.wave_started = Some(spec.wave_number);
                    out.is_boss_wave = spec.is_boss_wave;
                    if spec.total_spawns == 0 {
                        self.enter_next_wave_or_victory(wave_index, &mut out);
                    } else {
                        out.spawns_due = out.spawns_due.saturating_add(1);
                        if spec.total_spawns == 1 {
                            self.phase = WavePhase::Clearing {
                                wave_index,
                                remaining_ms: spec.clear_timeout_ms,
                            };
                        } else {
                            self.phase = WavePhase::Spawning {
                                wave_index,
                                spawned: 1,
                                total: spec.total_spawns,
                                next_spawn_in_ms: spec.spawn_interval_ms.max(1),
                                clear_remaining_ms: spec.clear_timeout_ms,
                            };
                        }
                    }
                }
                WavePhase::Spawning {
                    wave_index,
                    mut spawned,
                    total,
                    mut next_spawn_in_ms,
                    clear_remaining_ms,
                } => {
                    let spec = self.waves[wave_index];
                    out.is_boss_wave |= spec.is_boss_wave;
                    if dt_ms < next_spawn_in_ms {
                        self.phase = WavePhase::Spawning {
                            wave_index,
                            spawned,
                            total,
                            next_spawn_in_ms: next_spawn_in_ms - dt_ms,
                            clear_remaining_ms,
                        };
                        break;
                    }
                    dt_ms -= next_spawn_in_ms;
                    spawned = spawned.saturating_add(1);
                    out.spawns_due = out.spawns_due.saturating_add(1);
                    if spawned >= total {
                        self.phase = WavePhase::Clearing {
                            wave_index,
                            remaining_ms: clear_remaining_ms,
                        };
                    } else {
                        next_spawn_in_ms = spec.spawn_interval_ms.max(1);
                        self.phase = WavePhase::Spawning {
                            wave_index,
                            spawned,
                            total,
                            next_spawn_in_ms,
                            clear_remaining_ms,
                        };
                    }
                }
                WavePhase::Clearing { wave_index, remaining_ms } => {
                    if dt_ms < remaining_ms {
                        self.phase = WavePhase::Clearing {
                            wave_index,
                            remaining_ms: remaining_ms - dt_ms,
                        };
                        break;
                    }
                    dt_ms -= remaining_ms;
                    if wave_index + 1 < self.waves.len() {
                        out.timed_out_into_next_wave = true;
                    }
                    self.enter_next_wave_or_victory(wave_index, &mut out);
                }
            }
        }
        out
    }

    /// Notify that all active monsters of the current wave were eliminated early,
    /// transitioning immediately to the next wave's preparation phase and returning
    /// the proportional early-clear bonus.
    pub fn notify_wave_cleared(&mut self) -> u32 {
        let WavePhase::Clearing { wave_index, remaining_ms } = self.phase else {
            return 0;
        };
        let spec = self.waves[wave_index];
        let bonus = if spec.clear_timeout_ms == 0 {
            0
        } else {
            ((u64::from(spec.max_early_bonus) * u64::from(remaining_ms))
                / u64::from(spec.clear_timeout_ms)) as u32
        };
        let mut dummy = WaveStepOutcome::default();
        self.enter_next_wave_or_victory(wave_index, &mut dummy);
        bonus
    }

    fn enter_next_wave_or_victory(&mut self, current_index: usize, out: &mut WaveStepOutcome) {
        let next = current_index + 1;
        if next >= self.waves.len() {
            self.phase = WavePhase::Victory;
            out.all_waves_completed = true;
        } else {
            self.phase = WavePhase::Preparation {
                wave_index: next,
                remaining_ms: self.waves[next].prep_duration_ms,
            };
        }
    }
}

/// VIP base / Athena monument state with emergency Fortification invulnerability glyph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VipCoreState {
    pub current_hp: u32,
    pub max_hp: u32,
    pub invulnerable_until_ms: u64,
    pub glyph_ready_at_ms: u64,
    pub glyph_duration_ms: u32,
    pub glyph_cooldown_ms: u32,
}

impl VipCoreState {
    pub fn new(max_hp: u32, glyph_duration_ms: u32, glyph_cooldown_ms: u32) -> Self {
        Self {
            current_hp: max_hp.max(1),
            max_hp: max_hp.max(1),
            invulnerable_until_ms: 0,
            glyph_ready_at_ms: 0,
            glyph_duration_ms,
            glyph_cooldown_ms,
        }
    }

    pub fn is_invulnerable(&self, now_ms: u64) -> bool {
        now_ms < self.invulnerable_until_ms
    }

    /// Trigger base fortification (e.g. Athena invulnerability / DotA Glyph).
    pub fn activate_fortification(&mut self, now_ms: u64) -> bool {
        if now_ms < self.glyph_ready_at_ms {
            return false;
        }
        self.invulnerable_until_ms = now_ms.saturating_add(u64::from(self.glyph_duration_ms));
        self.glyph_ready_at_ms = now_ms.saturating_add(u64::from(self.glyph_cooldown_ms));
        true
    }

    /// Apply incoming damage respecting fortification invulnerability; returns `(actual_damage, is_destroyed)`.
    pub fn apply_damage(&mut self, now_ms: u64, raw_damage: u32) -> (u32, bool) {
        if self.is_invulnerable(now_ms) || self.current_hp == 0 {
            return (0, self.current_hp == 0);
        }
        let dealt = raw_damage.min(self.current_hp);
        self.current_hp -= dealt;
        (dealt, self.current_hp == 0)
    }
}

// ============================================================================
// 2. Tower Defense & MOBA Target Priority + Chain Bounce Planner
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetPriority {
    /// Nearest target to the attacker.
    Closest,
    /// Closest to the exit/monument (`remaining_goal_dist_sq` smallest) — classic TD anti-leak mode.
    MostProgressToGoal,
    /// Lowest current HP — execution / finisher towers.
    LowestHealth,
    /// Highest current HP — venom / %HP / armor-shred towers.
    HighestHealth,
    /// Classic War3/MOBA defensive tower aggro:
    /// 1) Enemy units actively threatening allied heroes (`hero_aggro_weight > 0`),
    /// 2) Non-hero lane creeps/summons,
    /// 3) Non-threatening enemy heroes (so heroes pushing behind creeps are not targeted until creeps die).
    MobaTowerProtectAllies,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetCandidate {
    pub entity: EntityId,
    pub position: GridPosition,
    pub current_hp: u32,
    pub remaining_goal_dist_sq: u128,
    pub is_hero: bool,
    pub hero_aggro_weight: u32,
}

/// Deterministically select the best in-range alive target according to `priority`.
/// Ties break cleanly by distance to attacker, then `(entity.index, entity.generation)`.
pub fn select_priority_target(
    origin: GridPosition,
    max_range_units: u32,
    priority: TargetPriority,
    candidates: &[TargetCandidate],
) -> Option<EntityId> {
    let max_r_sq = u128::from(max_range_units) * u128::from(max_range_units);
    let mut best: Option<(TargetCandidate, u128)> = None;

    for &cand in candidates {
        if cand.current_hp == 0 {
            continue;
        }
        let d_sq = dist_squared(origin, cand.position);
        if d_sq > max_r_sq {
            continue;
        }
        let replace = match best {
            None => true,
            Some((incumbent, inc_d_sq)) => {
                is_better_candidate(priority, cand, d_sq, incumbent, inc_d_sq)
            }
        };
        if replace {
            best = Some((cand, d_sq));
        }
    }
    best.map(|(c, _)| c.entity)
}

fn is_better_candidate(
    priority: TargetPriority,
    a: TargetCandidate,
    a_dist_sq: u128,
    b: TargetCandidate,
    b_dist_sq: u128,
) -> bool {
    let tie = (a_dist_sq, a.entity.index, a.entity.generation)
        < (b_dist_sq, b.entity.index, b.entity.generation);
    match priority {
        TargetPriority::Closest => tie,
        TargetPriority::MostProgressToGoal => {
            if a.remaining_goal_dist_sq != b.remaining_goal_dist_sq {
                a.remaining_goal_dist_sq < b.remaining_goal_dist_sq
            } else {
                tie
            }
        }
        TargetPriority::LowestHealth => {
            if a.current_hp != b.current_hp {
                a.current_hp < b.current_hp
            } else {
                tie
            }
        }
        TargetPriority::HighestHealth => {
            if a.current_hp != b.current_hp {
                a.current_hp > b.current_hp
            } else {
                tie
            }
        }
        TargetPriority::MobaTowerProtectAllies => {
            let bucket = |c: TargetCandidate| -> u8 {
                if c.hero_aggro_weight > 0 {
                    0 // Enemy attacking allied hero -> tower switches immediately!
                } else if !c.is_hero {
                    1 // Lane creeps / siege units soak tower shots first.
                } else {
                    2 // Non-aggressive enemy hero targeted last.
                }
            };
            let (ba, bb) = (bucket(a), bucket(b));
            if ba != bb {
                ba < bb
            } else if ba == 0 && a.hero_aggro_weight != b.hero_aggro_weight {
                a.hero_aggro_weight > b.hero_aggro_weight
            } else {
                tie
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChainBounceSpec {
    pub initial_damage: u32,
    /// Additional hops after the primary target (capped at `MAX_CHAIN_BOUNCES`).
    pub max_bounces: u8,
    pub bounce_radius_units: u32,
    /// Damage retention per bounce in basis points (`8500` = `-15%` per jump).
    pub damage_retention_bps: u16,
    /// `false` for Chain Lightning / Moon Glaive; `true` for Witch Doctor Cask / Lich Chain Frost.
    pub allow_repeat_targets: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChainHop {
    pub target: EntityId,
    pub hop_index: u8,
    pub damage: u32,
}

/// Plan deterministic chain/bounce impacts starting from `primary_target`.
pub fn plan_chain_bounces(
    primary_target: EntityId,
    spec: ChainBounceSpec,
    candidates: &[(EntityId, GridPosition, u32)],
) -> Vec<ChainHop> {
    let Some(&(_, mut curr_pos, primary_hp)) =
        candidates.iter().find(|&&(id, _, _)| id == primary_target)
    else {
        return Vec::new();
    };
    if primary_hp == 0 || spec.initial_damage == 0 {
        return Vec::new();
    }

    let cap = (spec.max_bounces as usize).min(MAX_CHAIN_BOUNCES) + 1;
    let mut hops = Vec::with_capacity(cap);
    let mut curr_damage = spec.initial_damage;
    let mut curr_entity = primary_target;
    hops.push(ChainHop {
        target: curr_entity,
        hop_index: 0,
        damage: curr_damage,
    });

    let radius_sq = u128::from(spec.bounce_radius_units) * u128::from(spec.bounce_radius_units);
    let max_bounces = (spec.max_bounces as usize).min(MAX_CHAIN_BOUNCES);

    for hop_idx in 1..=max_bounces {
        curr_damage = ((u64::from(curr_damage) * u64::from(spec.damage_retention_bps)) / 10_000) as u32;
        if curr_damage == 0 {
            break;
        }
        let mut best: Option<(EntityId, GridPosition, u128)> = None;
        for &(id, pos, hp) in candidates {
            if hp == 0 || id == curr_entity {
                continue;
            }
            if !spec.allow_repeat_targets && hops.iter().any(|h| h.target == id) {
                continue;
            }
            let d_sq = dist_squared(curr_pos, pos);
            if d_sq > radius_sq {
                continue;
            }
            if best.is_none_or(|(b_id, _, b_d)| {
                (d_sq, id.index, id.generation) < (b_d, b_id.index, b_id.generation)
            }) {
                best = Some((id, pos, d_sq));
            }
        }
        let Some((next_id, next_pos, _)) = best else {
            break;
        };
        curr_entity = next_id;
        curr_pos = next_pos;
        hops.push(ChainHop {
            target: next_id,
            hop_index: hop_idx as u8,
            damage: curr_damage,
        });
    }

    hops
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexedChainHop {
    pub candidate_index: usize,
    pub target: EntityId,
    pub hop_index: u8,
    pub damage: u32,
}

/// L1-resident, zero-steady-state-allocation 2D spatial bucket grid for high-density TD / RPG
/// target acquisition, chain-lightning bounce planning, and same-tick virtual-HP anti-overkill.
///
/// Clearing the grid each tick is `O(1)` via generation stamping (`epoch += 1`). Out-of-bounds
/// coordinates clamp safely into border buckets while retaining exact Euclidean radius checks,
/// guaranteeing 100% mathematical equivalence to full-array scans across all `i32` coordinates.
pub struct SpatialTargetGrid {
    origin: GridPosition,
    bucket_size: u32,
    cols: u32,
    rows: u32,
    epoch: u32,
    heads: Vec<u32>,
    stamps: Vec<u32>,
    entries: Vec<TargetCandidate>,
    next_in_bucket: Vec<u32>,
}

impl SpatialTargetGrid {
    pub fn new(
        origin: GridPosition,
        world_width_units: u32,
        world_height_units: u32,
        bucket_size_units: u32,
    ) -> Self {
        let bucket_size = bucket_size_units.max(128);
        let cols = world_width_units
            .max(bucket_size)
            .div_ceil(bucket_size)
            .clamp(1, 256);
        let rows = world_height_units
            .max(bucket_size)
            .div_ceil(bucket_size)
            .clamp(1, 256);
        let cell_count = (cols * rows) as usize;
        Self {
            origin,
            bucket_size,
            cols,
            rows,
            epoch: 1,
            heads: vec![u32::MAX; cell_count],
            stamps: vec![0; cell_count],
            entries: Vec::new(),
            next_in_bucket: Vec::new(),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    pub fn candidate(&self, index: usize) -> Option<&TargetCandidate> {
        self.entries.get(index)
    }

    /// `O(1)` per-tick reset without zeroing bucket memory.
    #[inline]
    pub fn clear_tick(&mut self) {
        self.entries.clear();
        self.next_in_bucket.clear();
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.stamps.fill(0);
            self.epoch = 1;
        }
    }

    #[inline]
    fn bucket_coords(&self, p: GridPosition) -> (usize, usize) {
        let rx = i64::from(p.x) - i64::from(self.origin.x);
        let ry = i64::from(p.y) - i64::from(self.origin.y);
        let bs = i64::from(self.bucket_size);
        let bx = rx.div_euclid(bs).clamp(0, i64::from(self.cols) - 1) as usize;
        let by = ry.div_euclid(bs).clamp(0, i64::from(self.rows) - 1) as usize;
        (bx, by)
    }

    #[inline]
    fn bucket_bounds(&self, center: GridPosition, radius_units: u32) -> (usize, usize, usize, usize) {
        let r = i64::from(radius_units);
        let bs = i64::from(self.bucket_size);
        let min_rx = i64::from(center.x) - r - i64::from(self.origin.x);
        let max_rx = i64::from(center.x) + r - i64::from(self.origin.x);
        let min_ry = i64::from(center.y) - r - i64::from(self.origin.y);
        let max_ry = i64::from(center.y) + r - i64::from(self.origin.y);
        let max_col = i64::from(self.cols) - 1;
        let max_row = i64::from(self.rows) - 1;
        (
            min_rx.div_euclid(bs).clamp(0, max_col) as usize,
            max_rx.div_euclid(bs).clamp(0, max_col) as usize,
            min_ry.div_euclid(bs).clamp(0, max_row) as usize,
            max_ry.div_euclid(bs).clamp(0, max_row) as usize,
        )
    }

    /// Insert a candidate into its spatial bucket in `O(1)`, returning its dense index.
    #[inline]
    pub fn insert(&mut self, cand: TargetCandidate) -> usize {
        let idx = self.entries.len();
        let (bx, by) = self.bucket_coords(cand.position);
        let cell = by * (self.cols as usize) + bx;
        let prev = if self.stamps[cell] == self.epoch {
            self.heads[cell]
        } else {
            self.stamps[cell] = self.epoch;
            u32::MAX
        };
        self.heads[cell] = idx as u32;
        self.entries.push(cand);
        self.next_in_bucket.push(prev);
        idx
    }

    /// Deduct anticipated incoming damage from `candidate_index` immediately so subsequent towers
    /// firing in the same tick skip already-doomed targets instead of wasting shots (anti-overkill).
    #[inline]
    pub fn apply_virtual_damage(&mut self, candidate_index: usize, damage: u32) -> u32 {
        let Some(entry) = self.entries.get_mut(candidate_index) else {
            return 0;
        };
        entry.current_hp = entry.current_hp.saturating_sub(damage);
        entry.current_hp
    }

    /// Select the best in-range alive target using only buckets intersecting `[origin - range, origin + range]`,
    /// returning its dense slot index (`0..len`). Produces identical tie-breaks to `select_priority_target`.
    pub fn select_priority_target_idx(
        &self,
        origin: GridPosition,
        max_range_units: u32,
        priority: TargetPriority,
    ) -> Option<usize> {
        if self.entries.is_empty() {
            return None;
        }
        let max_r_sq = u128::from(max_range_units) * u128::from(max_range_units);
        let (bx0, bx1, by0, by1) = self.bucket_bounds(origin, max_range_units);
        let cols = self.cols as usize;
        let mut best: Option<(usize, TargetCandidate, u128)> = None;

        for by in by0..=by1 {
            let row_off = by * cols;
            for bx in bx0..=bx1 {
                let cell = row_off + bx;
                if self.stamps[cell] != self.epoch {
                    continue;
                }
                let mut cur = self.heads[cell];
                while cur != u32::MAX {
                    let idx = cur as usize;
                    cur = self.next_in_bucket[idx];
                    let cand = self.entries[idx];
                    if cand.current_hp == 0 {
                        continue;
                    }
                    let d_sq = dist_squared(origin, cand.position);
                    if d_sq > max_r_sq {
                        continue;
                    }
                    let replace = match best {
                        None => true,
                        Some((_, incumbent, inc_d_sq)) => {
                            is_better_candidate(priority, cand, d_sq, incumbent, inc_d_sq)
                        }
                    };
                    if replace {
                        best = Some((idx, cand, d_sq));
                    }
                }
            }
        }
        best.map(|(idx, _, _)| idx)
    }

    #[inline]
    pub fn select_priority_target(
        &self,
        origin: GridPosition,
        max_range_units: u32,
        priority: TargetPriority,
    ) -> Option<EntityId> {
        self.select_priority_target_idx(origin, max_range_units, priority)
            .map(|idx| self.entries[idx].entity)
    }

    /// Zero-allocation spatially-indexed chain bounce planner writing into `out_hops`.
    pub fn plan_chain_bounces_into(
        &self,
        primary_index: usize,
        spec: ChainBounceSpec,
        out_hops: &mut Vec<IndexedChainHop>,
    ) {
        out_hops.clear();
        let Some(&primary) = self.entries.get(primary_index) else {
            return;
        };
        if primary.current_hp == 0 || spec.initial_damage == 0 {
            return;
        }

        let max_bounces = (spec.max_bounces as usize).min(MAX_CHAIN_BOUNCES);
        let mut curr_damage = spec.initial_damage;
        let mut curr_idx = primary_index;
        let mut curr_pos = primary.position;
        let mut visited_indices = [usize::MAX; MAX_CHAIN_BOUNCES + 1];
        visited_indices[0] = primary_index;
        let mut visited_len = 1usize;

        out_hops.push(IndexedChainHop {
            candidate_index: primary_index,
            target: primary.entity,
            hop_index: 0,
            damage: curr_damage,
        });

        let radius_sq = u128::from(spec.bounce_radius_units) * u128::from(spec.bounce_radius_units);
        let cols = self.cols as usize;

        for hop_idx in 1..=max_bounces {
            curr_damage =
                ((u64::from(curr_damage) * u64::from(spec.damage_retention_bps)) / 10_000) as u32;
            if curr_damage == 0 {
                break;
            }
            let (bx0, bx1, by0, by1) = self.bucket_bounds(curr_pos, spec.bounce_radius_units);
            let mut best: Option<(usize, EntityId, GridPosition, u128)> = None;

            for by in by0..=by1 {
                let row_off = by * cols;
                for bx in bx0..=bx1 {
                    let cell = row_off + bx;
                    if self.stamps[cell] != self.epoch {
                        continue;
                    }
                    let mut cur = self.heads[cell];
                    while cur != u32::MAX {
                        let idx = cur as usize;
                        cur = self.next_in_bucket[idx];
                        if idx == curr_idx {
                            continue;
                        }
                        let cand = self.entries[idx];
                        if cand.current_hp == 0 {
                            continue;
                        }
                        if !spec.allow_repeat_targets
                            && visited_indices[..visited_len].contains(&idx)
                        {
                            continue;
                        }
                        let d_sq = dist_squared(curr_pos, cand.position);
                        if d_sq > radius_sq {
                            continue;
                        }
                        if best.is_none_or(|(_, b_id, _, b_d)| {
                            (d_sq, cand.entity.index, cand.entity.generation)
                                < (b_d, b_id.index, b_id.generation)
                        }) {
                            best = Some((idx, cand.entity, cand.position, d_sq));
                        }
                    }
                }
            }

            let Some((next_idx, next_id, next_pos, _)) = best else {
                break;
            };
            curr_idx = next_idx;
            curr_pos = next_pos;
            if visited_len < visited_indices.len() {
                visited_indices[visited_len] = next_idx;
                visited_len += 1;
            }
            out_hops.push(IndexedChainHop {
                candidate_index: next_idx,
                target: next_id,
                hop_index: hop_idx as u8,
                damage: curr_damage,
            });
        }
    }
}

// ============================================================================
// 3. MOBA & Asymmetric Survival: Server-Side Faction Fog-of-War & True Sight
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TeamId(pub u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisionObserver {
    pub team: TeamId,
    pub position: GridPosition,
    pub sight_radius_units: u32,
    /// Non-zero for towers, sentry wards, or gem carriers that reveal stealthed enemies.
    pub true_sight_radius_units: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisionSubject {
    pub entity: EntityId,
    pub team: TeamId,
    pub position: GridPosition,
    pub stealthed: bool,
    /// Temporary reveal expiration (e.g. Dust of Appearance / Track / attacking from shadow).
    pub revealed_until_ms: u64,
}

/// Server-authoritative alliance & Fog-of-War visibility matrix (up to 8 factions).
/// Prevents maphack cheats by filtering hidden/stealthed enemy entities prior to replication.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FactionVisionFilter {
    alliance_masks: [u8; MAX_FACTIONS],
}

impl Default for FactionVisionFilter {
    fn default() -> Self {
        let mut masks = [0u8; MAX_FACTIONS];
        for (i, slot) in masks.iter_mut().enumerate() {
            *slot = 1u8 << i;
        }
        Self { alliance_masks: masks }
    }
}

impl FactionVisionFilter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_mutual_allies(&mut self, a: TeamId, b: TeamId, allied: bool) {
        let (ia, ib) = (a.0 as usize, b.0 as usize);
        if ia >= MAX_FACTIONS || ib >= MAX_FACTIONS || ia == ib {
            return;
        }
        if allied {
            self.alliance_masks[ia] |= 1u8 << ib;
            self.alliance_masks[ib] |= 1u8 << ia;
        } else {
            self.alliance_masks[ia] &= !(1u8 << ib);
            self.alliance_masks[ib] &= !(1u8 << ia);
        }
    }

    #[inline]
    pub fn shares_vision(&self, viewer: TeamId, source: TeamId) -> bool {
        let (iv, is) = (viewer.0 as usize, source.0 as usize);
        if iv >= MAX_FACTIONS || is >= MAX_FACTIONS {
            return viewer == source;
        }
        (self.alliance_masks[iv] & (1u8 << is)) != 0
    }

    pub fn is_subject_visible_to_team(
        &self,
        viewer_team: TeamId,
        subject: VisionSubject,
        observers: &[VisionObserver],
        now_ms: u64,
    ) -> bool {
        if self.shares_vision(viewer_team, subject.team) {
            return true;
        }
        let needs_true_sight = subject.stealthed && now_ms >= subject.revealed_until_ms;
        for obs in observers {
            if !self.shares_vision(viewer_team, obs.team) {
                continue;
            }
            let d_sq = dist_squared(obs.position, subject.position);
            let sight_sq = u128::from(obs.sight_radius_units) * u128::from(obs.sight_radius_units);
            if d_sq > sight_sq {
                continue;
            }
            if !needs_true_sight {
                return true;
            }
            let ts_sq =
                u128::from(obs.true_sight_radius_units) * u128::from(obs.true_sight_radius_units);
            if obs.true_sight_radius_units > 0 && d_sq <= ts_sq {
                return true;
            }
        }
        false
    }

    pub fn collect_visible_entities(
        &self,
        viewer_team: TeamId,
        subjects: &[VisionSubject],
        observers: &[VisionObserver],
        now_ms: u64,
        out: &mut Vec<EntityId>,
    ) {
        out.clear();
        for &subj in subjects {
            if self.is_subject_visible_to_team(viewer_team, subj, observers, now_ms) {
                out.push(subj.entity);
            }
        }
    }
}

// ============================================================================
// 4. MOBA Lane Creep Waypoint March & Leash Recovery
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaneWaypointCursor {
    waypoints: Vec<GridPosition>,
    current_index: usize,
    arrival_radius_units: u32,
}

impl LaneWaypointCursor {
    pub fn new(mut waypoints: Vec<GridPosition>, arrival_radius_units: u32) -> Self {
        waypoints.truncate(MAX_LANE_WAYPOINTS);
        Self {
            waypoints,
            current_index: 0,
            arrival_radius_units,
        }
    }

    pub fn current_goal(&self) -> Option<GridPosition> {
        self.waypoints.get(self.current_index).copied()
    }

    /// Advance the creep's active lane waypoint when within `arrival_radius_units`.
    pub fn update_position(&mut self, position: GridPosition) -> Option<GridPosition> {
        let r_sq = u128::from(self.arrival_radius_units) * u128::from(self.arrival_radius_units);
        while self.current_index + 1 < self.waypoints.len() {
            let target = self.waypoints[self.current_index];
            if dist_squared(position, target) <= r_sq {
                self.current_index += 1;
            } else {
                break;
            }
        }
        self.current_goal()
    }

    /// After chasing an enemy off-lane, snap forward (never backward!) to the closest
    /// remaining waypoint so lane creeps resume marching toward the enemy throne.
    pub fn resume_forward_from(&mut self, position: GridPosition) -> Option<GridPosition> {
        if self.current_index >= self.waypoints.len() {
            return None;
        }
        let mut best_idx = self.current_index;
        let mut best_d = dist_squared(position, self.waypoints[best_idx]);
        for idx in (self.current_index + 1)..self.waypoints.len() {
            let d = dist_squared(position, self.waypoints[idx]);
            if d < best_d {
                best_d = d;
                best_idx = idx;
            }
        }
        self.current_index = best_idx;
        self.current_goal()
    }
}

// ============================================================================
// 5. Party Brawl Shrinking Hazard Ring (*Warlock* Lava / Battle Arena)
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArenaHazardZone {
    pub center: GridPosition,
    pub initial_radius_units: u32,
    pub min_radius_units: u32,
    pub shrink_start_ms: u64,
    pub shrink_duration_ms: u64,
    pub damage_per_tick: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HazardSample {
    pub safe_radius_units: u32,
    pub outside_safe_zone: bool,
    pub damage: u32,
    /// Unit-scaled (`DIRECTION_SCALE = 1_000_000` compatible sign/ratio) inward pull vector toward `center`.
    pub inward_step: GridPosition,
}

impl ArenaHazardZone {
    pub fn safe_radius_at(&self, now_ms: u64) -> u32 {
        if now_ms <= self.shrink_start_ms || self.initial_radius_units <= self.min_radius_units {
            return self.initial_radius_units;
        }
        if self.shrink_duration_ms == 0
            || now_ms >= self.shrink_start_ms.saturating_add(self.shrink_duration_ms)
        {
            return self.min_radius_units;
        }
        let elapsed = now_ms - self.shrink_start_ms;
        let span = self.initial_radius_units - self.min_radius_units;
        let shrunk = ((u128::from(span) * u128::from(elapsed))
            / u128::from(self.shrink_duration_ms)) as u32;
        self.initial_radius_units.saturating_sub(shrunk).max(self.min_radius_units)
    }

    pub fn evaluate(&self, position: GridPosition, now_ms: u64, push_units: u32) -> HazardSample {
        let safe_r = self.safe_radius_at(now_ms);
        let d_sq = dist_squared(self.center, position);
        let safe_sq = u128::from(safe_r) * u128::from(safe_r);
        if d_sq <= safe_sq {
            return HazardSample {
                safe_radius_units: safe_r,
                outside_safe_zone: false,
                damage: 0,
                inward_step: GridPosition { x: 0, y: 0 },
            };
        }
        let dist = d_sq.isqrt().max(1) as i128;
        let dx = i128::from(self.center.x) - i128::from(position.x);
        let dy = i128::from(self.center.y) - i128::from(position.y);
        let step_x = ((dx * i128::from(push_units)) / dist) as i32;
        let step_y = ((dy * i128::from(push_units)) / dist) as i32;
        HazardSample {
            safe_radius_units: safe_r,
            outside_safe_zone: true,
            damage: self.damage_per_tick,
            inward_step: GridPosition { x: step_x, y: step_y },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wave_director_spawns_early_clears_and_vip_fortification_blocks_damage() {
        let mut director = WaveDirector::new(vec![
            WaveSpec {
                wave_number: 1,
                prep_duration_ms: 1000,
                total_spawns: 3,
                spawn_interval_ms: 500,
                clear_timeout_ms: 10_000,
                is_boss_wave: false,
                max_early_bonus: 200,
            },
            WaveSpec {
                wave_number: 2,
                prep_duration_ms: 500,
                total_spawns: 1,
                spawn_interval_ms: 500,
                clear_timeout_ms: 5_000,
                is_boss_wave: true,
                max_early_bonus: 500,
            },
        ]);

        // Advance through prep + 2 intervals -> all 3 wave-1 creeps spawn!
        let step1 = director.advance(2000);
        assert_eq!(step1.wave_started, Some(1));
        assert_eq!(step1.spawns_due, 3);
        assert!(matches!(director.phase(), WavePhase::Clearing { wave_index: 0, remaining_ms: 10_000 }));

        // Players clear after 2.5s (7.5s left of 10s) -> 75% early clear gold bonus = 150!
        director.advance(2500);
        let bonus = director.notify_wave_cleared();
        assert_eq!(bonus, 150);
        assert!(matches!(director.phase(), WavePhase::Preparation { wave_index: 1, remaining_ms: 500 }));

        // VIP Athena fortification blocks lethal hit while active, then respects cooldown.
        let mut athena = VipCoreState::new(1000, 5000, 30_000);
        assert!(athena.activate_fortification(1000));
        assert!(!athena.activate_fortification(2000));
        assert_eq!(athena.apply_damage(5999, 9999), (0, false));
        assert_eq!(athena.apply_damage(6000, 400), (400, false));
        assert_eq!(athena.current_hp, 600);
    }

    #[test]
    fn td_priority_and_moba_tower_aggro_plus_chain_lightning_work() {
        let origin = GridPosition { x: 0, y: 0 };
        let creep = TargetCandidate {
            entity: EntityId { index: 1, generation: 0 },
            position: GridPosition { x: 100, y: 0 },
            current_hp: 300,
            remaining_goal_dist_sq: 5000,
            is_hero: false,
            hero_aggro_weight: 0,
        };
        let leak_runner = TargetCandidate {
            entity: EntityId { index: 2, generation: 0 },
            position: GridPosition { x: 180, y: 0 },
            current_hp: 80,
            remaining_goal_dist_sq: 100,
            is_hero: false,
            hero_aggro_weight: 0,
        };
        let passive_hero = TargetCandidate {
            entity: EntityId { index: 3, generation: 0 },
            position: GridPosition { x: 50, y: 0 },
            current_hp: 900,
            remaining_goal_dist_sq: 8000,
            is_hero: true,
            hero_aggro_weight: 0,
        };
        let diving_hero = TargetCandidate {
            entity: EntityId { index: 4, generation: 0 },
            position: GridPosition { x: 190, y: 0 },
            current_hp: 850,
            remaining_goal_dist_sq: 9000,
            is_hero: true,
            hero_aggro_weight: 10,
        };

        // TD anti-leak chooses leak_runner even though passive_hero and creep are closer to tower.
        let cands = [creep, leak_runner, passive_hero];
        assert_eq!(
            select_priority_target(origin, 300, TargetPriority::MostProgressToGoal, &cands),
            Some(leak_runner.entity)
        );
        // MOBA tower ignores closer passive_hero while creeps exist, unless diving_hero attacks an ally!
        assert_eq!(
            select_priority_target(origin, 300, TargetPriority::MobaTowerProtectAllies, &cands),
            Some(creep.entity)
        );
        let dive_cands = [creep, passive_hero, diving_hero];
        assert_eq!(
            select_priority_target(origin, 300, TargetPriority::MobaTowerProtectAllies, &dive_cands),
            Some(diving_hero.entity)
        );

        // Chain lightning jumps 3 times without hitting previous targets, decaying 20% per hop.
        let chain_targets = [
            (EntityId { index: 10, generation: 0 }, GridPosition { x: 0, y: 0 }, 500),
            (EntityId { index: 11, generation: 0 }, GridPosition { x: 60, y: 0 }, 500),
            (EntityId { index: 12, generation: 0 }, GridPosition { x: 110, y: 0 }, 500),
        ];
        let hops = plan_chain_bounces(
            chain_targets[0].0,
            ChainBounceSpec {
                initial_damage: 100,
                max_bounces: 4,
                bounce_radius_units: 80,
                damage_retention_bps: 8000,
                allow_repeat_targets: false,
            },
            &chain_targets,
        );
        assert_eq!(hops.len(), 3);
        assert_eq!((hops[0].damage, hops[1].damage, hops[2].damage), (100, 80, 64));
    }

    #[test]
    fn faction_fog_of_war_hides_stealthed_assassin_until_true_sight() {
        let filter = FactionVisionFilter::new();
        let assassin = VisionSubject {
            entity: EntityId { index: 9, generation: 0 },
            team: TeamId(1),
            position: GridPosition { x: 100, y: 100 },
            stealthed: true,
            revealed_until_ms: 0,
        };
        let hero_obs = VisionObserver {
            team: TeamId(0),
            position: GridPosition { x: 90, y: 100 },
            sight_radius_units: 200,
            true_sight_radius_units: 0,
        };
        assert!(!filter.is_subject_visible_to_team(TeamId(0), assassin, &[hero_obs], 5000));

        let sentry_ward = VisionObserver {
            team: TeamId(0),
            position: GridPosition { x: 120, y: 100 },
            sight_radius_units: 150,
            true_sight_radius_units: 120,
        };
        assert!(filter.is_subject_visible_to_team(TeamId(0), assassin, &[hero_obs, sentry_ward], 5000));
    }

    #[test]
    fn spatial_target_grid_matches_linear_exact_and_eliminates_same_tick_overkill() {
        let mut grid = SpatialTargetGrid::new(GridPosition::default(), 8_192, 8_192, 512);
        let mut linear_cands = Vec::new();
        let mut linear_bounce = Vec::new();

        // Populate 200 deterministic creeps across the map (including negative/out-of-bounds edge coords):
        for i in 0..200u32 {
            let pos = GridPosition {
                x: ((i * 197) % 9_000) as i32 - 400,
                y: ((i * 353) % 9_000) as i32 - 400,
            };
            let hp = 50 + (i % 7) * 40;
            let cand = TargetCandidate {
                entity: EntityId {
                    index: i + 1,
                    generation: i & 3,
                },
                position: pos,
                current_hp: hp,
                remaining_goal_dist_sq: u128::from(9_000 - (i * 37) % 8_500),
                is_hero: i % 17 == 0,
                hero_aggro_weight: if i % 29 == 0 { i } else { 0 },
            };
            grid.insert(cand);
            linear_cands.push(cand);
            linear_bounce.push((cand.entity, pos, hp));
        }

        let spec = ChainBounceSpec {
            initial_damage: 90,
            max_bounces: 5,
            bounce_radius_units: 900,
            damage_retention_bps: 8500,
            allow_repeat_targets: false,
        };
        let priorities = [
            TargetPriority::Closest,
            TargetPriority::MostProgressToGoal,
            TargetPriority::LowestHealth,
            TargetPriority::HighestHealth,
            TargetPriority::MobaTowerProtectAllies,
        ];
        let mut idx_hops = Vec::new();

        for t in 0..40u32 {
            let origin = GridPosition {
                x: ((t * 613) % 8_192) as i32,
                y: ((t * 911) % 8_192) as i32,
            };
            let prio = priorities[(t as usize) % priorities.len()];
            let lin_sel = select_priority_target(origin, 1_500, prio, &linear_cands);
            let grid_idx = grid.select_priority_target_idx(origin, 1_500, prio);
            assert_eq!(grid_idx.map(|idx| linear_cands[idx].entity), lin_sel);

            if let Some(p_idx) = grid_idx {
                let lin_hops = plan_chain_bounces(linear_cands[p_idx].entity, spec, &linear_bounce);
                grid.plan_chain_bounces_into(p_idx, spec, &mut idx_hops);
                assert_eq!(idx_hops.len(), lin_hops.len());
                for (ih, lh) in idx_hops.iter().zip(lin_hops.iter()) {
                    assert_eq!((ih.target, ih.hop_index, ih.damage), (lh.target, lh.hop_index, lh.damage));
                }
            }
        }

        // Verify generation-stamped `clear_tick` + same-tick virtual-HP anti-overkill:
        grid.clear_tick();
        let c0 = grid.insert(TargetCandidate {
            entity: EntityId { index: 1, generation: 0 },
            position: GridPosition { x: 400, y: 400 },
            current_hp: 60,
            remaining_goal_dist_sq: 100,
            is_hero: false,
            hero_aggro_weight: 0,
        });
        let c1 = grid.insert(TargetCandidate {
            entity: EntityId { index: 2, generation: 0 },
            position: GridPosition { x: 420, y: 400 },
            current_hp: 60,
            remaining_goal_dist_sq: 200,
            is_hero: false,
            hero_aggro_weight: 0,
        });
        assert_eq!(
            grid.select_priority_target_idx(
                GridPosition { x: 400, y: 400 },
                500,
                TargetPriority::MostProgressToGoal
            ),
            Some(c0)
        );
        // Tower #1 deals 60 lethal virtual damage to `c0` -> Tower #2 in the SAME tick automatically switches to `c1`!
        assert_eq!(grid.apply_virtual_damage(c0, 60), 0);
        assert_eq!(
            grid.select_priority_target_idx(
                GridPosition { x: 400, y: 400 },
                500,
                TargetPriority::MostProgressToGoal
            ),
            Some(c1)
        );
    }
}
