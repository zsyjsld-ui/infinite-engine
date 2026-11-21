use std::num::{NonZeroU16, NonZeroU32};
use infinite_core::*;
use infinite_runtime::*;

fn nz(v: u32) -> NonZeroU32 {
    NonZeroU32::new(v).unwrap()
}

fn nz16(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v).unwrap()
}

fn tok(id: u64) -> ControlToken {
    ControlToken { id, epoch: 1 }
}

fn pt(x: i32, y: i32) -> GridPosition {
    GridPosition { x, y }
}

fn base_attack() -> TargetedAttack {
    TargetedAttack {
        skill: 1,
        timing_ms: CadenceTiming {
            cooldown: 400,
            recovery: None,
        },
        windup_ms: 100,
        range: 700,
        damage: nz(20),
        require_sight: true,
    }
}

fn make_arena(map: CollisionMap, actors: &[(u64, GridPosition, u16)]) -> (BattleRuntime, Vec<EntityId>) {
    let movement = MovementRuntime::new(map, Config::default()).unwrap();
    let mut b = BattleRuntime::with_hit_capacity(
        movement,
        actors.len().max(8),
        CadenceGrace {
            maximum: 0,
            divisor: nz(10),
        },
        ChasePolicy {
            route_updates_per_step: 8,
            ..ChasePolicy::default()
        },
        256,
    )
    .unwrap();
    let mut ids = Vec::with_capacity(actors.len());
    for &(id, p, speed) in actors {
        let e = b
            .attach(tok(id), p, speed, 200, nz(200), base_attack())
            .unwrap();
        b.configure_resource(tok(id), 150, 200).unwrap();
        b.enable_components(tok(id), ComponentScope::Nearby).unwrap();
        if id != 1 {
            b.set_area_target(e, 1, id).unwrap();
        }
        ids.push(e);
    }
    (b, ids)
}

#[test]
fn petrify_and_freeze_lock_movement_turning_and_interleaved_casts_and_roundtrip_wire() {
    let map = CollisionMap::new(pt(0, 0), nz(64), nz(64), nz(256)).unwrap();
    let (mut b, ids) = make_arena(
        map,
        &[
            (1, pt(1000, 1000), 400),
            (2, pt(1400, 1000), 0), // Medusa East (octant 0)
        ],
    );
    let hero = ids[0];
    let medusa = ids[1];

    // Grant active attack, ground AoE, and instant shield to test interleaved cast lock.
    let active_atk = AttackSkill {
        profile: TargetedAttack {
            skill: 10,
            timing_ms: CadenceTiming {
                cooldown: 300,
                recovery: None,
            },
            windup_ms: 50,
            range: 800,
            damage: nz(30),
            require_sight: true,
        },
        area: Some(AreaRule {
            shape: AreaShape::GroundCircle { radius: nz(120) },
            target_mask: 1,
            scale_per_mille: [1000; 4],
            overlap_direction: pt(1, 0),
        }),
        resource_cost: 10,
        physical: None,
    };
    let shield = ShieldSkill {
        id: 11,
        timing_ms: CadenceTiming {
            cooldown: 300,
            recovery: None,
        },
        resource_cost: 10,
        duration_ms: Some(nz(2000)),
        profile: ShieldProfile::Absorb { capacity: nz(50) },
    };
    b.grant_skill(tok(1), BattleSkill::Attack(active_atk)).unwrap();
    b.grant_skill(tok(1), BattleSkill::Shield(shield)).unwrap();

    // Default facing is South (octant 2). Attacking Medusa (east) turns hero to East (octant 0).
    assert_eq!(b.actor_facing_octant(1).unwrap(), 2);
    assert!(ControlKind::Petrify.is_hard());
    assert!(ControlKind::Petrify.locks_facing());
    assert!(ControlKind::Freeze.locks_facing());
    assert!(!ControlKind::Slow.is_hard());

    b.submit(tok(1), 1, BattleInput::Attack(medusa)).unwrap();
    b.step().unwrap(); // 50ms into windup, facing East (octant 0)
    assert_eq!(b.actor_facing_octant(1).unwrap(), 0);
    assert!(b.view(1).unwrap().windup.is_some());

    // Medusa petrifies hero for 200ms (4 ticks).
    let applied = b
        .apply_control(
            medusa,
            tok(1),
            ControlSpec {
                kind: ControlKind::Petrify,
                duration_ms: nz(200),
                move_bps: 0,
            },
            ControlInterruption::Pending,
        )
        .unwrap();
    assert_eq!(
        b.active_hard_control(1).unwrap(),
        Some((ControlKind::Petrify, applied.expires_at))
    );
    assert!(
        b.view(1).unwrap().windup.is_none(),
        "petrify must interrupt uncommitted windup"
    );

    // IC v9 and IP wire round-trip for ControlKind::Petrify!
    b.publish_components().unwrap();
    let view = ViewRect {
        min: pt(0, 0),
        max: pt(4096, 4096),
    };
    let mut ic_frame = CombatFrame::new_milliseconds(nz(256));
    b.capture_combat(&mut ic_frame).unwrap();
    let mut ic_sender =
        CombatSyncSender::new_treatments_milliseconds(1, CombatSyncConfig::default()).unwrap();
    let mut ic_replica = CombatReplica::new_treatments_milliseconds(1);
    ic_sender.observe(&ic_frame, view).unwrap();
    let ic_pkt = ic_sender.prepare().unwrap().unwrap().to_vec();
    ic_replica.apply(&ic_pkt).unwrap();
    let fb: Vec<_> = ic_replica.drain_feedback().collect();
    assert!(fb.iter().any(|e| matches!(
        e.kind,
        CombatFeedbackKind::ControlApplied {
            kind: ControlKind::Petrify,
            ..
        }
    )));

    let mut ip_frame = ComponentFrame::new(nz(256));
    ip_frame.capture(b.movement().world()).unwrap();
    let mut selector = ComponentSelector::new(Some(hero));
    let ip_rows = selector.select(&ip_frame, view).unwrap();
    assert!(
        ip_rows
            .iter()
            .any(|r| r.entity == hero && r.record.key.kind == ComponentKind::Effect && r.record.fields.get(6) == Some(9)),
        "ControlKind::Petrify must project as kind=9 (5 + 4) in IP Effect component"
    );

    // While petrified: turning, moving, and ALL interleaved casts (including instant shield) are locked!
    let anchor = b.movement().view(1).unwrap().position;
    assert!(matches!(
        b.set_actor_facing(tok(1), -1, 0),
        Err(BattleError::Controlled)
    ));
    assert!(matches!(
        b.submit_cast(tok(1), 2, CastCommand::Turn { dx: -1000, dy: 0 }),
        Err(BattleError::Controlled)
    ));
    assert!(matches!(
        b.submit(tok(1), 3, BattleInput::Move(Input::Direction { x: -32767, y: 0 })),
        Err(BattleError::Controlled)
    ));
    assert!(matches!(
        b.submit_cast(
            tok(1),
            4,
            CastCommand::CastPoint {
                skill_id: 10,
                flags: 0,
                aim: pt(1400, 1000),
            }
        ),
        Err(BattleError::Controlled)
    ));
    assert!(matches!(
        b.submit_cast(
            tok(1),
            5,
            CastCommand::CastEntity {
                skill_id: 11,
                flags: 0,
                target: hero,
            }
        ),
        Err(BattleError::Controlled)
    ));
    assert_eq!(b.actor_facing_octant(1).unwrap(), 0, "facing must remain frozen East");
    assert!(b.movement().world().shield(hero).unwrap().is_none());

    // Step through the 200ms petrify window: position & facing stay frozen, then unlock cleanly on expiry!
    for _ in 0..4 {
        b.clear_feedback();
        b.step().unwrap();
    }
    assert_eq!(b.movement().view(1).unwrap().position, anchor);
    assert_eq!(b.actor_facing_octant(1).unwrap(), 0);
    assert!(b.active_hard_control(1).unwrap().is_none());

    // Now turning West (-X, octant 4) and casting instant shield succeed!
    b.submit_cast(tok(1), 6, CastCommand::Turn { dx: -1000, dy: 0 })
        .unwrap();
    assert_eq!(b.actor_facing_octant(1).unwrap(), 4);
    b.submit_cast(
        tok(1),
        7,
        CastCommand::CastEntity {
            skill_id: 11,
            flags: 0,
            target: hero,
        },
    )
    .unwrap();
    assert!(b.movement().world().shield(hero).unwrap().is_some());
}

#[test]
fn debuff_duration_bps_scales_boss_controls_and_hit_statuses_and_supports_full_immunity() {
    let map = CollisionMap::new(pt(0, 0), nz(64), nz(64), nz(256)).unwrap();
    let (mut b, ids) = make_arena(
        map,
        &[
            (1, pt(1000, 1000), 300),
            (2, pt(1300, 1000), 200), // Medusa with 0.5x debuff duration (5_000 bps)
            (3, pt(1300, 1200), 0),   // Altar totem with 0 bps (100% debuff immune)
        ],
    );
    b.configure_effect_work_limit(nz(256)).unwrap();
    b.set_debuff_duration_bps(tok(2), 5_000).unwrap();
    b.set_debuff_duration_bps(tok(3), 0).unwrap();
    assert_eq!(b.debuff_duration_bps(2).unwrap(), 5_000);
    assert_eq!(b.debuff_duration_bps(3).unwrap(), 0);

    let poison_strike = AttackSkill {
        profile: TargetedAttack {
            skill: 20,
            timing_ms: CadenceTiming {
                cooldown: 200,
                recovery: None,
            },
            windup_ms: 50,
            range: 800,
            damage: nz(15),
            require_sight: true,
        },
        area: None,
        resource_cost: 0,
        physical: None,
    };
    b.grant_skill(tok(1), BattleSkill::Attack(poison_strike))
        .unwrap();
    b.bind_hit_status(
        tok(1),
        20,
        HitStatus {
            key: 5,
            damage: nz(10),
            interval_ms: nz16(500),
            duration_ms: nz(2000), // Unscaled: 4 pulses (40 dmg); Medusa 0.5x => 1000ms = 2 pulses (20 dmg)!
        },
    )
    .unwrap();
    b.bind_hit_control(
        tok(1),
        20,
        HitControl {
            spec: ControlSpec {
                kind: ControlKind::Freeze,
                duration_ms: nz(600), // Medusa 0.5x => 300ms!
                move_bps: 0,
            },
            interruption: ControlInterruption::Pending,
        },
    )
    .unwrap();

    // Hit Medusa with poison_strike at t=50ms: Freeze expires at 50 + 300 = 350ms; Poison expires at 50 + 1000 = 1050ms!
    b.submit_cast(
        tok(1),
        1,
        CastCommand::CastEntity {
            skill_id: 20,
            flags: 0,
            target: ids[1],
        },
    )
    .unwrap();
    b.step().unwrap();
    assert_eq!(
        b.active_hard_control(2).unwrap(),
        Some((ControlKind::Freeze, Tick(350)))
    );
    assert_eq!(
        b.hit_status_feedback()[0].result.as_ref().unwrap().expires_at,
        Tick(1050)
    );

    // Step 6 ticks (to 350ms): Freeze expires at 350ms; step through 1200ms: exactly 2 poison pulses land (200 - 15 - 20 = 165)!
    for _ in 0..6 {
        b.clear_feedback();
        b.step().unwrap();
    }
    assert!(b.active_hard_control(2).unwrap().is_none());
    for _ in 0..20 {
        b.clear_feedback();
        b.step().unwrap();
    }
    assert_eq!(b.movement().world().health(ids[1]).unwrap().current, 165);

    // Hitting 100% debuff-immune totem (bps=0) deals full direct hit damage (15) while cleanly rejecting control & status with Immune!
    b.submit_cast(
        tok(1),
        2,
        CastCommand::CastEntity {
            skill_id: 20,
            flags: 0,
            target: ids[2],
        },
    )
    .unwrap();
    b.clear_feedback();
    b.step().unwrap();
    assert_eq!(b.movement().world().health(ids[2]).unwrap().current, 185);
    assert_eq!(
        b.hit_status_feedback()[0].result,
        Err(EffectError::Immune)
    );
    assert_eq!(
        b.hit_control_feedback()[0].result,
        Err(ControlFailure::Effect(EffectError::Immune))
    );
    assert_eq!(
        b.movement()
            .world()
            .effect_work_reservation()
            .unwrap()
            .held,
        0,
        "immune rejection must release all reserved effect work without leak"
    );

    // OfflinePlayer round-trip preserves debuff_duration_bps.
    b.revoke(tok(2)).unwrap();
    let saved = b.retire_player(tok(2)).unwrap();
    let tok2_new = ControlToken { id: 2, epoch: 2 };
    b.attach(
        tok2_new,
        saved.position,
        200,
        saved.health.current,
        saved.health.maximum,
        base_attack(),
    )
    .unwrap();
    b.restore_player(tok2_new, &saved).unwrap();
    assert_eq!(b.debuff_duration_bps(2).unwrap(), 5_000);
}

#[test]
fn composite_damage_lifesteal_mana_burn_and_wall_sliding_knockback_settle_atomically() {
    // Pure-integer logarithmic poison & elemental curve sanity check against reference math.
    let mitigation = CompositeMitigation {
        physical_curve: ArmorCurve {
            base: nz(1500),
            per_level: 0,
            armor_rate_bps: 10_000,
        },
        elemental_curve: ElementalCurve {
            reduction_per_point_bps: 50, // 0.5% per point
            max_reduction_bps: 8_000,    // 80% cap
        },
        poison_curve: PoisonCurve {
            log_scale: nz(1000),
            multiplier_bps: 5_000, // 50% Boss poison multiplier
        },
        ignore_defense_bps: 0,
    };
    let raw = DamageBreakdown {
        physical: 100,
        fire: 100,
        ice: 100,
        lightning: 0,
        poison: 200,
        true_damage: 10,
    };
    let resists = ElementalResistances {
        fire: 60,  // 30% reduction => 70
        ice: 200,  // capped at 80% => 20
        lightning: 0,
        poison: 0,
    };
    let settled = composite_damage(raw, 1500, 500, nz16(1), resists, mitigation).unwrap();
    // remaining_def = 1500 - 500 = 1000:
    // physical = round(100 * 1500 / (1500 + 1000)) = 60
    // poison = round(200 * 0.5 / (1 + ln(2))) = round(100 / 1.69314718) = 59
    assert_eq!(settled.physical, 60);
    assert_eq!(settled.fire, 70);
    assert_eq!(settled.ice, 20);
    assert_eq!(settled.lightning, 0);
    assert_eq!(settled.poison, 59);
    assert_eq!(settled.true_damage, 10);
    assert_eq!(settled.total(), 219);

    // Build arena with a solid vertical wall at cell x = 6 (world x in 1536..1792).
    let mut map = CollisionMap::new(pt(0, 0), nz(64), nz(64), nz(256)).unwrap();
    for cy in 0..16 {
        map.set_blocked(6, cy, true).unwrap();
    }
    let (mut b, ids) = make_arena(
        map,
        &[
            (1, pt(1100, 1024), 300),
            (2, pt(1420, 1024), 300), // 116 units west of wall at x=1536
        ],
    );
    // Damage attacker HP to 100/200 and spend attacker MP to 40/200 so lifesteal & mana drain are observable.
    b.apply_trusted_damage(tok(1), 100).unwrap();
    b.movement().world();
    b.configure_attributes(
        tok(1),
        CombatAttributes {
            attack: 80,
            break_power: 20,
            defense: 10,
            maximum_health: nz(200),
            maximum_resource: 200,
            level: nz16(10),
        },
    )
    .unwrap();
    b.clear_feedback();

    struct BossPkPolicy {
        breakdown: DamageBreakdown,
    }
    impl InteractionPolicy for BossPkPolicy {
        fn permits(&self, _: &World, _: Interaction) -> bool {
            true
        }
        fn resolve_hit_damage(
            &self,
            _: &World,
            _: Interaction,
            _: Option<CastImpact<'_>>,
            _: NonZeroU32,
        ) -> Result<(CastDamageQuote, Option<DamageBreakdown>), DamageRuleRejected> {
            Ok((
                CastDamageQuote {
                    damage: self.breakdown.non_zero_total().unwrap(),
                    hit_status_damage: None,
                },
                Some(self.breakdown),
            ))
        }
        fn resolve_hit_side_effects(
            &self,
            _: &World,
            _: Interaction,
            _: Option<CastImpact<'_>>,
            primary: DamageOutcome,
            breakdown: Option<DamageBreakdown>,
        ) -> HitSettlementExt {
            let dealt = primary.health.before.current - primary.health.after.current;
            HitSettlementExt {
                breakdown,
                source_recovery: HitRecovery {
                    health: dealt / 2, // 50% lifesteal
                    resource: 10,      // +10 flat stamina steal
                },
                target_resource_burn: 50, // burn 50 MP from target
                burn_to_source_bps: 5_000, // +50% of burned MP (+25 MP) restored to attacker
                displacement: Some(HitDisplacementSpec {
                    direction_x: 0,
                    direction_y: 0, // radial push away from attacker (+X toward wall at 1536)
                    distance: 400,  // wants +400 X, must clip safely before wall x=1536!
                    interrupt_cast: true,
                }),
            }
        }
    }

    // Put target (2) into an uncommitted 200ms windup, while attacker (1) hits at 50ms with basic auto-attack (`cast: None`)!
    b.bind(
        tok(1),
        TargetedAttack {
            windup_ms: 50,
            ..base_attack()
        },
    )
    .unwrap();
    b.bind(
        tok(2),
        TargetedAttack {
            windup_ms: 200,
            ..base_attack()
        },
    )
    .unwrap();

    let mut policy = BossPkPolicy {
        breakdown: DamageBreakdown {
            physical: 30,
            fire: 20,
            ice: 0,
            lightning: 0,
            poison: 10,
            true_damage: 0,
        }, // total 60
    };

    let rev_before = b.movement().view(2).unwrap().motion_revision;
    b.submit_with_policy(tok(2), 1, BattleInput::Attack(ids[0]), &mut policy)
        .unwrap();
    b.submit_with_policy(tok(1), 1, BattleInput::Attack(ids[1]), &mut policy)
        .unwrap();
    b.step_with_policy(&mut policy).unwrap();

    assert_eq!(b.impacts().len(), 1);
    let impact = b.impacts()[0];
    assert_eq!(impact.breakdown, Some(policy.breakdown));
    assert_eq!(impact.burned_resource, 50);
    assert_eq!(
        impact.recovered,
        HitRecovery {
            health: 30,   // 60 / 2 lifesteal
            resource: 35, // 10 flat + 50 * 0.5 mana drain
        }
    );
    assert_eq!(b.movement().world().health(ids[1]).unwrap().current, 140);
    assert_eq!(b.movement().world().resource(ids[1]).unwrap().current, 100);
    assert_eq!(b.movement().world().health(ids[0]).unwrap().current, 130);
    assert_eq!(b.movement().world().resource(ids[0]).unwrap().current, 185);

    // Verify wall-safe knockback clipped before cell 6 (x < 1536), advanced motion_revision, and interrupted target's windup!
    let disp = impact.displaced.expect("knockback outcome recorded");
    assert_eq!(disp.before, pt(1420, 1024));
    assert!(
        disp.after.x > 1420 && disp.after.x < 1536,
        "knockback must advance eastward and clip cleanly before wall x=1536, got {:?}",
        disp.after
    );
    assert!(
        b.movement()
            .world()
            .collision_map()
            .unwrap()
            .is_walkable(disp.after)
    );
    assert_eq!(disp.motion_revision, rev_before + 1);
    assert!(
        b.view(2).unwrap().windup.is_none(),
        "knockback with interrupt_cast=true must cancel target's uncommitted windup"
    );
    assert!(
        b.timeline()
            .iter()
            .any(|e| matches!(e.kind, CombatFeedbackKind::WindupCancelled { .. }) && e.attacker == ids[1])
    );
}

#[test]
fn non_interrupting_knockback_retires_goal_and_direction_without_leaking_mover_slot_or_cancelling_cast() {
    struct SoftPushPolicy;
    impl InteractionPolicy for SoftPushPolicy {
        fn permits(&self, _: &World, _: Interaction) -> bool {
            true
        }
        fn resolve_hit_side_effects(
            &self,
            _: &World,
            _: Interaction,
            _: Option<CastImpact<'_>>,
            _: DamageOutcome,
            breakdown: Option<DamageBreakdown>,
        ) -> HitSettlementExt {
            HitSettlementExt {
                breakdown,
                source_recovery: HitRecovery::default(),
                target_resource_burn: 0,
                burn_to_source_bps: 0,
                displacement: Some(HitDisplacementSpec {
                    direction_x: 1,
                    direction_y: 0,
                    distance: 120,
                    interrupt_cast: false,
                }),
            }
        }
    }

    let map = CollisionMap::new(pt(0, 0), nz(64), nz(64), nz(256)).unwrap();
    let (mut b, ids) = make_arena(
        map,
        &[
            (1, pt(1000, 1000), 400),
            (2, pt(1300, 1000), 400),
        ],
    );
    b.bind(
        tok(1),
        TargetedAttack {
            windup_ms: 20, // Hits mid-interval at 20ms!
            ..base_attack()
        },
    )
    .unwrap();
    b.bind(
        tok(2),
        TargetedAttack {
            windup_ms: 200,
            ..base_attack()
        },
    )
    .unwrap();

    // Subcase A: Target is navigating via `Input::Goal` when knocked back at 20ms with `interrupt_cast = false`.
    let mut policy = SoftPushPolicy;
    b.submit_with_policy(tok(2), 1, BattleInput::Move(Input::Goal(pt(1300, 2000))), &mut policy)
        .unwrap();
    b.step_with_policy(&mut policy).unwrap(); // Route ready & running northward
    assert_eq!(b.movement().active_moving_controllers(), 1);

    b.clear_feedback();
    b.submit_with_policy(tok(1), 1, BattleInput::Attack(ids[1]), &mut policy)
        .unwrap();
    b.step_with_policy(&mut policy).unwrap();
    let disp = b.impacts()[0].displaced.expect("displaced");
    let v2 = b.movement().view(2).unwrap();
    assert_eq!(v2.position, disp.after);
    assert_eq!(v2.input, Input::Stop);
    assert_eq!(v2.phase, Phase::Cancelled);
    assert_eq!(v2.processed_seq, v2.received_seq);
    assert_eq!(
        b.movement().active_moving_controllers(),
        0,
        "relocated Goal mover must not leak a moving_controllers slot"
    );

    // Subcase B: Target has uncommitted windup (or stationary charge + buffered_move) when knocked back with `interrupt_cast = false`.
    for _ in 0..8 {
        b.clear_feedback();
        b.step_with_policy(&mut policy).unwrap();
    }
    b.submit_with_policy(tok(2), 2, BattleInput::Attack(ids[0]), &mut policy)
        .unwrap();
    b.submit_with_policy(tok(1), 2, BattleInput::Attack(ids[1]), &mut policy)
        .unwrap();
    b.step_with_policy(&mut policy).unwrap();
    assert!(
        b.view(2).unwrap().windup.is_some(),
        "interrupt_cast=false must preserve target's uncommitted windup"
    );
}

#[test]
fn facing_lock_semantics_equal_deadline_priority_and_scaled_short_control_admission() {
    let mut w = World::default();
    w.use_millisecond_effects().unwrap();
    let a = w.spawn(pt(100, 100)).unwrap();
    let b_ent = w.spawn(pt(200, 100)).unwrap();
    w.configure_health(a, 100, nz(100)).unwrap();
    w.configure_health(b_ent, 100, nz(100)).unwrap();

    // Stun & Paralysis are hard controls, NOT facing-locking; Freeze & Petrify ARE facing-locking!
    w.apply_control_milliseconds(
        a,
        b_ent,
        ControlSpec {
            kind: ControlKind::Stun,
            duration_ms: nz(100),
            move_bps: 0,
        },
        0,
    )
    .unwrap();
    assert!(!w.is_facing_locked_milliseconds(b_ent, 50).unwrap());

    // Equal-deadline merge: Petrify (t=100..300) followed by Stun (t=150..300, expires=300) must retain Petrify!
    w.apply_control_milliseconds(
        a,
        b_ent,
        ControlSpec {
            kind: ControlKind::Petrify,
            duration_ms: nz(200),
            move_bps: 0,
        },
        100,
    )
    .unwrap();
    assert!(w.is_facing_locked_milliseconds(b_ent, 150).unwrap());
    w.apply_control_milliseconds(
        a,
        b_ent,
        ControlSpec {
            kind: ControlKind::Stun,
            duration_ms: nz(150),
            move_bps: 0,
        },
        150,
    )
    .unwrap();
    assert_eq!(
        w.active_hard_control_milliseconds(b_ent, 200).unwrap(),
        Some((ControlKind::Petrify, Tick(300)))
    );
    assert!(w.is_facing_locked_milliseconds(b_ent, 200).unwrap());

    // Non-bounded mode: 80ms hit-control scaled down to 40ms (<= 50ms) by 5000 bps resolves within the same 50ms step!
    let map = CollisionMap::new(pt(0, 0), nz(64), nz(64), nz(256)).unwrap();
    let (mut b, ids) = make_arena(
        map,
        &[
            (1, pt(1000, 1000), 300),
            (2, pt(1200, 1000), 200),
        ],
    );
    b.set_debuff_duration_bps(tok(2), 5_000).unwrap();
    let fast_hit = AttackSkill {
        profile: TargetedAttack {
            skill: 30,
            timing_ms: CadenceTiming {
                cooldown: 200,
                recovery: None,
            },
            windup_ms: 5,
            range: 500,
            damage: nz(10),
            require_sight: true,
        },
        area: None,
        resource_cost: 0,
        physical: None,
    };
    b.grant_skill(tok(1), BattleSkill::Attack(fast_hit)).unwrap();
    b.bind_hit_control(
        tok(1),
        30,
        HitControl {
            spec: ControlSpec {
                kind: ControlKind::Petrify,
                duration_ms: nz(80), // 80ms * 0.5 = 40ms -> expires at 5 + 40 = 45ms <= 50ms!
                move_bps: 0,
            },
            interruption: ControlInterruption::Pending,
        },
    )
    .unwrap();
    b.submit_cast(
        tok(1),
        1,
        CastCommand::CastEntity {
            skill_id: 30,
            flags: 0,
            target: ids[1],
        },
    )
    .unwrap();
    b.step().unwrap();
    assert!(b.timeline().iter().any(|e| matches!(
        e.kind,
        CombatFeedbackKind::ControlApplied {
            kind: ControlKind::Petrify,
            expires_at: Tick(45),
            ..
        }
    )));
    assert!(b.active_hard_control(2).unwrap().is_none());
}
