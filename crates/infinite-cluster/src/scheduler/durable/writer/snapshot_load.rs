//! Compare three host policies on identical ticks. Never use the waiting
//! policy on a simulation thread. FIFO is bounded by this finite test only.
use super::*;
use super::{control_tests::heartbeat, priority_load::retry};
use infinite_store::{FrameKind, IoStage};
use std::collections::VecDeque;

const TICKS: u64 = 128;
const PERIOD: Duration = Duration::from_millis(20);

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Wait,
    Fifo,
    Latest,
}

#[test]
#[ignore = "real file sync plus an injected 250 ms journal stall"]
fn snapshot_stall() {
    for mode in [Mode::Wait, Mode::Fifo, Mode::Latest] {
        run(mode);
    }
}

fn run(mode: Mode) {
    let dir = path("snapshot-load");
    let (mut c, owners) = maps(&dir, 1);
    let mut stamp = c.save_map_image(owners[0], 1, &[0; 8192], 0).unwrap();
    let pause_at = c.journal.mark().sequence + 8;
    let pause = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let paused = pause.clone();
    c.journal.set_fault_hook(Some(Arc::new(move |p| {
        if p.kind == FrameKind::Transaction
            && p.sequence == pause_at
            && p.stage == IoStage::AfterWrite
        {
            paused.store(true, std::sync::atomic::Ordering::Relaxed);
            thread::sleep(Duration::from_millis(250));
        }
        Ok(())
    })));
    let writer = MapWriter::start(c, 0, Default::default()).unwrap();
    let client = writer.submitter();
    let mut buffer = client.snapshot_buffer(stamp);
    let mut queue = VecDeque::new();
    let count = TICKS * 5;
    let (start, monitor) = probes(&client, count);
    let mut missed = 0;
    let mut peak = 0;
    let mut superseded = 0;
    let mut samples = Vec::new();
    let mut max_lag = 0;
    for i in 0..TICKS {
        let due = start + PERIOD * i as u32;
        thread::sleep(due.saturating_duration_since(Instant::now()));
        let begin = Instant::now();
        let revision = i + 2;
        let bytes: Arc<[u8]> = vec![i as u8; 8192].into();
        if mode == Mode::Wait {
            let req = MapWrite::replace(stamp, revision, bytes).unwrap();
            stamp = outcome(retry(|| client.try_submit(&req))).unwrap();
        } else {
            if mode == Mode::Latest {
                superseded += u64::from(buffer.stage(revision, &bytes).unwrap().is_some());
            } else {
                queue.push_back((revision, bytes));
                if buffer.staged().is_none() {
                    let (rev, bytes) = queue.pop_front().unwrap();
                    assert!(buffer.stage(rev, &bytes).unwrap().is_none());
                }
            }
            buffer.poll().unwrap();
            stamp = buffer.confirmed();
            let retained = queue.len()
                + usize::from(buffer.staged().is_some())
                + usize::from(buffer.submitted().is_some());
            peak = peak.max(retained);
            if mode == Mode::Latest {
                assert!(retained <= 2);
            }
        }
        max_lag = max_lag.max(revision - stamp.revision);
        samples.push(begin.elapsed());
        missed += usize::from(due.elapsed() > PERIOD);
    }
    let drain = Instant::now();
    if mode != Mode::Wait {
        loop {
            if buffer.staged().is_none() {
                if let Some((rev, bytes)) = queue.pop_front() {
                    assert!(buffer.stage(rev, &bytes).unwrap().is_none());
                }
            }
            if buffer.poll().unwrap() == SnapshotState::Idle && queue.is_empty() {
                break;
            }
            assert!(drain.elapsed() < Duration::from_secs(15));
            thread::sleep(Duration::from_millis(1));
        }
        stamp = buffer.confirmed();
    }
    let drain_ms = drain.elapsed().as_millis();
    monitor.join().unwrap();
    drop(writer.shutdown().unwrap());
    let stats = client.stats();
    assert!(pause.load(std::sync::atomic::Ordering::Relaxed));
    assert_eq!(stats.committed + superseded, TICKS);
    assert_eq!((stats.failed, stats.pending, stats.retries), (0, 0, 0));
    assert_eq!(stamp.revision, TICKS + 1);
    let c = open(&dir);
    let image = c.map_image(stamp.authority.key).unwrap();
    assert_eq!(image.stamp, stamp);
    assert_eq!(image.bytes, vec![(TICKS - 1) as u8; 8192]);
    let mut priority = client
        .state
        .lock()
        .unwrap()
        .priority_samples
        .take()
        .unwrap();
    assert_eq!(priority.len(), count as usize * 2);
    fn p99(v: &mut [Duration]) -> u128 {
        v.sort_unstable();
        v[(v.len() * 99).div_ceil(100) - 1].as_micros()
    }
    let max_save_us = samples.iter().max().unwrap().as_micros();
    let writes = stats.committed;
    println!(
        "mode={mode:?} ticks={TICKS} missed={missed} writes={writes} superseded={superseded} peak={peak} max_lag={max_lag} drain_ms={drain_ms} max_save_us={max_save_us} save_p99_us={} priority_p99_us={}",
        p99(&mut samples),
        p99(&mut priority)
    );
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

pub(super) fn probes(client: &MapSubmitter, count: u64) -> (Instant, thread::JoinHandle<()>) {
    let probe = client.clone();
    client.state.lock().unwrap().priority_samples = Some(Vec::with_capacity(count as usize * 2));
    let start = Instant::now() + Duration::from_millis(50);
    let monitor = thread::spawn(move || {
        let mut pending = Vec::new();
        for i in 0..count {
            let due = start + Duration::from_millis(i * 4);
            thread::sleep(due.saturating_duration_since(Instant::now()));
            let hb = retry(|| probe.try_heartbeat(heartbeat(i + 1)));
            let route = retry(|| probe.try_route(MapId(1), None));
            pending.push((hb, route));
        }
        for (hb, route) in pending {
            assert!(hb.recv_timeout(Duration::from_secs(5)).unwrap());
            assert_eq!(
                route
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap()
                    .authority_node,
                A
            );
        }
    });
    (start, monitor)
}
