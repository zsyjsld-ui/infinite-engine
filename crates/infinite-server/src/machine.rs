//! Cooperative limits for game hosts on one physical uplink. Foreground
//! traffic never waits for this clock. Public asset servers use their own.
use infinite_cluster::NodeCapacity;
use std::sync::{Arc, Mutex, Weak, atomic::{AtomicU64, Ordering}};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

mod local;
pub(crate) mod system;
pub use local::{coordinate, Coordination};

/// Budget available to bulk work in this process, after foreground traffic.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub processes: u32,
    pub hosts: u32,
    pub ceiling_kbps: u32,
    pub foreground_kbps: u32,
    pub bulk_kbps: u32,
    pub cpu_pressure: bool,
    pub memory_pressure: bool,
    pub disk_pressure: bool,
    pub congested: bool,
    pub waiting_for_peers: bool,
}

impl Status {
    fn foreground_limit(self, own: u32) -> u32 {
        let n = self.hosts.max(1);
        let cap = self.ceiling_kbps;
        if n == 1 { return cap; }
        if self.foreground_kbps == 0 || self.waiting_for_peers {
            return (cap / n).max(1);
        }
        // Reserve an eighth of a fair share for each host. Distribute
        // the remainder by demand so an idle shard yields its spare link.
        let base = cap / n / 8;
        let remaining = cap - base * n;
        let demand = own.min(self.foreground_kbps);
        let flexible = u64::from(remaining) * u64::from(demand) / u64::from(self.foreground_kbps);
        (base + flexible as u32).max(1)
    }
}

pub fn status() -> Status { process().status() }

#[derive(Clone, Copy, Default, Debug)]
struct Load {
    ceiling: u32,
    cpu_limit: u32,
    cpu: u32,
    foreground: u32,
    hosts: u32,
    flags: u32,
}

const CPU: u32 = 1;
const MEMORY: u32 = 2;
const DISK: u32 = 4;
const CONGESTED: u32 = 8;
const BUSY: u32 = 16;
const TTL: Duration = Duration::from_secs(2);

fn tighter(a: u32, b: u32) -> u32 {
    if a == 0 || b == 0 { a.max(b) } else { a.min(b) }
}

impl Load {
    fn merge(&mut self, other: Self) {
        self.ceiling = tighter(self.ceiling, other.ceiling);
        self.cpu_limit = tighter(self.cpu_limit, other.cpu_limit);
        self.cpu = self.cpu.saturating_add(other.cpu);
        self.foreground = self.foreground.saturating_add(other.foreground);
        self.hosts = self.hosts.saturating_add(other.hosts);
        self.flags |= other.flags;
    }

    fn status(self, processes: u32) -> Status {
        let ceiling = if self.ceiling == 0 {
            NodeCapacity::default().safe_egress_ceiling_kbps()
        } else { self.ceiling };
        let cpu = self.flags & CPU != 0 || (self.cpu_limit != 0 && self.cpu >= self.cpu_limit);
        let congested = self.flags & CONGESTED != 0 || self.foreground >= ceiling;
        let spare = ceiling.saturating_sub(self.foreground);
        let available = if congested { 0 }
            else if cpu || self.flags != 0 { spare / 8 }
            else if self.hosts != 0 { spare / 2 }
            else { spare };
        Status {
            processes, hosts: self.hosts, ceiling_kbps: ceiling,
            foreground_kbps: self.foreground, bulk_kbps: available / processes.max(1),
            cpu_pressure: cpu, memory_pressure: self.flags & MEMORY != 0,
            disk_pressure: self.flags & DISK != 0, congested, waiting_for_peers: false,
        }
    }
}

struct Sample {
    load: Load,
    at: Instant,
    bytes: u64,
    work_us: u64,
}

pub(crate) struct Meter {
    pub machine: Arc<Machine>,
    sample: Arc<Mutex<Sample>>,
    _system: Option<system::Lease>,
    pub files: AtomicU64,
}

impl Meter {
    /// Share a single physical budget across participating game hosts.
    /// Use measured foreground bytes only. A low target is never fed back
    /// into the machine ceiling. The director can still impose a lower cap.
    pub fn foreground_limit(&self) -> u32 {
        let s = self.machine.status();
        let own = self.sample.lock().unwrap().load.foreground;
        s.foreground_limit(own)
    }

    pub fn new(cap: NodeCapacity) -> Self {
        process().register(cap.safe_egress_ceiling_kbps(), cap.safe_cpu_ceiling_mcpu(), true)
    }

    pub fn configure(&self, kbps: u32) {
        self.sample.lock().unwrap().load.ceiling = kbps;
    }

    // Sample from the node clock, once across all simulation lanes. HTTP
    // bulk bytes already paid for by the clock are not foreground demand.
    pub fn observe(&self, bytes: u64, work_us: u64, health: crate::EgressHealth,
        pressured: bool, storage: impl FnOnce() -> crate::StorageHealth)
    {
        let mut sample = self.sample.lock().unwrap();
        sample.work_us = sample.work_us.saturating_add(work_us);
        let elapsed = sample.at.elapsed().as_micros() as u64;
        if elapsed < 250_000 { return; }
        let disk = storage();
        let foreground = bytes.saturating_sub(self.files.load(Ordering::Relaxed));
        let kbps = foreground.saturating_sub(sample.bytes).saturating_mul(8_000).div_ceil(elapsed);
        // Preserve short pressure peaks through the next observation.
        sample.load.foreground = (kbps.min(u32::MAX as u64) as u32).max(sample.load.foreground / 2);
        sample.load.cpu = (sample.work_us.saturating_mul(1000) / elapsed).min(u32::MAX as u64) as u32;
        let mut flags = 0;
        if pressured { flags |= CPU; }
        if disk.memory.blocked { flags |= MEMORY; }
        if disk.protecting() || disk.failed_archives > 0 || disk.checkpoint_overdue() || disk.peak_read_ms >= 100 {
            flags |= DISK;
        }
        if health.saturated { flags |= CONGESTED; }
        if health.coordinate_stride >= crate::egress::BURST_STRIDE { flags |= BUSY; }
        sample.load.flags = flags;
        sample.bytes = foreground;
        sample.at = Instant::now();
        sample.work_us = 0;
    }
}

pub(crate) struct Machine {
    sources: Mutex<Vec<Weak<Mutex<Sample>>>>,
    pub clock: Clock,
    pub files: Arc<Semaphore>,
    repairs: Arc<Semaphore>,
    peers: Mutex<Option<local::View>>,
}

impl Default for Machine {
    fn default() -> Self {
        Self {
            sources: Mutex::default(), clock: Clock::default(),
            files: Arc::new(Semaphore::new(8)), repairs: Arc::new(Semaphore::new(1)),
            peers: Mutex::default(),
        }
    }
}

#[cfg(not(test))]
pub(crate) fn process() -> Arc<Machine> {
    static MACHINE: std::sync::OnceLock<Arc<Machine>> = std::sync::OnceLock::new();
    MACHINE.get_or_init(Arc::default).clone()
}

// Unrelated unit tests run concurrent synthetic machines on separate threads.
// Integration tests and applications use the real process-wide registry.
#[cfg(test)]
pub(crate) fn process() -> Arc<Machine> {
    thread_local! { static MACHINE: Arc<Machine> = Arc::default(); }
    MACHINE.with(Arc::clone)
}

impl Machine {
    // Call with a per-write timeout. Re-sample foreground demand even if
    // an in-flight background response has already started.
    pub async fn grant_bulk(&self, limit: usize) -> usize {
        loop {
            let (n, _) = self.clock.grant(limit, 0, || self.status().bulk_kbps).await;
            if n != 0 { return n; }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub fn register(self: &Arc<Self>, ceiling: u32, cpu_limit: u32, host: bool) -> Meter {
        let load = Load { ceiling, cpu_limit, hosts: u32::from(host), ..Load::default() };
        let sample = Arc::new(Mutex::new(Sample { load, at: Instant::now(), bytes: 0, work_us: 0 }));
        let mut sources = self.sources.lock().unwrap();
        sources.retain(|s| s.strong_count() > 0);
        sources.push(Arc::downgrade(&sample));
        drop(sources);
        let _system = if host { system::lease() } else { None };
        Meter { machine: self.clone(), sample, files: AtomicU64::new(0), _system }
    }

    fn load(&self) -> Load {
        let mut total = Load::default();
        let mut sources = self.sources.lock().unwrap();
        sources.retain(|weak| {
            let Some(source) = weak.upgrade() else { return false; };
            let sample = source.lock().unwrap();
            let mut load = sample.load;
            if load.hosts != 0 && sample.at.elapsed() > TTL {
                // A stalled host cannot prove it has any spare capacity.
                load.flags |= CONGESTED;
            }
            total.merge(load);
            true
        });
        total
    }

    pub fn status(&self) -> Status {
        let mut state = self.raw_status();
        if let Some(s) = system::snapshot() {
            state.bulk_kbps = s.protection.bulk(state.bulk_kbps);
        }
        state
    }

    fn raw_status(&self) -> Status {
        let mut load = self.load();
        let peers = self.peers.lock().unwrap();
        match peers.as_ref() {
            None => load.status(1),
            Some(view) => view.status(&mut load),
        }
    }

    // Delay expensive background cloning before taking a second image.
    // Ordinary log appends, elections and current save receipts bypass it.
    pub fn repair(&self) -> Option<OwnedSemaphorePermit> {
        let state = self.status();
        if state.bulk_kbps == 0 || state.memory_pressure || state.disk_pressure { return None; }
        self.repairs.clone().try_acquire_owned().ok()
    }
}

/// FIFO scheduling with at most one outstanding reservation. A cancelled
/// waiter cannot build up a queue of future or stale reservations.
pub(crate) struct Clock(tokio::sync::Mutex<Instant>);
impl Default for Clock {
    fn default() -> Self { Self(tokio::sync::Mutex::new(Instant::now())) }
}
impl Clock {
    pub async fn grant(&self, limit: usize, overhead: usize, rate: impl FnOnce() -> u32) -> (usize, u32) {
        let mut next = self.0.lock().await;
        let kbps = rate();
        if kbps == 0 { return (0, 0); }
        let bytes = limit.min((kbps as usize).saturating_mul(3).max(32));
        let micros = ((bytes as u64 + overhead as u64) * 8_000).div_ceil(u64::from(kbps));
        let now = Instant::now();
        if now.saturating_duration_since(*next) > Duration::from_millis(20) { *next = now; }
        *next += Duration::from_micros(micros);
        if *next > now { tokio::time::sleep_until((*next).into()).await; }
        (bytes, kbps)
    }
}

#[cfg(test)]
mod tests;
