use super::pool_tests::fixture;
use super::*;

const CAPS: [usize; 7] = [40, 40, 40, 8, 8, 8, 8];
const WINDOW: usize = 64;

fn ready(client: &MapSubmitter, s: &[ImageStamp], window: usize) -> SnapshotPool {
    let spec: Vec<_> = s.iter().copied().zip(CAPS).collect();
    let mut pool = client
        .snapshot_pool(&spec, CAPS.iter().sum::<usize>() + window)
        .unwrap();
    for (stamp, len) in spec {
        pool.stage(stamp.authority.key, 2, &vec![2; len].into())
            .unwrap();
    }
    pool
}

// Freeze the writer during admission so a receipt cannot change the
// number of free bytes in the middle of this measurement.
#[test]
fn strict_fifo_leaves_a_gap_behind_the_first_large_image() {
    let dir = path("backfill-fifo");
    let (mut writer, s) = fixture(&dir, CAPS.len() as u32, 128);
    let mut pool = ready(&writer.submitter(), &s, WINDOW);
    let mut pool = writer
        .control(move |_, _| {
            let stats = pool.poll().unwrap();
            println!(
                "fifo submitted={} ready={} unused={}",
                stats.submitted_bytes,
                stats.ready,
                WINDOW - stats.submitted_bytes
            );
            assert_eq!((stats.pending, stats.submitted_bytes), (1, 40));
            pool
        })
        .unwrap();
    pool.drain(Duration::from_secs(5)).unwrap();
    assert_eq!(pool.stats().confirmed, CAPS.len() as u64);
    drop(writer.shutdown().unwrap());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn fill_a_gap_once_then_protect_every_skipped_position() {
    let dir = path("backfill-protect");
    let (mut writer, s) = fixture(&dir, CAPS.len() as u32, 128);
    let mut pool = ready(&writer.submitter(), &s, WINDOW);
    pool.set_backfill(true);
    let [a, b, c, d, e, f, g] = std::array::from_fn(|i| s[i].authority.key);
    let mut pool = writer
        .control(move |_, _| {
            let stats = pool.poll().unwrap();
            let fill = pool.backfill_stats();
            assert_eq!((stats.pending, stats.submitted_bytes), (4, 64));
            assert_eq!((fill.admitted, fill.bytes, fill.protected), (3, 24, 2));
            for k in [a, d, e, f] {
                assert!(pool.channel(k).unwrap().submitted().is_some());
            }
            for k in [b, c, g] {
                assert!(pool.channel(k).unwrap().staged().is_some());
            }
            pool
        })
        .unwrap();
    // Restaging a blocked image or toggling the mode cannot reset protection.
    pool.set_backfill(false);
    assert_eq!(pool.stage(b, 3, &Arc::from([3; 40])).unwrap(), Some(2));
    pool.set_backfill(true);
    let mut pool = writer
        .control(move |_, _| {
            let stats = pool.poll().unwrap();
            assert_eq!(stats.pending, 1);
            assert_eq!(pool.channel(b).unwrap().submitted().unwrap().0, 3);
            assert_eq!(pool.backfill_stats().protected, 1);
            for rev in 3..=20 {
                pool.stage(c, rev, &Arc::from([rev as u8; 40])).unwrap();
                pool.stage(g, rev, &Arc::from([rev as u8; 8])).unwrap();
                assert_eq!(pool.poll().unwrap().pending, 1);
            }
            pool
        })
        .unwrap();
    pool.drain(Duration::from_secs(5)).unwrap();
    assert_eq!(pool.stats().confirmed, CAPS.len() as u64);
    assert_eq!(pool.backfill_stats().protected, 0);
    assert_eq!(pool.backfill_stats().admitted, 3);
    drop(writer.shutdown().unwrap());
    let cluster = open(&dir);
    for (key, len) in [(c, 40), (g, 8)] {
        let image = cluster.map_image(key).unwrap();
        assert_eq!(image.stamp.revision, 20);
        assert_eq!(image.bytes, vec![20; len]);
    }
    drop(cluster);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn share_spare_writer_bytes_without_exceeding_the_pass_limit() {
    let dir = path("backfill-external");
    let (mut writer, s) = fixture(&dir, 8, WINDOW);
    let client = writer.submitter();
    let mut pool = ready(&client, &s, WINDOW);
    pool.set_backfill(true);
    let outside = MapWrite::replace(s[7], 2, Arc::from([7; 32])).unwrap();
    let (mut pool, ticket) = writer
        .control(move |_, _| {
            let lock = client.state.lock().unwrap();
            assert_eq!(pool.poll().unwrap().ready, CAPS.len());
            drop(lock);
            let ticket = client.try_submit(&outside).unwrap();
            for _ in 0..8 {
                let stats = pool.poll().unwrap();
                assert_eq!((stats.pending, stats.submitted_bytes), (3, 24));
                assert_eq!(client.stats().pending_bytes, 56);
                assert_eq!(pool.backfill_stats().protected, 3);
                assert_eq!(pool.backfill_stats().admitted, 3);
            }
            (pool, ticket)
        })
        .unwrap();
    assert_eq!(outcome(ticket).unwrap().revision, 2);
    pool.drain(Duration::from_secs(5)).unwrap();
    assert!(pool.is_idle());
    assert_eq!(pool.backfill_stats().admitted, 3);
    assert_eq!(pool.stats().confirmed, 7);
    drop(writer.shutdown().unwrap());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn conflicting_candidate_keeps_earlier_credits_and_freezes_only_its_own_image() {
    let dir = path("backfill-conflict");
    let (mut writer, s) = fixture(&dir, CAPS.len() as u32, 128);
    let client = writer.submitter();
    let mut pool = ready(&client, &s, WINDOW);
    pool.set_backfill(true);
    let conflict = s[4].authority.key;
    let extra = MapWrite::replace(s[4], 2, Arc::from([9; 8])).unwrap();
    let (mut pool,ticket)=writer.control(move |_,_|{
        let ticket=client.try_submit(&extra).unwrap();
        assert!(matches!(pool.poll(),Err(SnapshotPoolError::Failed(k,SnapshotError::Admission(MapSubmitError::InFlight))) if k==conflict));
        assert_eq!(pool.stats().submitted_bytes,48);
        assert_eq!(pool.stats().pending,2);
        assert_eq!(pool.backfill_stats().admitted,1);
        assert_eq!(pool.backfill_stats().protected,2);
        let (failed,_)=pool.take_failed().unwrap();
        assert!(failed.submitted().is_none());
        assert_eq!(**failed.staged().unwrap().1,[2;8]);
        assert_eq!(pool.poll().unwrap().pending,2);
        (pool,ticket)
    }).unwrap();
    assert_eq!(outcome(ticket).unwrap().revision, 2);
    pool.drain(Duration::from_secs(5)).unwrap();
    assert_eq!(pool.stats().confirmed, 6);
    assert_eq!(
        (pool.stats().submitted_bytes, pool.stats().staged_bytes),
        (0, 0)
    );
    let cluster = writer.shutdown().unwrap();
    assert_eq!(cluster.map_image(conflict).unwrap().bytes, [9; 8]);
    drop(cluster);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn scan_stops_before_the_ninth_follower_and_never_expands_the_tick_budget() {
    for (prefix, blockers) in [(1, 9), (31, 1)] {
        let dir = path("backfill-lookahead");
        let window = prefix + 1;
        let (mut writer, s) = fixture(&dir, (prefix + blockers + 1) as u32, window);
        let caps: Vec<_> = s
            .iter()
            .enumerate()
            .map(|(i, &stamp)| {
                let len = if (prefix..prefix + blockers).contains(&i) {
                    window
                } else {
                    1
                };
                (stamp, len)
            })
            .collect();
        let budget = window + caps.iter().map(|e| e.1).sum::<usize>();
        let mut pool = writer.submitter().snapshot_pool(&caps, budget).unwrap();
        pool.set_backfill(true);
        for (stamp, len) in caps {
            pool.stage(stamp.authority.key, 2, &vec![2; len].into())
                .unwrap();
        }
        let mut pool = writer
            .control(move |_, _| {
                let stats = pool.poll().unwrap();
                assert_eq!(stats.pending, prefix);
                assert_eq!(pool.backfill_stats().admitted, 0);
                pool
            })
            .unwrap();
        pool.drain(Duration::from_secs(5)).unwrap();
        assert_eq!(pool.stats().confirmed, s.len() as u64);
        drop(writer.shutdown().unwrap());
        fs::remove_dir_all(dir).unwrap();
    }
}
