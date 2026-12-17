use infinite_store::*;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

fn path(name: &str) -> PathBuf {
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    std::env::temp_dir().join(format!("infinite-{name}-{}-{stamp}", std::process::id()))
}

fn append(journal: &mut Journal, value: u8) {
    let change = Change {
        key: RecordKey { table: 1, id: 1 },
        value: Some(vec![value].into()),
    };
    journal.commit(journal.mark(), &[change]).unwrap();
}

fn filled(dir: &Path, options: JournalOptions) -> Journal {
    let mut journal = Journal::create(dir, [83; 16], options).unwrap();
    for i in 1..=32 {
        append(&mut journal, i);
    }
    journal
}

#[test]
fn repeated_paced_rolls_and_close_keep_only_the_last_suffix() {
    let dir = path("paced");
    let opts = JournalOptions { max_log_files: 32, ..Default::default() };
    let mut j = filled(&dir, opts);
    j.checkpoint_with_paced_prune().unwrap();
    assert!(j.background_checkpoint_pending());
    assert!(matches!(Journal::open(&dir, opts), Err(JournalError::Locked)));
    for i in 33..=64 {
        append(&mut j, i);
    }
    assert!(matches!(j.commit(j.mark(), &[Change {
        key: RecordKey { table: 1, id: 1 }, value: None
    }]), Err(JournalError::HighWater)));
    j.checkpoint_with_paced_prune().unwrap();
    append(&mut j, 65);
    let expected = (j.mark(), j.records().clone());
    j.close().unwrap();
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    let restored = recover(&dir, opts).unwrap();
    assert_eq!(restored.replayed, 1);
    assert_eq!((restored.mark, restored.records), expected);
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(feature = "fault-injection")]
mod faults {
    use super::*;
    use std::{
        io,
        process::{self, Command},
        sync::{atomic::{AtomicUsize, Ordering}, mpsc, Arc, Mutex},
        thread,
        time::{Duration, Instant},
    };

    #[test]
    fn failed_publication_does_not_issue_a_single_removal() {
        let dir = path("publish");
        let opts = JournalOptions::default();
        let mut j = filled(&dir, opts);
        j.set_fault_hook(Some(Arc::new(|p| {
            if p.stage == IoStage::BeforeDirectorySync {
                return Err(io::Error::other("injected directory sync failure"));
            }
            assert_ne!(p.stage, IoStage::BeforePrune);
            Ok(())
        })));
        assert!(matches!(j.checkpoint_with_paced_prune(), Err(JournalError::Published { .. })));
        assert!(j.stopped());
        assert!(!j.background_checkpoint_pending());
        let mark = j.mark();
        j.close().unwrap();
        // Two checkpoints and all 32 transactions are still present.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 34);
        assert_eq!(recover(&dir, opts).unwrap().mark, mark);
        fs::remove_dir_all(dir).unwrap();
    }

    // Pause the worker after eight files. A new suffix must be committable
    // while cleanup is suspended and must survive failure or process exit.
    fn interrupt(dir: &Path, exit: bool) {
        let opts = JournalOptions::default();
        let mut j = filled(dir, opts);
        let (ready, reached) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        let removed = AtomicUsize::new(0);
        j.set_fault_hook(Some(Arc::new(move |p| {
            if p.stage == IoStage::AfterPrune && removed.fetch_add(1, Ordering::Relaxed) == 7 {
                ready.send(()).unwrap();
                wait.lock().unwrap().recv_timeout(Duration::from_secs(10)).unwrap();
                if exit {
                    process::exit(73);
                }
                return Err(io::Error::other("injected prune error"));
            }
            Ok(())
        })));
        j.checkpoint_with_paced_prune().unwrap();
        reached.recv_timeout(Duration::from_secs(10)).unwrap();
        append(&mut j, 33);
        resume.send(()).unwrap();
        assert!(j.drain_background_checkpoint().is_err());
        assert!(j.stopped());
        assert!(matches!(j.commit(j.mark(), &[]), Err(JournalError::Stopped)));
        j.close().unwrap();
    }

    fn verify(dir: &Path) {
        let opts = JournalOptions::default();
        let r = recover(dir, opts).unwrap();
        assert_eq!(r.mark.sequence, 33);
        assert_eq!(r.replayed, 1);
        assert_eq!(&*r.records[&RecordKey { table: 1, id: 1 }], &[33]);
        thread::sleep(Duration::from_millis(20));
        let mut j = Journal::open_with_lease_recovery(dir, opts, Duration::from_millis(1)).unwrap();
        assert_eq!(j.mark(), r.mark);
        append(&mut j, 34);
        j.close().unwrap();
        assert_eq!(recover(dir, opts).unwrap().mark.sequence, 34);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn partial_failure_stops_writer_and_preserves_confirmed_suffix() {
        let dir = path("failed-cleanup");
        interrupt(&dir, false);
        verify(&dir);
    }

    #[test]
    fn abrupt_exit_during_cleanup_replays_confirmed_suffix() {
        const CHILD: &str = "INFINITE_TEST_PACED_PRUNE_CHILD";
        if let Some(dir) = std::env::var_os(CHILD) {
            interrupt(Path::new(&dir), true);
            panic!("child did not exit at the fault point");
        }
        let dir = path("exit");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "faults::abrupt_exit_during_cleanup_replays_confirmed_suffix"])
            .env(CHILD, &dir)
            .spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert_eq!(status.code(), Some(73));
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("cleanup worker failed to reach fault point");
            }
            thread::sleep(Duration::from_millis(10));
        }
        verify(&dir);
    }
}
