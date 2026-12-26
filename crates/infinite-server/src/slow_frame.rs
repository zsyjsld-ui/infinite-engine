//! Bounded wall-clock diagnostics. No player identifiers, arbitrary labels,
//! allocation, procfs reads or synchronous logging on the simulation path.
use std::{
    cell::Cell,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender},
        OnceLock,
    },
    time::{Duration, Instant},
};

static CLOCK: OnceLock<Instant> = OnceLock::new();
static UNTIL: AtomicU64 = AtomicU64::new(0);
fn now_ms() -> u64 {
    CLOCK.get_or_init(Instant::now).elapsed().as_millis() as u64
}

pub(crate) fn protect() {
    UNTIL.fetch_max(now_ms() + 3000, Ordering::Relaxed);
}

impl crate::UnifiedEdgeConfig {
    /// Short process-wide hint for optional background work only. Never
    /// defer receipts, session expiry, durable writes or simulation with it.
    pub fn foreground_pressure() -> bool {
        now_ms() < UNTIL.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Copy, Default, Debug)]
struct Peak {
    shard: u64,
    map: Option<u32>,
    players: usize,
    entities: usize,
    rate_entries: usize,
    input: u64,
    hook: u64,
    simulation: u64,
    publish: u64,
}
impl Peak {
    fn total(self) -> u64 {
        self.input + self.hook + self.simulation + self.publish
    }
}
thread_local! { static BUSIEST:Cell<Peak>=Cell::new(Peak::default()); }
pub(crate) fn reset() {
    BUSIEST.set(Peak::default());
}
pub(crate) fn record(
    shard: u64,
    label: &str,
    players: usize,
    entities: usize,
    rates: impl FnOnce() -> usize,
    [start, hook, sim, publish, end]: [Instant; 5],
) {
    let elapsed = (end - start).as_micros() as u64;
    if elapsed < 1000 || elapsed <= BUSIEST.get().total() {
        return;
    }
    let map = label
        .strip_prefix("app-map-")
        .and_then(|s| s.split_once("-ch-"))
        .and_then(|(n, _)| n.parse().ok());
    BUSIEST.set(Peak {
        shard,
        map,
        players,
        entities,
        rate_entries: rates(),
        input: (hook - start).as_micros() as u64,
        hook: (sim - hook).as_micros() as u64,
        simulation: (publish - sim).as_micros() as u64,
        publish: (end - publish).as_micros() as u64,
    });
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Frame {
    lane: usize,
    sequence: u64,
    late: u64,
    wall: u64,
    lock: u64,
    prepare: u64,
    pool: u64,
    finish: u64,
    early: u64,
    success: bool,
    peak: Peak,
}
impl Frame {
    pub(crate) fn measure(
        lane: usize,
        sequence: u64,
        late_ms: u64,
        early_ns: u64,
        success: bool,
        [begin, locked, world, done, end]: [Instant; 5],
    ) -> Self {
        Self {
            lane,
            sequence,
            late: late_ms.saturating_mul(1000),
            early: early_ns / 1000,
            success,
            wall: (end - begin).as_micros() as u64,
            lock: (locked - begin).as_micros() as u64,
            prepare: (world - locked).as_micros() as u64,
            pool: (done - world).as_micros() as u64,
            finish: (end - done).as_micros() as u64,
            peak: BUSIEST.get(),
        }
    }
    fn severity(self) -> u64 {
        self.wall.max(self.late).max(self.early)
    }
    fn pressure(self, period_ms: u64) -> bool {
        self.wall + self.early >= period_ms * 750 || self.late >= period_ms * 500
    }
    pub(crate) fn observe(self, period_ms: u64, tx: &Option<SyncSender<Frame>>) {
        if self.pressure(period_ms) {
            protect();
        }
        if self.severity() >= 100_000 {
            if let Some(tx) = tx {
                let _ = tx.try_send(self);
            }
        }
    }
    fn log(self, count: u64, pressure: &str) {
        let s = self.peak;
        eprintln!(concat!("[slow-frame] samples={} lane={} seq={} ok={} wall_us={} wake_late_us={} ",
            "turn_lock_us={} prepare_and_pool_lock_us={} pool_us={} finish_us={} early_us={} ",
            "shard={} map={:?} players={} entities={} rate_entries={} input_us={} before_step_us={} ",
            "simulate_us={} publish_us={} other_pool_us={} {}"),
            count,self.lane,self.sequence,self.success,self.wall,self.late,self.lock,self.prepare,self.pool,
            self.finish,self.early,s.shard,s.map,s.players,s.entities,s.rate_entries,s.input,s.hook,
            s.simulation,s.publish,self.pool.saturating_sub(s.total()),pressure);
    }
}

#[derive(Clone, Copy, Default)]
struct Limits {
    high: Option<u64>,
    throttle: Option<u64>,
}
#[cfg(target_os = "linux")]
fn counter(path: &std::path::Path, key: &str) -> Option<u64> {
    std::fs::read_to_string(path)
        .ok()?
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(' ')?;
            (k == key).then(|| v.parse().ok()).flatten()
        })
}
impl Limits {
    fn read() -> Self {
        #[cfg(target_os = "linux")]
        if let Ok(group) = std::fs::read_to_string("/proc/self/cgroup") {
            if let Some(rel) = group.lines().find_map(|l| l.strip_prefix("0::/")) {
                if std::path::Path::new(rel)
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
                {
                    let dir = std::path::Path::new("/sys/fs/cgroup").join(rel);
                    return Self {
                        high: counter(&dir.join("memory.events"), "high"),
                        throttle: counter(&dir.join("cpu.stat"), "throttled_usec"),
                    };
                }
            }
        }
        Self::default()
    }
    fn context(self, prev: Self, span: Duration) -> String {
        let delta = |a: Option<u64>, b: Option<u64>| a.zip(b).and_then(|(x, y)| x.checked_sub(y));
        let host = crate::machine::system::snapshot();
        format!("sample_ms={} high_delta={:?} throttled_us_delta={:?} host_busy_pct={:?} host_steal_pct={:?}",
            span.as_millis(),delta(self.high,prev.high),delta(self.throttle,prev.throttle),
            host.and_then(|s|s.latest.busy),host.and_then(|s|s.latest.steal))
    }
}

// One bounded queue per host. Log the first event immediately, then the
// worst event per five seconds, even if the burst ends abruptly.
pub(crate) fn reporter() -> Option<SyncSender<Frame>> {
    let (tx, rx) = mpsc::sync_channel::<Frame>(16);
    std::thread::Builder::new()
        .name("frame-diagnostic".into())
        .spawn(move || {
            let mut prev = Limits::read();
            let mut sampled = Instant::now();
            let mut next = sampled;
            let mut worst = None::<Frame>;
            let mut count = 0;
            loop {
                let delay = next.saturating_duration_since(Instant::now());
                let event = rx.recv_timeout(if worst.is_some() {
                    delay
                } else {
                    Duration::from_secs(5)
                });
                if let Ok(f) = event {
                    count += 1;
                    if worst.is_none_or(|w| f.severity() > w.severity()) {
                        worst = Some(f);
                    }
                }
                let stopped = matches!(event, Err(mpsc::RecvTimeoutError::Disconnected));
                if stopped || Instant::now() >= next {
                    if let Some(f) = worst.take() {
                        let current = Limits::read();
                        f.log(count, &current.context(prev, sampled.elapsed()));
                        count = 0;
                        sampled = Instant::now();
                        prev = current;
                        next = sampled + Duration::from_secs(5);
                    } else if sampled.elapsed() >= Duration::from_secs(5) {
                        sampled = Instant::now();
                        prev = Limits::read();
                    }
                }
                if stopped {
                    break;
                }
            }
        })
        .ok()?;
    Some(tx)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn waits_are_distinct_from_world_cost_and_full_queue_is_lossy() {
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        reset();
        record(
            7,
            "app-map-42-ch-1",
            8,
            100,
            || 2,
            [ms(435), ms(436), ms(438), ms(442), ms(444)],
        );
        let f = Frame::measure(
            0,
            1,
            1,
            0,
            true,
            [start, ms(430), ms(435), ms(446), ms(447)],
        );
        assert_eq!(
            (f.wall, f.lock, f.pool, f.peak.total()),
            (447000, 430000, 11000, 9000)
        );
        assert_eq!((f.peak.map, f.peak.simulation), (Some(42), 4000));
        assert!(f.pressure(50));
        let (tx, rx) = mpsc::sync_channel(1);
        let tx = Some(tx);
        f.observe(50, &tx);
        f.observe(50, &tx);
        assert_eq!(rx.try_iter().count(), 1);
        reset();
        let fast = Frame::measure(0, 2, 0, 0, true, [start; 5]);
        assert!(!fast.pressure(50));
        assert_eq!(fast.peak.total(), 0);
        let late = Frame {
            late: 105000,
            ..fast
        };
        assert!(late.pressure(50));
        assert_eq!(late.severity(), 105000);
    }
}
