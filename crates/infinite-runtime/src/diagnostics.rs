//! Bounded operational telemetry for native applications. Never a save log.
//! Only compile-time names and unsigned measurements cross this boundary.
use std::{
    collections::VecDeque,
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
        mpsc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

mod incident;

const HISTORY: usize = 24 * 1024;
const ROTATE: u64 = 1024 * 1024;

#[derive(Clone, Copy)]
pub enum Component {
    Server,
    Native,
}

#[derive(Default)]
struct History {
    bytes: usize,
    lines: VecDeque<Arc<str>>,
    seq: u64,
    removed: u64,
    incident: incident::Recorder,
}

#[derive(Default)]
struct Loss {
    skipped: AtomicU64,
    disk: AtomicU64,
    written: AtomicU64,
    incidents: AtomicU64,
    restored: std::sync::atomic::AtomicBool,
}

enum Message {
    Line(Arc<str>),
    Barrier(mpsc::Sender<()>),
}

struct Inner {
    role: &'static str,
    start: Instant,
    run: u128,
    history: Arc<Mutex<History>>,
    loss: Arc<Loss>,
    sender: Option<mpsc::SyncSender<Message>>,
    enabled: bool,
}

/// A bounded memory window and optional private directory. Give each
/// instance its own directory. No synchronous file I/O on sample paths.
#[derive(Clone)]
pub struct RunLog(Arc<Inner>);

fn utc() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

impl RunLog {
    pub fn new(role: Component, directory: Option<PathBuf>) -> Self {
        let enabled = directory.is_some();
        let loss = Arc::new(Loss::default());
        let history = Arc::new(Mutex::new(History::default()));
        let sender = directory.and_then(|dir| {
            let state = history.clone();
            let (tx, rx) = mpsc::sync_channel(32);
            let counters = loss.clone();
            std::thread::Builder::new()
                .name("runtime-log".into())
                .spawn(move || {
                    incident::restore(&dir, role, &state, &counters);
                    counters
                        .restored
                        .store(true, std::sync::atomic::Ordering::Release);
                    let mut file = None;
                    let mut retry = None;
                    while let Ok(msg) = rx.recv() {
                        match msg {
                            Message::Line(line) => {
                                if retry.is_some_and(|at: Instant| {
                                    at.elapsed() < Duration::from_secs(30)
                                }) {
                                    counters.disk.fetch_add(1, Relaxed);
                                    continue;
                                }
                                if append(&dir, &mut file, &line, ROTATE).is_ok() {
                                    counters.written.fetch_add(1, Relaxed);
                                    incident::save(&dir, role, &state, &counters);
                                    retry = None;
                                } else {
                                    file = None;
                                    retry = Some(Instant::now());
                                    counters.disk.fetch_add(1, Relaxed);
                                }
                            }
                            Message::Barrier(ack) => {
                                let _ = ack.send(());
                            }
                        }
                    }
                })
                .ok()
                .map(|_| tx)
        });
        let role = match role {
            Component::Server => "server",
            Component::Native => "native",
        };
        let log = Self(Arc::new(Inner {
            role,
            enabled,
            start: Instant::now(),
            run: utc(),
            history,
            loss,
            sender,
        }));
        log.record("start", &[]);
        log
    }

    /// Keep the schema independent of application text, paths and payloads.
    /// Use aggregate counters only. Never supply account IDs or secrets.
    pub fn record(&self, event: &'static str, fields: &[(&'static str, u64)]) {
        let valid = |k: &str| {
            !k.is_empty()
                && k.len() <= 32
                && k.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        };
        let inner = &self.0;
        let skip = || {
            inner.loss.skipped.fetch_add(1, Relaxed);
        };
        if !valid(event)
            || fields.len() > 32
            || fields
                .iter()
                .enumerate()
                .any(|(i, (k, _))| !valid(k) || fields[..i].iter().any(|(other, _)| other == k))
        {
            return skip();
        }
        let Ok(mut h) = inner.history.try_lock() else {
            return skip();
        };
        h.seq += 1;
        let seq = h.seq;
        let at = utc();
        let up = inner.start.elapsed().as_millis();
        h.incident
            .record(inner.run as u64, seq, at as u64, up as u64, event, fields);
        let mut line = format!(
            r#"{{"schema":1,"engine":"{}","side":"{}","run":{},"seq":{},"utcMs":{},"upMs":{},"event":"{}","data":{{"#,
            env!("CARGO_PKG_VERSION"),
            inner.role,
            inner.run,
            seq,
            at,
            up,
            event
        );
        for (i, (k, v)) in fields.iter().enumerate() {
            if i != 0 {
                line.push(',')
            }
            let _ = write!(line, r#""{k}":{v}"#);
        }
        line.push_str("}}\n");
        let row: Arc<str> = line.into();
        h.bytes += row.len();
        h.lines.push_back(row.clone());
        while h.bytes > HISTORY {
            if let Some(old) = h.lines.pop_front() {
                h.bytes -= old.len();
                h.removed += 1;
            }
        }
        if inner.enabled
            && !inner
                .sender
                .as_ref()
                .is_some_and(|s| s.try_send(Message::Line(row)).is_ok())
        {
            inner.loss.disk.fetch_add(1, Relaxed);
        }
    }

    /// Export only typed, in-process events. Never read an arbitrary file
    /// from a game directory into the management channel.
    pub fn snapshot(&self) -> String {
        let i = &self.0;
        let (removed, lines) = {
            let h = i.history.lock().unwrap_or_else(|e| e.into_inner());
            (h.removed, h.lines.clone())
        };
        let mut json = format!(
            r#"{{"schema":1,"diskEnabled":{},"written":{},"diskDropped":{},"skipped":{},"evicted":{},"events":["#,
            i.enabled,
            i.loss.written.load(Relaxed),
            i.loss.disk.load(Relaxed),
            i.loss.skipped.load(Relaxed),
            removed
        );
        for (n, row) in lines.iter().enumerate() {
            if n != 0 {
                json.push(',')
            }
            json.push_str(row.trim_end());
        }
        json.push_str("]}");
        json
    }

    /// For shutdown on a worker only. Never wait indefinitely for a slow
    /// diagnostic disk. A completed queue is not a durability guarantee.
    pub fn wait_for_writer(&self, limit: Duration) -> bool {
        let Some(sender) = &self.0.sender else {
            return !self.0.enabled;
        };
        let (tx, rx) = mpsc::channel();
        sender.try_send(Message::Barrier(tx)).is_ok() && rx.recv_timeout(limit).is_ok()
    }
}

fn append(dir: &Path, file: &mut Option<(File, u64)>, line: &str, limit: u64) -> io::Result<()> {
    if file
        .as_ref()
        .is_some_and(|(_, n)| *n + line.len() as u64 > limit)
    {
        *file = None;
    }
    if file.is_none() {
        fs::create_dir_all(dir)?;
        if !fs::symlink_metadata(dir)?.is_dir() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let path = dir.join("current.jsonl");
        match fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() => fs::rename(&path, dir.join("previous.jsonl"))?,
            Ok(_) => return Err(io::ErrorKind::InvalidInput.into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        let mut open = OpenOptions::new();
        open.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open.mode(0o600);
        }
        *file = Some((open.open(path)?, 0));
    }
    let (handle, n) = file.as_mut().unwrap();
    handle.write_all(line.as_bytes())?;
    *n += line.len() as u64;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    pub(super) fn directory() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "runtime-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&path).unwrap();
        path
    }

    #[test]
    fn overrun_keeps_recent_events_and_rejects_injected_names() {
        let log = RunLog::new(Component::Server, None);
        for i in 1..=1000 {
            log.record("frame", &[("value", i)])
        }
        log.record("x\nleak", &[]);
        log.record("test", &[("secret\":1", 1)]);
        log.record("test", &[("key", 1), ("key", 2)]);
        let export = log.snapshot();
        assert!(export.len() < 25000 && export.contains(r#""value":1000"#));
        assert!(!export.contains("leak") && !export.contains("secret"));
        assert!(export.contains(r#""skipped":3"#) && !export.contains(r#""evicted":0"#));
    }

    #[test]
    fn rotation_keeps_whole_rows_and_one_previous_file() {
        let dir = directory();
        let mut f = None;
        for _ in 0..3 {
            append(&dir, &mut f, "12345\n", 10).unwrap()
        }
        drop(f);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        for name in ["previous.jsonl", "current.jsonl"] {
            assert_eq!(fs::read_to_string(dir.join(name)).unwrap(), "12345\n");
            fs::remove_file(dir.join(name)).unwrap();
        }
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn disk_unavailable_preserves_export_and_counts_losses() {
        let dir = directory();
        let path = dir.join("deny");
        fs::write(&path, "untouched").unwrap();
        let log = RunLog::new(Component::Server, Some(path.clone()));
        log.record("test", &[]);
        assert!(log.wait_for_writer(Duration::from_secs(2)));
        assert!(log.snapshot().contains(r#""diskDropped":2"#));
        assert_eq!(fs::read_to_string(&path).unwrap(), "untouched");
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn file_content_is_never_included_in_memory_export() {
        let dir = directory();
        fs::write(dir.join("current.jsonl"), "private existing content").unwrap();
        let log = RunLog::new(Component::Server, Some(dir.clone()));
        log.record("drain_ok", &[("elapsedMs", 5301)]);
        assert!(log.wait_for_writer(Duration::from_secs(2)));
        let text = fs::read_to_string(dir.join("current.jsonl")).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.contains("5301") && !log.snapshot().contains("private"));
        assert_eq!(
            fs::read_to_string(dir.join("previous.jsonl")).unwrap(),
            "private existing content"
        );
        drop(log);
        fs::remove_file(dir.join("incidents.v1")).unwrap();
        fs::remove_file(dir.join("previous.jsonl")).unwrap();
        fs::remove_file(dir.join("current.jsonl")).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
