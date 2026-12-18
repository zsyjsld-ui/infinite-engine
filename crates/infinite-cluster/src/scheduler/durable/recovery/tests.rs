use super::*;
use crate::durable::tests::{A, B, KEY, admit, create, install_primary, open, path, registered};
use std::fs;

#[test]
fn isolated_generation_survives_restart_and_missing_image_without_losing_siblings() {
    let dir = path("isolated");
    let mut c = create(&dir);
    let (owner, mut live) = install_primary(&mut c);
    let other = c
        .register_map(
            MapId(70),
            "other",
            MapScalingMode::default_dynamic_channels(),
            A,
            2,
        )
        .unwrap();
    live.maps.insert(other.key, other.epoch);
    admit(&mut c, &live, &[], 1).unwrap();
    assert!(c.reassign_fenced_map(owner, None, 2).is_err());
    assert!(c.fence_reported_map(owner, "ws://replaced").is_err());
    assert!(
        c.fence_map(Authority {
            epoch: owner.epoch + 1,
            ..owner
        })
        .is_err()
    );
    assert!(c.route(KEY.map, None, 2).is_some());
    c.fence_map(owner).unwrap();
    let mark = c.journal.mark();
    c.fence_map(owner).unwrap();
    assert_eq!(c.journal.mark(), mark);
    assert!(c.route(KEY.map, None, 3).is_none());
    assert!(c.route(other.key.map, None, 3).is_some());
    assert!(c.save_map_image(owner, 1, b"late", 3).is_err());
    live.maps.remove(&KEY);
    assert_eq!(c.expected_inventory(A), live);
    drop(c);
    let mut c = open(&dir);
    admit(&mut c, &live, &[], 4).unwrap();
    registered(&mut c, B, 4);
    assert!(matches!(
        c.plan_map_recovery(owner, 5, |_, _| true),
        Err(ControlError::MissingImage)
    ));
    assert_eq!(
        c.map_recoveries().unwrap(),
        [(owner, RecoveryPhase::Isolated)]
    );
    assert!(c.route(KEY.map, None, 5).is_none());
    assert!(c.route(other.key.map, None, 5).is_some());
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn reservation_and_event_tail_survive_crash_and_only_matching_proof_reopens() {
    let dir = path("restore-gate");
    let mut c = create(&dir);
    let (owner, _) = install_primary(&mut c);
    let base = c.save_map_image(owner, 1, b"abc", 1).unwrap();
    let stamp = c
        .append_map_event(
            base,
            &[MapEdit {
                offset: 1,
                expected: b"b",
                replacement: b"B",
            }],
            2,
        )
        .unwrap();
    c.fence_map(owner).unwrap();
    assert!(
        c.append_map_event(
            stamp,
            &[MapEdit {
                offset: 1,
                expected: b"B",
                replacement: b"x"
            }],
            2
        )
        .is_err()
    );
    assert!(matches!(
        c.plan_map_recovery(owner, 3, |_, _| true),
        Err(ControlError::Unavailable)
    ));
    registered(&mut c, B, 4);
    assert!(matches!(
        c.plan_map_recovery(owner, 4, |_, _| false),
        Err(ControlError::Unavailable)
    ));
    let image = c.plan_map_recovery(owner, 5, |_, _| true).unwrap();
    let target = image.stamp.authority;
    assert_eq!(target.node, B);
    assert!(target.epoch > owner.epoch);
    assert_eq!(image.bytes, b"aBc");
    assert_eq!(image.stamp.digest, stamp.digest);
    let lease = c.map_lease(KEY).unwrap().lease_id;
    assert!(c.routable_lease(lease, 6).is_none());
    assert!(c.save_map_image(target, 3, b"early", 6).is_err());
    c.journal.checkpoint().unwrap();
    drop(c);
    let mut c = open(&dir);
    assert_eq!(
        c.map_recoveries().unwrap(),
        [(target, RecoveryPhase::Restoring)]
    );
    assert!(c.plan_map_recovery(target, 6, |_, _| true).is_err());
    registered(&mut c, A, 7);
    registered(&mut c, B, 7);
    let mark = c.journal.mark();
    assert_eq!(
        c.plan_map_recovery(target, 8, |_, _| true).unwrap().stamp,
        image.stamp
    );
    assert_eq!(c.journal.mark(), mark);
    // Even a matching inventory must not skip the durable start decision.
    let mut live = Inventory::empty(B);
    live.maps.insert(KEY, target.epoch);
    assert!(matches!(
        c.confirm_map_recovery(image.stamp, &live, "ws://node2", 9),
        Err(ControlError::StaleOwner)
    ));
    assert_eq!(c.journal.mark(), mark);
    assert!(c.save_map_image(target, 3, b"early", 9).is_err());
    c.authorize_map_activation(image.stamp, "ws://node2", 9).unwrap();
    live.maps.clear();
    assert!(
        c.confirm_map_recovery(image.stamp, &live, "ws://node2", 9)
            .is_err()
    );
    live.maps.insert(KEY, target.epoch);
    assert!(
        c.confirm_map_recovery(image.stamp, &live, "ws://old", 9)
            .is_err()
    );
    for wrong in [
        ImageStamp {
            digest: [0; 32],
            ..image.stamp
        },
        ImageStamp {
            revision: 1,
            ..image.stamp
        },
        stamp,
    ] {
        assert!(
            c.confirm_map_recovery(wrong, &live, "ws://node2", 9)
                .is_err()
        );
    }
    assert!(c.route(KEY.map, None, 9).is_none());
    assert!(c.routable_lease(lease, 9).is_none());
    assert!(
        c.confirm_map_recovery(image.stamp, &live, "ws://node2", 1010)
            .is_err()
    );
    registered(&mut c, B, 1011);
    c.confirm_map_recovery(image.stamp, &live, "ws://node2", 1012)
        .unwrap();
    assert_eq!(c.route(KEY.map, None, 1012).unwrap().authority_node, B);
    assert!(c.routable_lease(lease, 1012).is_some());
    assert!(c.fence_map(owner).is_err());
    assert!(
        c.confirm_map_recovery(image.stamp, &live, "ws://node2", 1012)
            .is_err()
    );
    assert!(c.map_recoveries().unwrap().is_empty());
    drop(c);
    let mut c = open(&dir);
    assert!(c.route(KEY.map, None, 11).is_none());
    admit(&mut c, &live, &[image.stamp], 11).unwrap();
    assert_eq!(c.route(KEY.map, None, 11).unwrap().map_epoch, target.epoch);
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn failed_target_can_be_fenced_again_without_reusing_its_epoch_or_lease() {
    let dir = path("second-failure");
    let mut c = create(&dir);
    let (owner, _) = install_primary(&mut c);
    registered(&mut c, B, 0);
    c.save_map_image(owner, 12, b"receipt", 1).unwrap();
    c.fence_map(owner).unwrap();
    let first = c.plan_map_recovery(owner, 2, |_, _| true).unwrap();
    let old_lease = c.map_lease(KEY).unwrap().lease_id;
    c.fence_map(first.stamp.authority).unwrap();
    let second = c
        .plan_map_recovery(first.stamp.authority, 3, |_, _| true)
        .unwrap();
    assert!(c.lease(old_lease).is_none());
    assert_ne!(old_lease, c.map_lease(KEY).unwrap().lease_id);
    assert_eq!(second.stamp.authority.node, A);
    assert!(second.stamp.authority.epoch > first.stamp.authority.epoch);
    assert_eq!(second.bytes, b"receipt");
    assert!(c.fence_map(first.stamp.authority).is_err());
    assert!(c.save_map_image(owner, 13, b"stale", 4).is_err());
    assert!(c.route(KEY.map, None, 4).is_none());
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn concurrent_recoveries_share_headroom_across_eligible_nodes() {
    let dir = path("spread");
    let mut c = create(&dir);
    let mut owners = Vec::new();
    for map in 1..=11 {
        owners.push(
            c.register_map(
                MapId(map),
                "map",
                MapScalingMode::default_dynamic_channels(),
                A,
                0,
            )
            .unwrap(),
        );
    }
    let mut source = Inventory::empty(A);
    source.maps.extend(owners.iter().map(|o| (o.key, o.epoch)));
    admit(&mut c, &source, &[], 0).unwrap();
    for node in [B, NodeId(3), NodeId(4)] {
        registered(&mut c, node, 0);
    }
    for &owner in &owners {
        c.save_map_image(owner, 1, b"initial", 1).unwrap();
        c.fence_map(owner).unwrap();
    }
    let mut counts = [0; 3];
    for owner in owners {
        let image = c.plan_map_recovery(owner, 2, |_, _| true).unwrap();
        counts[(image.stamp.authority.node.0 - 2) as usize] += 1;
        assert!(c.route(owner.key.map, None, 2).is_none());
    }
    counts.sort_unstable();
    assert_eq!(counts, [3, 4, 4]);
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn activation_survives_lost_replies_without_publishing_on_reconciliation() {
    let dir = path("activating");
    let mut c = create(&dir);
    let (owner, _) = install_primary(&mut c);
    let sibling = c
        .register_map(
            MapId(71),
            "other",
            MapScalingMode::default_dynamic_channels(),
            B,
            1,
        )
        .unwrap();
    let mut live = Inventory::empty(B);
    live.maps.insert(sibling.key, sibling.epoch);
    admit(&mut c, &live, &[], 0).unwrap();
    c.save_map_image(owner, 1, b"state", 1).unwrap();
    c.fence_map(owner).unwrap();
    let image = c.plan_map_recovery(owner, 2, |_, _| true).unwrap();
    let stamp = image.stamp;
    let target = stamp.authority;
    let lease = c.map_lease(KEY).unwrap().lease_id;
    let wrong = ImageStamp {
        digest: [0; 32],
        ..stamp
    };
    assert!(c.authorize_map_activation(wrong, "ws://node2", 3).is_err());
    assert!(c.authorize_map_activation(stamp, "ws://old", 3).is_err());
    assert!(
        c.authorize_map_activation(stamp, "ws://node2", 1002)
            .is_err()
    );
    c.authorize_map_activation(stamp, "ws://node2", 3).unwrap();
    let mark = c.journal.mark();
    c.authorize_map_activation(stamp, "ws://node2", 4).unwrap();
    assert_eq!(c.journal.mark(), mark);
    c.journal.checkpoint().unwrap();
    drop(c);
    let mut c = open(&dir);
    assert_eq!(
        c.map_recoveries().unwrap(),
        [(target, RecoveryPhase::Activating)]
    );
    // Request lost. Only the unrelated sibling is already running.
    admit(&mut c, &live, &[], 5).unwrap();
    assert!(
        c.confirm_map_recovery(stamp, &live, "ws://node2", 5)
            .is_err()
    );
    assert!(c.route(KEY.map, None, 5).is_none());
    assert!(c.route(sibling.key.map, None, 5).is_some());
    assert!(c.plan_map_recovery(target, 5, |_, _| true).is_err());
    c.authorize_map_activation(stamp, "ws://node2", 5).unwrap();
    // Reply lost. A live target is optional, but its proof is mandatory.
    live.maps.insert(KEY, target.epoch);
    assert!(admit(&mut c, &live, &[], 6).is_err());
    assert!(admit(&mut c, &live, &[wrong], 6).is_err());
    *live.maps.get_mut(&KEY).unwrap() += 1;
    assert!(admit(&mut c, &live, &[stamp], 6).is_err());
    live.maps.insert(KEY, target.epoch);
    admit(&mut c, &live, &[stamp], 7).unwrap();
    assert!(c.route(sibling.key.map, None, 7).is_some());
    assert!(c.route(KEY.map, None, 7).is_none());
    assert!(c.routable_lease(lease, 7).is_none());
    assert!(c.save_map_image(target, 2, b"early", 7).is_err());
    c.confirm_map_recovery(stamp, &live, "ws://node2", 8)
        .unwrap();
    assert!(c.routable_lease(lease, 8).is_some());
    assert!(c.route(KEY.map, None, 8).is_some());
    c.save_map_image(target, 2, b"next", 8).unwrap();
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}
