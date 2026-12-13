use super::*;
use crate::MapChannelObservation;
use std::{fs, path::PathBuf, process::Command};

pub(super) const HISTORY: [u8; 16] = [37; 16];
pub(super) const A: NodeId = NodeId(1);
pub(super) const B: NodeId = NodeId(2);
const C: NodeId = NodeId(3);
pub(super) const KEY: ChannelKey = ChannelKey {
    map: MapId(42),
    channel: ChannelId::PRIMARY,
};

pub(super) fn path(tag: &str) -> PathBuf {
    let parent = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.local/control-tests");
    fs::create_dir_all(&parent).unwrap();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    parent.join(format!("{tag}-{}-{stamp}", std::process::id()))
}
pub(super) fn create(path: &Path) -> DurableCluster {
    DurableCluster::create(
        path,
        HISTORY,
        ClusterDirector::new(1000),
        WorldMapTopologyController::default(),
    )
    .unwrap()
}
pub(super) fn open(path: &Path) -> DurableCluster {
    DurableCluster::open(path, HISTORY, Duration::from_millis(1)).unwrap()
}
pub(super) fn admit(
    c: &mut DurableCluster,
    live: &Inventory,
    images: &[ImageStamp],
    time: u64,
) -> Result<()> {
    c.reconcile_node(
        live.node,
        format!("ws://node{}", live.node.0),
        NodeCapacity::default(),
        live,
        images,
        time,
    )
}
pub(super) fn registered(c: &mut DurableCluster, node: NodeId, time: u64) {
    admit(c, &Inventory::empty(node), &[], time).unwrap();
}
pub(super) fn install_primary(c: &mut DurableCluster) -> (Authority, Inventory) {
    let owner = c
        .register_map(
            KEY.map,
            "arena",
            MapScalingMode::default_dynamic_channels(),
            A,
            4,
        )
        .unwrap();
    let mut live = Inventory::empty(A);
    live.maps.insert(KEY, owner.epoch);
    admit(c, &live, &[], 0).unwrap();
    (owner, live)
}

#[test]
fn arrival_advice_is_transient_and_only_routes_to_confirmed_owners() {
    let dir = path("arrival-advice");
    let mut c = create(&dir);
    let (primary, live) = install_primary(&mut c);
    registered(&mut c, B, 0);
    let report = |c: &mut DurableCluster, active_players, now| {
        c.observe_map(primary, MapChannelObservation {
            map_id: KEY.map, channel_id: KEY.channel, active_players,
            active_monsters: 4, measured_cpu_mcpu: 100,
        }, now).unwrap();
    };
    for (players, now) in [(20, 1), (40, 251), (60, 501)] {
        report(&mut c, players, now);
    }
    let early = ChannelAdvice::Open { node: B, early: true };
    assert_eq!(c.channel_advice(KEY.map, 501).unwrap(), early);
    drop(c);
    let mut c = open(&dir);
    admit(&mut c, &live, &[], 502).unwrap();
    registered(&mut c, B, 502);
    report(&mut c, 60, 503);
    assert_eq!(c.channel_advice(KEY.map, 503).unwrap(), ChannelAdvice::Hold {
        channel: KEY.channel, players: 60, open_at: 80,
    });
    report(&mut c, 65, 753);
    report(&mut c, 70, 1003);
    assert_eq!(c.channel_advice(KEY.map, 1003).unwrap(), early);
    let extra = c.open_channel_if_needed(KEY.map, 1003).unwrap().unwrap();
    assert_eq!(extra.node, B);
    assert_eq!(c.channel_advice(KEY.map, 1003).unwrap(), ChannelAdvice::AwaitAuthority);
    assert_eq!(c.route(KEY.map, None, 1003).unwrap().authority_node, A);
    let mut second = Inventory::empty(B);
    second.maps.insert(extra.key, extra.epoch);
    admit(&mut c, &second, &[], 1004).unwrap();
    assert_eq!(c.route(KEY.map, None, 1004).unwrap().authority_node, B);
    assert_eq!(c.route(KEY.map, Some(KEY.channel), 1004).unwrap().authority_node, A);
    assert_eq!(c.authority(KEY), Some(primary));
}

#[test]
fn pressure_channel_waits_for_inventory_and_never_moves_the_primary() {
    let dir = path("channel-pressure");
    let mut c = create(&dir);
    let (primary, live) = install_primary(&mut c);
    registered(&mut c, B, 0);
    c.observe_map(primary, MapChannelObservation {
        map_id: KEY.map, channel_id: KEY.channel, active_players: 40,
        active_monsters: 4, measured_cpu_mcpu: 200,
    }, 1).unwrap();
    assert!(c.open_channel_if_needed(KEY.map, 1).unwrap().is_none());
    assert!(c.ingest_heartbeat_at(EdgeHeartbeatWire {
        node_id: A.0, timestamp_ms: 1, lifecycle_code: 0,
        measured_cpu_millicores: 200, measured_egress_kbps: 1800,
        measured_ingress_kbps: 0, used_memory_mib: 0, active_match_rooms: 0,
        active_gateway_conns: 40, reserved_cpu_millicores: 0, reserved_egress_kbps: 5000,
    }, 2));
    let extra = c.open_channel_if_needed(KEY.map, 2).unwrap().unwrap();
    assert_eq!(extra.node, B);
    assert_eq!(c.route(KEY.map, None, 3).unwrap().authority_node, A);
    assert!(c.open_channel_if_needed(KEY.map, 3).unwrap().is_none());
    drop(c);
    let mut c = open(&dir);
    assert_eq!(c.authority(KEY), Some(primary));
    assert_eq!(c.authority(extra.key), Some(extra));
    admit(&mut c, &live, &[], 4).unwrap();
    assert!(c.open_channel_if_needed(KEY.map, 4).unwrap().is_none());
    let mut second = Inventory::empty(B);
    second.maps.insert(extra.key, extra.epoch);
    admit(&mut c, &second, &[], 5).unwrap();
    assert_eq!(c.route(KEY.map, Some(extra.key.channel), 5).unwrap().authority_node, B);
    assert!(c.open_channel_if_needed(KEY.map, 5).unwrap().is_none());
}

#[test]
fn process_exit_after_dispatch_never_reuses_a_released_id_or_epoch() {
    const CHILD: &str = "INFINITE_CONTROL_CRASH_DIR";
    if let Some(dir) = std::env::var_os(CHILD) {
        let mut cluster = create(Path::new(&dir));
        registered(&mut cluster, A, 0);
        let first = cluster
            .schedule(WorkloadDemand::moba_arena(2), None, 1)
            .unwrap();
        let second = cluster
            .schedule(WorkloadDemand::open_world_gateway_slice(5), None, 2)
            .unwrap();
        assert_eq!((first.lease_id, second.lease_id), (LeaseId(1), LeaseId(2)));
        cluster
            .release_if_current(second.lease_id, A, second.lease_epoch)
            .unwrap();
        // No graceful shutdown, no writer lock cleanup and no final checkpoint.
        std::process::exit(73);
    }
    let dir = path("exit");
    let status=Command::new(std::env::current_exe().unwrap())
        .args(["--exact","scheduler::durable::tests::process_exit_after_dispatch_never_reuses_a_released_id_or_epoch"])
        .env(CHILD,&dir).status().unwrap();
    assert_eq!(status.code(), Some(73));
    std::thread::sleep(Duration::from_millis(25));
    let mut cluster = open(&dir);
    assert!(cluster.routable_lease(LeaseId(1), 0).is_none());
    let first = cluster.lease(LeaseId(1)).unwrap().to_wire();
    assert_eq!(first.lease_epoch, 1);
    assert!(cluster.lease(LeaseId(2)).is_none());
    let mut live = Inventory::empty(A);
    assert!(admit(&mut cluster, &live, &[], 1).is_err());
    live.leases.insert(LeaseId(1), first);
    admit(&mut cluster, &live, &[], 2).unwrap();
    assert!(cluster.routable_lease(LeaseId(1), 2).is_some());
    let third = cluster
        .schedule(WorkloadDemand::open_world_gateway_slice(5), Some(A), 3)
        .unwrap();
    assert_eq!((third.lease_id, third.lease_epoch), (LeaseId(3), 3));
    assert!(cluster.routable_lease(third.lease_id, 4).is_none());
    cluster
        .release_if_current(LeaseId(first.lease_id), A, 1)
        .unwrap();
    cluster
        .release_if_current(third.lease_id, A, third.lease_epoch)
        .unwrap();
    drop(cluster);
    let mut cluster = open(&dir);
    assert_eq!(cluster.retired_lease_prefix(), Some(LeaseId(3)));
    registered(&mut cluster, B, 0);
    assert_eq!(
        cluster
            .schedule(WorkloadDemand::moba_arena(2), None, 1)
            .unwrap()
            .lease_id,
        LeaseId(4)
    );
    drop(cluster);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn image_survives_shrink_reassignment_and_restart_before_confirmation() {
    let dir = path("image");
    let mut cluster = create(&dir);
    let (owner, old_live) = install_primary(&mut cluster);
    let image = vec![35; 2 * 65536 + 1];
    let original = cluster.save_map_image(owner, 7, &image, 1).unwrap();
    let mark = cluster.journal.mark();
    assert_eq!(
        cluster.save_map_image(owner, 7, &image, 2).unwrap(),
        original
    );
    assert_eq!(cluster.journal.mark(), mark);
    assert!(cluster.save_map_image(owner, 6, &image, 2).is_err());
    assert!(cluster.save_map_image(owner, 7, b"other", 2).is_err());
    drop(cluster);
    let mut cluster = open(&dir);
    assert_eq!(cluster.map_image(KEY).unwrap().bytes, image);
    assert!(cluster.route(KEY.map, None, 0).is_none());
    assert!(admit(&mut cluster, &old_live, &[], 0).is_err());
    admit(&mut cluster, &old_live, &[original], 0).unwrap();
    cluster.save_map_image(owner, 8, b"final", 1).unwrap();
    assert!(cluster.reassign_fenced_map(owner, None, 1).is_err());
    assert!(cluster.route(KEY.map, None, 1001).is_none());
    assert_eq!(cluster.expire_stale_nodes(1001), [A]);
    assert!(cluster.reassign_fenced_map(owner, None, 1001).is_err());
    assert_eq!(cluster.authority(KEY), Some(owner));
    registered(&mut cluster, B, 1002);
    let recovery = cluster.reassign_fenced_map(owner, Some(B), 1003).unwrap();
    assert_eq!(recovery.bytes, b"final");
    assert_eq!(recovery.stamp.revision, 8);
    let new = recovery.stamp.authority;
    assert!(new.epoch > owner.epoch);
    let lease = cluster.map_lease(KEY).unwrap().clone();
    assert!(
        cluster
            .release_if_current(lease.lease_id, B, lease.lease_epoch)
            .is_err()
    );
    assert!(cluster.routable_lease(lease.lease_id, 1004).is_none());
    assert!(cluster.route(KEY.map, None, 1004).is_none());
    assert!(cluster.save_map_image(new, 9, b"premature", 1004).is_err());
    drop(cluster);
    let mut cluster = open(&dir);
    assert_eq!(cluster.authority(KEY), Some(new));
    assert_eq!(cluster.map_image(KEY).unwrap().stamp, recovery.stamp);
    assert!(admit(&mut cluster, &old_live, &[original], 0).is_err());
    assert!(cluster.save_map_image(owner, 99, b"late", 1).is_err());
    let mut live = Inventory::empty(B);
    live.maps.insert(KEY, new.epoch);
    let mut wrong = recovery.stamp;
    wrong.digest[0] ^= 1;
    assert!(admit(&mut cluster, &live, &[wrong], 1).is_err());
    assert!(cluster.route(KEY.map, None, 1).is_none());
    admit(&mut cluster, &live, &[recovery.stamp], 2).unwrap();
    assert_eq!(cluster.route(KEY.map, None, 3).unwrap().authority_node, B);
    let sample = MapChannelObservation {
        map_id: KEY.map,
        channel_id: KEY.channel,
        active_players: 151,
        active_monsters: 1,
        measured_cpu_mcpu: 250,
    };
    let before = cluster.journal.mark();
    assert!(cluster.observe_map(owner, sample, 3).is_err());
    assert!(cluster.route(KEY.map, None, 3).is_some());
    cluster.observe_map(new, sample, 3).unwrap();
    assert!(cluster.route(KEY.map, None, 3).is_none());
    cluster
        .observe_map(
            new,
            MapChannelObservation {
                active_players: 10,
                ..sample
            },
            4,
        )
        .unwrap();
    assert!(cluster.route(KEY.map, None, 4).is_some());
    assert_eq!(cluster.journal.mark(), before);
    assert_eq!(
        cluster.save_map_image(new, 9, b"new", 4).unwrap().revision,
        9
    );
    let next = cluster
        .register_map(
            MapId(43),
            "next",
            MapScalingMode::default_dynamic_channels(),
            B,
            0,
        )
        .unwrap();
    assert!(next.epoch > new.epoch);
    assert!(cluster.route(next.key.map, None, 4).is_none());
    assert!(cluster.route(KEY.map, None, 4).is_some());
    drop(cluster);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn recovered_gateway_requires_exact_inventory_and_preserves_relay_exclusion() {
    let dir = path("relay");
    let mut d = ClusterDirector::new(1000);
    d.register_node(A, "ws://a", NodeCapacity::default(), 0);
    d.register_node(B, "ws://b", NodeCapacity::default(), 0);
    let mut t = WorldMapTopologyController::default();
    t.register_map(
        KEY.map,
        "relay",
        MapScalingMode::default_single_world_siege(),
        A,
        1,
    );
    t.reconcile_auto(
        &mut d,
        &[MapChannelObservation {
            map_id: KEY.map,
            channel_id: KEY.channel,
            active_players: 151,
            active_monsters: 1,
            measured_cpu_mcpu: 1,
        }],
        1,
    );
    let id = t.channel_snapshots(KEY.map).unwrap()[0].vpc_relays[0].lease_id;
    let initial = d.current_lease(id).unwrap().clone();
    drop(DurableCluster::create(&dir, HISTORY, d, t).unwrap());
    let mut cluster = open(&dir);
    let mut auth = Inventory::empty(A);
    auth.maps.insert(KEY, cluster.authority(KEY).unwrap().epoch);
    admit(&mut cluster, &auth, &[], 0).unwrap();
    assert!(
        cluster
            .reassign_fenced_gateway(id, B, initial.lease_epoch, 0)
            .is_err()
    );
    registered(&mut cluster, C, 1);
    let moved = cluster
        .reassign_fenced_gateway(id, B, initial.lease_epoch, 1)
        .unwrap();
    assert_eq!(moved.node_id, C);
    assert!(moved.lease_epoch > initial.lease_epoch);
    assert!(cluster.route(KEY.map, None, 2).is_none());
    drop(cluster);
    let mut cluster = open(&dir);
    admit(&mut cluster, &auth, &[], 1).unwrap();
    let mut live = Inventory::empty(C);
    let mut bad = moved.to_wire();
    bad.lease_epoch = initial.lease_epoch;
    live.leases.insert(id, bad);
    assert!(admit(&mut cluster, &live, &[], 1).is_err());
    live.leases.insert(id, moved.to_wire());
    admit(&mut cluster, &live, &[], 2).unwrap();
    assert_eq!(
        cluster
            .route(KEY.map, None, 2)
            .unwrap()
            .ingress_gateway_node,
        C
    );
    assert!(
        cluster
            .release_if_current(id, B, initial.lease_epoch)
            .is_err()
    );
    live.leases.insert(LeaseId(77), bad);
    assert!(admit(&mut cluster, &live, &[], 3).is_err());
    assert!(cluster.route(KEY.map, None, 3).is_none());
    drop(cluster);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn mismatched_history_inconsistent_counters_and_truncated_images_fail_closed() {
    let dir = path("malformed");
    let mut cluster = create(&dir);
    let (owner, _) = install_primary(&mut cluster);
    cluster.save_map_image(owner, 1, b"snapshot", 1).unwrap();
    let mut rows = cluster.journal.records().clone();
    let key = RecordKey { table: 1, id: 0 };
    let mut meta = rows[&key].to_vec();
    meta[20..28].copy_from_slice(&1u64.to_le_bytes());
    rows.insert(key, meta.into());
    assert!(codec::decode(&rows).is_err());
    let chunk = cluster
        .journal
        .records()
        .keys()
        .find(|k| k.table > codec::IMAGE)
        .copied()
        .unwrap();
    cluster
        .commit(&[Change {
            key: chunk,
            value: None,
        }])
        .unwrap();
    drop(cluster);
    assert!(matches!(
        DurableCluster::open(&dir, [13; 16], Duration::ZERO),
        Err(ControlError::InvalidHistory)
    ));
    assert!(matches!(
        DurableCluster::open(&dir, HISTORY, Duration::ZERO),
        Err(ControlError::InvalidImage)
    ));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn capacity_failure_does_not_publish_or_advance_an_assignment() {
    let dir = path("capacity");
    drop(create(&dir));
    let journal = Journal::open(
        &dir,
        JournalOptions {
            max_live_bytes: 100,
            ..Default::default()
        },
    )
    .unwrap();
    let mut cluster = DurableCluster::cold(codec::decode(journal.records()).unwrap(), journal);
    registered(&mut cluster, A, 0);
    assert!(matches!(
        cluster.schedule(WorkloadDemand::moba_arena(2), None, 1),
        Err(ControlError::Storage(JournalError::LiveLimit))
    ));
    assert!(cluster.lease(LeaseId(1)).is_none());
    assert_eq!(cluster.layout.director.next_lease_id, 1);
    drop(cluster);
    let mut cluster = open(&dir);
    registered(&mut cluster, A, 0);
    assert_eq!(
        cluster
            .schedule(WorkloadDemand::moba_arena(2), None, 1)
            .unwrap()
            .lease_id,
        LeaseId(1)
    );
    drop(cluster);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn channel_growth_keeps_old_routes_and_counters_across_checkpoints() {
    let dir = path("channels");
    let mut d = ClusterDirector::new(1000);
    let mut t = WorldMapTopologyController::default();
    d.register_node(A, "ws://a", NodeCapacity::default(), 0);
    for i in 1..=300 {
        t.register_map(
            MapId(i),
            format!("map{i}"),
            MapScalingMode::default_dynamic_channels(),
            A,
            3,
        );
    }
    let mut c = DurableCluster::create(&dir, HISTORY, d, t).unwrap();
    let mut live = Inventory::empty(A);
    for i in 1..=300 {
        live.maps.insert(
            ChannelKey {
                map: MapId(i),
                channel: ChannelId::PRIMARY,
            },
            u64::from(i),
        );
    }
    admit(&mut c, &live, &[], 0).unwrap();
    registered(&mut c, B, 0);
    let extra = c.open_channel(KEY.map, Some(B), 1).unwrap();
    assert_eq!(extra.key.channel, ChannelId(2));
    assert_eq!(
        c.route(KEY.map, Some(ChannelId(2)), 1)
            .unwrap()
            .authority_node,
        A
    );
    let mut second = Inventory::empty(B);
    second.maps.insert(extra.key, extra.epoch);
    admit(&mut c, &second, &[], 2).unwrap();
    assert_eq!(
        c.route(KEY.map, Some(ChannelId(2)), 2)
            .unwrap()
            .authority_node,
        B
    );
    for i in 1..=130 {
        let lease = c
            .schedule(WorkloadDemand::moba_arena(2), Some(A), i)
            .unwrap();
        assert_eq!(c.route(KEY.map, None, i).unwrap().authority_node, A);
        c.release_if_current(lease.lease_id, A, lease.lease_epoch)
            .unwrap();
    }
    assert!(c.journal.retained_log_files() < 256);
    drop(c);
    let mut c = open(&dir);
    assert_eq!(c.expected_inventory(A), live);
    assert_eq!(c.expected_inventory(B), second);
    admit(&mut c, &live, &[], 0).unwrap();
    admit(&mut c, &second, &[], 1).unwrap();
    let later = c.open_channel(KEY.map, Some(B), 2).unwrap();
    assert_eq!(later.key.channel, ChannelId(3));
    assert!(later.epoch > extra.epoch);
    assert_eq!(c.map_lease(later.key).unwrap().lease_id, LeaseId(132));
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn exhausted_counters_return_errors_without_mutating_the_layout() {
    let dir = path("exhausted");
    let mut c = create(&dir);
    registered(&mut c, A, 0);
    let initial = c.journal.mark();
    c.layout.director.next_epoch = u64::MAX;
    assert!(matches!(
        c.schedule(WorkloadDemand::moba_arena(2), None, 0),
        Err(ControlError::SequenceExhausted)
    ));
    c.layout.director.next_epoch = 1;
    c.layout.topology.next_map_epoch = u64::MAX;
    assert!(matches!(
        c.register_map(
            KEY.map,
            "full",
            MapScalingMode::default_dynamic_channels(),
            A,
            1
        ),
        Err(ControlError::SequenceExhausted)
    ));
    assert_eq!(c.journal.mark(), initial);
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

fn pressure_report(node: NodeId, stamp: u64, cpu: u32, egress: u32) -> EdgeHeartbeatWire {
    EdgeHeartbeatWire {
        node_id: node.0,
        timestamp_ms: stamp,
        lifecycle_code: NodeLifecycle::Active as u8,
        measured_cpu_millicores: cpu,
        measured_egress_kbps: egress,
        measured_ingress_kbps: 0,
        used_memory_mib: 0,
        active_match_rooms: 0,
        active_gateway_conns: 0,
        reserved_cpu_millicores: 0,
        reserved_egress_kbps: 0,
    }
}

#[test]
fn capacity_window_heartbeat_does_not_confirm_pending_channels() {
    let dir = path("capacity-window");
    let mut c = create(&dir);
    let (owner, _) = install_primary(&mut c);
    registered(&mut c, B, 0);
    registered(&mut c, C, 0);
    for hb in [
        pressure_report(A, 1, 2000, 0),
        pressure_report(B, 1, 0, 5000),
        pressure_report(C, 1, 0, 3000),
    ] {
        assert!(c.ingest_heartbeat_at(hb, 1));
    }
    c.observe_map(owner, MapChannelObservation {
        map_id: KEY.map, channel_id: KEY.channel, active_players: 40,
        active_monsters: 4, measured_cpu_mcpu: 200,
    }, 1).unwrap();
    let extra = c.open_channel_if_needed(KEY.map, 2).unwrap().unwrap();
    assert_eq!(extra.node, C);
    let demand = c.map_lease(extra.key).unwrap().demand;
    assert_eq!(demand.egress_kbps, 1025);
    let before = c.journal.mark();
    for stamp in 2..=4 {
        assert!(c.ingest_heartbeat_at(pressure_report(C, stamp, 0, 3000), stamp));
        assert!(matches!(c.schedule(demand, Some(C), stamp), Err(ControlError::Unavailable)),
            "two 1025 kbps leases plus the existing 3000 exceed the 4400 kbps ceiling");
        assert_eq!(c.journal.mark(), before);
    }
    let mut live = Inventory::empty(C);
    live.maps.insert(extra.key, extra.epoch);
    admit(&mut c, &live, &[], 5).unwrap();
    assert_eq!(c.route(KEY.map, None, 5).unwrap().authority_node, C);
    // A fresh report after inventory confirmation can include the new line.
    assert!(c.ingest_heartbeat_at(pressure_report(C, 6, 0, 3000), 6));
    assert_eq!(c.schedule(demand, None, 6).unwrap().node_id, C);
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn capacity_window_rechecks_pressure_until_activation_but_never_replans_a_live_owner() {
    let dir = path("capacity-activation");
    let mut c = create(&dir);
    let (old, _) = install_primary(&mut c);
    registered(&mut c, B, 0);
    registered(&mut c, C, 0);
    c.save_map_image(old, 1, b"state", 1).unwrap();
    c.fence_map(old).unwrap();
    let image = c.plan_map_recovery(old, 2, |id, _| id == B).unwrap();
    let target = image.stamp.authority;
    let before = c.journal.mark();
    for hb in [pressure_report(B, 3, 2000, 0), pressure_report(B, 4, 0, 5000)] {
        assert!(c.ingest_heartbeat_at(hb, hb.timestamp_ms));
        assert!(matches!(c.authorize_map_activation(image.stamp, "ws://node2", 4),
            Err(ControlError::Unavailable)));
        assert_eq!(c.journal.mark(), before);
        assert_eq!(c.map_recoveries().unwrap(), [(target, RecoveryPhase::Restoring)]);
        assert!(c.route(KEY.map, None, 4).is_none());
    }
    assert!(c.ingest_heartbeat_at(pressure_report(B, 5, 0, 0), 5));
    c.authorize_map_activation(image.stamp, "ws://node2", 5).unwrap();
    // Activation can have succeeded even if the acknowledgement was lost.
    assert!(c.ingest_heartbeat_at(pressure_report(B, 6, 0, 5000), 6));
    c.authorize_map_activation(image.stamp, "ws://node2", 6).unwrap();
    assert!(c.plan_map_recovery(target, 6, |_, _| true).is_err());
    let mut live = Inventory::empty(B);
    live.maps.insert(KEY, target.epoch);
    c.confirm_map_recovery(image.stamp, &live, "ws://node2", 6).unwrap();
    assert_eq!(c.route(KEY.map, None, 6).unwrap().authority_node, B);
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn capacity_window_counts_a_parked_map_once_and_budgets_its_future_traffic() {
    let dir = path("capacity-parked");
    let mut c = create(&dir);
    let (old, _) = install_primary(&mut c);
    registered(&mut c, B, 0);
    c.observe_map(
        old,
        MapChannelObservation {
            map_id: KEY.map,
            channel_id: KEY.channel,
            active_players: 96,
            active_monsters: 4,
            measured_cpu_mcpu: 200,
        },
        1,
    ).unwrap();
    c.save_map_image(old, 1, b"state", 1).unwrap();
    c.fence_map(old).unwrap();
    let stamp = c.plan_map_recovery(old, 2, |_, _| true).unwrap().stamp;
    let demand = c.map_lease(KEY).unwrap().demand;
    assert_eq!(demand.egress_kbps, 2425);
    let cap = NodeCapacity::default();
    let ceiling = cap.safe_egress_ceiling_kbps();
    let mut report = pressure_report(B, 3, 0, 0);
    report.reserved_egress_kbps = demand.egress_kbps;
    report.reserved_cpu_millicores = demand.cpu_millicores;
    report.used_memory_mib = demand.memory_mib;

    // The sample predates mounting: these reservations are unrelated.
    assert!(c.ingest_heartbeat_at(report, 3));
    assert!(matches!(
        c.authorize_map_activation(stamp, "ws://node2", 3),
        Err(ControlError::Unavailable)
    ));
    report.active_match_rooms = 1;
    report.timestamp_ms = 4;
    report.measured_egress_kbps = ceiling - demand.egress_kbps + 1;
    assert!(c.ingest_heartbeat_at(report, 4));
    assert!(matches!(
        c.authorize_map_activation(stamp, "ws://node2", 4),
        Err(ControlError::Unavailable)
    ));
    report.timestamp_ms = 5;
    report.measured_egress_kbps -= 1;
    report.used_memory_mib = cap.safe_memory_ceiling_mib() + 1;
    assert!(c.ingest_heartbeat_at(report, 5));
    assert!(matches!(
        c.authorize_map_activation(stamp, "ws://node2", 5),
        Err(ControlError::Unavailable)
    ));
    report.timestamp_ms = 6;
    report.used_memory_mib -= 1;
    assert!(c.ingest_heartbeat_at(report, 6));
    c.authorize_map_activation(stamp, "ws://node2", 6).unwrap();
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn shared_egress_survives_placement_checkpoint_and_reconfiguration() {
    let dir = path("shared-reopen");
    let mut c = create(&dir);
    registered(&mut c, A, 0);
    registered(&mut c, B, 0);
    c.set_shared_egress(9, 2000, &[B, A]).unwrap();
    let demand = WorkloadDemand::dedicated_open_world_map(40, 0, 40);
    let first = c.schedule(demand, Some(A), 1).unwrap();
    let mark = c.journal.mark();
    assert!(c.ingest_heartbeat_at(pressure_report(A, 2, 0, 500), 2));
    assert_eq!(c.shared_egress(B).unwrap().used_kbps, 1525);
    assert!(matches!(c.schedule(demand, Some(B), 3), Err(ControlError::Unavailable)));
    assert!(matches!(
        c.set_shared_egress(10, 5000, &[B, C]),
        Err(ControlError::InvalidLayout)
    ));
    assert_eq!(c.journal.mark(), mark);
    c.journal.checkpoint().unwrap();
    drop(c);
    let mut c = open(&dir);
    registered(&mut c, B, 4);
    // Cold start discards the 500 kbps sample, but retains A's committed
    // lease even before A re-registers.
    assert_eq!(c.shared_egress(B).unwrap().remaining_kbps(), 975);
    assert!(matches!(c.schedule(demand, Some(B), 5), Err(ControlError::Unavailable)));
    c.set_shared_egress(9, 2050, &[A, B]).unwrap();
    assert_eq!(c.schedule(demand, Some(B), 6).unwrap().node_id, B);
    assert_eq!(c.shared_egress(A).unwrap().remaining_kbps(), 0);
    c.remove_shared_egress(9).unwrap();
    drop(c);
    let c = open(&dir);
    assert!(c.shared_egress(B).is_none());
    assert_eq!(c.lease(first.lease_id).unwrap().lease_epoch, first.lease_epoch);
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn shared_egress_rechecks_sibling_usage_before_first_activation_only() {
    let dir = path("shared-recovery");
    let mut c = create(&dir);
    let (old, _) = install_primary(&mut c);
    registered(&mut c, B, 0);
    registered(&mut c, C, 0);
    c.set_shared_egress(1, 4400, &[B, C]).unwrap();
    c.save_map_image(old, 1, b"state", 1).unwrap();
    c.fence_map(old).unwrap();
    assert!(c.ingest_heartbeat_at(pressure_report(C, 2, 0, 4000), 2));
    assert!(matches!(
        c.plan_map_recovery(old, 2, |_, _| true),
        Err(ControlError::Unavailable)
    ));
    assert!(c.ingest_heartbeat_at(pressure_report(C, 3, 0, 3000), 3));
    let stamp = c.plan_map_recovery(old, 3, |id, _| id == B).unwrap().stamp;
    let kbps = c.map_lease(KEY).unwrap().demand.egress_kbps;
    let before = c.journal.mark();
    assert!(c.ingest_heartbeat_at(pressure_report(C, 4, 0, 4401 - kbps), 4));
    assert!(matches!(
        c.authorize_map_activation(stamp, "ws://node2", 4),
        Err(ControlError::Unavailable)
    ));
    assert_eq!(c.journal.mark(), before);
    assert_eq!(c.map_recoveries().unwrap()[0].1, RecoveryPhase::Restoring);
    assert!(c.ingest_heartbeat_at(pressure_report(C, 5, 0, 4400 - kbps), 5));
    c.authorize_map_activation(stamp, "ws://node2", 5).unwrap();
    assert!(c.ingest_heartbeat_at(pressure_report(C, 6, 0, 5000), 6));
    c.authorize_map_activation(stamp, "ws://node2", 6).unwrap();
    assert!(c.route(KEY.map, None, 6).is_none());
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn shared_egress_recovery_compares_the_link_peak_even_when_both_targets_fit() {
    let dir = path("shared-peak");
    let mut c = create(&dir);
    let (old, _) = install_primary(&mut c);
    registered(&mut c, B, 0);
    registered(&mut c, C, 0);
    c.set_shared_egress(1, 4400, &[A, B]).unwrap();
    assert!(c.ingest_heartbeat_at(pressure_report(A, 1, 0, 3000), 1));
    assert!(c.ingest_heartbeat_at(pressure_report(C, 1, 0, 1000), 1));
    c.save_map_image(old, 1, b"state", 1).unwrap();
    c.fence_map(old).unwrap();
    // B is locally idle but would use A's busier link. C has its own.
    let target = c.plan_map_recovery(old, 2, |_, _| true).unwrap();
    assert_eq!(target.stamp.authority.node, C);
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn shared_egress_codec_requires_unique_canonical_membership() {
    let dir = path("shared-rows");
    let mut c = create(&dir);
    let initial = codec::encode(&c.layout).unwrap();
    c.set_shared_egress(1, 4400, &[A, B]).unwrap();
    let rows = codec::encode(&c.layout).unwrap();
    let (&key, value) = rows.iter().find(|(k, _)| !initial.contains_key(k)).unwrap();
    for invalid in [
        value[..value.len() - 1].to_vec(),
        [value[..8].to_vec(), B.0.to_le_bytes().to_vec(), A.0.to_le_bytes().to_vec()].concat(),
        [value[..12].to_vec(), A.0.to_le_bytes().to_vec()].concat(),
    ] {
        let mut broken = rows.clone();
        broken.insert(key, invalid.into());
        assert!(matches!(codec::decode(&broken), Err(ControlError::InvalidLayout)));
    }
    let mut overlap = rows.clone();
    overlap.insert(RecordKey { id: 2, ..key }, value.clone());
    assert!(matches!(codec::decode(&overlap), Err(ControlError::InvalidLayout)));
    c.remove_shared_egress(1).unwrap();
    assert_eq!(initial, codec::encode(&c.layout).unwrap());
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn channel_advice_tracks_thresholds_and_placement_without_consuming_a_lease() {
    let dir = path("capacity-advice");
    let mut c = create(&dir);
    let (primary, _) = install_primary(&mut c);
    let observe = |c: &mut DurableCluster, players, now| {
        c.observe_map(primary, MapChannelObservation {
            map_id: KEY.map, channel_id: KEY.channel, active_players: players,
            active_monsters: 4, measured_cpu_mcpu: 100,
        }, now).unwrap();
    };
    observe(&mut c, 40, 1);
    let next = c.layout.director.next_lease_id;
    let peek = |c: &DurableCluster, now| c.channel_advice(KEY.map, now).unwrap();
    for (stamp, load, threshold) in [(1, 0, 80), (2, 1400, 60)] {
        assert!(c.ingest_heartbeat_at(pressure_report(A, stamp, load, 0), stamp));
        assert_eq!(peek(&c, stamp), ChannelAdvice::Hold {
            channel: KEY.channel, players: 40, open_at: threshold,
        });
    }
    assert!(c.ingest_heartbeat_at(pressure_report(A, 3, 1700, 0), 3));
    let ChannelAdvice::NeedCapacity { early: true, gap } = peek(&c, 3) else { panic!() };
    assert_eq!(gap.node, A);
    assert!(gap.requires_cool_node);
    assert_eq!(gap.cpu_millicores, 109);
    assert!(peek(&c, 3).to_string().contains("CPU"));
    assert_eq!(peek(&c, 1004), ChannelAdvice::AwaitAuthority);
    registered(&mut c, B, 1004);
    assert!(c.ingest_heartbeat_at(pressure_report(A, 4, 1700, 0), 1005));
    assert_eq!(peek(&c, 1005), ChannelAdvice::Open { node: B, early: true });
    // A fresh heartbeat can invalidate a previous recommendation.
    let mut report = pressure_report(B, 1, 0, 0);
    report.used_memory_mib = NodeCapacity::default().safe_memory_ceiling_mib();
    assert!(c.ingest_heartbeat_at(report, 1006));
    let ChannelAdvice::NeedCapacity { gap, .. } = peek(&c, 1006) else { panic!() };
    assert_eq!(gap.node, B);
    assert_eq!(gap.memory_mib, 53);
    assert!(c.open_channel_if_needed(KEY.map, 1006).unwrap().is_none());
    assert_eq!(c.layout.director.next_lease_id, next);
    assert!(c.ingest_heartbeat_at(pressure_report(B, 2, 0, 0), 1007));
    observe(&mut c, 80, 1007);
    assert_eq!(peek(&c, 1007), ChannelAdvice::Open { node: B, early: false });
    let extra = c.open_channel_if_needed(KEY.map, 1007).unwrap().unwrap();
    assert_eq!(extra.node, B);
    assert_eq!(peek(&c, 1007), ChannelAdvice::AwaitAuthority);
    assert_eq!(c.layout.director.next_lease_id, next + 1);
    assert_eq!(c.authority(KEY), Some(primary));
}

#[test]
fn channel_advice_distinguishes_shared_shortfall_from_local_egress_and_policy() {
    let dir = path("capacity-shared");
    let mut c = create(&dir);
    let (primary, _) = install_primary(&mut c);
    registered(&mut c, B, 0);
    c.set_shared_egress_mbps(9, 5, &[A, B]).unwrap();
    c.observe_map(primary, MapChannelObservation {
        map_id: KEY.map, channel_id: KEY.channel, active_players: 80,
        active_monsters: 0, measured_cpu_mcpu: 100,
    }, 1).unwrap();
    for node in [A, B] {
        assert!(c.ingest_heartbeat_at(pressure_report(node, 1, 0, 2200), 2));
    }
    let advice = c.channel_advice(KEY.map, 2).unwrap();
    let ChannelAdvice::NeedCapacity { early: false, gap } = advice else { panic!() };
    assert_eq!(gap.shared_group, Some(9));
    assert_eq!(gap.shared_kbps, 1025);
    assert_eq!(gap.egress_kbps, 0);
    assert!(advice.to_string().contains("共享出口组 9 缺 1025 kbps"));
    c.remove_shared_egress(9).unwrap();
    for node in [A, B] {
        assert!(c.ingest_heartbeat_at(pressure_report(node, 2, 0, 3800), 3));
    }
    let ChannelAdvice::NeedCapacity { gap, .. } = c.channel_advice(KEY.map, 3).unwrap() else { panic!() };
    assert_eq!(gap.egress_kbps, 425);
    assert_eq!(gap.shared_group, None);
    let map = c.layout.topology.maps.get_mut(&KEY.map).unwrap();
    map.next_channel_num = u16::MAX;
    assert_eq!(c.channel_advice(KEY.map, 4).unwrap(), ChannelAdvice::AtLimit);
    c.layout.topology.maps.get_mut(&KEY.map).unwrap().control_policy =
        crate::world_topology::MapControlPolicy::ManualPinnedColocated;
    assert_eq!(c.channel_advice(KEY.map, 4).unwrap(), ChannelAdvice::Policy);
}
