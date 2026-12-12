use super::super::tests::{
    A, B, HISTORY, KEY, admit, create, install_primary, open, path, registered,
};
use super::*;
use std::{fs, process::Command};

fn edit<'a>(offset: u32, expected: &'a [u8], replacement: &'a [u8]) -> MapEdit<'a> {
    MapEdit {
        offset,
        expected,
        replacement,
    }
}

#[test]
fn encoded_size_limit_and_persisted_header_match_the_existing_format() {
    let dir = path("event-size");
    let mut c = create(&dir);
    let (owner, _) = install_primary(&mut c);
    let len = (MAX_BYTES - 40 - 6) / 2;
    let before = vec![7; len + 1];
    let after = vec![8; len + 1];
    let base = c.save_map_image(owner, 1, &before, 0).unwrap();
    assert!(matches!(
        encode_event(base, &[edit(0, &before, &after)]),
        Err(Bad)
    ));
    let edits = [edit(1, &before[..len], &after[..len])];
    let mut bytes = base.revision.to_le_bytes().to_vec();
    bytes.extend(base.digest);
    bytes.extend(1u32.to_le_bytes());
    bytes.extend((len as u16).to_le_bytes());
    bytes.extend(&before[..len]);
    bytes.extend(&after[..len]);
    assert_eq!(bytes.len(), MAX_BYTES);
    assert_eq!(&*encode_event(base, &edits).unwrap(), bytes.as_slice());
    let stamp = c.append_map_event(base, &edits, 1).unwrap();
    let mut header = Vec::from(*b"IME1");
    header.extend(1u16.to_le_bytes());
    header.extend(2u64.to_le_bytes());
    header.extend(stamp.digest);
    header.extend(link(base.digest, &bytes));
    assert_eq!(&*c.journal.records()[&key(owner.key, 0)], header.as_slice());
    drop(c);
    let mut expected = after;
    expected[0] = 7;
    assert_eq!(open(&dir).map_image(owner.key).unwrap().bytes, expected);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn exit_after_fold_before_ack() {
    const CHILD: &str = "INFINITE_EVENT_CRASH_DIR";
    if let Some(dir) = std::env::var_os(CHILD) {
        let mut c = create(Path::new(&dir));
        let (owner, _) = install_primary(&mut c);
        let mut stamp = c.save_map_image(owner, 1, &0u32.to_le_bytes(), 0).unwrap();
        // Cross four folds and an automatic journal checkpoint.
        for i in 0..257u32 {
            stamp = c
                .append_map_event(
                    stamp,
                    &[edit(0, &i.to_le_bytes(), &(i + 1).to_le_bytes())],
                    1,
                )
                .unwrap();
        }
        std::process::exit(73);
    }
    let dir = path("fold");
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "scheduler::durable::events::tests::exit_after_fold_before_ack",
        ])
        .env(CHILD, &dir)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(73));
    std::thread::sleep(Duration::from_millis(25));
    let mut c = open(&dir);
    let owner = c.authority(KEY).unwrap();
    let mut live = Inventory::empty(A);
    live.maps.insert(KEY, owner.epoch);
    let prev = ImageStamp {
        authority: owner,
        revision: 257,
        digest: Sha256::digest(256u32.to_le_bytes()).into(),
    };
    let recovered = c.map_image(KEY).unwrap();
    assert_eq!(recovered.stamp.revision, 258);
    assert_eq!(recovered.bytes, 257u32.to_le_bytes());
    assert_eq!(
        c.journal
            .records()
            .keys()
            .filter(|k| k.table >= HEAD)
            .count(),
        2
    );
    assert!(admit(&mut c, &live, &[prev], 0).is_err());
    admit(&mut c, &live, &[recovered.stamp], 1).unwrap();
    let mark = c.journal.mark();
    let ack = c
        .append_map_event(
            prev,
            &[edit(0, &256u32.to_le_bytes(), &257u32.to_le_bytes())],
            2,
        )
        .unwrap();
    assert_eq!(ack, recovered.stamp);
    assert_eq!(c.journal.mark(), mark);
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn atomic_edits_and_stale_snapshots() {
    let dir = path("edits");
    let mut c = create(&dir);
    let (owner, _) = install_primary(&mut c);
    let base = c.save_map_image(owner, 5, b"abcde", 1).unwrap();
    let mark = c.journal.mark();
    let a = edit(0, b"a", b"A");
    let b = edit(2, b"cd", b"CD");
    let large = vec![0; MAX_BYTES];
    for invalid in [
        vec![],
        vec![a, edit(2, b"x", b"X")],
        vec![a, a],
        vec![b, a],
        vec![edit(1, b"b", b"b")],
        vec![edit(1, b"b", b"")],
        vec![edit(u32::MAX, b"e", b"x")],
        vec![a; MAX_EDITS + 1],
        vec![edit(0, &large, &large)],
    ] {
        assert!(matches!(c.append_map_event(base, &invalid, 1), Err(Bad)));
    }
    assert_eq!(c.journal.mark(), mark);
    assert_eq!(c.map_image(KEY).unwrap().bytes, b"abcde");
    let first = c.append_map_event(base, &[a, b], 1).unwrap();
    // Discard a partially edited cached image on error.
    assert!(matches!(
        c.append_map_event(first, &[edit(0, b"A", b"x"), edit(4, b"z", b"E")], 1),
        Err(Bad)
    ));
    let last = c
        .append_map_event(first, &[edit(4, b"e", b"E")], 1)
        .unwrap();
    assert_eq!(c.map_image(KEY).unwrap().bytes, b"AbCDE");
    assert!(matches!(
        c.append_map_event(base, &[a, b], 1),
        Err(Conflict)
    ));
    assert!(matches!(
        c.save_map_image(owner, 10, b"old", 1),
        Err(Conflict)
    ));
    assert!(matches!(
        c.replace_map_image(first, 10, b"old", 1),
        Err(Conflict)
    ));
    let fresh = c.replace_map_image(last, 10, b"schema2", 1).unwrap();
    assert_eq!(c.replace_map_image(last, 10, b"schema2", 2).unwrap(), fresh);
    assert!(c.journal.records().keys().all(|k| k.table < HEAD));
    drop(c);
    assert_eq!(open(&dir).map_image(KEY).unwrap().bytes, b"schema2");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn incomplete_or_inconsistent_tail_blocks_recovery() {
    for variant in 0..5 {
        let dir = path("invalid-tail");
        let mut c = create(&dir);
        let (owner, _) = install_primary(&mut c);
        let base = c.save_map_image(owner, 2, b"a", 1).unwrap();
        c.append_map_event(base, &[edit(0, b"a", b"b")], 1).unwrap();
        let key = key(KEY, [0, 1, 2, 0, 1][variant]);
        let value = match variant {
            0 | 1 => None,
            2 => Some(Arc::from(&b"extra"[..])),
            _ => {
                let mut bytes = c.journal.records()[&key].to_vec();
                *bytes.last_mut().unwrap() ^= 1;
                Some(bytes.into())
            }
        };
        c.commit(&[Change { key, value }]).unwrap();
        drop(c);
        assert!(DurableCluster::open(&dir, HISTORY, Duration::from_millis(1)).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}

fn report(node: NodeId, time: u64, cpu: u32) -> EdgeHeartbeatWire {
    EdgeHeartbeatWire {
        node_id: node.0,
        timestamp_ms: time,
        lifecycle_code: NodeLifecycle::Active as u8,
        measured_cpu_millicores: cpu,
        reserved_cpu_millicores: 0,
        measured_egress_kbps: 0,
        measured_ingress_kbps: 0,
        used_memory_mib: 0,
        active_match_rooms: 0,
        active_gateway_conns: 0,
        reserved_egress_kbps: 0,
    }
}

#[test]
fn partition_and_saturated_target_never_publish_a_partial_replay() {
    let dir = path("partition");
    let mut c = create(&dir);
    let (owner, _) = install_primary(&mut c);
    let base = c.save_map_image(owner, 1, b"a", 1).unwrap();
    let state = c.append_map_event(base, &[edit(0, b"a", b"b")], 2).unwrap();
    registered(&mut c, B, 10);
    // No more reports from A. B remains reachable but has no CPU headroom.
    assert!(c.ingest_heartbeat_at(report(B, 1, 2000), 950));
    assert!(c.route(KEY.map, None, 1001).is_none());
    assert_eq!(c.expire_stale_nodes(1001), [A]);
    let mark = c.journal.mark();
    // A delayed heartbeat and a delayed request cannot reactivate an expired owner.
    assert!(c.ingest_heartbeat_at(report(A, 1, 0), 1002));
    let late = [edit(0, b"b", b"c")];
    assert!(matches!(
        c.append_map_event(state, &late, 1002),
        Err(ControlError::StaleOwner)
    ));
    assert!(matches!(
        c.reassign_fenced_map(owner, Some(B), 1002),
        Err(ControlError::Unavailable)
    ));
    assert_eq!(c.journal.mark(), mark);
    assert_eq!(c.authority(KEY), Some(owner));
    assert!(c.ingest_heartbeat_at(report(B, 2, 25), 1003));
    let recovered = c.reassign_fenced_map(owner, Some(B), 1003).unwrap();
    assert_eq!(recovered.bytes, b"b");
    assert!(c.route(KEY.map, None, 1004).is_none());
    let mut live = Inventory::empty(B);
    live.maps.insert(KEY, recovered.stamp.authority.epoch);
    admit(&mut c, &live, &[recovered.stamp], 1004).unwrap();
    assert_eq!(c.route(KEY.map, None, 1005).unwrap().authority_node, B);
    assert!(matches!(
        c.append_map_event(state, &late, 1005),
        Err(ControlError::StaleOwner)
    ));
    c.append_map_event(recovered.stamp, &late, 1005).unwrap();
    drop(c);
    assert_eq!(open(&dir).map_image(KEY).unwrap().bytes, b"c");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn failed_commit_discards_the_working_image() {
    let dir = path("event-limit");
    let mut c = create(&dir);
    let (owner, live) = install_primary(&mut c);
    let base = c.save_map_image(owner, 1, b"abc", 1).unwrap();
    let max_live_bytes = c.journal.records().values().map(|v| v.len()).sum::<usize>() + 150;
    drop(c);
    let journal = Journal::open(
        &dir,
        JournalOptions {
            max_live_bytes,
            ..Default::default()
        },
    )
    .unwrap();
    let mut c = DurableCluster::cold(codec::decode(journal.records()).unwrap(), journal);
    admit(&mut c, &live, &[base], 0).unwrap();
    let one = c.append_map_event(base, &[edit(0, b"a", b"x")], 1).unwrap();
    let mark = c.journal.mark();
    let two = [edit(1, b"b", b"y")];
    assert!(matches!(
        c.append_map_event(one, &two, 1),
        Err(ControlError::Storage(JournalError::LiveLimit))
    ));
    assert_eq!(c.journal.mark(), mark);
    assert_eq!(c.map_image(KEY).unwrap().bytes, b"xbc");
    assert!(c.last_append.is_none());
    drop(c);
    let mut c = open(&dir);
    admit(&mut c, &live, &[one], 0).unwrap();
    c.append_map_event(one, &two, 1).unwrap();
    assert_eq!(c.map_image(KEY).unwrap().bytes, b"xyc");
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}
