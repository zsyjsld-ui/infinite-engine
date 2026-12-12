//! Identical 20 ms arrivals with more channels than the writer can admit.
//! Fairness is measured before draining, so cleanup cannot hide starvation.
use super::*;
use super::{
    pool_tests::{MAPS, SIZE, SLOTS, setup},
    snapshot_load::probes,
};
use infinite_store::{FrameKind, IoStage};
use std::sync::atomic::{AtomicBool, Ordering};

const TICKS: u64 = 96;
const PERIOD: Duration = Duration::from_millis(20);

#[test]
#[ignore = "compares host policies with real syncs and a 250 ms journal pause"]
fn snapshot_pool_load() {
    for window in [0, SLOTS, 1] {
        run(window);
    }
}

fn run(window: usize) {
    let dir = path("pool-load");
    let (mut writer, stamps) = setup(&dir);
    let client = writer.submitter();
    let fired = pause_after_eight(&mut writer);
    let channels: Vec<_> = stamps.iter().map(|&s| (s, SIZE)).collect();
    let budget = (MAPS + window) * SIZE;
    let mut pool = (window != 0).then(|| client.snapshot_pool(&channels, budget).unwrap());
    let mut fixed: Vec<_> = stamps.iter().map(|&s| client.snapshot_buffer(s)).collect();
    let mut confirmed = [1u64; MAPS];
    let mut counts = [0u64; MAPS];
    let mut peak = 0;
    let mut missed = 0;
    let mut superseded = 0u64;
    let mut saves = Vec::new();
    let mut lag = 0;
    let (start, monitor) = probes(&client, TICKS * 5);
    for tick in 0..TICKS {
        let due = start + PERIOD * tick as u32;
        thread::sleep(due.saturating_duration_since(Instant::now()));
        let began = Instant::now();
        let revision = tick + 2;
        for (i, s) in stamps.iter().enumerate() {
            let image: Arc<[u8]> = vec![(revision + i as u64) as u8; SIZE].into();
            let replaced = if let Some(p) = &mut pool {
                p.stage(s.authority.key, revision, &image).unwrap()
            } else {
                fixed[i].stage(revision, &image).unwrap()
            };
            superseded += u64::from(replaced.is_some());
        }
        if let Some(p) = &mut pool {
            peak = p.poll().unwrap().peak_bytes;
            assert!(peak <= budget);
        } else {
            peak =
                peak.max((MAPS + fixed.iter().filter(|b| b.submitted().is_some()).count()) * SIZE);
            for b in &mut fixed {
                b.poll().unwrap();
            }
        }
        saves.push(began.elapsed());
        missed += usize::from(due.elapsed() > PERIOD);
        for (i, s) in stamps.iter().enumerate() {
            let b = pool
                .as_ref()
                .map_or(&fixed[i], |p| p.channel(s.authority.key).unwrap());
            let rev = b.confirmed().revision;
            counts[i] += u64::from(rev > confirmed[i]);
            confirmed[i] = rev;
            lag = lag.max(revision - rev);
        }
    }
    let drain = Instant::now();
    if let Some(p) = &mut pool {
        p.drain(Duration::from_secs(15)).unwrap();
        assert_eq!(p.stats().superseded, superseded);
        assert_eq!((p.stats().staged_bytes, p.stats().submitted_bytes), (0, 0));
    } else {
        loop {
            let mut idle = true;
            for b in &mut fixed {
                idle &= b.poll().unwrap() == SnapshotState::Idle;
            }
            if idle {
                break;
            }
            assert!(drain.elapsed() < Duration::from_secs(15));
            thread::sleep(Duration::from_millis(1));
        }
    }
    let drain_us = drain.elapsed().as_micros();
    monitor.join().unwrap();
    drop(writer.shutdown().unwrap());
    let stats = client.stats();
    assert!(fired.load(Ordering::Relaxed));
    assert_eq!(stats.committed + superseded, TICKS * MAPS as u64);
    assert_eq!((stats.failed, stats.pending, stats.retries), (0, 0, 0));
    let c = open(&dir);
    for (i, s) in stamps.iter().enumerate() {
        let b = pool
            .as_ref()
            .map_or(&fixed[i], |p| p.channel(s.authority.key).unwrap());
        let image = c.map_image(s.authority.key).unwrap();
        assert_eq!(image.stamp, b.confirmed());
        assert_eq!(image.stamp.revision, TICKS + 1);
        assert_eq!(image.bytes, vec![(TICKS + 1 + i as u64) as u8; SIZE]);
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
    println!(
        "window={window} ticks={TICKS} missed={missed} writes={} tx={} peak_bytes={peak} min_confirmed={} max_confirmed={} starved={} max_lag={lag} drain_us={drain_us} save_p99_us={} priority_p99_us={}",
        stats.committed,
        stats.transactions,
        counts.iter().min().unwrap(),
        counts.iter().max().unwrap(),
        counts.iter().filter(|&&n| n == 0).count(),
        p99(&mut saves),
        p99(&mut priority)
    );
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

pub(super) fn pause_after_eight(writer: &mut MapWriter) -> Arc<AtomicBool> {
    let fired = Arc::new(AtomicBool::new(false));
    let paused = fired.clone();
    writer
        .control(move |c, _| {
            let pause_at = c.journal.mark().sequence + 8;
            c.journal.set_fault_hook(Some(Arc::new(move |point| {
                if point.kind == FrameKind::Transaction
                    && point.sequence == pause_at
                    && point.stage == IoStage::AfterWrite
                {
                    paused.store(true, Ordering::Relaxed);
                    thread::sleep(Duration::from_millis(250));
                }
                Ok(())
            })));
        })
        .unwrap();
    fired
}
