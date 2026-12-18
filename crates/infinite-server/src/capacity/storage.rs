//! Host-local archive pressure. A sampler reads only small gauges, never a
//! shard, its player list, a journal, or the filesystem.
pub(crate) mod memory;
pub use memory::ArchiveMemory;
use crate::multi_room_daemon::admission::Window;
use std::{
    sync::{Arc, Mutex, Weak},
    time::Instant,
};

pub(crate) const READS_PER_MAP: usize = 2;
pub(crate) const CHECKPOINT_INTERVAL_MS: u64 = 15_000;
const CHECKPOINT_OVERDUE_MS: u64 = CHECKPOINT_INTERVAL_MS * 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StoragePhase {
    #[default]
    Healthy,
    Limited,
    Paused,
    Recovering,
}

/// Latest node observation. Only writes completed in this window contribute
/// timing peaks. The oldest pending timestamp also covers a stuck writer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StorageHealth {
    pub phase: StoragePhase,
    pub memory: ArchiveMemory,
    pub archives: usize,
    pub slow_archives: usize,
    pub failed_archives: usize,
    pub pending: usize,
    pub oldest_pending_ms: u64,
    pub awaiting_checkpoint: usize,
    pub oldest_checkpoint_ms: u64,
    pub peak_queue_ms: u64,
    pub peak_write_ms: u64,
    /// Includes ongoing OS reads, excludes time waiting for a read permit.
    pub peak_read_ms: u64,
    /// Extra host-wide budget for new arrivals on archived maps. None leaves
    /// the existing connection and network controls in charge.
    pub new_accounts_per_50ms: Option<usize>,
    pub denied: u64,
}

impl StorageHealth {
    /// A live or grace player has gone two normal intervals without coverage.
    pub fn checkpoint_overdue(&self) -> bool { self.oldest_checkpoint_ms >= CHECKPOINT_OVERDUE_MS }

    pub fn protecting(&self) -> bool { self.phase != StoragePhase::Healthy }

    /// Preserve the CPU measurement. Use the existing reservation field as
    /// a placement hint even on directors predating storage telemetry.
    pub(crate) fn reservation(&self, safe_cpu: u32, total_cpu: u32) -> u32 {
        match self.phase {
            StoragePhase::Healthy => 0,
            StoragePhase::Limited | StoragePhase::Paused => total_cpu,
            StoragePhase::Recovering => match self.new_accounts_per_50ms {
                Some(2) => safe_cpu - safe_cpu / 4,
                Some(4) => safe_cpu.div_ceil(2),
                _ => safe_cpu.div_ceil(4),
            },
        }
    }
}

impl std::fmt::Display for StorageHealth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let action = match self.phase {
            StoragePhase::Healthy if self.checkpoint_overdue() => "在线存档超过预期等待时间",
            StoragePhase::Healthy => "归档正常",
            StoragePhase::Limited => "归档持续变慢，限制新账号接入",
            StoragePhase::Paused if self.memory.blocked => "归档内存保护中",
            StoragePhase::Paused if self.slow_archives == 0 => "归档恢复观察中，暂缓新账号接入",
            StoragePhase::Paused => "归档持续受阻，暂停新账号接入",
            StoragePhase::Recovering => "归档压力回落，逐步恢复接入",
        };
        write!(f, "{action}，慢分片 {}/{}，写入失败 {}，待写 {}，最早等待 {} ms，排队峰值 {} ms，写入峰值 {} ms，读取峰值 {} ms",
            self.slow_archives, self.archives, self.failed_archives, self.pending,
            self.oldest_pending_ms, self.peak_queue_ms, self.peak_write_ms, self.peak_read_ms)?;
        if self.oldest_checkpoint_ms > 0 || self.awaiting_checkpoint > 0 {
            write!(f, "，{} 人等待首次存档，在线存档最长间隔 {} ms",
                self.awaiting_checkpoint, self.oldest_checkpoint_ms)?;
        }
        if self.memory.blocked {
            write!(f, "，归档内存预算不足，已计入 {} / {} KiB，预留 {} 人，待写约 {} KiB，暂缓需要额外空间的接入",
                self.memory.charged_bytes().div_ceil(1024), self.memory.budget_bytes / 1024,
                self.memory.reserved_accounts, self.memory.pending_bytes.div_ceil(1024))?;
        }
        if let Some(limit) = self.new_accounts_per_50ms {
            write!(f, "，归档地图每 50 ms 最多新增 {limit} 人")?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Reading {
    pending: usize,
    oldest: Option<Instant>,
    awaiting_checkpoint: usize,
    oldest_checkpoint: Option<Instant>,
    failed: bool,
    wait_ms: u64,
    write_ms: u64,
    read_ms: u64,
    reads: [Option<Instant>; READS_PER_MAP],
}

pub(crate) struct ReadTimer<'a> {
    gauge: &'a Gauge,
    slot: usize,
}

impl Drop for ReadTimer<'_> {
    fn drop(&mut self) {
        let mut r = self.gauge.0.lock().expect("archive gauge");
        if let Some(start) = r.reads[self.slot].take() {
            r.read_ms = r.read_ms.max(start.elapsed().as_millis() as u64);
        }
    }
}

#[derive(Default)]
pub(crate) struct Gauge(Mutex<Reading>);

impl Gauge {
    // Called inside the blocking job. A cancelled handshake cannot make a
    // still-running OS read disappear from the next pressure sample.
    pub fn reading(&self) -> Option<ReadTimer<'_>> {
        let mut r = self.0.lock().expect("archive gauge");
        let slot = r.reads.iter().position(Option::is_none)?;
        r.reads[slot] = Some(Instant::now());
        Some(ReadTimer { gauge: self, slot })
    }

    pub fn update(&self, pending: usize, oldest: Option<Instant>, failed: bool) {
        let mut r = self.0.lock().expect("archive gauge");
        r.pending = pending;
        r.oldest = oldest;
        r.failed = failed;
    }

    pub fn coverage(&self, awaiting: usize, oldest: Option<Instant>) {
        let mut r = self.0.lock().expect("archive gauge");
        r.awaiting_checkpoint = awaiting;
        r.oldest_checkpoint = oldest;
    }

    pub fn completed(&self, wait_ms: u64, write_ms: u64) {
        let mut r = self.0.lock().expect("archive gauge");
        r.wait_ms = r.wait_ms.max(wait_ms);
        r.write_ms = r.write_ms.max(write_ms);
    }

    fn collect(&self, now: Instant, sample: &mut StorageHealth) {
        let mut r = self.0.lock().expect("archive gauge");
        let age = r.oldest.map_or(0, |t| now.saturating_duration_since(t).as_millis() as u64);
        let queue = std::mem::take(&mut r.wait_ms);
        let write = std::mem::take(&mut r.write_ms);
        let completed = std::mem::take(&mut r.read_ms);
        let read = r.reads.iter().flatten().fold(completed, |peak, &start| {
            peak.max(now.saturating_duration_since(start).as_millis() as u64)
        });
        sample.peak_read_ms = sample.peak_read_ms.max(read);
        sample.archives += 1;
        sample.pending = sample.pending.saturating_add(r.pending);
        sample.oldest_pending_ms = sample.oldest_pending_ms.max(age);
        sample.awaiting_checkpoint = sample.awaiting_checkpoint.saturating_add(r.awaiting_checkpoint);
        let since = r.oldest_checkpoint.map_or(0, |t| now.saturating_duration_since(t).as_millis() as u64);
        sample.oldest_checkpoint_ms = sample.oldest_checkpoint_ms.max(since);
        sample.peak_queue_ms = sample.peak_queue_ms.max(queue);
        sample.peak_write_ms = sample.peak_write_ms.max(write);
        sample.failed_archives += usize::from(r.failed);
        if r.failed || age >= 1000 || queue >= 1000 || write >= 500 || read >= 500 || since >= CHECKPOINT_OVERDUE_MS {
            sample.slow_archives += 1;
        }
    }
}

#[derive(Default)]
struct Controller {
    latest: StorageHealth,
    log_peaks: StorageHealth,
    bad: u8,
    clear: u8,
    admissions: Window,
}

impl Controller {
    fn apply(&mut self, mut s: StorageHealth) -> StorageHealth {
        use StoragePhase::*;
        // One isolated stall on a multi-map host is not evidence of a slow
        // shared volume. Guard memory separately during a large backlog.
        let widespread = s.slow_archives >= 2 || (s.archives == 1 && s.slow_archives == 1);
        let pressure = widespread || (s.pending >= 256 && s.oldest_pending_ms >= 2000);
        let old = self.latest;
        s.denied = old.denied;
        let (phase, limit) = if s.archives == 0 {
            self.bad = 0;
            self.clear = 0;
            (Healthy, None)
        } else if s.memory.blocked {
            // Do not wait for slow I/O evidence when the host has no room.
            self.clear = 0;
            self.bad = 4;
            (Paused, Some(0))
        } else if pressure {
            self.clear = 0;
            self.bad = self.bad.saturating_add(1);
            if self.bad >= 4 || old.phase == Paused || (old.phase == Recovering && self.bad >= 2) {
                (Paused, Some(0))
            } else if self.bad >= 2 || old.phase == Limited {
                (Limited, Some(4))
            } else {
                (old.phase, old.new_accounts_per_50ms)
            }
        } else {
            self.bad = 0;
            self.clear = self.clear.saturating_add(1);
            match old.phase {
                Paused if self.clear >= 3 => { self.clear = 0; (Recovering, Some(2)) }
                Limited if self.clear >= 3 => { self.clear = 0; (Recovering, Some(8)) }
                Recovering if self.clear >= 2 => {
                    self.clear = 0;
                    match old.new_accounts_per_50ms {
                        Some(2) => (Recovering, Some(4)),
                        Some(4) => (Recovering, Some(8)),
                        _ => (Healthy, None),
                    }
                }
                _ => (old.phase, old.new_accounts_per_50ms),
            }
        };
        s.phase = phase;
        s.new_accounts_per_50ms = limit;
        self.latest = s;
        s
    }
}

#[derive(Default)]
pub(crate) struct Storage {
    pub memory: Arc<memory::Budget>,
    gauges: Mutex<Vec<Weak<Gauge>>>,
    state: Mutex<Controller>,
}

impl Storage {
    pub fn register(&self) -> Arc<Gauge> {
        let g = Arc::new(Gauge::default());
        self.gauges.lock().expect("storage gauges").push(Arc::downgrade(&g));
        g
    }

    pub(super) fn sampled(&self) -> StorageHealth {
        self.state.lock().expect("storage health").latest
    }

    // Single local recorder. This window is independent of the admission
    // controller and also includes measurements from a stale scheduling turn.
    pub(crate) fn take_log_peaks(&self) -> StorageHealth {
        std::mem::take(&mut self.state.lock().expect("storage health").log_peaks)
    }

    pub fn health(&self) -> StorageHealth {
        let mut h = self.sampled();
        h.memory = self.memory.snapshot();
        // A zero-budget host cannot mount archives. It must not advertise
        // storage pressure on otherwise healthy, unarchived rooms.
        if h.memory.budget_bytes == 0 {
            h.memory = ArchiveMemory::default();
        } else if h.memory.blocked {
            h.phase = StoragePhase::Paused;
            h.new_accounts_per_50ms = Some(0);
        }
        h
    }

    /// One update per host sampling window, independent of the number of
    /// scheduling groups, connections and heartbeat consumers.
    pub fn sample(&self, now: Instant, stale: bool) -> StorageHealth {
        let mut s = StorageHealth::default();
        self.gauges.lock().expect("storage gauges").retain(|weak| {
            let Some(gauge) = weak.upgrade() else { return false };
            gauge.collect(now, &mut s);
            true
        });
        if s.archives > 0 { s.memory = self.memory.snapshot(); }
        let mut c = self.state.lock().expect("storage health");
        let peaks = &mut c.log_peaks;
        peaks.peak_queue_ms = peaks.peak_queue_ms.max(s.peak_queue_ms);
        peaks.peak_write_ms = peaks.peak_write_ms.max(s.peak_write_ms);
        peaks.peak_read_ms = peaks.peak_read_ms.max(s.peak_read_ms);
        peaks.oldest_pending_ms = peaks.oldest_pending_ms.max(s.oldest_pending_ms);
        peaks.oldest_checkpoint_ms = peaks.oldest_checkpoint_ms.max(s.oldest_checkpoint_ms);
        peaks.failed_archives = peaks.failed_archives.max(s.failed_archives);
        peaks.pending = peaks.pending.max(s.pending);
        peaks.memory.blocked |= s.memory.budget_bytes != 0 && s.memory.blocked;
        if stale {
            // A missing window cannot count as either trouble or recovery.
            c.bad = 0;
            c.clear = 0;
            return c.latest;
        }
        c.apply(s)
    }

    // Callers hold the host admission turn through successful attachment.
    pub fn allow_new(&self, now: u64) -> bool {
        let mut c = self.state.lock().expect("storage health");
        if let Some(n) = c.latest.new_accounts_per_50ms {
            if n == 0 || c.admissions.wait_ms(now, n) != 0 {
                c.latest.denied = c.latest.denied.saturating_add(1);
                return false;
            }
        }
        true
    }

    pub fn accepted(&self, now: u64) {
        let mut c = self.state.lock().expect("storage health");
        if let Some(n @ 1..) = c.latest.new_accounts_per_50ms {
            c.admissions.record(now, n);
        }
    }
}

#[cfg(test)]
mod tests;
