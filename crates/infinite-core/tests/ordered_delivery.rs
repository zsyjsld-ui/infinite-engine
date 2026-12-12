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
