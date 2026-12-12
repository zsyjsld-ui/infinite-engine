use super::*;

fn collect(ticket: MapBatchTicket, count: usize) -> Vec<MapOutcome> {
    let results = ticket.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(results.len(), count);
    assert!(matches!(
        ticket.recv_timeout(Duration::from_secs(5)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
    results
}

#[test]
fn rejected_groups_consume_no_credits_and_enqueue_no_prefix() {
    use MapSubmitError::*;
    let dir = path("group-capacity");
    let (cluster, owners) = maps(&dir, 4);
    let options = MapWriterOptions {
        max_pending: 3,
        max_pending_bytes: 6,
        max_batch: 1,
    };
    let mut writer = MapWriter::start(cluster, 0, options).unwrap();
    let client = writer.submitter();
    let sender = client.clone();
    let keys: Vec<_> = owners.iter().map(|a| a.key).collect();
    let (single, group) = writer
        .control(move |_, _| {
            let req = |n: usize| initial(owners[n], b"ok");
            let guard = sender.state.lock().unwrap();
            assert_eq!(sender.try_submit_batch(&[req(0)]).unwrap_err(), Busy);
            drop(guard);
            collect(sender.try_submit_batch(&[]).unwrap(), 0);
            assert_eq!(
                sender
                    .try_submit_batch(&[req(0), req(1), req(2), req(3)])
                    .unwrap_err(),
                Oversize
            );
            assert_eq!(
                sender
                    .try_submit_batch(&[req(0), initial(owners[2], b"large")])
                    .unwrap_err(),
                Oversize
            );
            assert_eq!(
                sender.try_submit_batch(&[req(1), req(1)]).unwrap_err(),
                InFlight
            );
            let single = sender.try_submit(&req(0)).unwrap();
            assert_eq!(
                sender.try_submit_batch(&[req(3), req(0)]).unwrap_err(),
                InFlight
            );
            assert_eq!(
                sender
                    .try_submit_batch(&[req(1), req(2), req(3)])
                    .unwrap_err(),
                Full
            );
            assert_eq!(
                sender
                    .try_submit_batch(&[req(3), initial(owners[1], b"big")])
                    .unwrap_err(),
                Full
            );
            let stats = sender.stats();
            assert_eq!((stats.pending, stats.pending_bytes, stats.full), (1, 2, 2));
            let group = sender.try_submit_batch(&[req(2), req(1)]).unwrap();
            assert_eq!(sender.try_submit(&req(1)).unwrap_err(), InFlight);
            assert_eq!(sender.try_submit(&req(3)).unwrap_err(), Full);
            (single, group)
        })
        .unwrap();
    let c = writer.shutdown().unwrap();
    assert_eq!(client.try_submit_batch(&[]).unwrap_err(), Closed);
    assert_eq!(outcome(single).unwrap().authority.key, keys[0]);
    let results = collect(group, 2);
    assert_eq!(results[0].as_ref().unwrap().authority.key, keys[2]);
    assert_eq!(results[1].as_ref().unwrap().authority.key, keys[1]);
    assert!(matches!(
        c.map_image(keys[3]),
        Err(ControlError::MissingImage)
    ));
    let stats = client.stats();
    assert_eq!(
        (
            stats.peak_pending,
            stats.peak_bytes,
            stats.pending,
            stats.pending_bytes,
            stats.transactions
        ),
        (3, 6, 0, 0, 3)
    );
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn mixed_results_keep_original_indices_across_validation_retries_and_barriers() {
    let dir = path("group-results");
    let (mut cluster, owners) = maps(&dir, 4);
    let stamps: Vec<_> = owners
        .iter()
        .map(|&owner| cluster.save_map_image(owner, 1, b"a", 0).unwrap())
        .collect();
    let mut writer = MapWriter::start(cluster, 0, Default::default()).unwrap();
    let client = writer.submitter();
    let writes = [
        event(stamps[0], 97, 98),
        event(stamps[1], 42, 43),
        initial(owners[2], b"a"),
        event(stamps[3], 97, 99),
    ];
    let ticket = client.try_submit_batch(&writes).unwrap();
    let after = writer
        .control(move |c, _| {
            owners
                .iter()
                .map(|a| c.map_image(a.key).unwrap().bytes)
                .collect::<Vec<_>>()
        })
        .unwrap();
    assert_eq!(after, [b"b", b"a", b"a", b"c"]);
    let results = collect(ticket, 4);
    assert_eq!(results[0].as_ref().unwrap().revision, 2);
    assert!(matches!(
        &**results[1].as_ref().unwrap_err(),
        ControlError::InvalidEvent
    ));
    assert_eq!(results[2].as_ref().unwrap(), &stamps[2]);
    assert_eq!(results[3].as_ref().unwrap().revision, 2);
    let stats = client.stats();
    assert_eq!(
        (
            stats.committed,
            stats.retries,
            stats.failed,
            stats.transactions
        ),
        (2, 1, 1, 1)
    );
    drop(writer);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn maximum_group_drains_even_with_unread_or_dropped_tickets() {
    let dir = path("group-unread");
    let (cluster, owners) = maps(&dir, 33);
    let mut writer = MapWriter::start_fixed(
        cluster,
        0,
        MapWriterOptions {
            max_batch: 7,
            ..Default::default()
        },
    )
    .unwrap();
    let client = writer.submitter();
    let writes: Vec<_> = owners.iter().map(|&a| initial(a, b"saved")).collect();
    assert_eq!(
        client.try_submit_batch(&writes).unwrap_err(),
        MapSubmitError::Oversize
    );
    let ticket = client.try_submit_batch(&writes[..32]).unwrap();
    writer.control(|_, _| ()).unwrap();
    drop(client.try_submit_batch(&writes[32..]).unwrap());
    drop(writer.shutdown().unwrap());
    for (index, result) in collect(ticket, 32).into_iter().enumerate() {
        assert_eq!(result.unwrap().authority, owners[index]);
    }
    let stats = client.stats();
    assert_eq!(
        (stats.committed, stats.pending, stats.transactions),
        (33, 0, 6)
    );
    let c = open(&dir);
    for owner in owners {
        assert_eq!(c.map_image(owner.key).unwrap().bytes, b"saved");
    }
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(feature = "fault-injection")]
#[test]
fn failed_split_does_not_overwrite_confirmed_results_or_ack_later_writes() {
    use infinite_store::{FrameKind, IoStage};
    let dir = path("group-split-failure");
    let (mut cluster, owners) = maps(&dir, 5);
    let fail = cluster.journal.mark().sequence + 2;
    cluster.journal.set_fault_hook(Some(Arc::new(move |point| {
        if point.kind == FrameKind::Transaction
            && point.sequence == fail
            && point.stage == IoStage::BeforePublish
        {
            return Err(std::io::Error::other("simulated second commit failure"));
        }
        Ok(())
    })));
    let writer = MapWriter::start_fixed(
        cluster,
        0,
        MapWriterOptions {
            max_batch: 2,
            ..Default::default()
        },
    )
    .unwrap();
    let client = writer.submitter();
    let writes: Vec<_> = owners.iter().map(|&a| initial(a, b"ok")).collect();
    let results = collect(client.try_submit_batch(&writes).unwrap(), 5);
    assert!(results[0].is_ok() && results[1].is_ok());
    assert!(Arc::ptr_eq(
        results[2].as_ref().unwrap_err(),
        results[3].as_ref().unwrap_err()
    ));
    assert!(matches!(
        &**results[4].as_ref().unwrap_err(),
        ControlError::Storage(JournalError::Stopped)
    ));
    drop(writer.shutdown().unwrap());
    let stats = client.stats();
    assert_eq!((stats.committed, stats.failed, stats.pending), (2, 3, 0));
    let c = open(&dir);
    for (index, owner) in owners.iter().enumerate() {
        assert_eq!(c.map_image(owner.key).is_ok(), index < 2);
    }
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}
