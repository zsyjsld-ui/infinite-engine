use super::super::tests::{A, HISTORY, admit, open, path};
use super::*;
use std::{fs, path::PathBuf, process::Command as Process};

#[path = "adaptive_tests.rs"]
mod adaptive_tests;
#[path = "admission_tests.rs"]
mod admission_tests;
#[cfg(feature = "fault-injection")]
#[path = "backfill_load.rs"]
mod backfill_load;
#[path = "backfill_tests.rs"]
mod backfill_tests;
#[path = "batch_tests.rs"]
mod batch_tests;
#[path = "control_tests.rs"]
mod control_tests;
#[cfg(feature = "fault-injection")]
#[path = "mixed_load.rs"]
mod mixed_load;
#[cfg(feature = "fault-injection")]
#[path = "paced_load.rs"]
mod paced_load;
#[cfg(feature = "fault-injection")]
#[path = "pool_load.rs"]
mod pool_load;
#[path = "pool_tests.rs"]
mod pool_tests;
#[cfg(feature = "fault-injection")]
#[path = "priority_load.rs"]
mod priority_load;
#[cfg(feature = "fault-injection")]
#[path = "snapshot_load.rs"]
mod snapshot_load;
#[path = "snapshot_tests.rs"]
mod snapshot_tests;
#[cfg(feature = "fault-injection")]
#[path = "storage_tests.rs"]
mod storage_tests;

fn maps(dir: &Path, n: u32) -> (DurableCluster, Vec<Authority>) {
    let mut c = DurableCluster::create(
        dir,
        HISTORY,
        ClusterDirector::new(60_000),
        WorldMapTopologyController::default(),
    )
    .unwrap();
    let owners: Vec<_> = (1..=n)
        .map(|id| {
            c.register_map(
                MapId(id),
                "map",
                MapScalingMode::default_dynamic_channels(),
                A,
                1,
            )
            .unwrap()
        })
        .collect();
    let mut live = Inventory::empty(A);
    for owner in &owners {
        live.maps.insert(owner.key, owner.epoch);
    }
    admit(&mut c, &live, &[], 0).unwrap();
    (c, owners)
}

fn initial(owner: Authority, bytes: &[u8]) -> MapWrite {
    MapWrite::initial(owner, 1, Arc::from(bytes)).unwrap()
}
fn event(previous: ImageStamp, from: u8, to: u8) -> MapWrite {
    MapWrite::event(
        previous,
        &[MapEdit {
            offset: 0,
            expected: &[from],
            replacement: &[to],
        }],
    )
    .unwrap()
}
fn outcome(ticket: MapTicket) -> std::result::Result<ImageStamp, Arc<ControlError>> {
    ticket.recv_timeout(Duration::from_secs(15)).unwrap()
}

// Enqueue from a control callback so the whole batch is ready before the
// worker starts processing. No scheduler timing assumptions are needed.
fn queue(writer: &mut MapWriter, requests: Vec<MapWrite>) -> Vec<MapTicket> {
    let client = writer.submitter();
    writer
        .control(move |_, _| {
            requests
                .iter()
                .map(|req| client.try_submit(req).unwrap())
                .collect()
        })
        .unwrap()
}

#[test]
fn distinct_maps_share_a_commit_and_invalid_edits_are_isolated() {
    let dir = path("writer-group");
    let (cluster, owners) = maps(&dir, 4);
    let start = cluster.journal.mark().sequence;
    let mut writer = MapWriter::start(cluster, 0, Default::default()).unwrap();
    let client = writer.submitter();
    let tickets = queue(
        &mut writer,
        owners.iter().map(|&owner| initial(owner, b"a")).collect(),
    );
    let stamps: Vec<_> = tickets.into_iter().map(|t| outcome(t).unwrap()).collect();
    let edits = vec![
        event(stamps[0], 97, 98),
        event(stamps[1], 99, 100),
        MapWrite::replace(stamps[2], 2, Arc::from(&b"new"[..])).unwrap(),
        event(stamps[3], 97, 99),
    ];
    let mut tickets = queue(&mut writer, edits.clone()).into_iter();
    let mark = writer.control(|c, _| c.journal.mark()).unwrap();
    assert_eq!(mark.sequence, start + 2);
    assert_eq!(outcome(tickets.next().unwrap()).unwrap().revision, 2);
    assert!(matches!(
        &*outcome(tickets.next().unwrap()).unwrap_err(),
        ControlError::InvalidEvent
    ));
    for ticket in tickets {
        assert_eq!(outcome(ticket).unwrap().revision, 2);
    }
    let mut retries = queue(
        &mut writer,
        vec![edits[0].clone(), edits[2].clone(), initial(owners[3], b"a")],
    )
    .into_iter();
    assert_eq!(outcome(retries.next().unwrap()).unwrap().revision, 2);
    assert_eq!(outcome(retries.next().unwrap()).unwrap().revision, 2);
    assert!(matches!(
        &*outcome(retries.next().unwrap()).unwrap_err(),
        ControlError::RevisionConflict
    ));
    let c = writer.shutdown().unwrap();
    assert_eq!(c.journal.mark(), mark);
    let stats = client.stats();
    assert_eq!(
        (
            stats.pending,
            stats.pending_bytes,
            stats.committed,
            stats.failed,
            stats.retries,
            stats.transactions
        ),
        (0, 0, 7, 2, 2, 2)
    );
    drop(c);
    let c = open(&dir);
    for (owner, expected) in owners.iter().zip([&b"b"[..], b"a", b"new", b"c"]) {
        assert_eq!(c.map_image(owner.key).unwrap().bytes, expected);
    }
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn byte_and_count_limits_include_the_active_batch_and_shutdown_drains() {
    let dir = path("writer-limits");
    let (c, owners) = maps(&dir, 3);
    let opts = MapWriterOptions {
        max_pending: 2,
        max_pending_bytes: 5,
        max_batch: 1,
    };
    let mut writer = MapWriter::start(c, 0, opts).unwrap();
    let client = writer.submitter();
    let first = initial(owners[0], b"abcd");
    let retry = first.clone();
    let submit = client.clone();
    let ticket = writer
        .control(move |_, _| {
            let _guard = submit.state.lock().unwrap();
            assert_eq!(submit.try_submit(&first).unwrap_err(), MapSubmitError::Busy);
            drop(_guard);
            let ticket = submit.try_submit(&first).unwrap();
            assert_eq!(
                submit.try_submit(&first).unwrap_err(),
                MapSubmitError::InFlight
            );
            assert_eq!(
                submit
                    .try_submit(&initial(owners[1], b"123456"))
                    .unwrap_err(),
                MapSubmitError::Oversize
            );
            assert_eq!(
                submit.try_submit(&initial(owners[1], b"ab")).unwrap_err(),
                MapSubmitError::Full
            );
            drop(submit.try_submit(&initial(owners[1], b"b")).unwrap());
            assert_eq!(
                submit.try_submit(&initial(owners[2], b"c")).unwrap_err(),
                MapSubmitError::Full
            );
            ticket
        })
        .unwrap();
    let c = writer.shutdown().unwrap();
    assert_eq!(outcome(ticket).unwrap().revision, 1);
    assert_eq!(
        client.try_submit(&retry).unwrap_err(),
        MapSubmitError::Closed
    );
    let stats = client.stats();
    assert_eq!(
        (
            stats.pending,
            stats.pending_bytes,
            stats.peak_pending,
            stats.peak_bytes,
            stats.full
        ),
        (0, 0, 2, 5, 2)
    );
    assert_eq!((stats.transactions, stats.committed), (2, 2));
    assert_eq!(
        c.map_image(ChannelKey {
            map: MapId(2),
            channel: ChannelId::PRIMARY
        })
        .unwrap()
        .bytes,
        b"b"
    );
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn split_large_images_before_exceeding_journal_frame_limit() {
    let dir = path("writer-split");
    let (cluster, owners) = maps(&dir, 2);
    let mut writer = MapWriter::start(cluster, 0, Default::default()).unwrap();
    let client = writer.submitter();
    let bytes = vec![7; codec::MAX_IMAGE];
    let tasks = queue(
        &mut writer,
        owners.iter().map(|&owner| initial(owner, &bytes)).collect(),
    );
    for t in tasks {
        outcome(t).unwrap();
    }
    drop(writer);
    assert_eq!(client.stats().transactions, 2);
    let c = open(&dir);
    for owner in owners {
        assert_eq!(c.map_image(owner.key).unwrap().bytes, bytes);
    }
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn queued_updates_use_fresh_owner_and_execution_time() {
    let dir = path("writer-expire");
    let (cluster, owners) = maps(&dir, 1);
    let owner = owners[0];
    let mut writer = MapWriter::start(cluster, 60_001, Default::default()).unwrap();
    let t = writer
        .submitter()
        .try_submit(&initial(owner, b"x"))
        .unwrap();
    assert!(matches!(
        &*outcome(t).unwrap_err(),
        ControlError::StaleOwner
    ));
    let mut stale = owner;
    stale.epoch += 1;
    writer
        .control(move |c, now| {
            let mut live = Inventory::empty(A);
            live.maps.insert(owner.key, owner.epoch);
            admit(c, &live, &[], now).unwrap();
        })
        .unwrap();
    let mut tickets = queue(&mut writer, vec![initial(stale, b"x")]);
    assert!(matches!(
        &*outcome(tickets.pop().unwrap()).unwrap_err(),
        ControlError::StaleOwner
    ));
    drop(writer);
    assert!(matches!(
        open(&dir).map_image(owner.key),
        Err(ControlError::MissingImage)
    ));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn crash_after_group_commit_before_application_ack() {
    const CHILD: &str = "INFINITE_GROUP_CRASH_DIR";
    if let Some(target) = std::env::var_os(CHILD) {
        let (cluster, owners) = maps(&PathBuf::from(target), 4);
        let mut writer = MapWriter::start(cluster, 0, Default::default()).unwrap();
        let _unread = queue(
            &mut writer,
            owners.into_iter().map(|o| initial(o, b"once")).collect(),
        );
        assert_eq!(writer.control(|c, _| c.journal.mark().sequence).unwrap(), 5);
        std::process::exit(73);
    }
    let dir = path("writer-exit");
    let status = Process::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "scheduler::durable::writer::tests::crash_after_group_commit_before_application_ack",
        ])
        .env(CHILD, &dir)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(73));
    thread::sleep(Duration::from_millis(25));
    let mut cluster = open(&dir);
    let inventory = cluster.expected_inventory(A);
    let stamps: Vec<_> = inventory
        .maps
        .keys()
        .map(|&key| {
            let image = cluster.map_image(key).unwrap();
            assert_eq!(image.bytes, b"once");
            image.stamp
        })
        .collect();
    assert_eq!(stamps.len(), 4);
    admit(&mut cluster, &inventory, &stamps, 0).unwrap();
    let mut writer = MapWriter::start(cluster, 0, Default::default()).unwrap();
    let retries = queue(
        &mut writer,
        stamps
            .iter()
            .map(|s| initial(s.authority, b"once"))
            .collect(),
    );
    for (retry, stamp) in retries.into_iter().zip(stamps) {
        assert_eq!(outcome(retry).unwrap(), stamp);
    }
    assert_eq!(writer.shutdown().unwrap().journal.mark().sequence, 5);
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(feature = "fault-injection")]
mod faults {
    use super::*;
    use infinite_store::{FrameKind, IoStage};
    use std::io;

    #[test]
    fn slow_disk_keeps_inflight_capacity_until_publication() {
        let dir = path("writer-backpressure");
        let (mut cluster, owners) = maps(&dir, 4);
        let (entered, blocked) = mpsc::sync_channel(1);
        let (release, resume) = mpsc::sync_channel(1);
        let resume = Mutex::new(resume);
        let sequence = cluster.journal.mark().sequence + 1;
        cluster.journal.set_fault_hook(Some(Arc::new(move |p| {
            if p.kind == FrameKind::Transaction
                && p.sequence == sequence
                && p.stage == IoStage::BeforePublish
            {
                entered.send(()).unwrap();
                resume
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(8))
                    .unwrap();
            }
            Ok(())
        })));
        let writer = MapWriter::start(
            cluster,
            0,
            MapWriterOptions {
                max_pending: 3,
                max_pending_bytes: 6,
                ..Default::default()
            },
        )
        .unwrap();
        let client = writer.submitter();
        let writes: Vec<_> = owners.iter().map(|&owner| initial(owner, b"ok")).collect();
        let first = client.try_submit(&writes[0]).unwrap();
        blocked.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(first.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let second = client.try_submit(&writes[1]).unwrap();
        let third = client.try_submit(&writes[2]).unwrap();
        assert_eq!(
            client.try_submit(&writes[3]).unwrap_err(),
            MapSubmitError::Full
        );
        assert_eq!(
            client.try_submit(&writes[0]).unwrap_err(),
            MapSubmitError::InFlight
        );
        assert_eq!(client.stats().pending_bytes, 6);
        release.send(()).unwrap();
        for t in [first, second, third] {
            outcome(t).unwrap();
        }
        outcome(client.try_submit(&writes[3]).unwrap()).unwrap();
        drop(writer);
        let stats = client.stats();
        assert_eq!(
            (stats.transactions, stats.committed, stats.pending),
            (3, 4, 0)
        );
        let c = open(&dir);
        for owner in owners {
            assert_eq!(c.map_image(owner.key).unwrap().bytes, b"ok");
        }
        drop(c);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn group_failure_before_or_after_publication_never_reports_success() {
        for stage in [IoStage::BeforePublish, IoStage::AfterPublish] {
            let dir = path("writer-failed-group");
            let (mut c, owners) = maps(&dir, 3);
            c.journal.set_fault_hook(Some(Arc::new(move |p| {
                if p.kind == FrameKind::Transaction && p.stage == stage {
                    return Err(io::Error::other("simulated storage failure"));
                }
                Ok(())
            })));
            let mut writer = MapWriter::start(
                c,
                0,
                MapWriterOptions {
                    max_batch: 2,
                    ..Default::default()
                },
            )
            .unwrap();
            let client = writer.submitter();
            let mut tickets = queue(
                &mut writer,
                owners
                    .iter()
                    .map(|&owner| initial(owner, b"value"))
                    .collect(),
            )
            .into_iter();
            let a = outcome(tickets.next().unwrap()).unwrap_err();
            let b = outcome(tickets.next().unwrap()).unwrap_err();
            assert!(Arc::ptr_eq(&a, &b));
            assert_eq!(
                matches!(&*a, ControlError::Storage(JournalError::Published { .. })),
                stage == IoStage::AfterPublish
            );
            assert!(matches!(
                &*outcome(tickets.next().unwrap()).unwrap_err(),
                ControlError::Storage(JournalError::Stopped)
            ));
            assert_eq!(
                client.try_submit(&initial(owners[2], b"late")).unwrap_err(),
                MapSubmitError::Closed
            );
            assert!(writer.shutdown().unwrap().journal.stopped());
            assert_eq!((client.stats().committed, client.stats().failed), (0, 3));
            let c = open(&dir);
            for (i, owner) in owners.iter().enumerate() {
                if i < 2 && stage == IoStage::AfterPublish {
                    assert_eq!(c.map_image(owner.key).unwrap().bytes, b"value");
                } else {
                    assert!(matches!(
                        c.map_image(owner.key),
                        Err(ControlError::MissingImage)
                    ));
                }
            }
            drop(c);
            fs::remove_dir_all(dir).unwrap();
        }
    }
}

#[cfg(feature = "fault-injection")]
#[test]
fn concurrent_map_burst_groups_writes_under_storage_delay() {
    use infinite_store::{FrameKind, IoStage};
    let dir = path("writer-burst");
    let (mut cluster, owners) = maps(&dir, 32);
    cluster.journal.set_fault_hook(Some(Arc::new(|p| {
        if p.kind == FrameKind::Transaction && p.stage == IoStage::AfterWrite {
            thread::sleep(Duration::from_millis(8));
        }
        Ok(())
    })));
    let first = vec![1; 65536];
    let next: Arc<[u8]> = vec![2; 65536].into();
    let start = Instant::now();
    let stamps: Vec<_> = owners
        .iter()
        .map(|&owner| cluster.save_map_image(owner, 1, &first, 0).unwrap())
        .collect();
    let serial = start.elapsed();
    let mut writer = MapWriter::start(cluster, 0, Default::default()).unwrap();
    let client = writer.submitter();
    let producer = client.clone();
    let start = Instant::now();
    // Start all producers at one logical frame boundary. This barrier keeps
    // group sizes reproducible without depending on wall-clock performance.
    let (tickets, handoff) = writer
        .control(move |_, _| {
            let start = Instant::now();
            let mut threads = Vec::new();
            for chunk in stamps.chunks(4) {
                let writes: Vec<_> = chunk
                    .iter()
                    .map(|&prev| MapWrite::replace(prev, 2, next.clone()).unwrap())
                    .collect();
                let client = producer.clone();
                threads.push(thread::spawn(move || {
                    let mut tickets = Vec::new();
                    for request in writes {
                        loop {
                            match client.try_submit(&request) {
                                Ok(t) => {
                                    tickets.push(t);
                                    break;
                                }
                                Err(MapSubmitError::Busy) => thread::yield_now(),
                                Err(e) => panic!("unexpected rejection {e:?}"),
                            }
                        }
                    }
                    tickets
                }));
            }
            let tickets: Vec<_> = threads
                .into_iter()
                .flat_map(|t| t.join().unwrap())
                .collect();
            (tickets, start.elapsed())
        })
        .unwrap();
    for ticket in tickets {
        assert_eq!(outcome(ticket).unwrap().revision, 2);
    }
    let elapsed = start.elapsed();
    let stats = client.stats();
    assert_eq!(
        (
            stats.peak_pending,
            stats.peak_bytes,
            stats.transactions,
            stats.committed
        ),
        (32, 32 * 65536, 2, 32)
    );
    println!(
        "32 maps x 64 KiB, 8 ms per transaction, serial={serial:?}, producer_handoff={handoff:?}, grouped={elapsed:?}, transactions={}, max_commit={:?}",
        stats.transactions, stats.max_commit_time
    );
    drop(writer);
    let c = open(&dir);
    for owner in owners {
        let image = c.map_image(owner.key).unwrap();
        assert_eq!(image.stamp.revision, 2);
        assert_eq!(image.bytes, vec![2; 65536]);
    }
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}
