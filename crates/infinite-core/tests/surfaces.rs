use infinite_core::{
    surfaces::{SurfaceError, SurfaceGraph, SurfaceLink, SurfacePoint, MAX_SURFACE_LINKS},
    CollisionMap, GridPosition,
};
use std::num::NonZeroU32;

fn floor() -> CollisionMap {
    let n = |v| NonZeroU32::new(v).unwrap();
    let mut map = CollisionMap::new(GridPosition::default(), n(7), n(3), n(100)).unwrap();
    map.prepare_target_selection();
    map
}

fn at(surface: u32, x: i32) -> SurfacePoint {
    SurfacePoint { surface, position: GridPosition { x, y: 150 } }
}

fn stairs(id: u32, entry: SurfacePoint, arrival: SurfacePoint) -> SurfaceLink {
    SurfaceLink { id, entry, arrival, radius: 100 }
}

#[test]
fn overlap_does_not_grant_interaction_or_reverse_passage() {
    let mut floors = [floor(), floor()];
    let a = at(0, 150);
    let b = at(1, 150);
    let links = [stairs(9, a, b)];
    let graph = SurfaceGraph::new(&links).unwrap();
    let get = |id: u32| floors.get(id as usize);
    assert!(!SurfaceGraph::clear_sight(a, b, get));
    assert!(SurfaceGraph::clear_sight(a, at(0, 250), get));
    assert_eq!(graph.route(a, a, get), Some(vec![]));
    assert_eq!(graph.route(b, a, get), None);
    assert_eq!(graph.transfer(b, 9, get), None);
    assert_eq!(graph.transfer(at(0, 251), 9, get), None);
    assert_eq!(graph.transfer(at(0, 250), 9, get), Some(b));
    assert_eq!(graph.transfer(a, 8, get), None);
    assert_eq!(graph.transfer(a, 9, |_| None), None);
    floors[1].set_blocked_incremental(1, 1, true).unwrap();
    let get = |id: u32| floors.get(id as usize);
    assert_eq!(graph.transfer(a, 9, get), None);
    assert_eq!(graph.route(a, b, get), None);
}

#[test]
fn routing_revisits_other_islands_and_rechecks_walls() {
    let mut floors = [floor(), floor()];
    for y in 0..3 {
        floors[0].set_blocked_incremental(3, y, true).unwrap();
    }
    let a = at(0, 150);
    let b = at(0, 550);
    let links = [
        stairs(1, a, at(1, 150)),
        stairs(2, at(1, 550), b),
        stairs(3, a, at(1, 250)),
    ];
    let graph = SurfaceGraph::new(&links).unwrap();
    let get = |id: u32| floors.get(id as usize);
    assert_eq!(graph.route(a, b, get), Some(vec![1, 2]));
    assert_eq!(graph.route(b, a, get), None);
    assert!(!SurfaceGraph::clear_sight(a, b, get));
    let wide = [SurfaceLink { radius: u32::MAX, ..links[0] }];
    assert_eq!(SurfaceGraph::new(&wide).unwrap().transfer(b, 1, get), None);
    floors[0].set_blocked_incremental(3, 1, false).unwrap();
    assert_eq!(graph.route(a, b, |id| floors.get(id as usize)), Some(vec![]));
}

#[test]
fn invalid_or_ambiguous_links_fail_closed() {
    let link = stairs(1, at(0, 150), at(1, 150));
    assert_eq!(SurfaceGraph::new(&[link, link]).unwrap_err(), SurfaceError::DuplicateLink);
    assert_eq!(SurfaceGraph::new(&[link; MAX_SURFACE_LINKS + 1]).unwrap_err(), SurfaceError::TooManyLinks);
    assert_eq!(SurfaceGraph::new(&[stairs(0, at(0, 0), at(0, 1))]).unwrap_err(), SurfaceError::SameSurface);
}
