use super::*;

pub(super) const MAPS: usize = 16;
pub(super) const SIZE: usize = 8192;
pub(super) const SLOTS: usize = 4;

pub(super) fn setup(dir: &Path) -> (MapWriter, Vec<ImageStamp>) {
    let (mut c, owners) = maps(dir, MAPS as u32);
    let stamps = owners
        .iter()
        .map(|&o| c.save_map_image(o, 1, &[0; SIZE], 0).unwrap())
        .collect();
    let writer = MapWriter::start(
        c,
        0,
        MapWriterOptions {
            max_pending: SLOTS,
            max_pending_bytes: SLOTS * SIZE,
            max_batch: SLOTS,
        },
    )
    .unwrap();
    (writer, stamps)
}

// Freeze the worker during each admission round, then let all admitted
// requests finish before the next one. Every round offers exactly four slots.
#[test]
fn fixed_order_can_starve_the_tail() {
    let dir = path("pool-order");
    let (mut writer, stamps) = setup(&dir);
    let client = writer.submitter();
    let mut buffers: Vec<_> = stamps
        .into_iter()
        .map(|s| client.snapshot_buffer(s))
        .collect();
    for revision in 2..=17 {
        buffers = writer
            .control(move |_, _| {
                for b in &mut buffers {
                    b.stage(revision, &Arc::from([revision as u8; SIZE]))
                        .unwrap();
                    b.poll().unwrap();
                }
                buffers
            })
            .unwrap();
    }
    let c = writer.shutdown().unwrap();
    let revisions: Vec<_> = buffers
        .iter()
        .map(|b| {
            c.map_image(b.confirmed().authority.key)
                .unwrap()
                .stamp
                .revision
        })
        .collect();
    println!("fixed order revisions={revisions:?}");
    assert_eq!(revisions[..SLOTS], [17; SLOTS]);
    assert_eq!(revisions[SLOTS..], [1; MAPS - SLOTS]);
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn every_ready_channel_gets_a_turn_even_when_all_images_keep_changing() {
    let dir = path("pool-fair");
    let (mut writer, stamps) = setup(&dir);
    let client = writer.submitter();
    let channels: Vec<_> = stamps.iter().map(|&s| (s, SIZE)).collect();
    let budget = (MAPS + SLOTS) * SIZE;
    let mut pool = client.snapshot_pool(&channels, budget).unwrap();
    let mut counts = [0; MAPS];
    let keys: [ChannelKey; MAPS] = std::array::from_fn(|i| stamps[i].authority.key);
    for revision in 2..=17 {
        (pool, counts) = writer
            .control(move |_, _| {
                for key in keys {
                    pool.stage(key, revision, &Arc::from([revision as u8; SIZE]))
                        .unwrap();
                }
                let stats = pool.poll().unwrap();
                assert_eq!((stats.pending, stats.ready), (SLOTS, MAPS - SLOTS));
                assert!(stats.staged_bytes + stats.submitted_bytes <= budget);
                for (i, &key) in keys.iter().enumerate() {
                    counts[i] += usize::from(pool.channel(key).unwrap().submitted().is_some());
                }
                (pool, counts)
            })
            .unwrap();
    }
    assert_eq!(counts, [4; MAPS]);
    assert_eq!(pool.stats().peak_bytes, budget);
    pool.drain(Duration::from_secs(10)).unwrap();
    assert!(pool.is_idle());
    let stats = pool.stats();
    assert_eq!((stats.staged_bytes, stats.submitted_bytes), (0, 0));
    assert_eq!(stats.confirmed + stats.superseded, (16 * MAPS) as u64);
    assert!(matches!(
        pool.stage(stamps[0].authority.key, 18, &Arc::from([18])),
        Err(SnapshotPoolError::Sealed)
    ));
    drop(writer.shutdown().unwrap());
    let c = open(&dir);
    for s in stamps {
        let image = c.map_image(s.authority.key).unwrap();
        assert_eq!(
            image.stamp,
            pool.channel(s.authority.key).unwrap().confirmed()
        );
        assert_eq!(image.stamp.revision, 17);
        assert_eq!(image.bytes, [17; SIZE]);
    }
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

pub(super) fn fixture(dir: &Path, n: u32, budget: usize) -> (MapWriter, Vec<ImageStamp>) {
    let (mut c, owners) = maps(dir, n);
    let stamps = owners
        .iter()
        .map(|&o| c.save_map_image(o, 1, &[1], 0).unwrap())
        .collect();
    let writer = MapWriter::start(
        c,
        0,
        MapWriterOptions {
            max_pending_bytes: budget,
            ..Default::default()
        },
    )
    .unwrap();
    (writer, stamps)
}

#[test]
fn uneven_sizes_reserve_space_for_the_head_and_rejections_do_not_charge() {
    use SnapshotPoolError::*;
    let dir = path("pool-budget");
    let (mut writer, s) = fixture(&dir, 4, 8);
    let client = writer.submitter();
    let spec = [(s[0], 2), (s[1], 5), (s[2], 1)];
    let [a, b, c, other] = std::array::from_fn(|i| s[i].authority.key);
    assert!(matches!(client.snapshot_pool(&[], 1), Err(InvalidBudget)));
    assert!(matches!(
        client.snapshot_pool(&spec, 12),
        Err(InvalidBudget)
    ));
    assert!(matches!(
        client.snapshot_pool(&[(s[0], 0)], 10),
        Err(InvalidBudget)
    ));
    assert!(matches!(
        client.snapshot_pool(&[(s[0], 9)], 99),
        Err(InvalidBudget)
    ));
    assert!(matches!(client.snapshot_pool(&[spec[0],spec[0]],16),Err(Duplicate(k)) if k==a));
    let mut pool = client.snapshot_pool(&spec, 13).unwrap();
    pool.stage(a, 2, &Arc::from([2; 2])).unwrap();
    pool.stage(b, 2, &Arc::from([2; 3])).unwrap();
    pool.stage(c, 2, &Arc::from([2])).unwrap();
    assert_eq!(pool.stage(b, 3, &Arc::from([3; 5])).unwrap(), Some(2));
    assert!(matches!(
        pool.stage(b, 4, &Arc::from([4; 6])),
        Err(Rejected(_))
    ));
    assert!(matches!(
        pool.stage(a, 2, &Arc::from([9])),
        Err(Rejected(_))
    ));
    assert!(matches!(pool.stage(other,2,&Arc::from([2])),Err(Unknown(k)) if k==other));
    assert_eq!(pool.stats().staged_bytes, 8);
    let mut pool = writer
        .control(move |_, _| {
            let lock = client.state.lock().unwrap();
            assert_eq!(pool.poll().unwrap().ready, 3);
            drop(lock);
            assert_eq!(pool.poll().unwrap().pending, 1);
            assert!(pool.channel(a).unwrap().submitted().is_some());
            // There is space for c, but repeatedly filling the remaining gap
            // could prevent b from ever getting a large enough window.
            assert_eq!(pool.poll().unwrap().ready, 2);
            pool.stage(a, 3, &Arc::from([3])).unwrap();
            pool
        })
        .unwrap();
    let mut pool = writer
        .control(move |_, _| {
            assert_eq!(pool.poll().unwrap().pending, 1);
            assert!(pool.channel(b).unwrap().submitted().is_some());
            assert_eq!(pool.stats().submitted_bytes, 5);
            pool
        })
        .unwrap();
    pool.drain(Duration::from_secs(5)).unwrap();
    assert_eq!(pool.stats().confirmed, 4);
    let cluster = writer.shutdown().unwrap();
    for (key, expected) in [(a, vec![3]), (b, vec![3; 5]), (c, vec![2])] {
        assert_eq!(cluster.map_image(key).unwrap().bytes, expected);
    }
    drop(cluster);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn timeout_keeps_inflight_and_successor_for_a_second_drain() {
    let dir = path("pool-timeout");
    let (mut writer, s) = fixture(&dir, 1, 1);
    let key = s[0].authority.key;
    let mut pool = writer.submitter().snapshot_pool(&[(s[0], 1)], 2).unwrap();
    pool.stage(key, 2, &Arc::from([2])).unwrap();
    let (go, wait) = mpsc::channel();
    let (release, wait_for_release) = mpsc::channel();
    let handle = thread::spawn(move || {
        writer
            .control(move |_, _| {
                pool.poll().unwrap();
                pool.stage(key, 3, &Arc::from([3])).unwrap();
                go.send(pool).unwrap();
                wait_for_release
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            })
            .unwrap();
        writer
    });
    let mut pool = wait.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(
        pool.drain(Duration::from_millis(5)),
        Err(SnapshotPoolError::Timeout)
    ));
    assert!(matches!(
        pool.stage(key, 4, &Arc::from([4])),
        Err(SnapshotPoolError::Sealed)
    ));
    assert_eq!(
        (pool.stats().submitted_bytes, pool.stats().staged_bytes),
        (1, 1)
    );
    release.send(()).unwrap();
    let writer = handle.join().unwrap();
    pool.drain(Duration::from_secs(5)).unwrap();
    assert!(pool.is_idle());
    assert_eq!(pool.channel(key).unwrap().confirmed().revision, 3);
    drop(writer.shutdown().unwrap());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn freeze_and_transfer_ambiguous_writes_before_resuming_other_channels() {
    let dir = path("pool-fail");
    let (mut writer, s) = fixture(&dir, 2, 1);
    let stamp = s[0];
    let a = stamp.authority.key;
    let b = s[1].authority.key;
    writer
        .control(move |c, now| c.replace_map_image(stamp, 2, &[99], now).unwrap())
        .unwrap();
    let mut pool = writer
        .submitter()
        .snapshot_pool(&[(stamp, 1), (s[1], 1)], 3)
        .unwrap();
    pool.stage(a, 3, &Arc::from([3])).unwrap();
    pool.stage(b, 2, &Arc::from([2])).unwrap();
    let mut pool = writer
        .control(move |_, _| {
            pool.poll().unwrap();
            pool.stage(a, 4, &Arc::from([4])).unwrap();
            pool
        })
        .unwrap();
    writer.control(|_, _| ()).unwrap();
    for _ in 0..2 {
        assert!(
            matches!(pool.poll(),Err(SnapshotPoolError::Failed(k,SnapshotError::Write(e))) if k==a && matches!(*e,ControlError::RevisionConflict))
        );
        assert!(!pool.is_idle());
    }
    let (mut failed, _) = pool.take_failed().unwrap();
    assert!(failed.poll().is_err());
    assert_eq!(failed.submitted().unwrap().0, 3);
    assert_eq!(failed.staged().unwrap().0, 4);
    assert_eq!(
        (pool.stats().submitted_bytes, pool.stats().staged_bytes),
        (0, 1)
    );
    assert!(pool.channel(a).is_none());
    pool.drain(Duration::from_secs(5)).unwrap();
    let cluster = writer.shutdown().unwrap();
    assert_eq!(cluster.map_image(a).unwrap().bytes, [99]);
    assert_eq!(cluster.map_image(b).unwrap().bytes, [2]);
    drop(cluster);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn writer_credits_do_not_release_the_pools_unread_receipt_budget() {
    let dir = path("pool-credits");
    let (mut writer, s) = fixture(&dir, 3, 2);
    let client = writer.submitter();
    let [a, b, external] = std::array::from_fn(|i| s[i].authority.key);
    let mut pool = client.snapshot_pool(&[(s[0], 2), (s[1], 2)], 6).unwrap();
    pool.stage(a, 2, &Arc::from([2; 2])).unwrap();
    pool.stage(b, 2, &Arc::from([2; 2])).unwrap();
    let outside = MapWrite::replace(s[2], 2, Arc::from([5; 2])).unwrap();
    let clone = client.clone();
    let (mut pool, ticket) = writer
        .control(move |_, _| {
            let ticket = clone.try_submit(&outside).unwrap();
            let stats = pool.poll().unwrap();
            assert_eq!((stats.ready, stats.pending, stats.staged_bytes), (2, 0, 4));
            (pool, ticket)
        })
        .unwrap();
    assert_eq!(outcome(ticket).unwrap().authority.key, external);
    let mut pool = writer
        .control(move |_, _| {
            assert_eq!(pool.poll().unwrap().pending, 1);
            pool
        })
        .unwrap();
    writer.control(|_, _| ()).unwrap();
    assert_eq!(client.stats().pending_bytes, 0);
    pool.stage(a, 3, &Arc::from([3; 2])).unwrap();
    assert_eq!(
        (pool.stats().submitted_bytes, pool.stats().staged_bytes),
        (2, 4)
    );
    assert_eq!(pool.stats().peak_bytes, 6);
    pool.drain(Duration::from_secs(5)).unwrap();
    assert_eq!(pool.stats().confirmed, 3);
    drop(writer.shutdown().unwrap());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn large_pool_limits_tick_work_and_a_closed_writer_preserves_the_unsent_tail() {
    let dir = path("pool-large");
    let n = MAX_BATCH + 1;
    let (mut writer, s) = fixture(&dir, n as u32, n);
    let channels: Vec<_> = s.iter().map(|&stamp| (stamp, 1)).collect();
    let mut pool = writer.submitter().snapshot_pool(&channels, 2 * n).unwrap();
    for stamp in &s {
        pool.stage(stamp.authority.key, 2, &Arc::from([2])).unwrap();
    }
    let mut pool = writer
        .control(move |_, _| {
            let stats = pool.poll().unwrap();
            assert_eq!((stats.ready, stats.pending), (1, MAX_BATCH));
            pool
        })
        .unwrap();
    let c = writer.shutdown().unwrap();
    let key = s.last().unwrap().authority.key;
    assert!(
        matches!(pool.drain(Duration::from_secs(2)),Err(SnapshotPoolError::Failed(k,SnapshotError::Admission(MapSubmitError::Closed))) if k==key)
    );
    assert_eq!(pool.stats().confirmed, MAX_BATCH as u64);
    assert_eq!(pool.stats().failed, Some(key));
    assert_eq!(pool.stats().staged_bytes, 1);
    assert!(!pool.is_idle());
    let (failed, _) = pool.take_failed().unwrap();
    assert!(pool.is_idle());
    assert_eq!(pool.stats().staged_bytes, 0);
    assert_eq!(failed.staged().unwrap().0, 2);
    assert_eq!(c.map_image(key).unwrap().stamp.revision, 1);
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}
