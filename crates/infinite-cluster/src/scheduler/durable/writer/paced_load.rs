//! Fixed arrival schedules. Count late frames instead of reducing the offered
//! load when the storage worker falls behind. Use a disposable fast filesystem
//! for the 1 ms stress tests.
use super::*;
use super::{control_tests::heartbeat, priority_load::retry};

const MAPS: usize = 16;

fn wait_until(t: Instant) {
    if let Some(delay) = t.checked_duration_since(Instant::now()) {
        thread::sleep(delay);
    }
}

fn p99(samples: &mut [Duration]) -> u128 {
    samples.sort_unstable();
    samples[(samples.len() * 99).div_ceil(100) - 1].as_micros()
}

#[test]
#[ignore = "fixed-rate writes and heartbeats"]
fn paced_single() {
    run_paced(false, 20, 256);
}

#[test]
#[ignore = "1 ms frame period, use a disposable fast filesystem"]
fn stress_single() {
    run_paced(false, 1, 4096);
}

#[test]
#[ignore = "fixed-rate writes and heartbeats"]
fn paced_group() {
    run_paced(true, 20, 256);
}

#[test]
#[ignore = "1 ms frame period, use a disposable fast filesystem"]
fn stress_group() {
    run_paced(true, 1, 4096);
}

fn run_paced(group: bool, period_ms: u64, frames: u64) {
    let dir = path("writer-paced");
    let (c, owners) = maps(&dir, MAPS as u32);
    let mut writer = MapWriter::start(c, 0, Default::default()).unwrap();
    let client = writer.submitter();
    let mut stamps: Vec<_> = queue(
        &mut writer,
        owners.iter().map(|&a| initial(a, &[0; 8192])).collect(),
    )
    .into_iter()
    .map(|t| outcome(t).unwrap())
    .collect();

    let monitor = client.clone();
    let start = Instant::now() + Duration::from_millis(50);
    let count = frames * period_ms / 4;
    client.state.lock().unwrap().priority_samples = Some(Vec::with_capacity(2 * count as usize));
    let probes = thread::spawn(move || {
        let mut late = Vec::new();
        let mut pending = Vec::new();
        for seq in 0..count {
            let due = start + Duration::from_millis(4 * seq);
            wait_until(due);
            late.push(due.elapsed());
            let hb = retry(|| monitor.try_heartbeat(heartbeat(seq + 1)));
            let route = retry(|| monitor.try_route(MapId(1), None));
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
        p99(&mut late)
    });
    let mut submit = Vec::new();
    let mut finish = Vec::new();
    let mut late = Vec::new();
    let mut missed = 0;
    let before = client.stats();
    for frame in 0..frames {
        let due = start + Duration::from_millis(frame * period_ms);
        wait_until(due);
        late.push(due.elapsed());
        let requests: Vec<_> = stamps
            .iter()
            .map(|&s| event(s, frame as u8, (frame + 1) as u8))
            .collect();
        let began = Instant::now();
        if group {
            let ticket = retry(|| client.try_submit_batch(&requests));
            submit.push(began.elapsed());
            let results = ticket.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(results.len(), MAPS);
            for (stamp, result) in stamps.iter_mut().zip(results) {
                *stamp = result.unwrap();
            }
        } else {
            let tickets: Vec<_> = requests
                .iter()
                .map(|w| retry(|| client.try_submit(w)))
                .collect();
            submit.push(began.elapsed());
            for (stamp, ticket) in stamps.iter_mut().zip(tickets) {
                *stamp = outcome(ticket).unwrap();
            }
        }
        let completed = due.elapsed();
        missed += u64::from(completed > Duration::from_millis(period_ms));
        finish.push(completed);
        assert!(stamps.iter().all(|s| s.revision == frame + 2));
    }
    let elapsed = start.elapsed();
    let probe_late = probes.join().unwrap();
    let after = client.stats();
    let admission = client.admission_stats();
    assert_eq!(
        admission.direct + admission.prepacked,
        if group { frames } else { 0 }
    );
    let priority = client.control_stats();
    let recent = client.latency();
    let mut priority_samples = client
        .state
        .lock()
        .unwrap()
        .priority_samples
        .take()
        .unwrap();
    assert_eq!(priority_samples.len(), 2 * count as usize);
    let priority_p99 = p99(&mut priority_samples);
    drop(writer.shutdown().unwrap());
    assert_eq!(after.committed - before.committed, frames * MAPS as u64);
    assert_eq!((after.failed, after.full, after.pending), (0, 0, 0));
    assert_eq!(
        (
            priority.heartbeats,
            priority.routes,
            priority.rejected_heartbeats
        ),
        (count, count, 0)
    );
    assert!(client.checkpoint_error().is_none());
    let c = open(&dir);
    for stamp in stamps {
        let image = c.map_image(stamp.authority.key).unwrap();
        assert_eq!(image.stamp, stamp);
        assert_eq!(image.bytes[0], frames as u8);
        assert_eq!(image.bytes.len(), 8192);
        assert!(image.bytes[1..].iter().all(|&b| b == 0));
    }
    println!(
        "group={group} period_ms={period_ms} frames={frames} probes={count} tx={} elapsed_ms={} missed={missed} submit_p99_us={} finish_p99_us={} late_p99_us={} probe_late_p99_us={probe_late} priority_p99_us={priority_p99} recent_priority_p99_us={} max_priority_us={} direct={} prepacked={} contended={}",
        after.transactions - before.transactions,
        elapsed.as_millis(),
        p99(&mut submit),
        p99(&mut finish),
        p99(&mut late),
        recent.priority.p99.as_micros(),
        priority.max_priority_delay.as_micros(),
        admission.direct,
        admission.prepacked,
        admission.contended
    );
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}
