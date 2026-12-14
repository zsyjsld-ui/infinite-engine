//! Optional coordination between trusted engine processes on one host.
//! Only this worker touches the bounded, disposable local telemetry file.
use super::*;
#[cfg(unix)]
use fs2::FileExt;
use std::{fs::OpenOptions, io::{self, Read, Seek, SeekFrom, Write}, path::Path,
    time::{SystemTime, UNIX_EPOCH}};

const ROW: usize = 48;
const SLOTS: usize = 32;
const LEN: usize = ROW * SLOTS;
const PERIOD: Duration = Duration::from_millis(250);

#[derive(Default)]
pub(super) struct View {
    others: Load,
    count: u32,
    updated: Option<Instant>,
}

impl View {
    pub(super) fn status(&self, local: &mut Load) -> Status {
        local.merge(self.others);
        let mut s = local.status(self.count + 1);
        if !self.updated.is_some_and(|at| at.elapsed() < TTL) {
            s.bulk_kbps = 0;
            s.waiting_for_peers = true;
        }
        s
    }
}

struct Table {
    path: std::path::PathBuf,
    id: u64,
}

impl Table {
    fn open(root: &Path) -> io::Result<Self> {
        let path = root.join("infinite-machine-v1.bin");
        if let Ok(meta) = path.symlink_metadata() {
            if !meta.is_file() { return Err(io::Error::other("expected a regular budget file")); }
        }
        let id = getrandom::u64().map_err(|_| io::Error::other("random source"))?.max(1);
        Ok(Self { path, id })
    }

    fn exchange(&mut self, load: Load, now: u64) -> io::Result<View> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(0);
        }
        let mut file = options.open(&self.path).map_err(|e| {
            if cfg!(windows) && e.raw_os_error() == Some(32) {
                io::Error::from(io::ErrorKind::WouldBlock)
            } else { e }
        })?;
        #[cfg(unix)]
        file.try_lock_exclusive()?;
        #[cfg(not(any(unix, windows)))]
        return Err(io::Error::other("unsupported machine lock"));
        // The OS releases the exclusive lock on close, including error paths.
        let mut table = [0u8; LEN];
        let len = file.metadata()?.len();
        file.rewind()?;
        if len == 0 { file.write_all(&table)?; }
        else if len == LEN as u64 { file.read_exact(&mut table)?; }
        else { return Err(io::Error::other("invalid machine table size")); }
        let mut view = View::default();
        let mut slot = None;
        for (i, row) in table.chunks_exact(ROW).enumerate() {
            let word = |at: usize| u64::from_le_bytes(row[at..at+8].try_into().unwrap());
            let field = |at: usize| u32::from_le_bytes(row[at..at+4].try_into().unwrap());
            if row == [0; ROW] { slot.get_or_insert(i); continue; }
            if &row[40..] != b"IMETER01" { return Err(io::Error::other("invalid machine slot")); }
            if word(0) == self.id { slot = Some(i); continue; }
            if word(8).abs_diff(now) >= TTL.as_millis() as u64 { slot.get_or_insert(i); continue; }
            view.count += 1;
            view.others.merge(Load { ceiling: field(16), cpu_limit: field(20), cpu: field(24),
                foreground: field(28), hosts: field(32), flags: field(36) });
        }
        let index = slot.ok_or_else(|| io::Error::other("machine table full"))?;
        let mut data = Vec::with_capacity(ROW);
        data.extend(self.id.to_le_bytes());
        data.extend(now.to_le_bytes());
        for value in [load.ceiling, load.cpu_limit, load.cpu, load.foreground, load.hosts, load.flags] {
            data.extend(value.to_le_bytes());
        }
        data.extend(b"IMETER01");
        file.seek(SeekFrom::Start((index * ROW) as u64))?;
        file.write_all(&data)?;
        view.updated = Some(Instant::now());
        Ok(view)
    }
}

/// Keep alive for the lifetime of the participating hosts.
#[must_use]
pub struct Coordination {
    stop: Arc<std::sync::atomic::AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
    machine: Arc<Machine>,
}

impl Drop for Coordination {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
        *self.machine.peers.lock().unwrap() = None;
    }
}

/// Call once at startup in each participating game process. Use the same
/// private, local directory on this machine. Never share it across hosts.
/// Each live process reserves an equal part of the remaining bulk allowance.
pub fn coordinate(root: &Path) -> io::Result<Coordination> {
    let machine = process();
    let mut peers = machine.peers.lock().unwrap();
    if peers.is_some() { return Err(io::Error::other("machine budget already configured")); }
    let mut table = Table::open(root)?;
    let now = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    let mut view = None;
    for _ in 0..10 {
        match table.exchange(Load::default(), now()) {
            Ok(v) => { view = Some(v); break; }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(e),
        }
    }
    let initial = view.ok_or_else(|| io::Error::other("machine table busy"))?;
    let owner = Arc::downgrade(&machine);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let signal = stop.clone();
    let worker = std::thread::Builder::new().name("machine-budget".into()).spawn(move || {
        while let Some(machine) = owner.upgrade() {
            if signal.load(Ordering::Acquire) { break; }
            let load = machine.load();
            if let Ok(view) = table.exchange(load, now()) {
                *machine.peers.lock().unwrap() = Some(view);
            }
            drop(machine);
            std::thread::park_timeout(PERIOD);
        }
    })?;
    *peers = Some(initial);
    drop(peers);
    Ok(Coordination { machine, stop, worker: Some(worker) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processes_subtract_combined_demand_once_then_split_and_expire() {
        let root = std::env::temp_dir().join(format!("bulk-{:x}",getrandom::u64().unwrap()));
        std::fs::create_dir(&root).unwrap();
        let mut a = Table::open(&root).unwrap();
        let mut b = Table::open(&root).unwrap();
        let x = Load { hosts: 1, foreground: 800, ceiling: 4400, ..Load::default() };
        let y = Load { hosts: 1, foreground: 400, ceiling: 2640, ..Load::default() };
        a.exchange(x,100).unwrap();
        let s = b.exchange(y,200).unwrap().status(&mut y.clone());
        assert_eq!((s.processes,s.foreground_kbps,s.bulk_kbps),(2,1200,360));
        assert_eq!(a.exchange(x,300).unwrap().status(&mut x.clone()),s);
        let alone = a.exchange(x,2200).unwrap().status(&mut x.clone());
        assert_eq!((alone.processes,alone.bulk_kbps),(1,1800));
        assert_eq!(View::default().status(&mut x.clone()).bulk_kbps,0);
        assert_eq!(a.path.metadata().unwrap().len(), LEN as u64);
        drop((a,b));
        std::fs::remove_file(root.join("infinite-machine-v1.bin")).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
}
