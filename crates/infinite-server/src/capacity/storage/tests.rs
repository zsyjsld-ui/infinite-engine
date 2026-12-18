use super::*;
use std::time::Duration;

#[test]
fn storage_ignores_isolated_and_transient_delays_and_does_not_replay_receipts() {
    let s = Storage::default();
    let now = Instant::now();
    let a = s.register();
    let b = s.register();
    let oldest = now.checked_sub(Duration::from_secs(3)).unwrap();
    a.update(32, Some(oldest), false);
    for _ in 0..6 {
        let h = s.sample(now, false);
        assert_eq!((h.archives, h.slow_archives, h.pending), (2, 1, 32));
        assert_eq!(h.phase, StoragePhase::Healthy);
    }
    b.completed(1400, 700);
    let spike = s.sample(now, false);
    assert_eq!((spike.peak_queue_ms, spike.peak_write_ms), (1400, 700));
    let quiet = s.sample(now, false);
    assert_eq!((quiet.phase, quiet.peak_queue_ms, quiet.peak_write_ms), (StoragePhase::Healthy, 0, 0));
    for _ in 0..2 { b.completed(0, 510); s.sample(now, false); }
    assert_eq!(s.health().phase, StoragePhase::Limited);
    drop(a);
    drop(b);
    assert_eq!(s.sample(now, false), StorageHealth::default());
}

#[test]
fn storage_limits_shared_new_admissions_and_reopens_in_steps_without_banked_credit() {
    use StoragePhase::*;
    let s = Storage::default();
    let now = Instant::now();
    let a = s.register();
    let b = s.register();
    for g in [&a, &b] { g.update(64, Some(now), false); }
    let later = now + Duration::from_secs(2);
    assert_eq!(s.sample(later, false).phase, Healthy);
    assert_eq!(s.sample(later, true).phase, Healthy);
    assert_eq!(s.sample(later, false).phase, Healthy);
    let h = s.sample(later, false);
    assert_eq!((h.phase, h.oldest_pending_ms, h.new_accounts_per_50ms), (Limited, 2000, Some(4)));
    for t in [200, 250] {
        for _ in 0..4 {
            assert!(s.allow_new(t));
            s.accepted(t);
        }
        assert!(!s.allow_new(t + 49));
    }
    s.sample(later, false);
    assert_eq!(s.sample(later, false).phase, Paused);
    assert!(!s.allow_new(9999));
    assert_eq!(s.health().denied, 3);
    for g in [&a, &b] { g.update(0, None, false); }
    let mut previous = 2000;
    for (i, quota) in [Some(0), Some(0), Some(2), Some(2), Some(4), Some(4), Some(8), Some(8), None]
        .into_iter().enumerate() {
        let h = s.sample(later, false);
        assert_eq!(h.new_accounts_per_50ms, quota);
        let reservation = h.reservation(1700, 2000);
        assert!(reservation <= previous);
        previous = reservation;
        let t = 20000 + i as u64 * 1000;
        if let Some(n) = quota {
            for _ in 0..n {
                assert!(s.allow_new(t));
                s.accepted(t);
            }
            assert!(!s.allow_new(t));
        }
    }
    assert_eq!((s.health().phase, previous), (Healthy, 0));
    assert!(s.allow_new(50000));
}

#[test]
fn storage_reacts_to_repeated_failures_large_local_backlogs_and_relapse() {
    let s = Storage::default();
    let now = Instant::now();
    let a = s.register();
    a.update(1, Some(now), true);
    for _ in 0..4 { s.sample(now, false); }
    assert_eq!(s.health().phase, StoragePhase::Paused);
    assert_eq!(s.health().failed_archives, 1);
    let _idle = s.register();
    a.update(0, None, false);
    for _ in 0..3 { s.sample(now, false); }
    assert_eq!(s.health().phase, StoragePhase::Recovering);
    a.update(256, Some(now), false);
    for _ in 0..2 { s.sample(now + Duration::from_secs(2), false); }
    assert_eq!(s.health().phase, StoragePhase::Paused);
}

#[test]
fn storage_measures_outstanding_cold_reads_without_a_write_backlog() {
    let s = Storage::default();
    let a = s.register();
    let b = s.register();
    let ra = a.reading().unwrap();
    let rb = b.reading().unwrap();
    let now = Instant::now();
    for seconds in 1..=4 { s.sample(now + Duration::from_secs(seconds), false); }
    let h = s.health();
    assert_eq!((h.phase, h.pending, h.slow_archives), (StoragePhase::Paused, 0, 2));
    assert!(h.peak_read_ms >= 4000);
    drop((ra, rb));
    s.sample(now, false);
    assert_eq!(s.sample(now, false).peak_read_ms, 0);
}

#[test]
fn storage_memory_serializes_reservations_and_keeps_room_for_retirement() {
    use memory::{Budget, FRAME_BYTES};
    assert!(Arc::new(Budget::new(0)).reserve().is_err());
    let no_headroom = crate::capacity::Telemetry::for_host(0).storage;
    assert_eq!(no_headroom.health(), StorageHealth::default());
    assert_eq!(Budget::new(u32::MAX).snapshot().budget_bytes, 512 << 20);
    let budget = Arc::new(Budget::new(4));
    let start = Arc::new(std::sync::Barrier::new(16));
    let jobs: Vec<_> = (0..16).map(|_| {
        let b = budget.clone();
        let s = start.clone();
        std::thread::spawn(move || {
            s.wait();
            b.reserve().ok()
        })
    }).collect();
    let mut held: Vec<_> = jobs.into_iter().filter_map(|t| t.join().unwrap()).collect();
    assert_eq!((held.len(), budget.snapshot().denied), (8, 8));
    // A full host must still be able to retain already admitted players.
    let mut write = budget.pending(FRAME_BYTES * 2);
    let full = budget.snapshot();
    assert!(full.blocked && full.charged_bytes() > full.budget_bytes);
    held.truncate(5);
    assert!(budget.snapshot().blocked); // 7/8 with pending work
    write.resize(FRAME_BYTES);
    assert!(!budget.snapshot().blocked); // 6/8
    drop((held, write));
    assert_eq!(budget.snapshot().charged_bytes(), 0);
}

#[test]
fn log_recovers_short_writes_at_all_five_offsets() {
    use crate::diagnostics::{Component, RunLog};
    let mut captured = Vec::new();
    for offset in 1..=5 {
        let storage = Storage::default();
        let gauge = storage.register();
        let now = Instant::now();
        let log = RunLog::new(Component::Server, None);
        for second in 1..=10 {
            if second == offset {
                gauge.completed(40, 1050);
            }
            let measured = storage.sample(now+Duration::from_secs(second), false);
            if second==offset { assert_eq!(measured.peak_write_ms,1050); }
            if second % 5 == 0 {
                let view = storage.take_log_peaks();
                assert_eq!(view.peak_write_ms, if second == 5 {1050} else {0});
                assert_eq!(storage.take_log_peaks().peak_write_ms, 0);
                assert_eq!(storage.health().peak_write_ms, measured.peak_write_ms);
                log.record("lane", &[("writeMs", view.peak_write_ms)]);
            }
        }
        if log.incident_bundle().contains("slow_write") {captured.push(offset);}
    }
    assert_eq!(captured, vec![1,2,3,4,5]);
}
