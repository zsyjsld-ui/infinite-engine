//! Heterogeneous full snapshots, with and without an independent producer.
//! Keep the same offered load even if a receipt is late.
use super::*;
use super::{pool_load::pause_after_eight, snapshot_load::probes};
use std::sync::atomic::Ordering;

const N: usize = 16;
const LARGE: usize = 4;
const WINDOW: usize = 64 * 1024;
const TICKS: u64 = 96;
const PERIOD: Duration = Duration::from_millis(20);

#[test]
#[ignore = "fixed-rate mixed sizes and a 250 ms journal stall"]
fn mixed_snapshot_windows() {
    for external in [false, true] {
        // Run both pair orders to reduce drift from machine load and file syncs.
        for enabled in [false, true, true, false] {
            run(external, enabled);
        }
    }
}

fn run(external: bool, enabled: bool) {
    let dir = path("backfill-load");
    let (mut c, owners) = maps(&dir, (N + 1) as u32);
    let stamps: Vec<_> = owners
        .iter()
        .map(|&o| c.save_map_image(o, 1, &[0], 0).unwrap())
        .collect();
    let mut writer = MapWriter::start(
        c,
        0,
        MapWriterOptions {
            max_pending: 4,
            max_pending_bytes: WINDOW,
            max_batch: 4,
        },
    )
    .unwrap();
    let client = writer.submitter();
    let fired = pause_after_eight(&mut writer);
    let spec: Vec<_> = stamps[..N]
        .iter()
        .enumerate()
        .map(|(i, &s)| (s, if i < LARGE { 40 * 1024 } else { 8 * 1024 }))
        .collect();
    let budget = WINDOW + spec.iter().map(|e| e.1).sum::<usize>();
    let mut pool = client.snapshot_pool(&spec, budget).unwrap();
    pool.set_backfill(enabled);
    let mut other = client.snapshot_buffer(stamps[N]);
    let mut revisions = [1; N];
    let mut outside_rev = 1;
    let mut outside_confirmed = 0;
    let mut confirmations = [0u64; N];
    let mut admitted = 0;
    let mut lag = 0;
    let mut last_progress = 0;
    let mut quiet_ticks = 0;
    let mut confirmed = 0;
    client.state.lock().unwrap().commit_samples = Some(Vec::with_capacity(N * TICKS as usize));
    let mut missed = 0;
    let mut saves = Vec::new();
    let (start, probes) = probes(&client, TICKS * 5);
    for tick in 0..TICKS {
        let due = start + PERIOD * tick as u32;
        thread::sleep(due.saturating_duration_since(Instant::now()));
        let begin = Instant::now();
        let revision = tick + 2;
        for (i, (stamp, len)) in spec.iter().enumerate() {
            let image = vec![(revision + i as u64) as u8; *len].into();
            pool.stage(stamp.authority.key, revision, &image).unwrap();
        }
        if external {
            if tick % 2 == 0 {
                other
                    .stage(revision, &vec![revision as u8; WINDOW / 2].into())
                    .unwrap();
            }
            other.poll().unwrap();
        }
        let stats = pool.poll().unwrap();
        saves.push(begin.elapsed());
        missed += usize::from(due.elapsed() > PERIOD);
        assert!(stats.submitted_bytes <= WINDOW && stats.peak_bytes <= budget);
        if stats.confirmed != confirmed {
            confirmed = stats.confirmed;
            last_progress = tick + 1;
        }
        quiet_ticks = quiet_ticks.max(tick + 1 - last_progress);
        let r = other.confirmed().revision;
        outside_confirmed += usize::from(r > outside_rev);
        outside_rev = r;
        for (i, (stamp, len)) in spec.iter().enumerate() {
            let b = pool.channel(stamp.authority.key).unwrap();
            if b.submitted().is_some_and(|(r, _)| r == revision) {
                admitted += len;
            }
            let r = b.confirmed().revision;
            confirmations[i] += u64::from(r > revisions[i]);
            revisions[i] = r;
            lag = lag.max(revision - r);
        }
    }
    let fills = pool.backfill_stats();
    let start = Instant::now();
    if external {
        while other.poll().unwrap() != SnapshotState::Idle {
            assert!(start.elapsed() < Duration::from_secs(15));
            thread::sleep(Duration::from_millis(1));
        }
    }
    pool.drain(Duration::from_secs(15)).unwrap();
    let drain_us = start.elapsed().as_micros();
    probes.join().unwrap();
    drop(writer.shutdown().unwrap());
    assert!(fired.load(Ordering::Relaxed));
    assert_eq!(
        pool.stats().confirmed + pool.stats().superseded,
        N as u64 * TICKS
    );
    assert_eq!(pool.backfill_stats().protected, 0);
    assert_eq!(pool.stats().submitted_bytes + pool.stats().staged_bytes, 0);
    assert_eq!(fills.bytes, fills.admitted * 8192);
    if !enabled {
        assert_eq!(fills.admitted, 0);
    }
    let stats = client.stats();
    assert_eq!((stats.failed, stats.pending, stats.retries), (0, 0, 0));
    assert!(stats.peak_bytes <= WINDOW);
    let c = open(&dir);
    for (i, (stamp, len)) in spec.iter().enumerate() {
        let image = c.map_image(stamp.authority.key).unwrap();
        assert_eq!(
            image.stamp,
            pool.channel(stamp.authority.key).unwrap().confirmed()
        );
        assert_eq!(image.stamp.revision, TICKS + 1);
        assert_eq!(image.bytes, vec![(TICKS + 1 + i as u64) as u8; *len]);
    }
    let image = c.map_image(stamps[N].authority.key).unwrap();
    assert_eq!(image.stamp, other.confirmed());
    if external {
        assert_eq!(image.stamp.revision, TICKS);
        assert_eq!(image.bytes, vec![TICKS as u8; WINDOW / 2]);
    } else {
        assert_eq!(image.bytes, [0]);
    }
    let mut priority = client
        .state
        .lock()
        .unwrap()
        .priority_samples
        .take()
        .unwrap();
    assert_eq!(priority.len(), (TICKS * 10) as usize);
    let p99 = |v: &mut [Duration]| {
        v.sort_unstable();
        v[(v.len() * 99).div_ceil(100) - 1].as_micros()
    };
    let samples = client.state.lock().unwrap().commit_samples.take().unwrap();
    let longest = samples.iter().max_by_key(|s| s.journal).unwrap();
    let sync = samples.iter().map(|s| s.io.file_sync).max().unwrap();
    let big = &confirmations[..LARGE];
    let small = &confirmations[LARGE..];
    println!(
        "external={external} enabled={enabled} ticks={TICKS} pool_kib={} fills={} large={} small={} min_large={} min_small={} max_lag={lag} outside={outside_confirmed} missed={missed} save_p99_us={} priority_p99_us={} drain_us={drain_us} quiet_ticks={quiet_ticks} longest_journal_us={} sync_in_longest_us={} max_sync_us={}",
        admitted / 1024,
        fills.admitted,
        big.iter().sum::<u64>(),
        small.iter().sum::<u64>(),
        big.iter().min().unwrap(),
        small.iter().min().unwrap(),
        p99(&mut saves),
        p99(&mut priority),
        longest.journal.as_micros(),
        longest.io.file_sync.as_micros(),
        sync.as_micros()
    );
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}
