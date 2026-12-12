//! Opt-in release exercise. Each mode sees the same four phases, with a
//! separate producer issuing heartbeats and route reads throughout.
use super::*;
use infinite_store::{FrameKind, IoStage};
use std::sync::atomic::{AtomicBool, Ordering};

fn submit<T>(mut f: impl FnMut() -> std::result::Result<T, MapSubmitError>) -> T {
    loop {
        match f() {
            Ok(t) => return t,
            Err(MapSubmitError::Busy) => thread::yield_now(),
            Err(e) => panic!("unexpected admission error {e:?}"),
        }
    }
}

fn p99(samples: &mut [Duration]) -> Duration {
    samples.sort_unstable();
    samples[(samples.len() * 99).div_ceil(100) - 1]
}

#[test]
#[ignore = "two one-minute runs with real journal syncs and synthetic stalls"]
fn mixed_writer_load() {
    for adaptive in [false, true] {
        exercise(adaptive);
    }
}

fn exercise(adaptive: bool) {
    let dir = path("writer-load");
    let (mut c, owners) = maps(&dir, 16);
    let slow = Arc::new(AtomicBool::new(false));
    let disk = slow.clone();
    c.journal.set_fault_hook(Some(Arc::new(move |p| {
        if p.kind == FrameKind::Transaction
            && p.stage == IoStage::AfterWrite
            && disk.load(Ordering::Relaxed)
        {
            thread::sleep(Duration::from_millis(12));
        }
        Ok(())
    })));
    let start = if adaptive {
        MapWriter::start
    } else {
        MapWriter::start_fixed
    };
    let mut writer = start(c, 0, Default::default()).unwrap();
    let client = writer.submitter();
    let mut stamps: Vec<_> = queue(
        &mut writer,
        owners.iter().map(|&a| initial(a, &[0])).collect(),
    )
    .into_iter()
    .map(|ticket| outcome(ticket).unwrap())
    .collect();
    let mut value = 0u8;
    let mut rounds = 0u64;
    for (phase, kib, delay, pause) in [
        ("steady", 32, false, false),
        ("large", 512, false, true),
        ("slow-disk", 512, true, false),
        ("recovery", 32, false, false),
    ] {
        slow.store(delay, Ordering::Relaxed);
        let before = client.stats();
        let monitor = client.clone();
        let begin = Instant::now();
        let duration = Duration::from_secs(15);
        let probes = thread::spawn(move || {
            let mut samples = Vec::new();
            while begin.elapsed() < duration {
                let t = Instant::now();
                let report = submit(|| {
                    monitor.try_heartbeat(control_tests::heartbeat(monitor.now_ms() + 1))
                });
                let route = submit(|| monitor.try_route(MapId(1), None));
                assert!(report.recv_timeout(Duration::from_secs(5)).unwrap());
                assert_eq!(
                    route
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap()
                        .unwrap()
                        .authority_node,
                    A
                );
                samples.push(t.elapsed());
                thread::sleep(Duration::from_millis(5));
            }
            samples
        });
        let mut first = Vec::new();
        let mut all = Vec::new();
        let mut next_pause = Duration::from_secs(2);
        while begin.elapsed() < duration {
            if pause && begin.elapsed() >= next_pause {
                writer
                    .control(|_, _| thread::sleep(Duration::from_millis(75)))
                    .unwrap();
                next_pause += Duration::from_secs(2);
            }
            let next = value.wrapping_add(1);
            let snapshot = first.is_empty();
            let requests: Vec<_> = stamps
                .iter()
                .enumerate()
                .map(|(i, &s)| {
                    if snapshot || (rounds % 41 == 0 && i == (rounds / 41 % 16) as usize) {
                        let mut bytes = vec![0; kib * 1024];
                        bytes[0] = next;
                        MapWrite::replace(s, s.revision + 1, bytes.into()).unwrap()
                    } else {
                        event(s, value, next)
                    }
                })
                .collect();
            let producer = client.clone();
            let (start, tickets) = writer
                .control(move |_, _| {
                    let start = Instant::now();
                    let tickets: Vec<_> = requests
                        .iter()
                        .map(|w| submit(|| producer.try_submit(w)))
                        .collect();
                    (start, tickets)
                })
                .unwrap();
            for (i, ticket) in tickets.into_iter().enumerate() {
                let stamp = outcome(ticket).unwrap();
                if i == 0 {
                    first.push(start.elapsed());
                }
                assert_eq!(stamp.revision, stamps[i].revision + 1);
                stamps[i] = stamp;
            }
            all.push(start.elapsed());
            rounds += 1;
            value = next;
        }
        let seconds = begin.elapsed().as_secs_f64();
        let mut probes = probes.join().unwrap();
        let after = client.stats();
        let writes = after.committed - before.committed;
        assert_eq!(writes, all.len() as u64 * 16);
        assert_eq!(
            (after.pending, after.pending_bytes, after.failed, after.full),
            (0, 0, 0, 0)
        );
        println!(
            "adaptive={adaptive} phase={phase} writes={writes} per_s={:.1} tx={} first_p99={:?} all_p99={:?} probes={} probe_p99={:?} stats={:?} recent={:?}",
            writes as f64 / seconds,
            after.transactions - before.transactions,
            p99(&mut first),
            p99(&mut all),
            probes.len(),
            p99(&mut probes),
            client.batch_stats(),
            client.latency()
        );
    }
    drop(writer.shutdown().unwrap());
    let control = client.control_stats();
    assert_eq!(control.rejected_heartbeats, 0);
    assert!(control.heartbeats > 0 && control.heartbeats == control.routes);
    assert!(control.checkpoints > 0 && client.checkpoint_error().is_none());
    let stats = client.stats();
    assert_eq!(stats.peak_pending, 16);
    assert_eq!(stats.peak_bytes, 8 * 1024 * 1024);
    assert_eq!(stats.committed, (rounds + 1) * 16);
    let c = open(&dir);
    for stamp in stamps {
        let image = c.map_image(stamp.authority.key).unwrap();
        assert_eq!(image.stamp, stamp);
        assert!(image.verify());
        assert_eq!(image.bytes.len(), 32 * 1024);
        assert_eq!(image.bytes[0], value);
        assert!(image.bytes[1..].iter().all(|&b| b == 0));
    }
    println!(
        "adaptive={adaptive} verified={} {control:?}",
        stats.committed
    );
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}
