//! Disconnect while dead, then reconnect via all three shard lifecycles.
use infinite_core::{CadenceGrace, CadenceTiming, CollisionMap, EntityId, GridPosition};
use infinite_runtime::{
    BattleInput, BattlePhase, BattleRuntime, ChasePolicy, Config, ControlToken, MovementRuntime,
    TargetedAttack,
};
use infinite_server::{
    battle_application::{BattleApplication, OwnerProjection},
    world_worker_pool::{BattleWorldShard, ManagedWorldShard},
};
use std::{
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

fn nz(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).unwrap()
}

struct App {
    held: bool,
    deaths: Arc<AtomicUsize>,
}
impl BattleApplication for App {
    fn can_spawn(&self, _: usize) -> bool {
        true
    }
    fn born(&mut self, _: &[EntityId]) -> Result<(), String> {
        Ok(())
    }
    fn joined(&mut self, _: u64, _: EntityId) -> Result<(), String> {
        Ok(())
    }
    fn projections(&self) -> &[OwnerProjection] {
        &[]
    }
    fn retain_disconnected(
        &mut self,
        _: &mut BattleRuntime,
        _: ControlToken,
        _: EntityId,
    ) -> Option<Instant> {
        self.held.then(|| Instant::now() + Duration::from_secs(60))
    }
    fn observe(&mut self, runtime: &BattleRuntime) -> Result<(), String> {
        for impact in runtime.impacts() {
            if impact.outcome.health.after.current == 0 {
                self.deaths.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(())
    }
}

#[test]
fn late_close_cannot_clear_death_or_detach_the_new_owner() {
    for (held, cold) in [(true, false), (false, false), (false, true)] {
        let map = CollisionMap::new(GridPosition::default(), nz(16), nz(16), nz(256)).unwrap();
        let movement = MovementRuntime::new(map, Config::default()).unwrap();
        let runtime = BattleRuntime::new(
            movement,
            4,
            CadenceGrace {
                maximum: 0,
                divisor: nz(10),
            },
            ChasePolicy {
                route_updates_per_step: 4,
                ..ChasePolicy::default()
            },
        )
        .unwrap();
        let deaths = Arc::new(AtomicUsize::new(0));
        let app = App {
            held,
            deaths: Arc::clone(&deaths),
        };
        let mut shard =
            BattleWorldShard::new(1, "rejoin", runtime, Box::new(app), 4, true).unwrap();
        shard.set_reconnect_grace(Duration::from_secs(60));
        let mut receivers = Vec::new();
        let mut join = |shard: &mut BattleWorldShard, token: ControlToken| {
            let (tx, rx) = mpsc::channel(128);
            receivers.push(rx);
            let attack = TargetedAttack {
                skill: 0,
                windup_ms: 25,
                damage: nz(10),
                range: 384,
                require_sight: true,
                timing_ms: CadenceTiming {
                    cooldown: 250,
                    recovery: None,
                },
            };
            let pos = GridPosition {
                x: 1024 + 128 * token.id as i32,
                y: 1024,
            };
            shard
                .attach_player(token.id, token, pos, 1600, nz(10), attack, tx)
                .unwrap()
                .0
        };
        let attacker = ControlToken { id: 1, epoch: 1 };
        let old = ControlToken { id: 2, epoch: 1 };
        let fresh = ControlToken { id: 2, epoch: 2 };
        join(&mut shard, attacker);
        let victim = join(&mut shard, old);
        shard
            .submit_battle_input(1, 1, BattleInput::Attack(victim))
            .unwrap();
        for tick in 1..=2 {
            shard.step_tick(tick, tick * 50, 256).unwrap();
        }
        assert_eq!(deaths.load(Ordering::Relaxed), 1);
        assert_eq!(shard.runtime().view(2).unwrap().phase, BattlePhase::Dead);
        if cold {
            assert!(
                shard
                    .detach_player_with_grace(2, Some(Duration::ZERO))
                    .unwrap()
            );
            assert_eq!(shard.offline_player_count(), 1);
        } else {
            assert!(shard.detach_session(old).unwrap());
            assert_eq!(shard.pending_retirement_count(), 1);
            assert_eq!(shard.runtime().view(2).unwrap().phase, BattlePhase::Dead);
        }
        let entity = join(&mut shard, fresh);
        assert_eq!(entity == victim, !cold);
        assert!(!shard.detach_session(old).unwrap());
        assert_eq!(shard.player_count(), 2);
        assert_eq!(shard.pending_retirement_count(), 0);
        assert_eq!(shard.offline_player_count(), 0);
        let runtime = shard.runtime_mut();
        assert_eq!(runtime.view(2).unwrap().token, fresh);
        assert_eq!(runtime.view(2).unwrap().phase, BattlePhase::Dead);
        assert_eq!(
            runtime.movement().world().health(entity).unwrap().current,
            0
        );
        runtime.submit(fresh, 1, BattleInput::CancelAttack).unwrap();
        assert_eq!(runtime.view(2).unwrap().phase, BattlePhase::Dead);
        runtime.revive(fresh, nz(1)).unwrap();
        assert_eq!(runtime.view(2).unwrap().phase, BattlePhase::Idle);
        for tick in 3..=12 {
            shard.step_tick(tick, tick * 50, 256).unwrap();
        }
        assert_eq!(deaths.load(Ordering::Relaxed), 1);
        assert_eq!(
            shard
                .runtime()
                .movement()
                .world()
                .health(entity)
                .unwrap()
                .current,
            1
        );
    }
}
