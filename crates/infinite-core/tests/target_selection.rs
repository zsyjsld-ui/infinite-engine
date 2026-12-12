use infinite_core::{CollisionMap,GridPosition as P};use std::num::NonZeroU32;
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}

#[test]
fn route_targets_obey_components_and_reopen_after_edits() {
    let mut m = CollisionMap::new(P::default(), n(80), n(7), n(100)).unwrap();
    for y in 0..7 { m.set_blocked(5, y, true).unwrap(); }
    m.prepare_target_selection();
    let start = P { x: 150, y: 350 };
    let other = P { x: 7031, y: 347 };
    let shore = P { x: 450, y: 350 };
    assert_eq!(m.select_reachable_target(start, other, 24, false), None);
    assert_eq!(m.select_reachable_target(start, other, 24, true), Some(shore));
    assert_eq!(m.select_reachable_target(start, P { x: 636, y: 313 }, 3, false), Some(shore));
    m.set_blocked_incremental(5, 3, false).unwrap();
    assert_eq!(m.select_reachable_target(start, other, 0, true), Some(other));
    m.set_blocked_incremental(5, 3, true).unwrap();
    assert_eq!(m.select_reachable_target(start, other, 24, true), Some(shore));
    assert_eq!(m.select_reachable_target(start, other, 33, true), None);
}

#[test]
fn staggered_shores_use_the_logical_distance_and_stable_cell_order() {
    let mut m = CollisionMap::new_staggered_connected(P::default(), n(6), n(5), n(768), n(192)).unwrap();
    m.prepare_target_selection();
    let from = P { x: 768, y: 384 };
    let point = P { x: 780, y: 378 };
    assert_eq!(m.select_reachable_target(from, point, 0, false), Some(point));
    let far = P { x: i32::MAX, y: 384 };
    assert_eq!(m.select_reachable_target(from, far, 2, true), Some(P { x: 4224, y: 192 }));
}
#[test]
fn nearest_reachable_component_wins_over_closer_disconnected_cell(){
 let mut m=CollisionMap::new(P{x:0,y:0},n(12),n(12),n(100)).unwrap();for y in 0..12{m.set_blocked(6,y,true).unwrap();}
 m.prepare_target_selection();let s=P{x:150,y:550};let target=P{x:699,y:550};assert_eq!(m.select_nearby_target(s,target,2),Some(P{x:550,y:550}));
 assert_eq!(m.select_nearby_target(s,P{x:850,y:550},2),Some(P{x:850,y:550}),"legal target still needs ordinary navigation reachability");
 assert_eq!(m.select_nearby_target(s,target,0),None);
}
#[test]
fn ties_bounds_and_occupancy_invalidation_are_deterministic(){
 let mut m=CollisionMap::new(P{x:0,y:0},n(5),n(5),n(100)).unwrap();m.set_blocked(2,2,true).unwrap();m.prepare_target_selection();
 assert_eq!(m.select_nearby_target(P{x:50,y:50},P{x:250,y:250},1),Some(P{x:250,y:150}));
 assert_eq!(m.select_nearby_target(P{x:50,y:50},P{x:i32::MAX,y:i32::MIN},8),None);
 assert_eq!(m.select_nearby_target(P{x:50,y:50},P{x:250,y:250},33),None);
 m.set_blocked(2,1,true).unwrap();assert_eq!(m.select_nearby_target(P{x:50,y:50},P{x:250,y:250},1),None);
 m.prepare_target_selection();assert_eq!(m.select_nearby_target(P{x:50,y:50},P{x:250,y:250},1),Some(P{x:150,y:250}));
}
