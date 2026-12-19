//! A battle clock, a generated empty field and three controlled actors. No
//! asset bundle, transport, game formulas, wall time or random AI is involved.
use infinite_core::{CadenceGrace, CadenceTiming, CollisionMap, EntityId, GridPosition};
use infinite_runtime::{
    BattleInput, BattlePhase, BattleRuntime, ChasePolicy, Config, ControlToken, Input,
    MovementRuntime, TargetedAttack,
};
use std::num::NonZeroU32;

fn nz(value: u32) -> NonZeroU32 {
    NonZeroU32::new(value).unwrap()
}

fn token(id: u64) -> ControlToken {
    ControlToken { id, epoch: 1 }
}

fn profile(windup_ms: u32) -> TargetedAttack {
    TargetedAttack {
        damage: nz(10),
        skill: 0,
        windup_ms,
        timing_ms: CadenceTiming {
            cooldown: 250,
            recovery: None,
        },
        range: 384,
        require_sight: true,
    }
}

fn arena(windups: [u32; 3]) -> (BattleRuntime, [EntityId; 3]) {
    let map = CollisionMap::new(GridPosition::default(), nz(16), nz(16), nz(256)).unwrap();
    let movement = MovementRuntime::new(map, Config::default()).unwrap();
    let mut runtime = BattleRuntime::new(
        movement,
        3,
        CadenceGrace {
            maximum: 0,
            divisor: nz(10),
        },
        ChasePolicy {
            route_updates_per_step: 3,
            ..ChasePolicy::default()
        },
    )
    .unwrap();
    let actors = std::array::from_fn(|i| {
        let attack = profile(windups[i]);
        let at = GridPosition {
            x: 1024 + 128 * i as i32,
            y: 1024,
        };
        runtime
            .attach(token(i as u64 + 1), at, 1600, 10, nz(10), attack)
            .unwrap()
    });
    (runtime, actors)
}

#[test]
fn concurrent_final_hits_and_retries_cannot_cross_the_revival_boundary() {
    // Exercise both sides of a tick boundary, ties, and reversed delivery.
    for delay in [1, 49, 50, 51, 99] {
        for stagger in [0, 1, 50] {
            for order in [[1, 3], [3, 1]] {
                let (mut battle, [first, victim, third]) = arena([delay, 170, delay + stagger]);
                for id in order {
                    let hit = BattleInput::Attack(victim);
                    assert!(!battle.submit(token(id), 1, hit).unwrap().duplicate);
                    assert!(battle.submit(token(id), 1, hit).unwrap().duplicate);
                }
                battle
                    .submit(token(2), 1, BattleInput::Attack(first))
                    .unwrap();
                for _ in 0..3 {
                    battle.step().unwrap();
                    if !battle.impacts().is_empty() {
                        break;
                    }
                    battle.clear_feedback();
                }
                let [impact] = battle.impacts() else {
                    panic!("expected exactly one lethal hit")
                };
                assert_eq!(impact.target, victim);
                assert!([first, third].contains(&impact.attacker));
                if stagger > 0 {
                    assert_eq!(impact.attacker, first);
                }
                assert_eq!(impact.outcome.health.after.current, 0);
                assert_eq!(battle.view(2).unwrap().phase, BattlePhase::Dead);
                battle.clear_feedback();
                battle.revive(token(2), nz(1)).unwrap();
                for id in order {
                    let retry = battle.submit(token(id), 1, BattleInput::Attack(victim));
                    assert!(retry.unwrap().duplicate);
                }
                // More than a full attack cycle: neither the late strike nor
                // the victim's own interrupted cast may cause a new impact.
                for _ in 0..9 {
                    battle.step().unwrap();
                    assert!(battle.impacts().is_empty(), "{delay} {stagger} {order:?}");
                    battle.clear_feedback();
                }
                let world = battle.movement().world();
                for (id, hp) in [(first, 10), (victim, 1), (third, 10)] {
                    assert_eq!(world.health(id).unwrap().current, hp);
                }
                // Revival did not leave the player frozen.
                let x = battle.movement().view(2).unwrap().position.x;
                let walk = BattleInput::Move(Input::Direction { x: 32767, y: 0 });
                battle.submit(token(2), 2, walk).unwrap();
                battle.step().unwrap();
                assert!(battle.movement().view(2).unwrap().position.x > x);
            }
        }
    }
}

// A reproducible schedule avoids using OS thread timing to select the winner.
#[test]
fn cutover_and_late_disconnects_agree_with_the_last_committed_hit() {
    let mut seed = 0x4793_88b1u32;
    let mut draw = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    let mut deaths = 0;
    for case in 0..256 {
        let windups = [1 + draw() % 190, 300, 1 + draw() % 190];
        let cut = draw() % 6;
        let (mut old, [first, victim, _]) = arena(windups);
        let order = if draw() & 1 == 0 { [1, 3] } else { [3, 1] };
        for id in order {
            let attack = BattleInput::Attack(victim);
            old.submit(token(id), 1, attack).unwrap();
            if draw() & 1 == 0 {
                assert!(old.submit(token(id), 1, attack).unwrap().duplicate);
            }
        }
        old.submit(token(2), 1, BattleInput::Attack(first)).unwrap();
        let mut hits = 0;
        for _ in 0..cut {
            old.step().unwrap();
            for impact in old.impacts() {
                assert_eq!(impact.target, victim);
                assert_eq!(impact.outcome.health.after.current, 0);
                hits += 1;
            }
            old.clear_feedback();
        }
        assert!(hits <= 1, "case {case}");
        deaths += hits;
        let dead = hits == 1;
        let hp = if dead { 0 } else { 10 };
        let original = token(2);
        let renewed = ControlToken { id: 2, epoch: 2 };
        old.revoke(original).unwrap();
        assert_eq!(
            old.view(2).unwrap().phase == BattlePhase::Dead,
            dead,
            "disconnect case {case}"
        );
        old.renew(renewed).unwrap();
        assert!(old.revoke(original).is_err());
        assert_eq!(
            old.view(2).unwrap().phase == BattlePhase::Dead,
            dead,
            "renew case {case}"
        );
        old.revoke(renewed).unwrap();
        let image = old.retire_player(renewed).unwrap();
        assert_eq!(image.health.current, hp, "case {case}");
        let successor = ControlToken { id: 2, epoch: 3 };
        let replacement = old
            .attach(successor, image.position, 1600, 10, nz(10), profile(1))
            .unwrap();
        assert_ne!(replacement, victim);
        // Reuse the same account and slot on a different world clock.
        let (mut next, _) = arena([1; 3]);
        next.despawn_attached(original).unwrap();
        let owner = next
            .attach(successor, image.position, 1600, hp, nz(10), profile(1))
            .unwrap();
        next.restore_player(successor, &image).unwrap();
        assert_eq!(
            next.view(2).unwrap().phase == BattlePhase::Dead,
            dead,
            "restore case {case}"
        );
        for stale in [original, renewed] {
            assert!(next.submit(stale, 2, BattleInput::Attack(first)).is_err());
            assert!(next.revoke(stale).is_err());
            assert!(old.retire_player(stale).is_err());
        }
        if dead {
            assert!(matches!(
                next.submit(successor, 1, BattleInput::Attack(first)),
                Err(infinite_runtime::BattleError::Dead)
            ));
            next.revive(successor, nz(1)).unwrap();
            assert!(matches!(
                next.submit(successor, 1, BattleInput::Attack(first)),
                Err(infinite_runtime::BattleError::Dead)
            ));
        }
        for _ in 0..10 {
            for world in [&mut old, &mut next] {
                world.step().unwrap();
                assert!(world.impacts().is_empty(), "stale impact case {case}");
                world.clear_feedback();
            }
        }
        assert_eq!(
            old.movement().world().health(replacement).unwrap().current,
            10
        );
        assert_eq!(
            next.movement().world().health(owner).unwrap().current,
            if dead { 1 } else { 10 }
        );
    }
    assert!(deaths > 0 && deaths < 256);
}
