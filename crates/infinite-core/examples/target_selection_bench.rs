//! CPU time of an obstacle change and the next route selection.
//! Run with cargo run --release -p infinite-core --example target_selection_bench
use infinite_core::{CollisionMap, GridPosition};
use std::{hint::black_box, num::NonZeroU32, time::Instant};

fn main() {
    for side in [512, 1024] {
        for case in ["open", "bridge", "scattered"] {
            measure(side, case);
        }
    }
}

fn measure(side: u32, case: &str) {
    let n = |v| NonZeroU32::new(v).unwrap();
    let mut map = CollisionMap::new_staggered_connected(
        GridPosition::default(), n(side), n(side), n(768), n(192),
    ).unwrap();
    let mid = side / 2;
    if case == "bridge" {
        for y in 0..side {
            if y != mid {
                map.set_blocked(mid, y, true).unwrap();
            }
        }
    } else if case == "scattered" {
        // Retain an open strip on both sides of the changing obstacle.
        let mut seed = 42u32;
        for y in 0..side {
            for x in 0..side {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                if y.abs_diff(mid) > 2 && seed >> 30 == 0 {
                    map.set_blocked(x, y, true).unwrap();
                }
            }
        }
    }
    let point = |x: u32| GridPosition { x: (x * 768) as i32, y: (mid * 192) as i32 };
    let (start, goal) = (point(8), point(side - 8));
    let load = Instant::now();
    map.prepare_target_selection();
    let prepare = load.elapsed();
    let retained = map.navigation_cache_bytes();
    let mut total = Vec::new();
    let mut query = Vec::new();
    for i in 0..32 {
        let closed = i % 2 == 0;
        let t = Instant::now();
        map.set_blocked_incremental(mid, mid, closed).unwrap();
        let q = Instant::now();
        let hit = black_box(map.select_reachable_target(start, goal, 24, true)).unwrap();
        query.push(q.elapsed());
        total.push(t.elapsed());
        if case == "bridge" && closed {
            assert!(hit.x < point(mid).x);
        } else {
            assert_eq!(hit, goal);
        }
    }
    query.sort();
    total.sort();
    println!("{side}x{side} {case} prepared={prepare:?} cache_bytes={retained} query_p50={:?} edit_and_query_p50={:?} edit_and_query_p95={:?}",
        query[15], total[15], total[30]);
}
