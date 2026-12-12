use super::*;
use super::{control_tests::heartbeat, priority_load::retry};
use infinite_store::{FrameKind, IoStage};

fn wait<T>(rx: mpsc::Receiver<T>) -> T {
    rx.recv_timeout(Duration::from_secs(5)).unwrap()
}

fn stall(
    c: &mut DurableCluster,
    kind: FrameKind,
    stage: IoStage,
) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (arrive, blocked) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let resume = Mutex::new(Some(resume));
    c.journal.set_fault_hook(Some(Arc::new(move |point| {
        if point.kind == kind && point.stage == stage {
            if let Some(rx) = resume.lock().unwrap().take() {
                arrive.send(()).unwrap();
                rx.recv_timeout(Duration::from_secs(12)).unwrap();
            }
        }
        Ok(())
    })));
    (blocked, release)
}

#[test]
fn offline_during_sync_fences_the_next_write_and_preserves_the_current_receipt() {
    let dir = path("io-offline");
    let (mut c, owners) = maps(&dir, 2);
    let (blocked, release) = stall(&mut c, FrameKind::Transaction, IoStage::BeforePublish);
    let writer = MapWriter::start(c, 0, Default::default()).unwrap();
    let sender = writer.submitter();
    let active = sender.try_submit(&initial(owners[0], b"first")).unwrap();
    wait(blocked);
    let queued = sender.try_submit(&initial(owners[1], b"second")).unwrap();
    // More than a complete priority window must progress before releasing I/O.
    for seq in 1..=FAST_LIMIT as u64 + 1 {
        assert!(wait(retry(|| sender.try_heartbeat(heartbeat(seq)))));
    }
    let mut report = heartbeat(200);
    report.lifecycle_code = NodeLifecycle::Offline as u8;
    assert!(wait(retry(|| sender.try_heartbeat(report))));
    assert!(!wait(retry(|| sender.try_heartbeat(heartbeat(199)))));
    assert!(wait(retry(|| sender.try_route(MapId(1), None))).is_none());
    assert!(matches!(active.try_recv(), Err(mpsc::TryRecvError::Empty)));
    assert_eq!(sender.stats().pending, 2);
    release.send(()).unwrap();
    assert_eq!(outcome(active).unwrap().revision, 1);
    assert!(matches!(
        &*outcome(queued).unwrap_err(),
        ControlError::StaleOwner
    ));
    let c = writer.shutdown().unwrap();
    assert!(c.route(MapId(1), None, sender.now_ms()).is_none());
    drop(c);
    let c = open(&dir);
    assert_eq!(c.map_image(owners[0].key).unwrap().bytes, b"first");
    assert!(matches!(
        c.map_image(owners[1].key),
        Err(ControlError::MissingImage)
    ));
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn checkpoint_publication_allows_reads_but_preserves_the_management_fence() {
    let dir = path("io-checkpoint");
    let (mut c, owners) = maps(&dir, 1);
    let owner = owners[0];
    let (blocked, release) = stall(&mut c, FrameKind::Checkpoint, IoStage::BeforeDirectorySync);
    let status = c.journal.status();
    assert!(c.journal.start_background_checkpoint().unwrap());
    let writer = MapWriter::start(c, 0, Default::default()).unwrap();
    let client = writer.submitter();
    wait(blocked);
    assert!(wait(client.try_heartbeat(heartbeat(1)).unwrap()));
    assert_eq!(
        wait(client.try_route(owner.key.map, None).unwrap())
            .unwrap()
            .authority_node,
        A
    );
    let ticket = client.try_submit(&initial(owner, b"saved")).unwrap();
    // Enqueue the same control command as control(), retaining the receiver
    // so we can deterministically enqueue another read after the fence.
    let (tx, result) = mpsc::channel();
    let fence = Command::Control(
        Instant::now(),
        Box::new(move |c, now| {
            assert_eq!(c.map_image(owner.key).unwrap().bytes, b"saved");
            let mut offline = heartbeat(2);
            offline.lifecycle_code = NodeLifecycle::Offline as u8;
            tx.send(c.ingest_heartbeat_at(offline, now)).unwrap();
        }),
    );
    client
        .state
        .lock()
        .unwrap()
        .sender
        .as_ref()
        .unwrap()
        .try_send(fence)
        .unwrap();
    let later = client.try_route(owner.key.map, None).unwrap();
    assert!(matches!(ticket.try_recv(), Err(mpsc::TryRecvError::Empty)));
    assert!(matches!(later.try_recv(), Err(mpsc::TryRecvError::Empty)));
    release.send(()).unwrap();
    let c = writer.shutdown().unwrap();
    assert!(wait(result));
    assert!(wait(later).is_none());
    assert_eq!(outcome(ticket).unwrap().revision, 1);
    assert_eq!(client.control_stats().checkpoints, 1);
    assert_eq!(client.stats().pending, 0);
    assert!(!status.stopped());
    c.journal.close().unwrap();
    assert_eq!(open(&dir).map_image(owner.key).unwrap().bytes, b"saved");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn failed_publication_closes_the_shared_status_and_does_not_ack_the_image() {
    let dir = path("io-failure");
    let (mut c, owners) = maps(&dir, 1);
    let status = c.journal.status();
    c.journal.set_fault_hook(Some(Arc::new(|p| {
        if p.kind == FrameKind::Transaction && p.stage == IoStage::AfterPublish {
            return Err(std::io::Error::other("simulated directory sync failure"));
        }
        Ok(())
    })));
    let writer = MapWriter::start(c, 0, Default::default()).unwrap();
    let client = writer.submitter();
    let t = client.try_submit(&initial(owners[0], b"value")).unwrap();
    assert!(matches!(
        &*outcome(t).unwrap_err(),
        ControlError::Storage(JournalError::Published { .. })
    ));
    assert!(status.stopped());
    assert_eq!(
        client.try_route(MapId(1), None).unwrap_err(),
        MapSubmitError::Closed
    );
    assert_eq!(client.stats().committed, 0);
    drop(writer.shutdown().unwrap());
    assert_eq!(open(&dir).map_image(owners[0].key).unwrap().bytes, b"value");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn storage_panic_disconnects_receipts_and_shutdown_does_not_hang() {
    let dir = path("io-panic");
    let (mut c, owners) = maps(&dir, 1);
    c.journal.set_fault_hook(Some(Arc::new(|p| {
        if p.kind == FrameKind::Transaction && p.stage == IoStage::BeforeCreate {
            panic!("simulated storage panic");
        }
        Ok(())
    })));
    let writer = MapWriter::start(c, 0, Default::default()).unwrap();
    let client = writer.submitter();
    let t = client.try_submit(&initial(owners[0], b"value")).unwrap();
    assert!(matches!(
        t.recv_timeout(Duration::from_secs(5)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
    assert!(writer.shutdown().is_err());
    assert_eq!(
        client.try_heartbeat(heartbeat(1)).unwrap_err(),
        MapSubmitError::Closed
    );
    assert!(matches!(
        open(&dir).map_image(owners[0].key),
        Err(ControlError::MissingImage)
    ));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn group_waits_for_every_split_while_heartbeats_and_routes_keep_running() {
    let dir = path("io-group");
    let (mut c, owners) = maps(&dir, 4);
    let (blocked, release) = stall(&mut c, FrameKind::Transaction, IoStage::AfterWrite);
    let writer = MapWriter::start_fixed(
        c,
        0,
        MapWriterOptions {
            max_batch: 2,
            ..Default::default()
        },
    )
    .unwrap();
    let client = writer.submitter();
    let writes: Vec<_> = owners.iter().map(|&owner| initial(owner, b"x")).collect();
    let ticket = client.try_submit_batch(&writes).unwrap();
    wait(blocked);
    let mut offline = heartbeat(1);
    offline.lifecycle_code = NodeLifecycle::Offline as u8;
    let hb = retry(|| client.try_heartbeat(offline));
    let route = retry(|| client.try_route(MapId(1), None));
    assert!(wait(hb));
    assert!(wait(route).is_none());
    assert_eq!(client.stats().pending, 4);
    assert!(matches!(ticket.try_recv(), Err(mpsc::TryRecvError::Empty)));
    release.send(()).unwrap();
    let results = wait(ticket);
    assert_eq!(results.len(), 4);
    for (index, result) in results.into_iter().enumerate() {
        if index < 2 {
            assert_eq!(result.unwrap().authority, owners[index]);
        } else {
            assert!(matches!(&*result.unwrap_err(), ControlError::StaleOwner));
        }
    }
    let stats = client.stats();
    assert_eq!(
        (stats.committed, stats.failed, stats.pending_bytes),
        (2, 2, 0)
    );
    drop(writer.shutdown().unwrap());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn interrupted_group_returns_no_partial_vector_and_reopens_at_the_confirmed_split() {
    let dir = path("io-group-panic");
    let (mut c, owners) = maps(&dir, 3);
    let fail = c.journal.mark().sequence + 2;
    c.journal.set_fault_hook(Some(Arc::new(move |p| {
        if p.kind == FrameKind::Transaction
            && p.sequence == fail
            && p.stage == IoStage::BeforeCreate
        {
            panic!("simulated interruption after first split");
        }
        Ok(())
    })));
    let writer = MapWriter::start_fixed(
        c,
        0,
        MapWriterOptions {
            max_batch: 2,
            ..Default::default()
        },
    )
    .unwrap();
    let client = writer.submitter();
    let writes: Vec<_> = owners.iter().map(|&owner| initial(owner, b"x")).collect();
    let ticket = client.try_submit_batch(&writes).unwrap();
    assert!(matches!(
        ticket.recv_timeout(Duration::from_secs(5)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
    assert!(writer.shutdown().is_err());
    assert_eq!(
        client.try_submit_batch(&writes).unwrap_err(),
        MapSubmitError::Closed
    );
    let c = open(&dir);
    assert_eq!(c.map_image(owners[0].key).unwrap().bytes, b"x");
    assert_eq!(c.map_image(owners[1].key).unwrap().bytes, b"x");
    assert!(matches!(
        c.map_image(owners[2].key),
        Err(ControlError::MissingImage)
    ));
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}
