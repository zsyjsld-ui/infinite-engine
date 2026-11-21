use std::num::NonZeroU32;
use std::time::Instant;
use infinite_core::*;
use infinite_runtime::*;

fn nz(v: u32) -> NonZeroU32 {
    NonZeroU32::new(v).unwrap()
}

fn tok(id: u64) -> ControlToken {
    ControlToken { id, epoch: 1 }
}

fn pt(x: i32, y: i32) -> GridPosition {
    GridPosition { x, y }
}

fn auto_profile() -> TargetedAttack {
    TargetedAttack {
        skill: 1,
        timing_ms: CadenceTiming {
            cooldown: 400,
            recovery: None,
        },
        windup_ms: 100,
        range: 600,
        damage: nz(10),
        require_sight: true,
    }
}

fn setup_arena(positions: &[(u64, GridPosition, u16)]) -> (BattleRuntime, Vec<EntityId>) {
    let map = CollisionMap::new(pt(0, 0), nz(128), nz(128), nz(256)).unwrap();
    let movement = MovementRuntime::new(
        map,
        Config {
            max_controllers: 1200,
            commands_per_tick: 1200,
            ..Config::default()
        },
    )
    .unwrap();
    let mut battle = BattleRuntime::with_hit_capacity(
        movement,
        positions.len().max(16),
        CadenceGrace {
            maximum: 0,
            divisor: nz(10),
        },
        ChasePolicy {
            route_updates_per_step: 16,
            ..ChasePolicy::default()
        },
        512,
    )
    .unwrap();

    let mut ids = Vec::with_capacity(positions.len());
    for &(id, p, speed) in positions {
        let e = battle
            .attach(tok(id), p, speed, 200, nz(200), auto_profile())
            .unwrap();
        battle.configure_resource(tok(id), 200, 200).unwrap();
        battle
            .enable_components(tok(id), ComponentScope::Nearby)
            .unwrap();
        if id != 1 {
            battle.set_area_target(e, 1, id).unwrap();
        }
        ids.push(e);
    }
    (battle, ids)
}

fn hp(b: &BattleRuntime, e: EntityId) -> u32 {
    b.movement().world().health(e).unwrap().current
}

#[test]
fn cast_entity_weaves_active_attack_and_support_without_breaking_auto_attack_lock() {
    let (mut b, ids) = setup_arena(&[
        (1, pt(1000, 1000), 300),
        (2, pt(1300, 1000), 0),
        (3, pt(1000, 1300), 0),
    ]);
    let boss = ids[1];
    let add = ids[2];

    // Grant active single-target skill 10 and instant shield skill 11; keep skill 1 as auto-attack!
    let heavy_strike = AttackSkill {
        profile: TargetedAttack {
            skill: 10,
            timing_ms: CadenceTiming {
                cooldown: 1000,
                recovery: None,
            },
            windup_ms: 50,
            range: 800,
            damage: nz(35),
            require_sight: true,
        },
        area: None,
        resource_cost: 15,
        physical: None,
    };
    let shield_skill = ShieldSkill {
        id: 11,
        timing_ms: CadenceTiming {
            cooldown: 1500,
            recovery: None,
        },
        resource_cost: 10,
        duration_ms: Some(nz(3000)),
        profile: ShieldProfile::Absorb { capacity: nz(40) },
    };
    b.grant_skill(tok(1), BattleSkill::Attack(heavy_strike))
        .unwrap();
    b.grant_skill(tok(1), BattleSkill::Shield(shield_skill))
        .unwrap();

    // Lock auto-attack onto Boss (ids[1]) and step 1 tick (50ms into 100ms auto-attack windup).
    b.submit(tok(1), 1, BattleInput::Attack(boss)).unwrap();
    b.step().unwrap();
    assert_eq!(b.view(1).unwrap().target, Some(boss));
    assert!(b.view(1).unwrap().windup.is_some());
    assert_eq!(hp(&b, boss), 200);

    // Weave CastEntity(skill=10) onto secondary mob `add` (ids[2]) mid-auto-windup!
    let weave_receipt = b
        .submit_cast(
            tok(1),
            2,
            CastCommand::CastEntity {
                skill_id: 10,
                flags: 0,
                target: add,
            },
        )
        .unwrap();
    assert!(
        weave_receipt.cancelled_cast.is_some(),
        "uncommitted auto-attack windup should yield to explicit active cast"
    );
    assert_eq!(
        b.view(1).unwrap().target,
        Some(boss),
        "auto-attack lock on boss must be preserved"
    );

    // Another explicit cast while explicit skill windup is active must reject with Busy without disturbing lock.
    let busy_err = b.submit_cast(
        tok(1),
        3,
        CastCommand::CastEntity {
            skill_id: 10,
            flags: 0,
            target: boss,
        },
    );
    assert!(matches!(
        busy_err,
        Err(BattleError::Action(AttackActionError::Busy))
    ));
    assert_eq!(b.view(1).unwrap().target, Some(boss));

    // Next 50ms tick lands heavy_strike on `add` (200 -> 165).
    b.clear_feedback();
    b.step().unwrap();
    assert_eq!(hp(&b, add), 165);
    assert_eq!(hp(&b, boss), 200);
    assert_eq!(b.view(1).unwrap().target, Some(boss));

    // Weave instant Shield via CastEntity while staying locked on boss.
    b.submit_cast(
        tok(1),
        4,
        CastCommand::CastEntity {
            skill_id: 11,
            flags: 0,
            target: ids[0],
        },
    )
    .unwrap();
    assert!(b.movement().world().shield(ids[0]).unwrap().is_some());
    assert_eq!(b.view(1).unwrap().target, Some(boss));

    // Step forward until auto-attack cooldown recovers and verify automatic resumption on Boss!
    for _ in 0..12 {
        b.clear_feedback();
        b.step().unwrap();
    }
    assert!(
        hp(&b, boss) <= 190,
        "auto-attack must automatically resume hitting boss without re-issuing Attack(boss)"
    );
    assert_eq!(hp(&b, add), 165);

    // Preflight cooldown rejection on skill 10 must NOT cancel an active auto-attack windup:
    // Start a fresh arena where skill 10 is already on cooldown when auto-attack enters windup.
    let (mut b2, ids2) = setup_arena(&[(1, pt(1000, 1000), 300), (2, pt(1300, 1000), 0)]);
    b2.grant_skill(tok(1), BattleSkill::Attack(heavy_strike))
        .unwrap();
    b2.submit_cast(
        tok(1),
        1,
        CastCommand::CastEntity {
            skill_id: 10,
            flags: 0,
            target: ids2[1],
        },
    )
    .unwrap();
    b2.step().unwrap(); // lands heavy_strike (200 -> 165); skill 10 now on 1000ms cooldown
    assert_eq!(hp(&b2, ids2[1]), 165);
    b2.submit(tok(1), 2, BattleInput::Attack(ids2[1])).unwrap();
    b2.step().unwrap(); // 50ms into auto-attack windup
    let active_windup = b2.view(1).unwrap().windup.unwrap();
    let cd_err = b2.submit_cast(
        tok(1),
        3,
        CastCommand::CastEntity {
            skill_id: 10,
            flags: 0,
            target: ids2[1],
        },
    );
    assert!(matches!(
        cd_err,
        Err(BattleError::Action(AttackActionError::Cooldown))
    ));
    assert_eq!(
        b2.view(1).unwrap().windup,
        Some(active_windup),
        "rejected cooldown cast must not cancel ongoing auto-attack windup"
    );
}

#[test]
fn cast_point_executes_ground_circle_meteor_explosion_flight_and_empty_ground() {
    let (mut b, ids) = setup_arena(&[
        (1, pt(1000, 1000), 300),
        (2, pt(1250, 1000), 0), // Boss near hero
        (3, pt(1800, 1400), 0), // Pack mob A
        (4, pt(1900, 1440), 0), // Pack mob B
    ]);
    let boss = ids[1];
    let mob_a = ids[2];
    let mob_b = ids[3];

    let meteor = AttackSkill {
        profile: TargetedAttack {
            skill: 20,
            timing_ms: CadenceTiming {
                cooldown: 300,
                recovery: None,
            },
            windup_ms: 50,
            range: 2000,
            damage: nz(50),
            require_sight: true,
        },
        area: Some(AreaRule {
            shape: AreaShape::GroundCircle { radius: nz(180) },
            target_mask: 1,
            scale_per_mille: [1000, 800, 600, 400],
            overlap_direction: pt(1, 0),
        }),
        resource_cost: 20,
        physical: None,
    };
    let firebomb_attack = AttackSkill {
        profile: TargetedAttack {
            skill: 21,
            timing_ms: CadenceTiming {
                cooldown: 300,
                recovery: None,
            },
            windup_ms: 50,
            range: 2000,
            damage: nz(30),
            require_sight: true,
        },
        area: None,
        resource_cost: 20,
        physical: None,
    };
    let firebomb_flight = ProjectileRule {
        mode: ProjectileMode::Explosion { radius: nz(180) },
        ..ProjectileRule::single(nz(1000), 12, 1)
    };
    b.grant_skill(tok(1), BattleSkill::Attack(meteor)).unwrap();
    b.grant_skill(
        tok(1),
        BattleSkill::Projectile {
            attack: firebomb_attack,
            flight: firebomb_flight,
        },
    )
    .unwrap();

    // Lock onto boss, then drop GroundCircle meteor onto distant ground (1830, 1420).
    b.submit(tok(1), 1, BattleInput::Attack(boss)).unwrap();
    b.submit_cast(
        tok(1),
        2,
        CastCommand::CastPoint {
            skill_id: 20,
            flags: 0,
            aim: pt(1830, 1420),
        },
    )
    .unwrap();
    b.step().unwrap();

    // 2 targets in GroundCircle => 50 * 800 / 1000 = 40 damage each; boss untouched by meteor; lock intact!
    assert_eq!(hp(&b, mob_a), 160);
    assert_eq!(hp(&b, mob_b), 160);
    assert_eq!(b.view(1).unwrap().target, Some(boss));

    // Advance past meteor cooldown (300ms = 6 ticks), then cast GroundCircle on completely empty ground.
    for _ in 0..6 {
        b.clear_feedback();
        b.step().unwrap();
    }
    let boss_hp_before_empty = hp(&b, boss);
    b.submit_cast(
        tok(1),
        3,
        CastCommand::CastPoint {
            skill_id: 20,
            flags: 0,
            aim: pt(1200, 1800),
        },
    )
    .unwrap();
    b.clear_feedback();
    b.step().unwrap();
    assert!(b.impacts().is_empty());
    assert!(b.resolutions().iter().all(|r| r.result.is_ok()));
    assert_eq!(hp(&b, mob_a), 160);
    assert_eq!(hp(&b, mob_b), 160);
    assert_eq!(hp(&b, boss), boss_hp_before_empty);
    assert_eq!(b.view(1).unwrap().target, Some(boss));

    // Point-aimed Explosion projectile flies over boss directly to ground point (1830, 1420) and splashes mob_a & mob_b!
    b.submit_cast(
        tok(1),
        4,
        CastCommand::CastPoint {
            skill_id: 21,
            flags: 0,
            aim: pt(1830, 1420),
        },
    )
    .unwrap();
    for _ in 0..24 {
        b.clear_feedback();
        b.step().unwrap();
    }
    assert_eq!(hp(&b, mob_a), 130);
    assert_eq!(hp(&b, mob_b), 130);
    assert_eq!(b.view(1).unwrap().target, Some(boss));
}

#[test]
fn cast_direction_executes_piercing_shot_forward_cleave_and_capsule_ray_thrust() {
    let (mut b, ids) = setup_arena(&[
        (1, pt(1000, 1000), 300),
        (2, pt(900, 1300), 0),  // Northwest boss (strictly behind eastward ForwardHalf plane)
        (3, pt(1350, 1000), 0), // East line front
        (4, pt(1750, 1000), 0), // East line back
    ]);
    let boss = ids[1];
    let east_front = ids[2];
    let east_back = ids[3];

    let pierce_arrow = AttackSkill {
        profile: TargetedAttack {
            skill: 30,
            timing_ms: CadenceTiming {
                cooldown: 200,
                recovery: None,
            },
            windup_ms: 50,
            range: 1000,
            damage: nz(25),
            require_sight: true,
        },
        area: None,
        resource_cost: 10,
        physical: None,
    };
    let cleave = AttackSkill {
        profile: TargetedAttack {
            skill: 31,
            timing_ms: CadenceTiming {
                cooldown: 200,
                recovery: None,
            },
            windup_ms: 50,
            range: 500,
            damage: nz(30),
            require_sight: true,
        },
        area: Some(AreaRule {
            shape: AreaShape::ForwardHalf,
            target_mask: 1,
            scale_per_mille: [1000, 1000, 1000, 1000],
            overlap_direction: pt(1, 0),
        }),
        resource_cost: 10,
        physical: None,
    };
    let spear_thrust = AttackSkill {
        profile: TargetedAttack {
            skill: 32,
            timing_ms: CadenceTiming {
                cooldown: 200,
                recovery: None,
            },
            windup_ms: 50,
            range: 900,
            damage: nz(40),
            require_sight: true,
        },
        area: None,
        resource_cost: 10,
        physical: None,
    };

    b.grant_skill(
        tok(1),
        BattleSkill::Projectile {
            attack: pierce_arrow,
            flight: ProjectileRule {
                mode: ProjectileMode::Pierce,
                ..ProjectileRule::single(nz(1000), 16, 1)
            },
        },
    )
    .unwrap();
    b.grant_skill(tok(1), BattleSkill::Attack(cleave)).unwrap();
    b.grant_skill(tok(1), BattleSkill::Attack(spear_thrust))
        .unwrap();

    // Zero vector must reject cleanly.
    assert!(matches!(
        b.submit_cast(
            tok(1),
            1,
            CastCommand::CastDirection {
                skill_id: 30,
                flags: 0,
                dx: 0,
                dy: 0,
            },
        ),
        Err(BattleError::Runtime(RuntimeError::Direction))
    ));

    // Lock auto-attack north onto boss, then fire piercing arrow east (dx=1000, dy=0).
    b.submit(tok(1), 2, BattleInput::Attack(boss)).unwrap();
    b.submit_cast(
        tok(1),
        3,
        CastCommand::CastDirection {
            skill_id: 30,
            flags: 0,
            dx: 1000,
            dy: 0,
        },
    )
    .unwrap();
    for _ in 0..24 {
        b.clear_feedback();
        b.step().unwrap();
    }
    assert_eq!(hp(&b, east_front), 175);
    assert_eq!(hp(&b, east_back), 175);
    assert_eq!(b.view(1).unwrap().target, Some(boss));

    // Directional ForwardHalf cleave east hits east_front (within 500 range), not north boss!
    let boss_hp_before = hp(&b, boss);
    b.submit_cast(
        tok(1),
        4,
        CastCommand::CastDirection {
            skill_id: 31,
            flags: 0,
            dx: 500,
            dy: 0,
        },
    )
    .unwrap();
    b.clear_feedback();
    b.step().unwrap();
    assert_eq!(hp(&b, east_front), 145);
    assert_eq!(hp(&b, east_back), 175);
    assert_eq!(hp(&b, boss), boss_hp_before);
    assert_eq!(b.view(1).unwrap().target, Some(boss));

    // Directional single-target ray thrust east hits ONLY the first target (`east_front`) along the ray!
    b.submit_cast(
        tok(1),
        5,
        CastCommand::CastDirection {
            skill_id: 32,
            flags: 0,
            dx: 1000,
            dy: 0,
        },
    )
    .unwrap();
    b.clear_feedback();
    b.step().unwrap();
    assert_eq!(hp(&b, east_front), 105);
    assert_eq!(hp(&b, east_back), 175);
    assert_eq!(b.view(1).unwrap().target, Some(boss));
}

#[test]
fn hunter_three_stage_charge_scales_damage_and_range_with_mobile_and_stationary_move_buffers() {
    // --- Subcase A: Mobile Charge (50% movement speed) + Linear Hold Scaling ---
    let (mut b, ids) = setup_arena(&[
        (1, pt(1000, 1000), 400), // 400 u/s => 20 u/tick normal, 10 u/tick at 50% charge speed
        (2, pt(2050, 1060), 0),   // 1050 units east of hunter's post-walk position (1000, 1060)
    ]);
    let target = ids[1];

    let snipe = AttackSkill {
        profile: TargetedAttack {
            skill: 40,
            timing_ms: CadenceTiming {
                cooldown: 500,
                recovery: None,
            },
            windup_ms: 100,
            range: 1000, // Base range 1000; scaled to 1100 at 60% charge!
            damage: nz(20),
            require_sight: true,
        },
        area: None,
        resource_cost: 15,
        physical: None,
    };
    let mobile_rule = ChargeRule {
        min_hold_ms: 100,
        full_charge_ms: nz(500),
        max_hold_ms: nz(1500),
        min_damage_bps: 5_000,  // 0.5x
        max_damage_bps: 20_000, // 2.0x
        min_range_bps: 5_000,   // 0.5x
        max_range_bps: 15_000,  // 1.5x
        move_speed_bps: 5_000,  // 50% speed while charging
    };
    b.grant_skill(
        tok(1),
        BattleSkill::Projectile {
            attack: snipe,
            flight: ProjectileRule::single(nz(2000), 16, 1),
        },
    )
    .unwrap();
    b.configure_charge_rule(tok(1), 40, mobile_rule).unwrap();

    // Stage 1: Start charging at t=0ms, then walk north (+Y) while holding charge!
    b.submit_cast(
        tok(1),
        1,
        CastCommand::Charge {
            skill_id: 40,
            flags: 0,
            stage: ChargeStage::Start,
            aim: pt(2050, 1000),
        },
    )
    .unwrap();
    assert!(b.charge_state(1).unwrap().is_some());

    b.submit(tok(1), 2, BattleInput::Move(Input::Direction { x: 0, y: 32767 }))
        .unwrap();
    b.step().unwrap(); // t=50ms: moved +10 units in Y (50% of 20)
    assert_eq!(b.movement().view(1).unwrap().position, pt(1000, 1010));
    assert!(b.charge_state(1).unwrap().is_some());

    // Early release at 50ms (< min_hold_ms=100ms) rejects with Cooldown AND keeps charge alive!
    assert!(matches!(
        b.submit_cast(
            tok(1),
            3,
            CastCommand::Charge {
                skill_id: 40,
                flags: 0,
                stage: ChargeStage::Fire,
                aim: pt(2050, 1010),
            },
        ),
        Err(BattleError::Action(AttackActionError::Cooldown))
    ));
    assert!(b.charge_state(1).unwrap().is_some());

    // Step 5 more ticks -> t=300ms (60% of 500ms full charge); Y advances +50 -> (1000, 1060).
    for _ in 0..5 {
        b.step().unwrap();
    }
    assert_eq!(b.movement().view(1).unwrap().position, pt(1000, 1060));
    assert!(b.charge_state(1).unwrap().is_some());

    // Stage 3: Fire at (2050, 1060), distance = 1050 (> base 1000, <= scaled 1100)!
    // Scaled damage = 20 * (5000 + 15000*300/500) / 10000 = 20 * 14000 / 10000 = 28!
    b.submit_cast(
        tok(1),
        4,
        CastCommand::Charge {
            skill_id: 40,
            flags: 0,
            stage: ChargeStage::Fire,
            aim: pt(2050, 1060),
        },
    )
    .unwrap();
    assert!(b.charge_state(1).unwrap().is_none());

    // Next tick restores full 100% walk speed (+20 Y/tick -> 1080) while arrow flies east and hits for 28!
    b.step().unwrap();
    assert_eq!(
        b.movement().view(1).unwrap().position,
        pt(1000, 1080),
        "full walk speed must resume immediately after ChargeFire"
    );
    for _ in 0..15 {
        b.clear_feedback();
        b.step().unwrap();
    }
    assert_eq!(hp(&b, target), 200 - 28);

    // --- Subcase B: Stationary Charge (move_speed_bps = 0) Buffers Move and Flushes on Release/Cancel ---
    let (mut b2, ids2) = setup_arena(&[(1, pt(1000, 1000), 400), (2, pt(1600, 1000), 0)]);
    let stationary_rule = ChargeRule {
        move_speed_bps: 0,
        ..mobile_rule
    };
    b2.grant_skill(
        tok(1),
        BattleSkill::Projectile {
            attack: snipe,
            flight: ProjectileRule::single(nz(2000), 16, 1),
        },
    )
    .unwrap();
    b2.configure_charge_rule(tok(1), 40, stationary_rule)
        .unwrap();

    b2.submit_cast(
        tok(1),
        1,
        CastCommand::Charge {
            skill_id: 40,
            flags: 0,
            stage: ChargeStage::Start,
            aim: pt(1600, 1000),
        },
    )
    .unwrap();
    // Player presses walk north while anchored in stationary charge: must buffer without cancelling charge!
    b2.submit(tok(1), 2, BattleInput::Move(Input::Direction { x: 0, y: 32767 }))
        .unwrap();
    for _ in 0..10 {
        b2.step().unwrap(); // 500ms = 100% full charge => 2.0x damage = 40!
    }
    assert_eq!(
        b2.movement().view(1).unwrap().position,
        pt(1000, 1000),
        "stationary charge must hold exact anchor position"
    );
    assert_eq!(
        b2.charge_state(1).unwrap().unwrap().buffered_move,
        Some(Input::Direction { x: 0, y: 32767 })
    );

    // Fire full charge: arrow launches from (1000, 1000) at 0ms AND buffered northward move flushes in the same tick!
    b2.submit_cast(
        tok(1),
        3,
        CastCommand::Charge {
            skill_id: 40,
            flags: 0,
            stage: ChargeStage::Fire,
            aim: pt(1600, 1000),
        },
    )
    .unwrap();
    b2.step().unwrap();
    assert_eq!(
        b2.movement().view(1).unwrap().position,
        pt(1000, 1020),
        "buffered move must automatically flush upon ChargeFire"
    );
    for _ in 0..10 {
        b2.clear_feedback();
        b2.step().unwrap();
    }
    assert_eq!(hp(&b2, ids2[1]), 200 - 40);

    // --- Subcase C: ChargeCancel flushes buffered move; Stun aborts without flushing; OfflinePlayer retains rule ---
    for _ in 0..10 {
        b2.step().unwrap();
    }
    let anchor = b2.movement().view(1).unwrap().position;
    b2.submit(tok(1), 4, BattleInput::Move(Input::Stop)).unwrap();
    b2.step().unwrap();

    b2.submit_cast(
        tok(1),
        5,
        CastCommand::Charge {
            skill_id: 40,
            flags: 0,
            stage: ChargeStage::Start,
            aim: pt(1600, 1000),
        },
    )
    .unwrap();
    b2.submit(tok(1), 6, BattleInput::Move(Input::Direction { x: 32767, y: 0 }))
        .unwrap();
    b2.step().unwrap();
    assert_eq!(b2.movement().view(1).unwrap().position, anchor);
    b2.submit_cast(
        tok(1),
        7,
        CastCommand::Charge {
            skill_id: 40,
            flags: 0,
            stage: ChargeStage::Cancel,
            aim: pt(0, 0),
        },
    )
    .unwrap();
    b2.step().unwrap();
    assert_eq!(b2.movement().view(1).unwrap().position.x, anchor.x + 20);

    // Hard CC (Stun) aborts active charge and clears buffered move.
    b2.submit(tok(1), 8, BattleInput::Move(Input::Stop)).unwrap();
    b2.step().unwrap();
    let stun_anchor = b2.movement().view(1).unwrap().position;
    b2.submit_cast(
        tok(1),
        9,
        CastCommand::Charge {
            skill_id: 40,
            flags: 0,
            stage: ChargeStage::Start,
            aim: pt(1600, 1000),
        },
    )
    .unwrap();
    b2.submit(
        tok(1),
        10,
        BattleInput::Move(Input::Direction { x: 32767, y: 0 }),
    )
    .unwrap();
    b2.apply_control(
        ids2[1],
        tok(1),
        ControlSpec {
            kind: ControlKind::Stun,
            duration_ms: nz(200),
            move_bps: 0,
        },
        ControlInterruption::Pending,
    )
    .unwrap();
    for _ in 0..6 {
        b2.step().unwrap();
    }
    assert!(b2.charge_state(1).unwrap().is_none());
    assert_eq!(
        b2.movement().view(1).unwrap().position,
        stun_anchor,
        "stunned abort must not resurrect buffered move after stun expires"
    );

    // OfflinePlayer round-trip preserves configured ChargeRule.
    b2.revoke(tok(1)).unwrap();
    let offline = b2.retire_player(tok(1)).unwrap();
    let resumed_tok = ControlToken { id: 1, epoch: 2 };
    b2.attach(
        resumed_tok,
        offline.position,
        400,
        offline.health.current,
        offline.health.maximum,
        auto_profile(),
    )
    .unwrap();
    b2.restore_player(resumed_tok, &offline).unwrap();
    b2.submit_cast(
        resumed_tok,
        1,
        CastCommand::Charge {
            skill_id: 40,
            flags: 0,
            stage: ChargeStage::Start,
            aim: pt(1600, 1000),
        },
    )
    .unwrap();
    assert_eq!(
        b2.charge_state(1).unwrap().unwrap().rule,
        stationary_rule,
        "ChargeRule must survive retire_player -> resume_player"
    );

    // Holding past max_hold_ms (1500ms = 30 ticks) automatically expires charge and flushes buffered move!
    let pre_expire_pos = b2.movement().view(1).unwrap().position;
    b2.submit(
        resumed_tok,
        2,
        BattleInput::Move(Input::Direction { x: 0, y: -32767 }),
    )
    .unwrap();
    for _ in 0..30 {
        b2.step().unwrap();
    }
    assert!(b2.charge_state(1).unwrap().is_some());
    assert_eq!(b2.movement().view(1).unwrap().position, pre_expire_pos);
    b2.step().unwrap(); // tick at start=1500ms >= max_hold_ms expires charge & flushes move!
    assert!(b2.charge_state(1).unwrap().is_none());
    assert_eq!(
        b2.movement().view(1).unwrap().position,
        pt(pre_expire_pos.x, pre_expire_pos.y - 20)
    );
}

#[test]
fn zero_entity_projectiles_and_1000_monster_flattening_invariants_and_metrics() {
    // 1. Verify 32 concurrent flights create 0 World entities, 0 IS/IC rows, and 32 IP spatial components.
    let (mut b, ids) = setup_arena(&[
        (1, pt(1000, 1000), 200),
        (2, pt(1000, 1200), 200),
        (3, pt(1000, 1400), 200),
        (4, pt(1000, 1600), 200),
        (5, pt(3200, 1300), 0),
    ]);
    let mut volley = ProjectileVolley::burst(8, 0, 8).unwrap();
    for (idx, s) in [-420i16, -300, -180, -60, 60, 180, 300, 420]
        .into_iter()
        .enumerate()
    {
        volley.pellets[idx].sine = s;
    }
    let barrage_atk = AttackSkill {
        profile: TargetedAttack {
            skill: 50,
            timing_ms: CadenceTiming {
                cooldown: 1000,
                recovery: None,
            },
            windup_ms: 50,
            range: 3000,
            damage: nz(5),
            require_sight: true,
        },
        area: None,
        resource_cost: 0,
        physical: None,
    };
    let barrage_flight = ProjectileRule {
        mode: ProjectileMode::Pierce,
        volley,
        ..ProjectileRule::single(nz(800), 10, 8)
    };
    for caster in 1..=4u64 {
        b.grant_skill(
            tok(caster),
            BattleSkill::Projectile {
                attack: barrage_atk,
                flight: barrage_flight,
            },
        )
        .unwrap();
        b.submit_cast(
            tok(caster),
            1,
            CastCommand::CastPoint {
                skill_id: 50,
                flags: 0,
                aim: pt(3200, 1300),
            },
        )
        .unwrap();
    }
    b.step().unwrap(); // Windup completes at 50ms -> 32 flights in the air!
    b.step().unwrap();
    assert_eq!(b.active_projectiles(), 32);
    assert_eq!(
        b.movement().world().len(),
        ids.len(),
        "32 active projectiles must allocate 0 entities in World"
    );
    assert_eq!(b.movement().world().spatial_component_count(), 32);

    b.publish_components().unwrap();
    let view = ViewRect {
        min: pt(0, 0),
        max: pt(4096, 4096),
    };
    let mut is_frame = SpatialFrame::new(nz(256));
    is_frame.capture_incremental(b.movement().world()).unwrap();
    let mut is_sender = SyncSender::new(1);
    let mut is_replica = Replica::new(1);
    let is_bytes = is_sender.prepare(&is_frame, view).unwrap().unwrap().to_vec();
    is_replica.apply(&is_bytes).unwrap();
    assert_eq!(
        is_replica.states().len(),
        5,
        "IS wire carries 0 projectile entities"
    );

    let mut ic_frame = CombatFrame::new_milliseconds(nz(256));
    b.capture_combat(&mut ic_frame).unwrap();
    let mut ic_sender =
        CombatSyncSender::new_treatments_milliseconds(1, CombatSyncConfig::default()).unwrap();
    let mut ic_replica = CombatReplica::new_treatments_milliseconds(1);
    ic_sender.observe(&ic_frame, view).unwrap();
    let ic_bytes = ic_sender.prepare().unwrap().unwrap().to_vec();
    ic_replica.apply(&ic_bytes).unwrap();
    assert_eq!(
        ic_replica.states().len(),
        5,
        "IC wire carries 0 projectile entities"
    );

    let mut ip_frame = ComponentFrame::new(nz(256));
    ip_frame.capture(b.movement().world()).unwrap();
    let mut selector = ComponentSelector::new(None);
    let rows = selector.select(&ip_frame, view).unwrap();
    assert_eq!(
        rows.iter()
            .filter(|r| r.record.key.kind == ComponentKind::Projectile)
            .count(),
        32,
        "IP replicates all 32 projectile spatial projections"
    );

    for _ in 0..80 {
        b.clear_feedback();
        b.step().unwrap();
    }
    assert_eq!(b.active_projectiles(), 0);
    assert_eq!(b.movement().world().spatial_component_count(), 0);

    // 2. 1,000 stationary monsters + 2 active players: active_moving_controllers <= 2 & 0 idle component churn.
    let map = CollisionMap::new(pt(0, 0), nz(128), nz(128), nz(256)).unwrap();
    let movement = MovementRuntime::new(
        map,
        Config {
            max_controllers: 1024,
            commands_per_tick: 1024,
            ..Config::default()
        },
    )
    .unwrap();
    let mut crowded = BattleRuntime::with_hit_capacity(
        movement,
        1002,
        CadenceGrace {
            maximum: 0,
            divisor: nz(10),
        },
        ChasePolicy::default(),
        1024,
    )
    .unwrap();
    for id in 1..=1002u64 {
        let px = 256 + ((id % 40) as i32) * 192;
        let py = 256 + ((id / 40) as i32) * 192;
        let speed = if id <= 2 { 320 } else { 0 };
        let e = crowded
            .attach(tok(id), pt(px, py), speed, 500, nz(500), auto_profile())
            .unwrap();
        crowded
            .enable_components(tok(id), ComponentScope::Nearby)
            .unwrap();
        if id > 2 {
            crowded.set_area_target(e, 1, id).unwrap();
        }
    }
    assert_eq!(crowded.movement().active_moving_controllers(), 0);

    // Initial component publish & wire ack for all 1,002 actors.
    crowded.publish_components().unwrap();
    let full_view = ViewRect {
        min: pt(0, 0),
        max: pt(16384, 16384),
    };
    let mut comp_frame = ComponentFrame::new(nz(512));
    comp_frame.capture(crowded.movement().world()).unwrap();
    let mut comp_sender = ComponentSender::new_with_definitions(9, None);
    let mut comp_rep = ComponentReplica::new_with_definitions(9);
    let init_pkt = comp_sender
        .prepare(&comp_frame, full_view)
        .unwrap()
        .unwrap()
        .to_vec();
    let init_ack = comp_rep.apply(&init_pkt).unwrap().acknowledgement();
    comp_sender.acknowledge_packet(&init_ack).unwrap();

    // Move only players 1 and 2; send KeepAlive for monster 3.
    crowded
        .submit(
            tok(1),
            1,
            BattleInput::Move(Input::Direction { x: 32767, y: 0 }),
        )
        .unwrap();
    crowded
        .submit(
            tok(2),
            1,
            BattleInput::Move(Input::Direction { x: 0, y: 32767 }),
        )
        .unwrap();
    crowded
        .submit(tok(3), 1, BattleInput::Move(Input::KeepAlive))
        .unwrap();

    let mut inc_spatial = SpatialFrame::new(nz(256));
    inc_spatial
        .capture_incremental(crowded.movement().world())
        .unwrap();
    let mut full_spatial = SpatialFrame::new(nz(256));
    full_spatial.capture(crowded.movement().world()).unwrap();

    let mut step_total_ns = 0u128;
    let mut inc_cap_ns = 0u128;
    let mut full_cap_ns = 0u128;
    for _ in 0..15 {
        crowded.clear_feedback();
        let t_step = Instant::now();
        let rep = crowded.step().unwrap();
        step_total_ns += t_step.elapsed().as_nanos();
        assert_eq!(rep.moved, 2);
        assert_eq!(crowded.movement().active_moving_controllers(), 2);

        crowded.publish_components().unwrap();
        comp_frame.capture(crowded.movement().world()).unwrap();
        assert!(
            comp_sender.prepare(&comp_frame, full_view).unwrap().is_none(),
            "2 moving players + KeepAlive with unchanged components must emit 0 IP component deltas"
        );

        let t_inc = Instant::now();
        let updated = inc_spatial
            .capture_incremental(crowded.movement().world())
            .unwrap();
        inc_cap_ns += t_inc.elapsed().as_nanos();
        assert_eq!(updated, 2);

        let t_full = Instant::now();
        full_spatial.capture(crowded.movement().world()).unwrap();
        full_cap_ns += t_full.elapsed().as_nanos();
    }

    println!(
        "WAVE2_RUNTIME_FLATTENING_METRICS {{\"controllers\":1002,\"active_movers\":2,\"ticks\":15,\"step_avg_us\":{},\"inc_spatial_total_ns\":{inc_cap_ns},\"full_spatial_total_ns\":{full_cap_ns},\"is_32_proj_bytes\":{},\"ic_32_proj_bytes\":{}}}",
        (step_total_ns / 15) / 1000,
        is_bytes.len(),
        ic_bytes.len()
    );
}

#[test]
fn cast_entity_single_target_heal_weaves_during_auto_attack_windup_and_forwards_requested_target() {
    struct TargetedHealPolicy {
        allowed: bool,
        fallback_target: EntityId,
        last_requested: Option<EntityId>,
        commits: Vec<TreatmentCommit>,
    }
    impl InteractionPolicy for TargetedHealPolicy {
        fn permits(&self, _: &World, _: Interaction) -> bool {
            true
        }
        fn treatment(
            &mut self,
            _: &World,
            req: ApplicationTreatmentRequest,
        ) -> Result<ApplicationTreatment, DamageRuleRejected> {
            self.last_requested = req.requested_target;
            if !self.allowed {
                return Err(DamageRuleRejected);
            }
            Ok(ApplicationTreatment {
                target: req.requested_target.unwrap_or(self.fallback_target),
                amount: 70,
                shield: None,
            })
        }
        fn prepare_treatment_feedback(&mut self, w: &World, c: TreatmentCommit) -> bool {
            assert_eq!(w.health(c.target).unwrap().current + c.amount, c.remaining);
            true
        }
        fn committed_treatment(&mut self, w: &World, c: TreatmentCommit) {
            assert_eq!(w.health(c.target).unwrap().current, c.remaining);
            self.commits.push(c);
        }
    }

    let (mut b, ids) = setup_arena(&[
        (1, pt(1000, 1000), 300), // Priest
        (2, pt(1250, 1000), 0),   // Boss (locked auto-attack target)
        (3, pt(1100, 1100), 0),   // Ally A (explicit CastEntity heal target)
        (4, pt(950, 1100), 0),    // Ally B (lower HP decoy fallback)
    ]);
    let boss = ids[1];
    let ally_a = ids[2];
    let ally_b = ids[3];

    // Damage Ally A to 80/200 and Ally B to 60/200.
    b.apply_trusted_damage(tok(3), 120).unwrap();
    b.apply_trusted_damage(tok(4), 140).unwrap();
    b.clear_feedback();
    assert_eq!(hp(&b, ally_a), 80);
    assert_eq!(hp(&b, ally_b), 60);

    b.grant_skill(
        tok(1),
        BattleSkill::Treatment(TreatmentSkill {
            id: 77,
            resource_cost: 20,
            timing_ms: CadenceTiming {
                cooldown: 300,
                recovery: None,
            },
        }),
    )
    .unwrap();
    b.grant_skill(
        tok(1),
        BattleSkill::Attack(AttackSkill {
            profile: TargetedAttack {
                skill: 88,
                timing_ms: CadenceTiming {
                    cooldown: 500,
                    recovery: None,
                },
                windup_ms: 100,
                range: 800,
                damage: nz(25),
                require_sight: true,
            },
            area: None,
            resource_cost: 10,
            physical: None,
        }),
    )
    .unwrap();

    let mut policy = TargetedHealPolicy {
        allowed: false,
        fallback_target: ally_b,
        last_requested: None,
        commits: Vec::new(),
    };

    // Start auto-attack on Boss and step 50ms into uncommitted 100ms auto-attack windup.
    b.submit_with_policy(tok(1), 1, BattleInput::Attack(boss), &mut policy)
        .unwrap();
    b.step_with_policy(&mut policy).unwrap();
    let ongoing_auto = b.view(1).unwrap().windup.expect("auto-attack windup active");
    assert_eq!(b.view(1).unwrap().target, Some(boss));

    // Preflight policy denial during auto-attack windup MUST NOT cancel the ongoing auto-attack windup!
    let denied = b.submit_cast_with_policy(
        tok(1),
        2,
        CastCommand::CastEntity {
            skill_id: 77,
            flags: 0,
            target: ally_a,
        },
        &mut policy,
    );
    assert!(matches!(denied, Err(BattleError::PolicyDenied)));
    assert_eq!(policy.last_requested, Some(ally_a));
    assert_eq!(
        b.view(1).unwrap().windup,
        Some(ongoing_auto),
        "failed preflight instant heal must not cancel ongoing auto-attack windup"
    );

    // Enable policy and weave CastEntity heal onto Ally A mid-auto-attack-windup!
    policy.allowed = true;
    let heal_receipt = b
        .submit_cast_with_policy(
            tok(1),
            3,
            CastCommand::CastEntity {
                skill_id: 77,
                flags: 0,
                target: ally_a,
            },
            &mut policy,
        )
        .unwrap();
    assert_eq!(heal_receipt.cancelled_cast, Some(ongoing_auto));
    assert_eq!(policy.last_requested, Some(ally_a));
    assert_eq!(hp(&b, ally_a), 150, "explicit target Ally A must be healed");
    assert_eq!(hp(&b, ally_b), 60, "fallback Ally B must stay untouched");
    assert_eq!(
        b.view(1).unwrap().target,
        Some(boss),
        "auto-attack target lock on Boss must remain intact"
    );
    let commit = policy.commits[0];
    assert!(matches!(
        b.timeline()[commit.timeline_index].kind,
        CombatFeedbackKind::Treatment {
            skill: 77,
            amount: 70,
            remaining: 150
        }
    ));

    // Explicit active skill windup (skill 88) MUST still reject instant CastEntity with Busy!
    for _ in 0..10 {
        b.clear_feedback();
        b.step_with_policy(&mut policy).unwrap();
    }
    assert!(
        hp(&b, boss) <= 190,
        "auto-attack must automatically resume hitting Boss after interleaved heal"
    );
    b.submit_cast_with_policy(
        tok(1),
        4,
        CastCommand::CastEntity {
            skill_id: 88,
            flags: 0,
            target: boss,
        },
        &mut policy,
    )
    .unwrap();
    assert!(matches!(
        b.submit_cast_with_policy(
            tok(1),
            5,
            CastCommand::CastEntity {
                skill_id: 77,
                flags: 0,
                target: ally_a,
            },
            &mut policy,
        ),
        Err(BattleError::Action(AttackActionError::Busy))
    ));
}

#[test]
fn death_during_charge_via_combat_and_trusted_damage_clears_speed_lock_and_buffered_move_on_revive() {
    let charge_skill = AttackSkill {
        profile: TargetedAttack {
            skill: 40,
            timing_ms: CadenceTiming {
                cooldown: 500,
                recovery: None,
            },
            windup_ms: 100,
            range: 1000,
            damage: nz(20),
            require_sight: true,
        },
        area: None,
        resource_cost: 10,
        physical: None,
    };
    let stationary_rule = ChargeRule {
        min_hold_ms: 100,
        full_charge_ms: nz(500),
        max_hold_ms: nz(1000),
        min_damage_bps: 10_000,
        max_damage_bps: 20_000,
        min_range_bps: 10_000,
        max_range_bps: 15_000,
        move_speed_bps: 0,
    };

    // --- Path A: Killed during stationary Charge by combat attack (`observe_action -> finish_death`) ---
    let (mut b, ids) = setup_arena(&[
        (1, pt(1000, 1000), 400), // Hunter (20 u/tick at 100% speed)
        (2, pt(1200, 1000), 0),   // Killer boss
    ]);
    b.grant_skill(tok(1), BattleSkill::Attack(charge_skill))
        .unwrap();
    b.configure_charge_rule(tok(1), 40, stationary_rule)
        .unwrap();
    b.bind(
        tok(2),
        TargetedAttack {
            skill: 1,
            timing_ms: CadenceTiming {
                cooldown: 500,
                recovery: None,
            },
            windup_ms: 50,
            range: 600,
            damage: nz(250),
            require_sight: true,
        },
    )
    .unwrap();

    b.submit_cast(
        tok(1),
        1,
        CastCommand::Charge {
            skill_id: 40,
            flags: 0,
            stage: ChargeStage::Start,
            aim: pt(1200, 1000),
        },
    )
    .unwrap();
    b.submit(tok(1), 2, BattleInput::Move(Input::Direction { x: 0, y: 32767 }))
        .unwrap();
    b.submit(tok(2), 1, BattleInput::Attack(ids[0])).unwrap();
    b.step().unwrap(); // Hunter killed at 50ms mid-charge!
    assert_eq!(b.view(1).unwrap().phase, BattlePhase::Dead);
    assert!(b.charge_state(1).unwrap().is_none());

    // Revive immediately (before 1000ms max_hold_ms): must NOT flush old buffered_move on timeout!
    b.revive(tok(1), nz(200)).unwrap();
    for _ in 0..25 {
        b.clear_feedback();
        b.step().unwrap();
    }
    assert_eq!(
        b.movement().view(1).unwrap().position,
        pt(1000, 1000),
        "pre-death buffered_move must never resurrect after revive or max_hold_ms"
    );

    // Fresh movement after revive must run at full 100% speed (+20 X/tick), not 0!
    b.submit(tok(1), 3, BattleInput::Move(Input::Direction { x: 32767, y: 0 }))
        .unwrap();
    b.step().unwrap();
    assert_eq!(b.movement().view(1).unwrap().position, pt(1020, 1000));

    // --- Path B: Killed during mobile Charge (50% speed) + buffered_move via `apply_trusted_damage` ---
    let (mut b2, _) = setup_arena(&[(1, pt(1000, 1000), 400), (2, pt(1500, 1000), 0)]);
    let mobile_rule = ChargeRule {
        move_speed_bps: 5_000,
        ..stationary_rule
    };
    b2.grant_skill(tok(1), BattleSkill::Attack(charge_skill))
        .unwrap();
    b2.configure_charge_rule(tok(1), 40, mobile_rule).unwrap();
    b2.submit_cast(
        tok(1),
        1,
        CastCommand::Charge {
            skill_id: 40,
            flags: 0,
            stage: ChargeStage::Start,
            aim: pt(1500, 1000),
        },
    )
    .unwrap();
    b2.submit(tok(1), 2, BattleInput::Move(Input::Direction { x: 0, y: 32767 }))
        .unwrap();
    b2.step().unwrap(); // +10 Y at 50% speed -> (1000, 1010)
    assert_eq!(b2.movement().view(1).unwrap().position, pt(1000, 1010));

    b2.apply_trusted_damage(tok(1), 500).unwrap();
    assert_eq!(b2.view(1).unwrap().phase, BattlePhase::Dead);
    assert!(b2.charge_state(1).unwrap().is_none());

    b2.revive(tok(1), nz(200)).unwrap();
    for _ in 0..25 {
        b2.clear_feedback();
        b2.step().unwrap();
    }
    assert_eq!(b2.movement().view(1).unwrap().position, pt(1000, 1010));

    b2.submit(tok(1), 3, BattleInput::Move(Input::Direction { x: 32767, y: 0 }))
        .unwrap();
    b2.step().unwrap();
    assert_eq!(
        b2.movement().view(1).unwrap().position,
        pt(1020, 1010),
        "revived hunter must move at 100% speed (+20 X/tick), not dead charge 50% (+10)"
    );
}
