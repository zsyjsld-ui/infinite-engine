use infinite_core::{
    GridPosition, MAX_DATAGRAM_BASELINES, Replica, SpatialFrame, SyncSender, ViewRect, World,
};
use std::num::NonZeroU32;

fn exercise(compact: bool, steps: &[i32]) {
    let mut world = World::default();
    let at = |x| GridPosition { x, y: 8 };
    let entity = world.spawn(at(0)).unwrap();
    let view = ViewRect {
        min: GridPosition { x: 0, y: 0 },
        max: GridPosition { x: 2048, y: 2048 },
    };
    let mut frame = SpatialFrame::new(NonZeroU32::new(256).unwrap());
    let mut sender = SyncSender::new(7);
    sender.configure_bandwidth_v2(compact, None);
    sender.set_datagram_mode(true);
    let mut replica = Replica::new(7);
    replica.set_datagram_mode(true);
    frame.capture(&world).unwrap();
    let first = replica.apply(sender.prepare(&frame, view).unwrap().unwrap()).unwrap();
    sender.acknowledge_packet(&first.acknowledgement()).unwrap();

    // Deliver updates, but withhold the return path for the entire burst.
    let mut last = first;
    let mut resets = 0;
    for &x in steps {
        world.advance_tick().unwrap();
        world.set_position(entity, at(x)).unwrap();
        frame.capture(&world).unwrap();
        let packet = sender.prepare(&frame, view).unwrap().expect("position changed");
        resets += usize::from(packet[3] == 1);
        last = replica.apply(packet).unwrap();
        assert!(!last.duplicate, "lost baseline at x={x}");
        assert_eq!(replica.states()[0].position, at(x));
        assert!(sender.in_flight_count() <= 2);
    }
    assert!(resets <= steps.len() / MAX_DATAGRAM_BASELINES);
    sender.acknowledge_packet(&last.acknowledgement()).unwrap();
    assert_eq!(sender.in_flight_count(), 0);
    assert!(sender.prepare(&frame, view).unwrap().is_none());
}

#[test]
fn return_to_confirmed_position_supersedes_unacknowledged_excursion() {
    for compact in [false, true] {
        exercise(compact, &[1, 0]);
    }
}

#[test]
fn long_ack_gap_recovers_before_the_receiver_evicts_the_base() {
    let steps: Vec<_> = (1..=(MAX_DATAGRAM_BASELINES * 3) as i32).collect();
    for compact in [false, true] {
        exercise(compact, &steps);
    }
}
