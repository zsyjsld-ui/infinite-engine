use super::super::admission::{Admission, Hints};
use super::*;

#[test]
fn cadence_needs_sustained_pressure_and_recovers_without_oscillating() {
    let mut a = Admission::default();
    let hints = Hints::default();
    let mut now = Instant::now();
    let mut step = |ms| {
        now += Duration::from_millis(ms);
        a.accepted(now, hints.prepack(), &hints);
        hints.prepack()
    };
    for gap in [0, 4, 4, 5, 4, 4] {
        assert!(!step(gap));
    }
    assert!(step(4));
    for _ in 0..7 {
        assert!(step(8));
    }
    assert!(step(7));
    for _ in 0..7 {
        assert!(step(8));
    }
    assert!(!step(8));
    assert!(!step(1));
    assert!(!step(1));
    assert!(step(1));
    assert!(!step(1000));
    assert!(!step(1));
}

#[test]
fn busy_is_counted_once_per_interval_and_retries_skip_speculative_work() {
    let mut a = Admission::default();
    let hints = Hints::default();
    let mut now = Instant::now();
    a.accepted(now, false, &hints);
    for _ in 0..3 {
        now += Duration::from_millis(20);
        hints.busy();
        hints.busy();
        assert!(!hints.prepack());
        a.accepted(now, false, &hints);
    }
    assert!(hints.prepack());
    hints.busy();
    assert!(!hints.prepack());
    a.accepted(now + Duration::from_millis(20), false, &hints);
    assert!(hints.prepack());
    hints.busy();
    a.accepted(now + Duration::from_secs(2), false, &hints);
    assert!(!hints.prepack());
}

#[test]
fn packed_and_direct_groups_share_capacity_and_release_all_keys() {
    for max_pending in [64, 65] {
        let dir = path("admission-keys");
        let (c, owners) = maps(&dir, 65);
        let options = MapWriterOptions {
            max_pending,
            max_batch: 7,
            ..Default::default()
        };
        let mut writer = MapWriter::start_fixed(c, 0, options).unwrap();
        let client = writer.submitter();
        let sender = client.clone();
        let writes: Vec<_> = owners.iter().map(|&a| initial(a, b"ok")).collect();
        let requests = writes.clone();
        let (first, second) = writer
            .control(move |_, _| {
                use MapSubmitError::*;
                let first = sender.try_submit_batch(&requests[..32]).unwrap();
                // Simulate a burst under the lock without depending on thread timing.
                let mut state = sender.state.lock().unwrap();
                let now = Instant::now();
                for _ in 0..4 {
                    state.admission.accepted(now, false, &sender.hints);
                }
                assert_eq!(sender.try_route(MapId(1), None).unwrap_err(), Busy);
                assert_eq!(sender.try_submit(&requests[32]).unwrap_err(), Busy);
                assert!(sender.hints.prepack());
                drop(state);
                let before = sender.admission_stats();
                assert_eq!(
                    sender.try_submit_batch(&requests[31..33]).unwrap_err(),
                    InFlight
                );
                assert_eq!(
                    sender.try_submit_batch(&requests[32..]).unwrap_err(),
                    Oversize
                );
                assert_eq!(
                    sender
                        .try_submit_batch(&[requests[32].clone(), requests[32].clone()])
                        .unwrap_err(),
                    InFlight
                );
                let second = sender.try_submit_batch(&requests[32..64]).unwrap();
                let after = sender.admission_stats();
                assert_eq!(after.prepacked, before.prepacked + 1);
                assert_eq!(after.direct, before.direct);
                assert_eq!(after.contended, 0);
                let state = sender.state.lock().unwrap();
                assert_eq!(sender.try_submit_batch(&requests[..2]).unwrap_err(), Busy);
                assert!(!sender.hints.prepack());
                drop(state);
                assert_eq!(sender.try_submit(&requests[63]).unwrap_err(), InFlight);
                if max_pending == 64 {
                    assert_eq!(sender.try_submit(&requests[64]).unwrap_err(), Full);
                }
                assert_eq!(sender.stats().pending, 64);
                (first, second)
            })
            .unwrap();
        writer.control(|_, _| ()).unwrap();
        for (ticket, slice) in [(first, &owners[..32]), (second, &owners[32..64])] {
            let receipts = ticket.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(receipts.len(), 32);
            for (receipt, authority) in receipts.into_iter().zip(slice) {
                assert_eq!(receipt.unwrap().authority, *authority);
            }
        }
        let retry = client.try_submit_batch(&writes[..32]).unwrap();
        drop(writer.shutdown().unwrap());
        assert!(retry.recv().unwrap().iter().all(|r| r.is_ok()));
        let stats = client.stats();
        assert_eq!(
            (
                stats.pending,
                stats.pending_bytes,
                stats.committed,
                stats.retries
            ),
            (0, 0, 64, 32)
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
