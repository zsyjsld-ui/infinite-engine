use super::Opponents;
use crate::{
    EntityId, GridPosition, MotionLodPolicy, MovementStatus, Replica, SpatialFrame, SyncSender,
    ViewRect, World,
};
use std::num::NonZeroU32;

fn pos(x: i32) -> GridPosition { GridPosition { x, y: 1000 } }

#[test]
fn threats_are_distinct_bounded_and_expire_even_without_new_hits() {
    let id = |index| EntityId { index, generation: 1 };
    let owner = Some(id(0));
    let mut ranks = Opponents::default();
    ranks.observe(owner, Some(id(8)), 1, [0, 1, 2, 3, 4, 1, 5].into_iter().map(id));
    for i in [1, 3, 4, 5, 8] { assert!(ranks.contains(id(i))); }
    assert!(!ranks.contains(id(0)) && !ranks.contains(id(2)));
    assert!(!ranks.contains(EntityId { index: 8, generation: 2 }));
    ranks.observe(owner, Some(id(9)), 13, [id(3)].into_iter());
    assert!(ranks.contains(id(9)) && !ranks.contains(id(8)));
    ranks.observe(owner, None, 14, std::iter::empty());
    assert!(ranks.contains(id(3)) && !ranks.contains(id(5)));
    ranks.observe(Some(id(2)), None, 15, std::iter::empty());
    assert!(!ranks.contains(id(3)));
    ranks.observe(None, Some(id(8)), 16, [id(1)].into_iter());
    assert!(!ranks.enabled() && !ranks.contains(id(8)));
}

struct Scene {
    world: World,
    ids: Vec<EntityId>,
    sender: SyncSender,
    replica: Replica,
    frame: SpatialFrame,
}

impl Scene {
    fn new(datagrams: bool, positions: &[i32], stride: u8) -> Self {
        let mut world = World::default();
        let ids: Vec<_> = positions.iter().map(|&x| {
            let id = world.spawn(pos(x)).unwrap();
            world.set_directional_position(id, pos(x), MovementStatus::Moving).unwrap();
            id
        }).collect();
        let mut sender = SyncSender::new_compact_v3(12, Some(MotionLodPolicy {
            inner_half_width: 400, inner_half_height: 400, outer_stride_ticks: 4,
        }));
        sender.set_window_capacity(8);
        sender.set_datagram_mode(datagrams);
        sender.set_coordinate_stride(stride);
        sender.pace_crowd = true;
        sender.crowd_focus(Some(ids[0]), None);
        sender.observe_opponents(Some(ids[0]), Some(ids[1]), 1, [ids[2]].into_iter());
        let mut replica = Replica::new_windowed(12);
        replica.set_datagram_mode(datagrams);
        let frame = SpatialFrame::new(NonZeroU32::new(512).unwrap());
        let mut s = Self { world, ids, sender, replica, frame };
        s.receive();
        s
    }

    fn packet(&mut self) -> Option<Vec<u8>> {
        self.frame.capture(&self.world).unwrap();
        let view = ViewRect { min: pos(0), max: pos(2000) };
        self.sender.prepare(&self.frame, view).unwrap().map(<[u8]>::to_vec)
    }

    fn receive(&mut self) {
        let packet = self.packet().unwrap();
        let ack = self.replica.apply(&packet).unwrap().acknowledgement();
        self.sender.acknowledge_packet(&ack).unwrap();
    }

    fn step(&mut self, tick: u64, status: MovementStatus) {
        while self.world.tick().0 < tick { self.world.advance_tick().unwrap(); }
        for &id in &self.ids[1..] {
            let x = self.world.position(id).unwrap().x + 1;
            self.world.set_directional_position(id, pos(x), status).unwrap();
        }
    }
}

#[test]
fn nearby_bystanders_and_outer_ring_keep_independent_slots() {
    for datagrams in [false, true] {
        let mut s = Scene::new(datagrams, &[1000, 1800, 1700, 1020, 1250, 1900], 1);
        for t in 1..=12 {
            s.step(t, MovementStatus::Moving);
            s.receive();
            let x = |i: usize| s.replica.states()[i].position.x;
            let t = t as i32;
            assert_eq!([x(1), x(2)], [1800 + t, 1700 + t]);
            assert_eq!(x(3), 1020 + t / 2 * 2);
            assert_eq!(x(4), 1250 + t / 6 * 6);
            assert_eq!(x(5), 1900 + t / 12 * 12);
        }
    }
}

#[test]
fn extra_slots_do_not_publish_bystander_stops_or_consume_their_refresh() {
    for datagrams in [false, true] {
        let mut s = Scene::new(datagrams, &[1000, 1800, 1700, 1050], 12);
        s.step(1, MovementStatus::Stopped);
        assert!(s.packet().is_none());
        s.step(2, MovementStatus::Stopped);
        let first = s.packet().unwrap();
        s.replica.apply(&first).unwrap(); // Deliberately withhold this ACK.
        for i in [1, 2] {
            assert_eq!(s.replica.states()[i].movement, MovementStatus::Stopped);
        }
        assert_eq!(s.replica.states()[3].movement, MovementStatus::Moving);
        s.step(4, MovementStatus::Moving);
        s.receive();
        assert_eq!(s.replica.states()[1].position, pos(1803));
        assert_eq!(s.replica.states()[3].position, pos(1050));
        s.step(6, MovementStatus::Stopped);
        s.receive();
        assert_eq!(s.replica.states()[3].movement, MovementStatus::Stopped);
        assert_eq!(s.replica.states()[3].position, pos(1054));
        s.step(7, MovementStatus::Moving);
        s.world.relocate(s.ids[3], pos(1060)).unwrap();
        s.receive();
        assert_eq!(s.replica.states()[3].position, pos(1060));
    }
}

#[test]
fn a_large_unacked_delta_does_not_consume_an_optional_sequence() {
    let mut s = Scene::new(true, &[1000; 200], 12);
    s.step(6, MovementStatus::Stopped);
    let packet = s.packet().unwrap();
    assert!(packet.len() > SyncSender::OPPONENT_BYTES);
    let ack = s.replica.apply(&packet).unwrap().acknowledgement();
    let sequence = s.sender.last_issued_sequence();
    s.step(8, MovementStatus::Moving);
    assert!(s.packet().is_none());
    assert_eq!(s.sender.last_issued_sequence(), sequence);
    assert_eq!(s.sender.pending_packet(), Some(packet.as_slice()));
    s.sender.acknowledge_packet(&ack).unwrap();
    s.step(10, MovementStatus::Moving);
    s.receive();
    assert_eq!(s.replica.states()[1].position, pos(1003));
    assert_eq!(s.replica.states()[3].position, pos(1001));
}
