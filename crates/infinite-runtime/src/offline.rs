//! Versioned, little-endian offline payloads for trusted server storage.
//! This format is independent of native padding and the public network protocol.
use super::{ChargeRule, ChargeTiming, OfflinePlayer};
use infinite_core::ShieldBreakFloor;
use std::num::NonZeroU8;
use crate::{
    AreaRule, AreaShape, AttackSkill, BattleSkill, BuffSkill, ControlInterruption,
    HitControl, Pellet, PhysicalSkill, ProjectileMode, ProjectileRule, ProjectileVolley,
    ShieldSkill, TargetedAttack, TreatmentSkill,
};
use infinite_core::{
    ActionCadence, ArmorCurve, AttributeModifiers, BuffModifiers, CadenceDeadline, CadenceGrace,
    CadenceTiming, CombatAttributes, ComponentScope, ControlKind, ControlSpec, GridPosition,
    HealthState, HitStatus, MAX_CADENCE_GROUPS, MAX_CADENCE_SKILLS, ResourceState, ShieldProfile, Tick,
};
use std::num::{NonZeroU16, NonZeroU32};

trait Field: Sized {
    fn put(&self, out: &mut Vec<u8>);
    fn take(input: &mut &[u8]) -> Option<Self>;
}

macro_rules! integer {
    ($($t:ty),*) => { $(
        impl Field for $t {
            fn put(&self, out: &mut Vec<u8>) { out.extend(self.to_le_bytes()); }
            fn take(input: &mut &[u8]) -> Option<Self> {
                let (bytes, tail) = input.split_at_checked(std::mem::size_of::<Self>())?;
                *input = tail;
                Some(Self::from_le_bytes(bytes.try_into().ok()?))
            }
        }
    )* };
}
integer!(u8, i16, u16, i32, u32, i64, u64);

macro_rules! row {
    ($t:ident { $($field:ident),+ $(,)? }) => {
        impl Field for $t {
            fn put(&self, out: &mut Vec<u8>) { $(self.$field.put(out);)+ }
            fn take(input: &mut &[u8]) -> Option<Self> {
                Some(Self { $($field: Field::take(input)?),+ })
            }
        }
    };
}
macro_rules! tags {
    ($t:ident { $($name:ident = $tag:literal),+ }) => {
        impl Field for $t {
            fn put(&self, out: &mut Vec<u8>) {
                out.push(match self { $(Self::$name => $tag),+ });
            }
            fn take(input: &mut &[u8]) -> Option<Self> {
                Some(match u8::take(input)? { $($tag => Self::$name,)+ _ => return None })
            }
        }
    };
}
impl Field for bool {
    fn put(&self, out: &mut Vec<u8>) { out.push(u8::from(*self)); }
    fn take(input: &mut &[u8]) -> Option<Self> {
        match u8::take(input)? { 0 => Some(false), 1 => Some(true), _ => None }
    }
}
impl Field for Tick {
    fn put(&self, out: &mut Vec<u8>) { self.0.put(out); }
    fn take(input: &mut &[u8]) -> Option<Self> { Some(Tick(u64::take(input)?)) }
}
impl Field for NonZeroU32 {
    fn put(&self, out: &mut Vec<u8>) { self.get().put(out); }
    fn take(input: &mut &[u8]) -> Option<Self> { Self::new(u32::take(input)?) }
}
impl Field for NonZeroU8 {
    fn put(&self, out: &mut Vec<u8>) { self.get().put(out); }
    fn take(input: &mut &[u8]) -> Option<Self> { Self::new(u8::take(input)?) }
}
impl Field for NonZeroU16 {
    fn put(&self, out: &mut Vec<u8>) { self.get().put(out); }
    fn take(input: &mut &[u8]) -> Option<Self> { Self::new(u16::take(input)?) }
}
impl<T: Field> Field for Option<T> {
    fn put(&self, out: &mut Vec<u8>) {
        self.is_some().put(out);
        if let Some(x) = self { x.put(out); }
    }
    fn take(input: &mut &[u8]) -> Option<Self> {
        if bool::take(input)? { Some(Some(T::take(input)?)) } else { Some(None) }
    }
}
impl<A: Field, B: Field> Field for (A, B) {
    fn put(&self, out: &mut Vec<u8>) { self.0.put(out); self.1.put(out); }
    fn take(input: &mut &[u8]) -> Option<Self> { Some((A::take(input)?, B::take(input)?)) }
}
impl<T: Field, const N: usize> Field for [T; N] {
    fn put(&self, out: &mut Vec<u8>) { for x in self { x.put(out); } }
    fn take(input: &mut &[u8]) -> Option<Self> {
        let mut items = Vec::with_capacity(N);
        for _ in 0..N { items.push(T::take(input)?); }
        items.try_into().ok()
    }
}

row!(GridPosition { x, y });
row!(HealthState { current, maximum });
row!(ResourceState { current, maximum });
row!(CadenceGrace { maximum, divisor });
row!(CadenceTiming { cooldown, recovery });
row!(CadenceDeadline { key, ready, duration });
row!(HitStatus { key, damage, interval_ms, duration_ms });
row!(CombatAttributes { attack, break_power, defense, maximum_health, maximum_resource, level });
row!(AttributeModifiers { flat, rate });
row!(BuffModifiers { flat, rate });
row!(ArmorCurve { base, per_level, armor_rate_bps });
row!(PhysicalSkill { multiplier_bps, flat_damage, ignore_defense_bps, armor });
row!(TargetedAttack { skill, timing_ms, windup_ms, range, damage, require_sight });
row!(AttackSkill { profile, area, resource_cost, physical });
row!(AreaRule { shape, target_mask, scale_per_mille, overlap_direction });
row!(BuffSkill { id, timing_ms, resource_cost, duration_ms, modifiers });
row!(ShieldSkill { id, timing_ms, resource_cost, duration_ms, profile });
row!(TreatmentSkill { id, timing_ms, resource_cost });
row!(Pellet { delay_ms, cosine, sine });
row!(ProjectileVolley { count, pellets, max_hits_per_target });
row!(ProjectileRule { speed_per_second, radius, target_mask, mode, volley, extend_to_range,
    clamp_point_to_range, strict_ends, presentation_id, retain_short_flights, present_to_aim_on_hit,
    pay_on_aimed_launch, uncharged_fan_count });
row!(ChargeTiming { release_windup_ms, check_cadence_on_fire_only });
tags!(ShieldBreakFloor { Disabled = 0, Any = 1, ManaOnly = 2 });
row!(ControlSpec { kind, duration_ms, move_bps });
row!(HitControl { spec, interruption });
row!(ChargeRule { min_hold_ms, full_charge_ms, max_hold_ms, move_speed_bps, min_damage_bps,
    max_damage_bps, min_range_bps, max_range_bps });
tags!(ControlKind { Slow = 0, Freeze = 1, Stun = 2, Paralysis = 3, Petrify = 4 });
tags!(ControlInterruption { Pending = 0, OwnedAttacks = 1 });
tags!(ComponentScope { Owner = 1, Nearby = 2, Map = 3 });

impl Field for AreaShape {
    fn put(&self, out: &mut Vec<u8>) {
        match self {
            Self::GroundNearest { radius, edge_per_mille } => { out.push(3); radius.put(out); edge_per_mille.put(out); }
            Self::Circle => out.push(0),
            Self::ForwardHalf => out.push(1),
            Self::GroundCircle { radius } => { out.push(2); radius.put(out); }
        }
    }
    fn take(i: &mut &[u8]) -> Option<Self> {
        Some(match u8::take(i)? {
            0 => Self::Circle,
            1 => Self::ForwardHalf,
            2 => Self::GroundCircle { radius: Field::take(i)? },
            3 => Self::GroundNearest { radius: Field::take(i)?, edge_per_mille: Field::take(i)? },
            _ => return None,
        })
    }
}
impl Field for ProjectileMode {
    fn put(&self, out: &mut Vec<u8>) {
        match self {
            Self::Homing => { out.push(3); }
            Self::EntityHoming { travel_range } => { out.push(4); travel_range.put(out); }
            Self::PierceLimited { max_targets } => { out.push(5); max_targets.put(out); }
            Self::PierceEllipse { half_height } => { out.push(6); half_height.put(out); }
            Self::OwnerPulse { radius, delay_ms } => { out.push(7); radius.put(out); delay_ms.put(out); }
            Self::First => out.push(0),
            Self::Pierce => out.push(1),
            Self::Explosion { radius } => { out.push(2); radius.put(out); }
        }
    }
    fn take(i: &mut &[u8]) -> Option<Self> {
        Some(match u8::take(i)? {
            0 => Self::First,
            1 => Self::Pierce,
            2 => Self::Explosion { radius: Field::take(i)? },
            3 => Self::Homing,
            4 => Self::EntityHoming { travel_range: Field::take(i)? },
            5 => Self::PierceLimited { max_targets: Field::take(i)? },
            6 => Self::PierceEllipse { half_height: Field::take(i)? },
            7 => Self::OwnerPulse { radius: Field::take(i)?, delay_ms: Field::take(i)? },
            _ => return None,
        })
    }
}
impl Field for ShieldProfile {
    fn put(&self, out: &mut Vec<u8>) {
        match self {
            Self::SplitMana { numerator, denominator, minimum_resource } => { out.push(2); numerator.put(out); denominator.put(out); minimum_resource.put(out); }
            Self::Absorb { capacity } => { out.push(0); capacity.put(out); }
            Self::Mana { numerator, denominator, minimum_resource } => {
                out.push(1); numerator.put(out); denominator.put(out); minimum_resource.put(out);
            }
        }
    }
    fn take(i: &mut &[u8]) -> Option<Self> {
        Some(match u8::take(i)? {
            0 => Self::Absorb { capacity: Field::take(i)? },
            1 => Self::Mana {
                numerator: Field::take(i)?, denominator: Field::take(i)?, minimum_resource: Field::take(i)?,
            },
            2 => Self::SplitMana { numerator: Field::take(i)?, denominator: Field::take(i)?, minimum_resource: Field::take(i)? },
            _ => return None,
        })
    }
}
impl Field for BattleSkill {
    fn put(&self, out: &mut Vec<u8>) {
        match self {
            Self::Attack(a) => { out.push(0); a.put(out); }
            Self::Buff(b) => { out.push(1); b.put(out); }
            Self::Shield(s) => { out.push(2); s.put(out); }
            Self::Projectile { attack, flight } => { out.push(3); attack.put(out); flight.put(out); }
            Self::Treatment(t) => { out.push(4); t.put(out); }
        }
    }
    fn take(i: &mut &[u8]) -> Option<Self> {
        Some(match u8::take(i)? {
            0 => Self::Attack(Field::take(i)?),
            1 => Self::Buff(Field::take(i)?),
            2 => Self::Shield(Field::take(i)?),
            3 => Self::Projectile { attack: Field::take(i)?, flight: Field::take(i)? },
            4 => Self::Treatment(Field::take(i)?),
            _ => return None,
        })
    }
}

fn put_list<T: Field>(items: &[T], out: &mut Vec<u8>) {
    out.push(u8::try_from(items.len()).expect("bounded skill ledger"));
    for item in items { item.put(out); }
}
fn list<T: Field>(input: &mut &[u8], max: usize) -> Option<Vec<T>> {
    let n = usize::from(u8::take(input)?);
    if n > max { return None; }
    (0..n).map(|_| T::take(input)).collect()
}

// The public IOP1 image used 16 pellets and had no game-specific timing or flight flags.
fn read_v1_flight(i: &mut &[u8]) -> Option<ProjectileRule> {
    let mut f = ProjectileRule::single(Field::take(i)?, Field::take(i)?, Field::take(i)?);
    f.mode = Field::take(i)?;
    f.volley.count = u8::take(i)?;
    if f.volley.count > 16 { return None; }
    for p in &mut f.volley.pellets[..16] { *p = Field::take(i)?; }
    f.volley.max_hits_per_target = Field::take(i)?;
    f.extend_to_range = bool::take(i)?;
    Some(f)
}
fn read_v1_skills(i: &mut &[u8]) -> Option<Vec<BattleSkill>> {
    let count = usize::from(u8::take(i)?);
    if count > MAX_CADENCE_SKILLS { return None; }
    (0..count).map(|_| {
        if i.first() != Some(&3) { return BattleSkill::take(i); }
        u8::take(i)?;
        Some(BattleSkill::Projectile { attack: Field::take(i)?, flight: read_v1_flight(i)? })
    }).collect()
}

impl OfflinePlayer {
    /// Encodes a trusted reconnect image. Use a checksummed storage envelope.
    pub fn encode_snapshot(&self) -> Vec<u8> {
        let mut out = b"IOP2".to_vec();
        self.position.put(&mut out);
        self.health.put(&mut out);
        self.resource.put(&mut out);
        self.cadence.grace().put(&mut out);
        self.cadence.last_skill().put(&mut out);
        self.cadence.last_accepted().put(&mut out);
        put_list(self.cadence.cooldowns(), &mut out);
        put_list(self.cadence.recoveries(), &mut out);
        put_list(&self.skills, &mut out);
        put_list(&self.status_rules, &mut out);
        put_list(&self.control_rules, &mut out);
        put_list(&self.charge_rules, &mut out);
        self.flight_rule.put(&mut out);
        self.active_skill.put(&mut out);
        self.active_area.put(&mut out);
        self.attributes.put(&mut out);
        self.component_scope.put(&mut out);
        self.shield_break_survival_floor.put(&mut out);
        self.debuff_duration_bps.put(&mut out);
        put_list(self.cadence.original_deadlines(), &mut out);
        out
    }

    /// Decode after verifying the storage envelope. Pass zero on the same
    /// clock, or the old simulation time at retirement when restarting at zero.
    pub fn decode_snapshot(bytes: &[u8], origin_ms: u64) -> Option<Self> {
        let legacy = bytes.starts_with(b"IOP1");
        let i = &mut bytes.strip_prefix(if legacy { b"IOP1" } else { b"IOP2" })?;
        let position = GridPosition::take(i)?;
        let health = HealthState::take(i)?;
        let resource: Option<ResourceState> = Field::take(i)?;
        if health.current > health.maximum.get()
            || resource.is_some_and(|r| r.current > r.maximum) { return None; }
        let cadence = ActionCadence::from_snapshot(
            Field::take(i)?, Field::take(i)?, Field::take(i)?,
            list(i, MAX_CADENCE_SKILLS)?, list(i, MAX_CADENCE_GROUPS)?, Tick(origin_ms),
        )?;
        let mut image = Self {
            position, health, resource, cadence,
            skills: if legacy { read_v1_skills(i)? } else { list(i, MAX_CADENCE_SKILLS)? },
            status_rules: list(i, MAX_CADENCE_SKILLS)?.into(),
            control_rules: list(i, MAX_CADENCE_SKILLS)?.into(),
            charge_rules: if legacy {
                list::<(u16, ChargeRule)>(i, MAX_CADENCE_SKILLS)?.into_iter()
                    .map(|(key, rule)| (key, (rule, ChargeTiming::default()))).collect()
            } else { list(i, MAX_CADENCE_SKILLS)?.into() },
            flight_rule: if legacy {
                if bool::take(i)? { Some(read_v1_flight(i)?) } else { None }
            } else { Field::take(i)? },
            active_skill: Field::take(i)?,
            active_area: Field::take(i)?,
            attributes: Field::take(i)?,
            component_scope: Field::take(i)?,
            shield_break_survival_floor: Field::take(i)?,
            debuff_duration_bps: Field::take(i)?,
        };
        if !legacy {
            image.cadence = image.cadence.with_original_deadlines(
                list(i, MAX_CADENCE_SKILLS)?, Tick(origin_ms),
            )?;
        }
        if !i.is_empty() || image.flight_rule.is_some_and(|f| !f.valid())
            || image.skills.iter().any(|s| matches!(s, BattleSkill::Projectile { flight, .. } if !flight.valid()))
            || image.status_rules.iter().any(|(_, s)| !s.valid())
            || image.control_rules.iter().any(|(_, c)| !c.spec.valid())
            || image.charge_rules.iter().any(|(_, (c, _))| !c.valid())
        { return None; }
        Some(image)
    }
}
