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
        let attack = TargetedAttack {
            damage: nz(10),
            skill: 0,
            windup_ms: windups[i],
            timing_ms: CadenceTiming {
                cooldown: 250,
                recovery: None,
            },
            range: 384,
            require_sight: true,
        };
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
