use super::*;
use crate::GridPosition;
use std::num::NonZeroU32;

fn n(value: u32) -> NonZeroU32 {
    NonZeroU32::new(value).unwrap()
}

// Independent whole-map flood using the exact, uncached centre-edge predicate.
fn reference(map: &CollisionMap) -> Vec<u32> {
    let mut labels = vec![u32::MAX; (map.width * map.height) as usize];
    let mut queue = Vec::new();
    for seed in 0..map.width * map.height {
        if labels[seed as usize] != u32::MAX
            || map.is_cell_blocked(seed % map.width, seed / map.width).unwrap()
        {
            continue;
        }
        labels[seed as usize] = seed;
        queue.push(seed);
        while let Some(cell) = queue.pop() {
            for (dx, dy, _) in NAV_STEPS {
                let x = (i64::from(cell % map.width) + dx) as u32;
                let y = (i64::from(cell / map.width) + dy) as u32;
                if x >= map.width || y >= map.height || map.is_cell_blocked(x, y).unwrap() {
                    continue;
                }
                let next = y * map.width + x;
                if labels[next as usize] == u32::MAX && map.nav_edge_is_clear_uncached(cell, next) {
                    labels[next as usize] = seed;
                    queue.push(next);
                }
            }
        }
    }
    labels
}

fn check(map: &CollisionMap) {
    let expected = reference(map);
    let actual = map.target_labels().unwrap();
    let edges = map.navigation_edges.as_ref().unwrap();
    let mut ids = vec![u32::MAX; expected.len()];
    for (cell, &seed) in expected.iter().enumerate() {
        let x = cell as u32 % map.width;
        let y = cell as u32 / map.width;
        let mut mask = 0;
        for (direction, &(dx, dy, _)) in NAV_STEPS.iter().enumerate() {
            let nx = (i64::from(x) + dx) as u32;
            let ny = (i64::from(y) + dy) as u32;
            if seed != u32::MAX && nx < map.width && ny < map.height
                && !map.is_cell_blocked(nx, ny).unwrap()
                && map.nav_edge_is_clear_uncached(cell as u32, ny * map.width + nx)
            {
                mask |= 1 << direction;
            }
        }
        assert_eq!(edges[cell], mask, "cached edges at ({x}, {y})");
        let id = actual.component(cell as u32);
        if seed == u32::MAX {
            assert_eq!(id, u32::MAX);
        } else {
            assert_eq!(id, actual.component(seed), "split component at {cell}");
            let previous = &mut ids[id as usize];
            assert!(*previous == u32::MAX || *previous == seed, "merged components at {cell}");
            *previous = seed;
        }
    }
    let Some(seed) = expected.iter().copied()
        .find(|&s| s != u32::MAX && map.is_walkable(map.nav_center(s))) else { return };
    let start = map.nav_center(seed);
    for target in [
        GridPosition { x: i32::MAX, y: i32::MIN },
        GridPosition { x: i32::MIN, y: i32::MAX },
        GridPosition { x: 0, y: i32::MAX },
    ] {
        let best = (0..map.width * map.height)
            .filter(|&cell| expected[cell as usize] == seed && edges[cell as usize] != u8::MAX)
            .min_by_key(|&cell| {
                let p = map.nav_center(cell);
                let dx = i128::from(p.x) - i128::from(target.x);
                let dy = i128::from(p.y) - i128::from(target.y);
                (dx * dx + dy * dy, cell)
            });
        assert_eq!(
            map.select_reachable_target(start, target, 0, true),
            best.map(|cell| map.nav_center(cell)),
        );
    }
}

#[test]
fn random_edits_match_whole_map_flood_even_at_seams_and_partial_blocks() {
    let origin = GridPosition { x: -500, y: -1000 };
    let mut state = 7u32;
    let mut random = || {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        state >> 8
    };
    for (w, h) in [(67, 65), (1, 97), (65, 1), (32, 32), (33, 35)] {
        for mut map in [
            CollisionMap::new(origin, n(w), n(h), n(1)).unwrap(),
            CollisionMap::new(origin, n(w), n(h), n(3)).unwrap(),
            CollisionMap::new(origin, n(w), n(h), n(64)).unwrap(),
            CollisionMap::new_staggered(origin, n(w), n(h), n(48), n(12)).unwrap(),
            CollisionMap::new_staggered_connected(origin, n(w), n(h), n(48), n(12)).unwrap(),
        ] {
            let initial = map.blocked_bitset().to_vec();
            for y in 0..h {
                for x in 0..w {
                    if random() % 10 < 4 {
                        map.set_blocked(x, y, true).unwrap();
                    }
                }
            }
            map.prepare_target_selection();
            check(&map);
            for i in 0..6 {
                for _ in 0..9 {
                    let x = if i % 2 == 0 { (30 + random() % 5) % w } else { random() % w };
                    let y = if i % 2 == 1 { (30 + random() % 5) % h } else { random() % h };
                    let blocked = map.is_cell_blocked(x, y).unwrap();
                    map.set_blocked_incremental(x, y, !blocked).unwrap();
                }
                check(&map);
            }
            assert!(map.reset_blocked_from_bitset(&initial));
            check(&map);
        }
    }
}

#[test]
fn interior_edits_reuse_clean_blocks_and_empty_blocks_are_never_selected() {
    let mut map = CollisionMap::new(GridPosition::default(), n(128), n(64), n(10)).unwrap();
    for y in 0..32 {
        for x in 64..96 {
            map.set_blocked(x, y, true).unwrap();
        }
    }
    map.prepare_target_selection();
    let bytes = map.navigation_cache_bytes();
    check(&map);
    for x in 8..24 {
        map.set_blocked_incremental(x, 12, true).unwrap();
    }
    let index = map.target_components.as_ref().unwrap();
    assert!(index.merged.get().is_none());
    assert_eq!(index.blocks.iter().filter(|b| b.regions.get().is_none()).count(), 1);
    assert!(index.blocks[3].crossings.get().is_some());
    check(&map);
    assert!(map.navigation_cache_bytes() > bytes);
    for x in 8..24 {
        map.set_blocked_incremental(x, 12, false).unwrap();
    }
    check(&map);
    assert_eq!(map.navigation_cache_bytes(), bytes);
}

#[test]
fn shoreline_tie_at_the_exact_block_distance_uses_global_row_order() {
    let mut map = CollisionMap::new(GridPosition::default(), n(64), n(20), n(10)).unwrap();
    for (x, y) in [(31, 10), (30, 10), (31, 9)] {
        map.set_blocked(x, y, true).unwrap();
    }
    map.prepare_target_selection();
    let start = map.nav_center(0);
    let target = GridPosition { x: 315, y: 105 };
    // The first block offers (315, 115). The next block has a lower bound
    // exactly equal to that distance, and its candidate is one row earlier.
    assert_eq!(
        map.select_reachable_target(start, target, 0, true),
        Some(GridPosition { x: 325, y: 105 }),
    );
    map.set_blocked_incremental(32, 10, true).unwrap();
    assert_eq!(
        map.select_reachable_target(start, target, 0, true),
        Some(GridPosition { x: 315, y: 115 }),
    );
}

#[test]
fn opening_one_cell_in_a_solid_external_block_joins_only_its_neighbours() {
    let mut map = CollisionMap::new(GridPosition::default(), n(65), n(65), n(10)).unwrap();
    for y in 0..65 {
        for x in 0..65 {
            if (x, y) != (31, 31) && (x, y) != (33, 31) {
                map.set_blocked(x, y, true).unwrap();
            }
        }
    }
    map.prepare_target_selection();
    check(&map);
    for closed in [false, true, false] {
        map.set_blocked_incremental(32, 31, closed).unwrap();
        check(&map);
        let a = GridPosition { x: 315, y: 315 };
        let b = GridPosition { x: 335, y: 315 };
        assert_eq!(map.select_reachable_target(a, b, 0, false), (!closed).then_some(b));
    }
}

#[test]
fn every_three_by_three_pattern_matches_uncached_edges_and_components() {
    let origin = GridPosition::default();
    for mut map in [
        CollisionMap::new(origin, n(3), n(3), n(64)).unwrap(),
        CollisionMap::new_staggered_connected(origin, n(3), n(3), n(48), n(12)).unwrap(),
    ] {
        for pattern in 0..512u16 {
            assert_eq!(map.reset_blocked_from_bitset(&pattern.to_le_bytes()), pattern != 0);
            map.prepare_target_selection();
            check(&map);
        }
    }
}

#[test]
fn dense_sparse_and_repeated_batches_match_whole_map_on_unaligned_rows() {
    let origin = GridPosition { x: -100, y: -40 };
    for (w, h) in [(67, 65), (33, 7), (1, 67), (99, 1)] {
        for mut map in [
            CollisionMap::new(origin, n(w), n(h), n(1)).unwrap(),
            CollisionMap::new(origin, n(w), n(h), n(3)).unwrap(),
            CollisionMap::new(origin, n(w), n(h), n(32)).unwrap(),
            CollisionMap::new_staggered(origin, n(w), n(h), n(48), n(12)).unwrap(),
            CollisionMap::new_staggered_connected(origin, n(w), n(h), n(48), n(12)).unwrap(),
        ] {
            map.prepare_target_selection();
            let dense: Vec<_> = (0..h).flat_map(|y| (0..w.min(34)).map(move |x| (x, y))).collect();
            let mut state = 91u32;
            let mut scattered: Vec<_> = (0..w * h).filter_map(|_| {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                (state % 6 == 0).then_some(((state >> 8) % w, (state >> 16) % h))
            }).collect();
            scattered.extend([(w - 1, h - 1), (0, 0), (w - 1, h - 1)]);
            for batch in [&dense, &scattered] {
                let epoch = map.geometry_epoch();
                for (closed, changed, step) in [(true, true, 1), (true, false, 1), (false, true, 2)] {
                    assert_eq!(
                        map.try_set_blocked_batch_preserving_paths(batch, closed, &[], &[], 1),
                        Ok(changed),
                    );
                    assert_eq!(map.geometry_epoch(), epoch + step);
                    check(&map);
                }
            }
        }
    }
}

#[test]
fn rejected_batches_keep_existing_walls_edges_and_epoch() {
    use crate::{DynamicObstacleError as Error, DynamicWorldObstacleError, World};
    let mut map = CollisionMap::new(GridPosition::default(), n(67), n(35), n(10)).unwrap();
    map.set_blocked(32, 7, true).unwrap();
    map.prepare_target_selection();
    let before = map.blocked_bitset().to_owned();
    let epoch = map.geometry_epoch();
    let mut cells: Vec<_> = (0..35).map(|y| (32, y)).collect();
    cells.extend([(32, 6), (32, 7)]);
    for (limit, error) in [(1, Error::ValidationBudgetExceeded), (5000, Error::BlocksRequiredPath)] {
        assert_eq!(map.try_set_blocked_batch_preserving_paths(
            &cells, true, &[(1, 6)], &[(60, 6)], limit,
        ), Err(error));
        assert_eq!(map.geometry_epoch(), epoch);
        assert_eq!(map.blocked_bitset(), before);
        check(&map);
    }
    let mut world = World::with_map(n(50), map);
    let occupant = world.spawn(GridPosition { x: 325, y: 65 }).unwrap();
    assert_eq!(
        world.mutate_dynamic_obstacles_batch(&cells, true, &[], &[], 1, false),
        Err(DynamicWorldObstacleError::EntityOccupiesCell(occupant)),
    );
    let map = world.collision_map().unwrap();
    assert_eq!(map.geometry_epoch(), epoch);
    assert_eq!(map.blocked_bitset(), before);
    check(map);
}
