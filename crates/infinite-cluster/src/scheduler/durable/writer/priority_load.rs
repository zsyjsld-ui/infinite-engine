//! Fixed-rate probes keep sampling while earlier replies are outstanding.
use super::*;
use infinite_store::{FrameKind, IoStage};

pub(super) fn retry<T>(mut f: impl FnMut() -> std::result::Result<T, MapSubmitError>) -> T {
    loop {
        match f() {
            Err(MapSubmitError::Busy) => thread::yield_now(),
            result => return result.unwrap(),
        }
    }
}

#[test]
#[ignore = "fixed-rate probes under intentional quarter-second stalls"]
fn fixed_rate_priority_load() {
    for phase in ["commit", "checkpoint", "control"] {
        let dir = path("priority-load");
        let (mut c, owners) = maps(&dir, 1);
        let owner = owners[0];
        let stamp = c.save_map_image(owner, 1, b"a", 0).unwrap();
        let (entered, blocked) = mpsc::sync_channel(1);
        let (release, resume) = mpsc::sync_channel(1);
        let resume = Mutex::new(resume);
        let pause = move || {
            entered.send(()).unwrap();
            resume
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(8))
                .unwrap();
        };
        let pause = Arc::new(pause);
        let hook = pause.clone();
        c.journal.set_fault_hook(Some(Arc::new(move |p| {
            if matches!(
                (phase, p.kind, p.stage),
                ("commit", FrameKind::Transaction, IoStage::AfterWrite)
                    | (
                        "checkpoint",
                        FrameKind::Checkpoint,
                        IoStage::BeforeDirectorySync
                    )
            ) {
                hook();
            }
            Ok(())
        })));
        if phase == "checkpoint" {
            assert!(c.journal.start_background_checkpoint().unwrap());
        }
        let mut writer = MapWriter::start(c, 0, Default::default()).unwrap();
        let client = writer.submitter();
        let write = (phase == "commit").then(|| retry(|| client.try_submit(&event(stamp, 97, 98))));
        let owner_thread = thread::spawn(move || {
            if phase == "control" {
                writer.control(move |_, _| pause()).unwrap();
            }
            writer
        });
        blocked.recv_timeout(Duration::from_secs(10)).unwrap();
        let start = Instant::now();
        let mut probes = Vec::new();
        for seq in 1..=50 {
            let due = start + Duration::from_millis(4 * (seq - 1));
            thread::sleep(due.saturating_duration_since(Instant::now()));
            let report = retry(|| client.try_heartbeat(control_tests::heartbeat(seq)));
            let route = retry(|| client.try_route(owner.key.map, None));
            probes.push((report, route));
        }
        thread::sleep(Duration::from_millis(250).saturating_sub(start.elapsed()));
        let early = client.control_stats().routes;
        release.send(()).unwrap();
        for (report, route) in probes {
            assert!(report.recv_timeout(Duration::from_secs(5)).unwrap());
            assert_eq!(
                route
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap()
                    .authority_node,
                A
            );
        }
        if let Some(ticket) = write {
            assert_eq!(outcome(ticket).unwrap().revision, 2);
        }
        let writer = owner_thread.join().unwrap();
        drop(writer.shutdown().unwrap());
        let latency = client.latency().priority;
        let counts = client.control_stats();
        assert_eq!(
            (counts.heartbeats, counts.routes, latency.samples),
            (50, 50, 100)
        );
        assert!(client.checkpoint_error().is_none());
        println!(
            "phase={phase} early={early}/50 p50_us={} p95_us={} p99_us={} max_us={}",
            latency.p50.as_micros(),
            latency.p95.as_micros(),
            latency.p99.as_micros(),
            counts.max_priority_delay.as_micros()
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
