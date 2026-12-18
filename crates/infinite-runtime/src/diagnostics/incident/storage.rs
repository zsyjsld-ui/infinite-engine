//! Private checkpoint for the last three windows. Never serve file bytes.
//! A fixed numeric dictionary prevents an edited cache from injecting text,
//! paths or HTML into an authenticated export.
use super::*;
use std::io::Read;

const MAX_SIZE: u64 = 64 * 1024;
fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
fn header(side: Component) -> String {
    format!(
        "IE1 {} {}",
        env!("CARGO_PKG_VERSION"),
        match side {
            Component::Server => 0,
            Component::Native => 1,
        }
    )
}

fn encode(cases: &VecDeque<Case>, role: Component) -> String {
    let mut result = header(role);
    result.push('\n');
    for c in cases {
        let _ = writeln!(
            result,
            "{} {} {} {} {} {} {} {}",
            c.run,
            c.trigger.seq,
            c.signals,
            c.repeats,
            c.complete as u8,
            c.before_cut as u8,
            c.after_cut as u8,
            c.rows.len()
        );
        for r in &c.rows {
            let _ = write!(result, "{} {} {} {}", r.seq, r.utc, r.up, r.kind);
            for (k, v) in &r.values {
                let _ = write!(result, " {k} {v}");
            }
            result.push('\n');
        }
    }
    result
}

fn numbers(line: &str) -> Option<Vec<u64>> {
    if line.len() > 1600 {
        return None;
    }
    line.split(' ').map(|n| n.parse().ok()).collect()
}

fn decode(input: &str, role: Component) -> Option<VecDeque<Case>> {
    let mut lines = input.lines();
    if lines.next()? != header(role) {
        return None;
    }
    let mut cases = VecDeque::new();
    while let Some(line) = lines.next() {
        let [run, seq, signals, repeats, complete, before, after, count]: [u64; 8] =
            numbers(line)?.try_into().ok()?;
        if cases.len() >= KEEP
            || signals == 0
            || signals >> SIGNALS.len() != 0
            || count > 192
            || complete > 1
            || before > 1
            || after > 1
        {
            return None;
        }
        let mut rows = vec![];
        let mut trigger = None;
        let mut last = (0, 0);
        let (mut pre, mut post) = (0, 0);
        for _ in 0..count {
            let xs = numbers(lines.next()?)?;
            let &[n, utc, up, kind, ref rest @ ..] = xs.as_slice() else {
                return None;
            };
            if n <= last.0
                || up < last.1
                || kind >= EVENTS.len() as u64
                || rest.len() > 64
                || rest.len() % 2 != 0
            {
                return None;
            }
            last = (n, up);
            let mut values = vec![];
            for pair in rest.chunks_exact(2) {
                if pair[0] >= KEYS.len() as u64
                    || values.iter().any(|&(k, _)| k == pair[0] as usize)
                {
                    return None;
                }
                values.push((pair[0] as usize, pair[1]));
            }
            let r = Arc::new(Sample {
                kind: kind as usize,
                up,
                seq: n,
                utc,
                values,
            });
            if n == seq {
                trigger = Some(r.clone())
            } else if n < seq {
                pre += r.bytes()
            } else {
                post += r.bytes()
            }
            rows.push(r);
        }
        let trigger = trigger?;
        if pre > PRE_BYTES || post > POST_BYTES || trigger.signals() & signals == 0 {
            return None;
        }
        cases.push_back(Case {
            run,
            trigger,
            signals,
            repeats,
            complete: complete != 0,
            before_cut: before != 0,
            after_cut: after != 0,
            rows,
            post_bytes: post,
            restored: true,
        });
    }
    Some(cases)
}

fn read(dir: &Path, role: Component) -> io::Result<VecDeque<Case>> {
    if !fs::symlink_metadata(dir)?.is_dir() {
        return Err(invalid());
    }
    let path = dir.join("incidents.v1");
    let meta = fs::symlink_metadata(&path)?;
    if !meta.is_file() || meta.len() > MAX_SIZE {
        return Err(invalid());
    }
    let mut input = String::new();
    File::open(path)?
        .take(MAX_SIZE + 1)
        .read_to_string(&mut input)?;
    if input.len() as u64 > MAX_SIZE {
        return Err(invalid());
    }
    decode(&input, role).ok_or_else(invalid)
}

pub(in crate::diagnostics) fn restore(
    dir: &Path,
    role: Component,
    state: &Mutex<History>,
    loss: &Loss,
) {
    match read(dir, role) {
        Ok(cases) => {
            let mut h = state.lock().unwrap_or_else(|e| e.into_inner());
            h.incident.cases.extend(cases);
            h.incident.cases.truncate(KEEP);
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(_) => {
            loss.incidents.fetch_add(1, Relaxed);
        }
    }
}

fn replace(dir: &Path, content: &str) -> io::Result<()> {
    if !fs::symlink_metadata(dir)?.is_dir() || content.len() as u64 > MAX_SIZE {
        return Err(invalid());
    }
    let tmp = dir.join("incidents.pending");
    // A previous process might have exited between write and rename.
    match fs::symlink_metadata(&tmp) {
        Ok(m) if m.is_file() => fs::remove_file(&tmp)?,
        Ok(_) => return Err(invalid()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e),
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(&tmp)?.write_all(content.as_bytes())?;
    fs::rename(tmp, dir.join("incidents.v1"))
}

pub(in crate::diagnostics) fn save(
    dir: &Path,
    role: Component,
    state: &Mutex<History>,
    loss: &Loss,
) {
    let cases = {
        let mut h = state.lock().unwrap_or_else(|e| e.into_inner());
        if h.incident
            .retry
            .is_some_and(|at| at.elapsed() < Duration::from_secs(30))
            || !std::mem::take(&mut h.incident.dirty)
        {
            return;
        }
        h.incident.cases.clone()
    };
    if replace(dir, &encode(&cases, role)).is_err() {
        loss.incidents.fetch_add(1, Relaxed);
        let mut h = state.lock().unwrap_or_else(|e| e.into_inner());
        h.incident.retry = Some(Instant::now());
        h.incident.dirty = true;
    }
}
