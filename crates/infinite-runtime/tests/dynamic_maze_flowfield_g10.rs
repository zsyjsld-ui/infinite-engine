use std::num::{NonZeroU16, NonZeroU32};

use infinite_core::{
    CadenceGrace, CollisionMap, DEFAULT_TICK_MS, DynamicObstacleError, DynamicWorldObstacleError,
    GridPosition, MovementStatus, NavigationConfig, NavigationStatus, SHARED_GOAL_CAPACITY, World,
};
use infinite_runtime::{
    BattleInput, BattleRuntime, ChasePolicy, Config as MovementConfig, ControlToken, Input,
    MovementRuntime, Phase, TargetedAttack,
};

fn n32(v: u32) -> NonZeroU32 {
    NonZeroU32::new(v).unwrap()
}

fn n16(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v).unwrap()
}

#[test]
fn eight_registered_goals_reuse_shared_flowfields_across_sequential_spawns_without_thrashing() {
    let mut map = CollisionMap::new(GridPosition { x: 0, y: 0 }, n32(32), n32(32), n32(64)).unwrap();
    // Add an interior baffle wall leaving corridors at top and bottom so raycast doesn't bypass search.
    for y in 4..28 {
        map.set_blocked(15, y, true).unwrap();
    }
    map.prepare_navigation();

    let mut world = World::with_map_and_navigation_config(
        DEFAULT_TICK_MS,
        map,
        NavigationConfig::rpg_swarm(),
    )
    .unwrap();

    // Register 8 distinct goals simultaneously (e.g. 6 Gem TD checkpoints + 2 Athena base gates).
    let goals: Vec<GridPosition> = (0..SHARED_GOAL_CAPACITY)
        .map(|i| GridPosition {
            x: 28 * 64 + 32,
            y: (3 + i as i32 * 3) * 64 + 32,
        })
        .collect();
    for &g in &goals {
        assert!(world.register_shared_goal(g).unwrap());
    }

    // Spawn 64 creeps STRICTLY ONE BY ONE (1 creep per tick, cycling across all 8 goals!).
    // Previously: `navigation_jobs` had only 1 job per tick (`grouped == false`) AND `SharedGoals`
    // held only 2 slots, resulting in 0 shared hits!
    let mut creeps = Vec::with_capacity(64);
    let mut total_shared_hits = 0usize;
    for step in 0..64usize {
        let spawn_pos = GridPosition {
            x: (1 + (step % 4) as i32) * 64 + 32,
            y: (4 + ((step / 4) % 16) as i32) * 64 + 32,
        };
        let goal = goals[step % goals.len()];
        let e = world.spawn(spawn_pos).unwrap();
        world.queue_navigation(e, goal, n16(1600)).unwrap();
        creeps.push((e, goal));

        world.advance_tick().unwrap();
        total_shared_hits += world.last_navigation_progress().shared;
    }

    assert_eq!(
        world.cached_shared_goal_count(),
        8,
        "all 8 registered goals must remain warm in the 8-slot SharedGoals LRU"
    );
    assert!(
        total_shared_hits >= 56,
        "sequential 1-by-1 creep waves must hit SharedGoals flow-fields (got {total_shared_hits})"
    );

    for _ in 0..400 {
        world.advance_tick().unwrap();
        if creeps.iter().all(|&(e, g)| world.position(e).unwrap() == g) {
            break;
        }
    }
    for (e, g) in creeps {
        assert_eq!(world.position(e).unwrap(), g);
    }
}

#[test]
fn world_dynamic_obstacle_rejects_entity_trap_and_seal_while_selectively_rerouting_affected_lane() {
    let mut map = CollisionMap::new(GridPosition { x: 0, y: 0 }, n32(28), n32(24), n32(64)).unwrap();
    map.prepare_navigation();
    let mut world = World::with_map_and_navigation_config(
        DEFAULT_TICK_MS,
        map,
        NavigationConfig::rpg_swarm(),
    )
    .unwrap();

    let north_goal = GridPosition { x: 25 * 64 + 32, y: 3 * 64 + 32 };
    let south_goal = GridPosition { x: 25 * 64 + 32, y: 20 * 64 + 32 };
    world.register_shared_goal(north_goal).unwrap();
    world.register_shared_goal(south_goal).unwrap();

    let origins = [(1u32, 3u32), (1u32, 20u32)];
    let anchor_goals = [(25u32, 3u32), (25u32, 20u32)];

    let mut north_creeps = Vec::new();
    let mut south_creeps = Vec::new();
    for i in 0..20 {
        let nc = world
            .spawn(GridPosition {
                x: (1 + (i % 5)) * 64 + 32,
                y: (2 + (i / 5) % 3) * 64 + 32,
            })
            .unwrap();
        world.queue_navigation(nc, north_goal, n16(960)).unwrap();
        north_creeps.push(nc);

        let sc = world
            .spawn(GridPosition {
                x: (1 + (i % 5)) * 64 + 32,
                y: (19 + (i / 5) % 3) * 64 + 32,
            })
            .unwrap();
        world.queue_navigation(sc, south_goal, n16(960)).unwrap();
        south_creeps.push(sc);
    }

    // Advance 6 ticks so all 40 creeps are actively moving east!
    for _ in 0..6 {
        world.advance_tick().unwrap();
    }

    // 1. Attempting to build a 2x2 War3 tower overlapping a live creep's cell MUST fail atomically
    //    (even its open neighbour cells must roll back to unblocked!) and keep epoch intact!
    let c0_pos = world.position(north_creeps[0]).unwrap();
    let c0_cx = (c0_pos.x / 64) as u32;
    let c0_cy = (c0_pos.y / 64) as u32;
    let epoch_before = world.collision_geometry_epoch();
    let tower_2x2 = [
        (c0_cx.saturating_add(1), 0),
        (c0_cx.saturating_add(2), 0),
        (c0_cx.saturating_add(1), 1),
        (c0_cx, c0_cy),
    ];
    let trap_err = world
        .mutate_dynamic_obstacles_batch(&tower_2x2, true, &origins, &anchor_goals, 1024, false)
        .unwrap_err();
    assert!(matches!(trap_err, DynamicWorldObstacleError::EntityOccupiesCell(_)));
    assert_eq!(world.collision_geometry_epoch(), epoch_before);
    for &(tx, ty) in &tower_2x2 {
        assert!(
            !world.collision_map().unwrap().is_cell_blocked(tx, ty).unwrap(),
            "failed 2x2 tower placement must roll back every footprint cell cleanly"
        );
    }

    // 2. Build a vertical tower wall across ONLY the North lane (`x = 14, y = 0..=8`)!
    let mut total_replanned = 0usize;
    for y in 0..=8 {
        let rep = world
            .mutate_dynamic_obstacle(14, y, true, &origins, &anchor_goals, 1024, false)
            .unwrap();
        assert!(rep.changed);
        total_replanned += rep.replanned_autonomous_movers;
    }
    // Only North lane creeps (<= 20) crossed x=14, y=0..=8; ALL 20 South lane creeps were untouched!
    assert!((1..=20).contains(&total_replanned), "expected 1..=20 replanned, got {total_replanned}");
    for &sc in &south_creeps {
        assert_eq!(
            world.entity_state(sc).unwrap().navigation,
            NavigationStatus::Ready { target: south_goal },
            "south lane creeps must NOT be needlessly replanned by a north lane tower"
        );
    }

    // 3. Attempting to extend the wall all the way to y = 23 (sealing the map) MUST roll back!
    for y in 9..23 {
        world
            .mutate_dynamic_obstacle(14, y, true, &origins, &anchor_goals, 1024, false)
            .unwrap();
    }
    let epoch_pre_seal = world.collision_geometry_epoch();
    let seal_err = world
        .mutate_dynamic_obstacle(14, 23, true, &origins, &anchor_goals, 1024, false)
        .unwrap_err();
    assert_eq!(
        seal_err,
        DynamicWorldObstacleError::Topology(DynamicObstacleError::BlocksRequiredPath)
    );
    assert_eq!(world.collision_geometry_epoch(), epoch_pre_seal);

    // Re-open y = 12..23 so South lane stays open cleanly and verify every single step is wall-free!
    for y in 12..23 {
        world
            .mutate_dynamic_obstacle(14, y, false, &origins, &anchor_goals, 1024, false)
            .unwrap();
    }

    for _ in 0..500 {
        let prev_n: Vec<_> = north_creeps.iter().map(|&e| world.position(e).unwrap()).collect();
        let prev_s: Vec<_> = south_creeps.iter().map(|&e| world.position(e).unwrap()).collect();
        world.advance_tick().unwrap();
        let cmap = world.collision_map().unwrap();
        for (&e, from) in north_creeps.iter().zip(prev_n) {
            let to = world.position(e).unwrap();
            assert!(cmap.segment_is_clear(from, to), "north creep clipped newly built tower!");
            assert_ne!(world.movement_status(e).unwrap(), MovementStatus::Blocked);
        }
        for (&e, from) in south_creeps.iter().zip(prev_s) {
            let to = world.position(e).unwrap();
            assert!(cmap.segment_is_clear(from, to), "south creep clipped obstacle!");
        }
        if north_creeps.iter().all(|&e| world.position(e).unwrap() == north_goal)
            && south_creeps.iter().all(|&e| world.position(e).unwrap() == south_goal)
        {
            break;
        }
    }

    for &nc in &north_creeps {
        assert_eq!(world.position(nc).unwrap(), north_goal);
    }
    for &sc in &south_creeps {
        assert_eq!(world.position(sc).unwrap(), south_goal);
    }
}

#[test]
fn battle_runtime_controlled_actor_automatically_detours_around_mid_flight_barricade() {
    let mut map = CollisionMap::new(GridPosition { x: 0, y: 0 }, n32(20), n32(16), n32(64)).unwrap();
    map.prepare_navigation();

    let movement = MovementRuntime::new_with_navigation_config(
        map,
        MovementConfig::default(),
        NavigationConfig::rpg_swarm(),
    )
    .unwrap();
    let mut runtime = BattleRuntime::new(
        movement,
        64,
        CadenceGrace {
            maximum: 80,
            divisor: n32(10),
        },
        ChasePolicy::default(),
    )
    .unwrap();

    let token = ControlToken { id: 1, epoch: 1 };
    let attack = TargetedAttack {
        skill: 0,
        timing_ms: infinite_core::CadenceTiming {
            cooldown: 800,
            recovery: None,
        },
        windup_ms: 0,
        range: 256,
        damage: n32(10),
        require_sight: false,
    };
    let start = GridPosition { x: 2 * 64 + 32, y: 8 * 64 + 32 };
    let goal = GridPosition { x: 17 * 64 + 32, y: 8 * 64 + 32 };
    runtime.attach(token, start, 1280, 100, n32(100), attack).unwrap();

    runtime
        .submit(token, 1, BattleInput::Move(Input::RouteGoal(goal)))
        .unwrap();

    for _ in 0..5 {
        runtime.step().unwrap();
    }
    assert_eq!(runtime.movement().view(1).unwrap().phase, Phase::Running);

    // Drop a barricade wall right across the player's straight path (`x = 10, y = 3..=12`), leaving y=0..2 & 13..15 open!
    let mut controlled_invalidations = 0usize;
    for y in 3..=12 {
        let rep = runtime
            .mutate_dynamic_obstacle(10, y, true, &[(2, 8)], &[(17, 8)], 512, false)
            .unwrap();
        controlled_invalidations += rep.invalidated_controlled_movers;
    }
    assert_eq!(
        controlled_invalidations, 1,
        "player's active straight segment must be invalidated and re-queued automatically"
    );
    assert_eq!(runtime.movement().view(1).unwrap().phase, Phase::Waiting);

    for _ in 0..120 {
        let prev = runtime.movement().view(1).unwrap().position;
        runtime.step().unwrap();
        let cur = runtime.movement().view(1).unwrap().position;
        assert!(
            runtime
                .movement()
                .world()
                .collision_map()
                .unwrap()
                .segment_is_clear(prev, cur),
            "controlled player crossed dynamic barricade!"
        );
        if runtime.movement().view(1).unwrap().phase == Phase::Arrived {
            break;
        }
    }

    assert_eq!(runtime.movement().view(1).unwrap().phase, Phase::Arrived);
    let end_pos = runtime.movement().view(1).unwrap().position;
    let dx = (end_pos.x - goal.x).abs();
    let dy = (end_pos.y - goal.y).abs();
    assert!(dx <= 80 && dy <= 80, "player must arrive within arrival_radius of goal");
}
