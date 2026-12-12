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

#[test]
fn reduced_coordinate_rate_keeps_unacked_moves_and_sends_discontinuities_immediately() {
    for datagram in [false, true] {
        let mut world = World::default();
        let at = |x| GridPosition { x, y: 8 };
        let entity = world.spawn(at(0)).unwrap();
        let view = ViewRect { min: at(0), max: at(1024) };
        let mut frame = SpatialFrame::new(NonZeroU32::new(256).unwrap());
        let mut sender = SyncSender::new_compact_v3(6, None);
        let mut replica = Replica::new(6);
        sender.set_datagram_mode(datagram);
        replica.set_datagram_mode(datagram);
        sender.set_coordinate_stride(3);
        frame.capture(&world).unwrap();
        let start = replica.apply(sender.prepare(&frame, view).unwrap().unwrap()).unwrap();
        sender.acknowledge_packet(&start.acknowledgement()).unwrap();

        for tick in 1..=6 {
            world.advance_tick().unwrap();
            world.set_position(entity, at(tick * 7)).unwrap();
            frame.capture(&world).unwrap();
            let packet = sender.prepare(&frame, view).unwrap();
            if tick % 3 == 0 {
                let state = replica.apply(packet.unwrap()).unwrap();
                if !datagram || tick == 6 {
                    sender.acknowledge_packet(&state.acknowledgement()).unwrap();
                }
            } else {
                assert!(packet.is_none());
            }
            assert_eq!(replica.states()[0].position, at((tick / 3) * 21));
        }
        for x in [777, 2000, 100] {
            world.advance_tick().unwrap();
            world.relocate(entity, at(x)).unwrap();
            frame.capture(&world).unwrap();
            let state = replica.apply(sender.prepare(&frame, view).unwrap().unwrap()).unwrap();
            sender.acknowledge_packet(&state.acknowledgement()).unwrap();
            assert_eq!(replica.states().len(), usize::from(x <= 1024));
            if x <= 1024 { assert_eq!(replica.states()[0].position, at(x)); }
        }
        sender.set_coordinate_stride(1);
        world.advance_tick().unwrap();
        world.set_position(entity, at(101)).unwrap();
        frame.capture(&world).unwrap();
        replica.apply(sender.prepare(&frame, view).unwrap().unwrap()).unwrap();
        assert_eq!(replica.states()[0].position, at(101));
    }
}

#[test]
fn delayed_reset_after_history_eviction_only_repeats_the_latest_ack() {
    use infinite_core::{MAX_MOTION_WINDOW_PACKETS, SyncError};

    for compact in [false, true] {
        let at = |x| GridPosition { x, y: 8 };
        let view = ViewRect { min: at(0), max: at(2048) };
        let mut world = World::default();
        let entity = world.spawn(at(0)).unwrap();
        let mut frame = SpatialFrame::new(NonZeroU32::new(256).unwrap());
        let mut sender = SyncSender::new(19);
        sender.configure_bandwidth_v2(compact, None);
        sender.set_datagram_mode(true);
        let mut replica = Replica::new(19);
        replica.set_datagram_mode(true);
        frame.capture(&world).unwrap();
        let first = sender.prepare(&frame, view).unwrap().unwrap().to_vec();
        let mut latest = replica.apply(&first).unwrap();
        // Keep the return path silent. A reset can be retried on the reliable
        // path after newer datagrams have displaced it from the duplicate cache.
        for x in 1..=MAX_MOTION_WINDOW_PACKETS as i32 + 2 {
            world.advance_tick().unwrap();
            world.set_position(entity, at(x)).unwrap();
            frame.capture(&world).unwrap();
            latest = replica.apply(sender.prepare(&frame, view).unwrap().unwrap()).unwrap();
        }
        let before = replica.states().to_vec();
        let repeat = replica.apply(&first).unwrap();
        assert!(repeat.duplicate);
        assert_eq!(repeat.acknowledgement(), latest.acknowledgement());
        assert_eq!(repeat.tick, latest.tick);
        assert_eq!(replica.states(), before);

        let mut foreign = first.clone();
        foreign[4] ^= 1;
        assert_eq!(replica.apply(&foreign), Err(SyncError::WrongStream));
        let mut conflicting = first;
        conflicting[12..20].copy_from_slice(&latest.sequence.to_le_bytes());
        assert_eq!(replica.apply(&conflicting), Err(SyncError::OutOfOrder));
        sender.acknowledge_packet(&repeat.acknowledgement()).unwrap();
        assert_eq!(sender.in_flight_count(), 0);
    }
}

#[test]
fn burst_cadence_keeps_unconfirmed_relocations_immediate() {
    let at = |x| GridPosition { x, y: 8 };
    let view = ViewRect { min: at(0), max: at(1024) };
    let mut world = World::default();
    let entity = world.spawn(at(0)).unwrap();
    let mut frame = SpatialFrame::new(NonZeroU32::new(256).unwrap());
    let mut sender = SyncSender::new_compact_v3(12, None);
    let mut replica = Replica::new(12);
    sender.set_datagram_mode(true);
    replica.set_datagram_mode(true);
    sender.set_coordinate_stride(12);
    frame.capture(&world).unwrap();
    let base = replica.apply(sender.prepare(&frame, view).unwrap().unwrap()).unwrap();
    sender.acknowledge_packet(&base.acknowledgement()).unwrap();

    // The receiver has seen the relocation, but its ACK has not arrived.
    world.advance_tick().unwrap();
    world.relocate(entity, at(500)).unwrap();
    frame.capture(&world).unwrap();
    replica.apply(sender.prepare(&frame, view).unwrap().unwrap()).unwrap();
    assert_eq!(replica.states()[0].position, at(500));
    world.advance_tick().unwrap();
    world.set_position(entity, at(505)).unwrap();
    frame.capture(&world).unwrap();
    assert!(sender.prepare(&frame, view).unwrap().is_none());

    world.advance_tick().unwrap();
    world.relocate(entity, at(900)).unwrap();
    frame.capture(&world).unwrap();
    let next = replica.apply(sender.prepare(&frame, view).unwrap().unwrap()).unwrap();
    assert_eq!(replica.states()[0].position, at(900));
    sender.acknowledge_packet(&next.acknowledgement()).unwrap();
    assert_eq!(sender.in_flight_count(), 0);
}
