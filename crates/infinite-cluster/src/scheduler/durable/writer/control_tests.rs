use super::*;
use crate::scheduler::durable::tests::{B, create, install_primary, registered};

pub(super) fn heartbeat(seq: u64) -> EdgeHeartbeatWire {
    EdgeHeartbeatWire {
        node_id: A.0,
        timestamp_ms: seq,
        lifecycle_code: NodeLifecycle::Active as u8,
        reserved_cpu_millicores: 0,
        measured_cpu_millicores: 20,
        measured_egress_kbps: 0,
        measured_ingress_kbps: 0,
        used_memory_mib: 0,
        active_match_rooms: 0,
        active_gateway_conns: 0,
        reserved_egress_kbps: 0,
    }
}

fn wait<T>(ticket: mpsc::Receiver<T>) -> T {
    ticket.recv_timeout(Duration::from_secs(8)).unwrap()
}

#[test]
fn saturated_queues_preserve_management_barrier_and_route_order() {
    let dir = path("priority-fence");
    let (mut c, owners) = maps(&dir, 4);
    registered(&mut c, B, 0);
    let owner = owners[3];
    let mut writer = MapWriter::start(
        c,
        0,
        MapWriterOptions {
            max_pending: 4,
            max_batch: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let client = writer.submitter();
    let sender = client.clone();
    let (writes, hb, queries) = writer
        .control(move |_, _| {
            let writes: Vec<_> = owners
                .into_iter()
                .map(|a| sender.try_submit(&initial(a, b"saved")).unwrap())
                .collect();
            let hb = sender.try_heartbeat(heartbeat(1)).unwrap();
            let queries: Vec<_> = (1..FAST_LIMIT)
                .map(|_| sender.try_route(owner.key.map, None).unwrap())
                .collect();
            assert_eq!(
                sender.try_heartbeat(heartbeat(2)).unwrap_err(),
                MapSubmitError::Full
            );
            (writes, hb, queries)
        })
        .unwrap();
    let after = client.clone();
    let (recovery, later) = writer
        .control(move |c, now| {
            let mut offline = heartbeat(2);
            offline.lifecycle_code = NodeLifecycle::Offline as u8;
            assert!(c.ingest_heartbeat_at(offline, now));
            // The old process has been fenced by the synthetic host.
            let recovery = c.reassign_fenced_map(owner, Some(B), now).unwrap();
            let later = after.try_route(owner.key.map, None).unwrap();
            (recovery, later)
        })
        .unwrap();
    for write in writes {
        assert_eq!(outcome(write).unwrap().revision, 1);
    }
    assert!(wait(hb));
    for query in queries {
        assert_eq!(wait(query).unwrap().authority_node, A);
    }
    assert_eq!(recovery.stamp.authority.node, B);
    assert_eq!(recovery.bytes, b"saved");
    assert!(wait(later).is_none());
    drop(writer);
    let stats = client.control_stats();
    assert_eq!(
        (stats.routes, stats.full, stats.peak_pending, stats.pending),
        (FAST_LIMIT as u64, 1, FAST_LIMIT, 0)
    );
    assert_eq!(
        client.try_route(owner.key.map, None).unwrap_err(),
        MapSubmitError::Closed
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn stalled_worker_cannot_turn_an_old_report_into_a_fresh_lease() {
    let dir = path("priority-clock");
    let mut c = create(&dir);
    let (owner, _) = install_primary(&mut c);
    let mut writer = MapWriter::start(c, 0, Default::default()).unwrap();
    let sender = writer.submitter();
    let (hb, route) = writer
        .control(move |_, _| {
            let hb = sender.try_heartbeat(heartbeat(1)).unwrap();
            let route = sender.try_route(owner.key.map, None).unwrap();
            thread::sleep(Duration::from_millis(1100));
            (hb, route)
        })
        .unwrap();
    assert!(wait(hb));
    assert!(wait(route).is_none());
    writer
        .control(|c, now| {
            assert_eq!(c.expire_stale_nodes(now), [A]);
            assert!(c.ingest_heartbeat_at(heartbeat(2), now));
        })
        .unwrap();
    let mut c = writer.shutdown().unwrap();
    assert!(c.route(owner.key.map, None, 1200).is_none());
    let live = c.expected_inventory(A);
    admit(&mut c, &live, &[], 3000).unwrap();
    let mut old = heartbeat(999);
    old.lifecycle_code = NodeLifecycle::Offline as u8;
    assert!(!c.ingest_heartbeat_at(old, 2999));
    assert!(c.ingest_heartbeat_at(heartbeat(1), 3000));
    assert_eq!(
        c.route(owner.key.map, None, 3001).unwrap().authority_node,
        A
    );
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn offline_signal_blocks_already_queued_snapshot() {
    let dir = path("priority-offline");
    let (c, owners) = maps(&dir, 1);
    let owner = owners[0];
    let mut writer = MapWriter::start(c, 0, Default::default()).unwrap();
    let client = writer.submitter();
    let (write, hb, repeated, route) = writer
        .control(move |_, _| {
            let ticket = client.try_submit(&initial(owner, b"obsolete")).unwrap();
            let mut offline = heartbeat(5);
            offline.lifecycle_code = NodeLifecycle::Offline as u8;
            (
                ticket,
                client.try_heartbeat(offline).unwrap(),
                client.try_heartbeat(heartbeat(4)).unwrap(),
                client.try_route(owner.key.map, None).unwrap(),
            )
        })
        .unwrap();
    assert!(wait(hb));
    assert!(!wait(repeated));
    assert!(wait(route).is_none());
    assert!(matches!(
        &*outcome(write).unwrap_err(),
        ControlError::StaleOwner
    ));
    assert_eq!(writer.submitter().control_stats().rejected_heartbeats, 1);
    assert!(matches!(
        writer.shutdown().unwrap().map_image(owner.key),
        Err(ControlError::MissingImage)
    ));
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(feature = "fault-injection")]
mod faults {
    use super::*;
    use infinite_store::{FrameKind, IoStage};

    #[test]
    fn priority_reads_pass_a_burst_without_reordering_handover() {
        let dir = path("priority-burst");
        let (mut c, owners) = maps(&dir, 16);
        let map = owners[0].key.map;
        let (entered, blocked) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let resume = Mutex::new(resume);
        let sequence = c.journal.mark().sequence + 1;
        c.journal.set_fault_hook(Some(Arc::new(move |p| {
            if p.kind == FrameKind::Transaction && p.stage == IoStage::AfterWrite {
                if p.sequence == sequence {
                    entered.send(()).unwrap();
                    resume
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(8))
                        .unwrap();
                }
                thread::sleep(Duration::from_millis(8));
            }
            Ok(())
        })));
        let mut writer = MapWriter::start(
            c,
            0,
            MapWriterOptions {
                max_pending: 16,
                max_batch: 1,
                ..Default::default()
            },
        )
        .unwrap();
        let sender = writer.submitter();
        let writes = queue(
            &mut writer,
            owners.into_iter().map(|a| initial(a, b"ok")).collect(),
        );
        wait(blocked);
        // All slots are charged. One transaction is already in the OS write
        // path and 15 still await processing when the heartbeat arrives.
        assert_eq!(sender.stats().pending, 16);
        let start = Instant::now();
        let hb = sender.try_heartbeat(heartbeat(1)).unwrap();
        let route = sender.try_route(map, None).unwrap();
        release.send(()).unwrap();
        assert!(wait(hb));
        assert_eq!(wait(route).unwrap().authority_node, A);
        let priority = start.elapsed();
        let seq = writer
            .control(move |c, now| {
                assert!(c.route(map, None, now).is_some());
                c.journal.mark().sequence
            })
            .unwrap();
        let barrier = start.elapsed();
        assert_eq!(seq, 32);
        for t in writes {
            outcome(t).unwrap();
        }
        println!("16 writes x 8 ms, priority={priority:?}, FIFO barrier={barrier:?}");
        drop(writer);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn commits_and_routing_continue_during_snapshot_io_and_prefix_prune() {
        let dir = path("priority-checkpoint");
        let (mut c, owners) = maps(&dir, 6);
        let bytes = vec![1u8; codec::MAX_IMAGE];
        for &owner in &owners[..4] {
            c.save_map_image(owner, 1, &bytes, 0).unwrap();
        }
        assert!(c.checkpoint_due());
        let prefix = c.journal.mark().sequence;
        let (reached, points) = mpsc::channel();
        let (resume, unblock) = mpsc::channel();
        let unblock = Mutex::new(unblock);
        c.journal.set_fault_hook(Some(Arc::new(move |p| {
            if p.kind == FrameKind::Checkpoint
                && matches!(p.stage, IoStage::BeforeCreate | IoStage::BeforePrune)
            {
                reached.send((p.stage, p.sequence)).unwrap();
                unblock
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(12))
                    .unwrap();
            }
            Ok(())
        })));
        let mut writer = MapWriter::start(c, 0, Default::default()).unwrap();
        let client = writer.submitter();
        for (stage, &owner) in [IoStage::BeforeCreate, IoStage::BeforePrune]
            .iter()
            .zip(&owners[4..])
        {
            assert_eq!(
                points.recv_timeout(Duration::from_secs(12)).unwrap(),
                (*stage, prefix)
            );
            let sender = client.clone();
            let (route, ticket) = writer
                .control(move |c, _| {
                    assert!(c.journal.background_checkpoint_pending());
                    assert!(!c.journal.start_background_checkpoint().unwrap());
                    (
                        sender.try_route(owner.key.map, None).unwrap(),
                        sender.try_submit(&initial(owner, b"after")).unwrap(),
                    )
                })
                .unwrap();
            assert_eq!(wait(route).unwrap().authority_node, A);
            assert_eq!(outcome(ticket).unwrap().revision, 1);
            resume.send(()).unwrap();
        }
        let c = writer.shutdown().unwrap();
        assert_eq!(client.control_stats().checkpoints, 1);
        assert!(client.checkpoint_error().is_none());
        assert!(!c.journal.background_checkpoint_pending());
        assert_eq!(c.journal.retained_log_files(), 2);
        drop(c);
        let c = open(&dir);
        for &owner in &owners[..4] {
            assert_eq!(c.map_image(owner.key).unwrap().bytes, bytes);
        }
        for &owner in &owners[4..] {
            assert_eq!(c.map_image(owner.key).unwrap().bytes, b"after");
        }
        drop(c);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_maintenance_stops_admission_but_preserves_confirmed_commits() {
        for stage in [
            IoStage::BeforeCreate,
            IoStage::BeforePublish,
            IoStage::AfterPublish,
            IoStage::BeforePrune,
        ] {
            let dir = path("priority-failure");
            let (mut c, owners) = maps(&dir, 1);
            let stamp = c.save_map_image(owners[0], 1, b"safe", 0).unwrap();
            c.journal.set_fault_hook(Some(Arc::new(move |p| {
                if p.kind == FrameKind::Checkpoint && p.stage == stage {
                    return Err(std::io::Error::other("injected maintenance failure"));
                }
                Ok(())
            })));
            assert!(c.journal.start_background_checkpoint().unwrap());
            let writer = MapWriter::start(c, 0, Default::default()).unwrap();
            let client = writer.submitter();
            let c = writer.shutdown().unwrap();
            assert!(c.journal.stopped());
            let err = client.checkpoint_error().unwrap();
            assert_eq!(
                matches!(&*err, JournalError::Published { .. }),
                stage == IoStage::AfterPublish
            );
            assert_eq!(
                client.try_heartbeat(heartbeat(1)).unwrap_err(),
                MapSubmitError::Closed
            );
            drop(c);
            assert_eq!(open(&dir).map_image(owners[0].key).unwrap().stamp, stamp);
            fs::remove_dir_all(dir).unwrap();
        }
    }
}
