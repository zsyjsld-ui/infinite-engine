use infinite_core::*;
use std::num::NonZeroU32;

struct Link {
    world: World,
    entity: EntityId,
    net: CombatConnections,
    id: ConnectionId,
    frame: SpatialFrame,
}

impl Link {
    fn new(ordered: bool, datagrams: bool) -> Self {
        let mut world = World::default();
        let entity = world.spawn(GridPosition::default()).unwrap();
        let mut net = CombatConnections::new(
            41,
            NetworkConfig {
                connections: 1,
                retry_backoff: true,
                ..NetworkConfig::default()
            },
        )
        .unwrap();
        net.configure_motion_bandwidth_v2(true, None);
        net.configure_motion_window(16);
        net.configure_ordered_delivery(ordered);
        let id = net.connect().unwrap();
        net.set_motion_view(
            id,
            ViewRect {
                min: GridPosition { x: -1000, y: -1000 },
                max: GridPosition { x: 1000, y: 1000 },
            },
        )
        .unwrap();
        net.set_motion_datagram_mode(id, datagrams).unwrap();
        Self {
            world,
            entity,
            net,
            id,
            frame: SpatialFrame::new(NonZeroU32::new(128).unwrap()),
        }
    }

    fn step(&mut self, now: u64) -> Vec<Vec<u8>> {
        self.world.advance_tick().unwrap();
        self.frame.capture(&self.world).unwrap();
        let mut wire = Vec::new();
        let mut notices = Vec::new();
        let mut budget = NetworkBudget {
            work: 32,
            bytes: 16384,
        };
        while budget.work > 0 {
            let report = self
                .net
                .poll_with_motion(now, &self.frame, &mut budget, &mut notices, |_, part| {
                    wire.extend_from_slice(part);
                    WriteProgress::Written(part.len())
                })
                .unwrap();
            assert!(notices.is_empty() || now == 5000, "{notices:?}");
            if report.writes == 0 {
                break;
            }
        }
        let mut frames = Vec::new();
        let mut bytes = wire.as_slice();
        while !bytes.is_empty() {
            let len = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
            frames.push(bytes[4..4 + len].to_vec());
            bytes = &bytes[4 + len..];
        }
        frames
    }

    fn move_to(&mut self, x: i32) {
        self.world
            .set_position(self.entity, GridPosition { x, y: 0 })
            .unwrap();
    }
}

#[test]
fn delayed_window_probes_only_the_head_without_extending_the_deadline() {
    let mut link = Link::new(true, false);
    let initial = link.step(0);
    assert_eq!(initial.len(), 1);
    link.move_to(10);
    assert_eq!(link.step(50).len(), 1);
    link.move_to(20);
    assert!(link.step(200).is_empty());
    assert!(link.step(1249).is_empty());
    assert_eq!(link.step(1250), initial);
    assert!(link.step(1300).is_empty());
    assert!(link.net.status(link.id).unwrap().attached);
    link.step(5000);
    assert!(!link.net.status(link.id).unwrap().attached);
}

#[test]
fn pressure_preserves_relocations_and_baselines_then_catches_up() {
    let mut link = Link::new(true, false);
    let mut replica = Replica::new(41);
    replica.apply(&link.step(0)[0]).unwrap();
    link.move_to(10);
    assert!(link.step(200).is_empty());
    assert!(link.net.motion_delayed(link.id, 200));
    link.world
        .relocate(link.entity, GridPosition { x: 400, y: 0 })
        .unwrap();
    let urgent = link.step(250);
    assert_eq!(urgent.len(), 1);
    let ack = replica.apply(&urgent[0]).unwrap().acknowledgement();
    assert_eq!(replica.states()[0].position.x, 400);
    link.net.acknowledge(link.id, &ack).unwrap();
    link.move_to(405);
    link.step(450).iter().for_each(|p| {
        replica.apply(p).unwrap();
    });
    assert!(!link.net.motion_delayed(link.id, 450));
    assert_eq!(replica.states()[0].position.x, 405);
}

#[test]
fn datagram_and_generic_transports_keep_fast_retries() {
    for (ordered, datagram) in [(true, true), (false, false)] {
        let mut link = Link::new(ordered, datagram);
        let initial = link.step(0);
        assert_eq!(initial.len(), 1);
        assert_eq!(link.step(200), initial);
        assert!(!link.net.motion_delayed(link.id, 200));
        link.move_to(10);
        let next = link.step(250);
        assert_eq!(next.len(), 1);
        assert_ne!(next, initial);
    }
}

#[test]
fn a_single_probe_recovers_the_cumulative_ack_after_lost_replies() {
    let mut link = Link::new(true, false);
    let mut replica = Replica::new_windowed(41);
    for i in 0..4 {
        link.move_to(i * 10);
        let packets = link.step(i as u64 * 50);
        assert_eq!(packets.len(), 1);
        replica.apply(&packets[0]).unwrap();
    }
    let retry = link.step(1250);
    assert_eq!(retry.len(), 1);
    let report = replica.apply(&retry[0]).unwrap();
    assert!(report.duplicate);
    assert_eq!(report.sequence, 4);
    link.net
        .acknowledge(link.id, &report.acknowledgement())
        .unwrap();
    assert_eq!(
        link.net
            .motion_status(link.id)
            .unwrap()
            .unwrap()
            .pending_bytes,
        0
    );
    link.move_to(80);
    replica.apply(&link.step(1300)[0]).unwrap();
    assert_eq!(replica.states()[0].position.x, 80);
}

#[test]
fn delayed_ack_progress_does_not_trigger_back_to_back_probes() {
    let mut link = Link::new(true, false);
    let mut replica = Replica::new_windowed(41);
    let first = replica.apply(&link.step(0)[0]).unwrap();
    link.move_to(10);
    let next = link.step(50);
    assert_eq!(link.step(1250).len(), 1);
    link.net
        .acknowledge(link.id, &first.acknowledgement())
        .unwrap();
    assert!(link.step(1300).is_empty());
    assert_eq!(link.step(2500), next);
}

#[test]
fn datagram_feedback_tracks_superseded_packets_and_resets_on_resume() {
    let mut link = Link::new(true, true);
    link.net.configure_datagram_feedback(true);
    let mut replica = Replica::new(41);
    replica.set_datagram_mode(true);
    let initial = replica.apply(&link.step(0)[0]).unwrap();
    link.net
        .acknowledge(link.id, &initial.acknowledgement())
        .unwrap();
    for step in 1..=5 {
        link.move_to(step * 10);
        let frame = link.step(step as u64 * 50);
        assert_eq!(frame.len(), 1);
        replica.apply(&frame[0]).unwrap();
    }
    assert!(!link.net.motion_delayed(link.id, 299));
    assert!(link.net.motion_delayed(link.id, 300));
    // Only the latest datagram remains retryable, but the older unacknowledged
    // snapshots still contribute to latency. Never suppress a relocation.
    link.move_to(60);
    assert!(link.step(300).is_empty());
    link.world
        .relocate(link.entity, GridPosition { x: 400, y: 0 })
        .unwrap();
    let sent = link.step(350);
    assert_eq!(sent.len(), 1);
    let latest = replica.apply(&sent[0]).unwrap();
    assert_eq!(replica.states()[0].position.x, 400);
    link.net.detach(link.id).unwrap();
    link.net.resume(link.id).unwrap();
    assert!(!link.net.motion_delayed(link.id, 2000));
    assert_eq!(link.step(2000), sent);
    assert!(link.net.motion_delayed(link.id, 2250));
    link.net
        .acknowledge(link.id, &latest.acknowledgement())
        .unwrap();
    assert!(!link.net.motion_delayed(link.id, 2250));
    link.move_to(410);
    replica.apply(&link.step(2300)[0]).unwrap();
    assert_eq!(replica.states()[0].position.x, 410);
}

#[test]
fn reliable_resets_and_lossy_deltas_have_distinct_retry_deadlines() {
    let mut link = Link::new(true, true);
    link.net.configure_datagram_feedback(true);
    let mut replica = Replica::new(41);
    replica.set_datagram_mode(true);
    let reset = link.step(0);
    assert!(link.step(200).is_empty());
    assert!(link.step(1249).is_empty());
    assert_eq!(link.step(1250), reset);
    let first = replica.apply(&reset[0]).unwrap();
    link.net
        .acknowledge(link.id, &first.acknowledgement())
        .unwrap();
    link.move_to(10);
    let delta = link.step(1300);
    assert_eq!(delta.len(), 1);
    assert_eq!(link.step(1500), delta);
    assert!(link.step(1900).is_empty());
    assert_eq!(link.step(2100), delta);
    let ack = replica.apply(&delta[0]).unwrap();
    link.net
        .acknowledge(link.id, &ack.acknowledgement())
        .unwrap();
    assert!(link.step(3100).is_empty());
}

#[test]
fn urgent_updates_do_not_starve_other_positions_while_datagram_acks_are_late() {
    let mut link = Link::new(true, true);
    link.net.configure_datagram_feedback(true);
    link.net.set_coordinate_stride(6);
    let other = link.world.spawn(GridPosition { x: -20, y: 1 }).unwrap();
    let mut replica = Replica::new(41);
    replica.set_datagram_mode(true);
    let first = replica.apply(&link.step(0)[0]).unwrap();
    link.net
        .acknowledge(link.id, &first.acknowledgement())
        .unwrap();
    let mut changes = Vec::new();
    let mut previous = 0;
    for step in 1..=25 {
        link.move_to(step);
        let urgent = GridPosition {
            x: -20 - step,
            y: 1,
        };
        link.world.relocate(other, urgent).unwrap();
        let frames = link.step(step as u64 * 50);
        assert_eq!(frames.len(), 1);
        replica.apply(&frames[0]).unwrap();
        let state = |id| {
            replica
                .states()
                .iter()
                .find(|s| s.entity == id)
                .unwrap()
                .position
        };
        assert_eq!(state(other), urgent);
        let x = state(link.entity).x;
        if x != previous {
            assert_eq!(x, step);
            changes.push(step);
            previous = x;
        }
    }
    // Stream 41 samples ticks 9 and 19 under pressure, independently
    // of the global six-tick cadence. The first frame was tick 1.
    assert_eq!(changes, [8, 18]);
}

#[test]
fn changing_view_membership_does_not_unthrottle_the_rest_of_the_view() {
    let mut link = Link::new(true, true);
    link.net.configure_datagram_feedback(true);
    let runner = link.world.spawn(GridPosition { x: 0, y: 1 }).unwrap();
    let mut replica = Replica::new(41);
    replica.set_datagram_mode(true);
    let first = replica.apply(&link.step(0)[0]).unwrap();
    link.net
        .acknowledge(link.id, &first.acknowledgement())
        .unwrap();
    link.world
        .set_position(runner, GridPosition { x: 1, y: 1 })
        .unwrap();
    replica.apply(&link.step(50)[0]).unwrap();

    // A lower ID leaving and re-entering shifts every subsequent row.
    for (now, x, count) in [(300, 1100, 1), (350, 0, 2)] {
        link.move_to(x);
        link.world
            .set_position(runner, GridPosition { x: 9, y: 1 })
            .unwrap();
        let frames = link.step(now);
        assert_eq!(frames.len(), 1);
        replica.apply(&frames[0]).unwrap();
        assert_eq!(replica.states().len(), count);
        assert_eq!(replica.states().last().unwrap().position.x, 1);
    }
    for now in [400, 450, 500, 550] {
        assert!(link.step(now).is_empty());
    }
    replica.apply(&link.step(600)[0]).unwrap();
    assert_eq!(replica.states().last().unwrap().position.x, 9);
}
