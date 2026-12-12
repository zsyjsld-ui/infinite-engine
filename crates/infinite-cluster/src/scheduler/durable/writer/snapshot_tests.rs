use super::*;

fn bytes(n: u8) -> Arc<[u8]> {
    Arc::from([n])
}

#[test]
fn full_or_busy_preserves_the_last_unsent_image_and_rejections_do_not_replace_it() {
    let dir = path("snapshot-full");
    let (mut c, owners) = maps(&dir, 2);
    let stamp = c.save_map_image(owners[0], 1, &[1], 0).unwrap();
    let options = MapWriterOptions {
        max_pending: 1,
        max_pending_bytes: 2,
        max_batch: 1,
    };
    let mut writer = MapWriter::start(c, 0, options).unwrap();
    let client = writer.submitter();
    let mut buffer = client.snapshot_buffer(stamp);
    let (mut buffer, other) = writer
        .control(move |_, _| {
            assert_eq!(buffer.poll().unwrap(), SnapshotState::Idle);
            buffer.stage(2, &bytes(2)).unwrap();
            let lock = client.state.lock().unwrap();
            assert_eq!(
                buffer.poll().unwrap(),
                SnapshotState::Retry(MapSubmitError::Busy)
            );
            drop(lock);
            let other = client.try_submit(&initial(owners[1], b"x")).unwrap();
            assert_eq!(
                buffer.poll().unwrap(),
                SnapshotState::Retry(MapSubmitError::Full)
            );
            assert_eq!(buffer.stage(3, &bytes(3)).unwrap(), Some(2));
            assert!(buffer.stage(3, &bytes(9)).is_err());
            assert!(buffer.stage(2, &bytes(9)).is_err());
            assert!(buffer.stage(4, &Arc::from([])).is_err());
            assert!(matches!(
                buffer.stage(4, &Arc::from([4; 3])),
                Err(SnapshotError::Admission(MapSubmitError::Oversize))
            ));
            assert_eq!(buffer.staged().unwrap().0, 3);
            assert!(buffer.submitted().is_none());
            (buffer, other)
        })
        .unwrap();
    outcome(other).unwrap();
    assert_eq!(buffer.poll().unwrap(), SnapshotState::Pending);
    assert_eq!(buffer.confirmed(), stamp);
    assert_eq!(buffer.submitted().unwrap().0, 3);
    assert!(buffer.staged().is_none());
    let c = writer.shutdown().unwrap();
    assert_eq!(buffer.poll().unwrap(), SnapshotState::Idle);
    assert_eq!(buffer.confirmed().revision, 3);
    assert_eq!(c.map_image(stamp.authority.key).unwrap().bytes, [3]);
    buffer.stage(4, &bytes(4)).unwrap();
    assert!(matches!(
        buffer.poll(),
        Err(SnapshotError::Admission(MapSubmitError::Closed))
    ));
    assert_eq!(buffer.staged().unwrap().0, 4);
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_stale_predecessor_freezes_both_images_without_rebasing_or_replaying() {
    let dir = path("snapshot-conflict");
    let (mut c, owners) = maps(&dir, 1);
    let stamp = c.save_map_image(owners[0], 1, &[1], 0).unwrap();
    c.replace_map_image(stamp, 2, &[2], 0).unwrap();
    let writer = MapWriter::start(c, 0, Default::default()).unwrap();
    let client = writer.submitter();
    let mut buffer = client.snapshot_buffer(stamp);
    buffer.stage(3, &bytes(3)).unwrap();
    assert_eq!(buffer.poll().unwrap(), SnapshotState::Pending);
    buffer.stage(4, &bytes(4)).unwrap();
    let c = writer.shutdown().unwrap();
    for _ in 0..2 {
        assert!(
            matches!(buffer.poll(),Err(SnapshotError::Write(e)) if matches!(&*e,ControlError::RevisionConflict))
        );
        assert!(buffer.stage(5, &bytes(5)).is_err());
    }
    assert_eq!(buffer.submitted().unwrap().0, 3);
    assert_eq!(buffer.staged().unwrap().0, 4);
    assert_eq!(buffer.confirmed(), stamp);
    assert_eq!(client.commit_stats().attempts, 0);
    assert_eq!(c.map_image(stamp.authority.key).unwrap().bytes, [2]);
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(feature = "fault-injection")]
#[test]
fn lost_receipt_after_publication_requires_reconciliation() {
    use infinite_store::{FrameKind, IoStage};
    let dir = path("snapshot-disconnect");
    let (mut c, owners) = maps(&dir, 1);
    let stamp = c.save_map_image(owners[0], 1, &[1], 0).unwrap();
    c.journal.set_fault_hook(Some(Arc::new(|p| {
        if p.kind == FrameKind::Transaction && p.stage == IoStage::AfterPublish {
            panic!("simulated lost receipt");
        }
        Ok(())
    })));
    let writer = MapWriter::start(c, 0, Default::default()).unwrap();
    let mut buffer = writer.submitter().snapshot_buffer(stamp);
    buffer.stage(2, &bytes(2)).unwrap();
    assert_eq!(buffer.poll().unwrap(), SnapshotState::Pending);
    buffer.stage(3, &bytes(3)).unwrap();
    assert!(writer.shutdown().is_err());
    assert!(matches!(buffer.poll(), Err(SnapshotError::Disconnected)));
    assert!(matches!(buffer.poll(), Err(SnapshotError::Disconnected)));
    assert_eq!(buffer.confirmed(), stamp);
    assert_eq!(buffer.submitted().unwrap().0, 2);
    assert_eq!(buffer.staged().unwrap().0, 3);
    assert_eq!(
        open(&dir).map_image(stamp.authority.key).unwrap().bytes,
        [2]
    );
    fs::remove_dir_all(dir).unwrap();
}
