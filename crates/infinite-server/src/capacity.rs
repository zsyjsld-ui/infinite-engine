//! Short-horizon estimates for a similar workload. Never admission guarantees.
//! One observation per primary turn, one fixed-size summary per second.
mod load;
mod planning;
pub(crate) use planning::Planning;
mod paths;
pub(crate) mod storage;
pub use storage::{ArchiveMemory, StorageHealth, StoragePhase};
pub use load::{CapacityDiagnostics, ShardPeaks, ShardSample};
#[cfg(test)]
mod tests;

use crate::{EgressHealth, TickHealth};
use infinite_cluster::{EgressShare, NodeCapacity, NodeId};
use paths::Paths;
#[cfg(feature = "webtransport")]
pub(crate) use paths::PathSampler;
use std::sync::{Mutex, atomic::{AtomicBool, AtomicU8, Ordering}};

const WINDOWS: usize = 5;
const MIN_PLAYERS: u32 = 8;
const STALE_MS: u64 = 2500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuicSummary {
    /// Session observations, not distinct users, over five windows.
    pub samples: u32,
    pub impaired: u32,
    pub loss_bps: u32,
    pub mean_rtt_ms: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapacityPressure {
    Cpu,
    Scheduling,
    Egress,
    SharedEgress,
    Network,
    Connections,
    Storage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapacityAssessment {
    pub observed_ms: u64,
    /// Active worker players, not every socket on the listener.
    pub players: u32,
    /// Estimated total at 80% of the binding budget, including current players.
    /// None means insufficient evidence. Never used to evict a player.
    pub recommended_players: Option<u32>,
    pub pressure: Option<CapacityPressure>,
    /// Maximum of coordinator duty and worker time against safe CPU capacity.
    pub compute_bps: u32,
    /// Reduced cadence can hide the cost of additional players.
    pub motion_thinned: bool,
    pub late_turns_bps: u32,
    pub payload_kbps: u32,
    pub target_kbps: u32,
    pub delayed_players_bps: u32,
    pub quic: Option<QuicSummary>,
}

impl CapacityAssessment {
    pub fn additional_players(&self) -> Option<u32> {
        self.recommended_players.map(|limit| limit.saturating_sub(self.players))
    }
}

impl std::fmt::Display for CapacityAssessment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match self.pressure {
            Some(CapacityPressure::Cpu) => "模拟耗时偏高，优先在空闲节点分线或增加计算资源",
            Some(CapacityPressure::Scheduling) => "模拟步进不稳定，暂缓新增玩家，检查慢分片与宿主机争用",
            Some(CapacityPressure::Egress) => "本机出口余量不足，请检查带宽额度或分流",
            Some(CapacityPressure::SharedEgress) => "共享出口余量不足，优先使用独立出口",
            Some(CapacityPressure::Network) => "多人网络质量下降，请检查丢包、时延和线路",
            Some(CapacityPressure::Storage) => "离线归档压力保护中，检查待写队列和磁盘响应",
            Some(CapacityPressure::Connections) => "接近连接数上限，请检查连接配置或分流",
            None if self.motion_thinned => "移动更新正在降频，暂缓新增玩家",
            None => "当前未发现持续压力",
        };
        write!(f, "{reason}，活跃 {} 人，", self.players)?;
        match self.recommended_players {
            Some(total) => write!(f, "按当前负载建议总计约 {total} 人")?,
            None => write!(f, "人数估算样本不足")?,
        }
        write!(f, "，计算占比 {}%，出口 {}/{} kbps", self.compute_bps / 100,
            self.payload_kbps, self.target_kbps)?;
        if self.delayed_players_bps > 0 {
            write!(f, "，确认延迟占比 {}%", self.delayed_players_bps / 100)?;
        }
        if let Some(q) = self.quic {
            write!(f, "，QUIC 估算丢包 {}‰，平均往返 {} ms", q.loss_bps / 10, q.mean_rtt_ms)?;
        }
        Ok(())
    }
}

/// The estimate and its evidence are published atomically.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapacityReport {
    pub estimate: CapacityAssessment,
    pub diagnostics: CapacityDiagnostics,
}

impl std::fmt::Display for CapacityReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.estimate)?;
        let d = self.diagnostics;
        if d.storage.protecting() { write!(f, "，{}", d.storage)?; }
        if d.stalled_windows > 0 || d.missed_deadlines > 0 {
            write!(f, "，近五窗停顿 {} 窗，错过 {} 步，补回 {} 步，主步最长间隔 {} ms",
                d.stalled_windows, d.missed_deadlines, d.recovered_steps, d.max_turn_gap_ms)?;
        }
        if d.recurring_stalls() {
            write!(f, "，单个停顿调度组活跃峰值约 {} 人", d.affected_players)?;
            if let Some(s) = d.shards.slowest {
                write!(f, "，已完成单步耗时峰值 {} μs（分片 {}，不含尚未返回的回调）", s.work_us, s.shard_id)?;
            }
        }
        if d.dense_combat() {
            if let Some(s) = d.shards.busiest_combat {
                write!(f, "，密集战斗，分片 {} 单步 {} 人、{} 次事件投递进入队列",
                    s.shard_id, s.players, s.combat_deliveries)?;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct Telemetry {
    pub storage: storage::Storage,
    paths: Mutex<Paths>,
    latest: Mutex<Option<(CapacityReport, Option<Planning>)>>,
    muted: AtomicBool,
    stalled: AtomicU8,
}

impl Telemetry {
    pub fn for_host(headroom_mib: u32) -> Self {
        let mut t = Self::default();
        t.storage.memory = std::sync::Arc::new(storage::memory::Budget::new(headroom_mib));
        t
    }

    pub fn set_stalled_groups(&self, mask: u8) {
        self.stalled.store(mask, Ordering::Relaxed);
    }

    pub fn stalled_groups(&self) -> Vec<usize> {
        let mask = self.stalled.load(Ordering::Relaxed);
        (0..u8::BITS as usize).filter(|&i| mask & (1 << i) != 0).collect()
    }

    #[cfg(feature = "webtransport")]
    pub fn record(&self, sampler: &mut PathSampler, now: u64, path: quinn_proto::PathStats) {
        let rtt = path.rtt.as_millis().min(u128::from(u32::MAX)) as u32;
        if let Some(sample) = sampler.sample(now, path.sent_packets, path.lost_packets, rtt) {
            self.paths.lock().expect("path counters").merge(sample);
        }
    }

    pub fn latest(&self, now: u64) -> Option<CapacityAssessment> {
        self.report(now).map(|r| r.estimate)
    }

    pub fn report(&self, now: u64) -> Option<CapacityReport> {
        self.snapshot(now).map(|(report, _)| report)
    }

    pub(crate) fn snapshot(&self, now: u64) -> Option<(CapacityReport, Option<Planning>)> {
        self.latest.lock().expect("capacity").filter(|(r, _)| now.saturating_sub(r.estimate.observed_ms) <= STALE_MS)
    }

    pub(crate) fn logging(&self) -> bool { !self.muted.load(Ordering::Relaxed) }

    pub fn set_logging(&self, enabled: bool) {
        self.muted.store(!enabled, Ordering::Relaxed);
    }

    fn sample_storage(&self, node: NodeId, stale: bool) -> StorageHealth {
        let previous = self.storage.sampled();
        let health = self.storage.sample(std::time::Instant::now(), stale);
        if (health.phase != previous.phase || health.memory.blocked != previous.memory.blocked
            || health.checkpoint_overdue() != previous.checkpoint_overdue())
            && !self.muted.load(Ordering::Relaxed) {
            tokio::task::spawn_blocking(move || {
                use std::io::Write;
                let _ = writeln!(std::io::stderr().lock(), "[infinite] 节点 {} {health}", node.0);
            });
        }
        health
    }

    fn publish(&self, node: NodeId, report: CapacityReport, plan: Option<Planning>) {
        let old = self.latest.lock().expect("capacity").replace((report, plan)).map(|v| v.0);
        // Storage transitions already log immediately, including warmup.
        let state = |r: CapacityReport| (
            r.estimate.pressure.filter(|p| *p != CapacityPressure::Storage),
            r.diagnostics.recurring_stalls(),
        );
        if old.map(state).unwrap_or_default() == state(report) || self.muted.load(Ordering::Relaxed) {
            return;
        }
        let stalled = self.stalled_groups();
        tokio::task::spawn_blocking(move || {
            use std::io::Write;
            let pending = if stalled.is_empty() { String::new() }
                else { format!("，采样时仍未推进的调度组 {stalled:?}") };
            let _ = writeln!(std::io::stderr().lock(), "[infinite] 节点 {} {report}{pending}", node.0);
        });
    }
}

fn ratio(used: u64, budget: u64) -> u32 {
    (used.saturating_mul(10_000) / budget.max(1)).min(u64::from(u32::MAX)) as u32
}

#[derive(Default, Clone, Copy)]
struct Window {
    diagnostics: CapacityDiagnostics,
    players: u32,
    compute: u32,
    primary: u32,
    worker: u32,
    late: u32,
    kbps: u32,
    target: u32,
    shared: u32,
    group_growth_kbps: Option<u32>,
    delayed: u32,
    paths: Paths,
    thinned: bool,
}

impl Window {
    fn egress(self) -> u32 {
        if self.target == 0 { 0 } else { ratio(self.kbps.into(), self.target.into()) }
    }

    fn group_growth(link: EgressShare) -> u32 {
        // Count only this member's fraction of the remaining group headroom.
        // Two hosts estimating at the same instant must not both spend it all.
        let safe = u64::from(link.group_safe_kbps);
        let spare = (safe * 8 / 10).saturating_sub(link.group_measured_kbps);
        (spare * u64::from(link.fair_kbps) / safe.max(1)) as u32
    }

    fn projected_players(self) -> u32 {
        let load = u64::from(self.compute.max(self.egress()).max(1));
        let n = u64::from(self.players);
        let mut total = (n * 8000 / load).min(n + n / 2);
        if let Some(extra) = self.group_growth_kbps {
            total = total.min(n + n * u64::from(extra) / u64::from(self.kbps.max(1)));
        }
        // A new participant in dense combat can both generate events and
        // receive those from everybody else. Limit positive egress growth
        // by the measured pairwise cost, without relaxing any existing cap.
        if total > n && self.diagnostics.dense_combat_windows > 0 && self.kbps > 0 {
            let mut budget = u64::from(self.target) * 8 / 10;
            if let Some(extra) = self.group_growth_kbps {
                budget = budget.min(u64::from(self.kbps) + u64::from(extra));
            }
            let pairs = u128::from(n) * u128::from(n) * u128::from(budget) / u128::from(self.kbps);
            total = total.min(pairs.isqrt() as u64);
        }
        total.min(u64::from(u32::MAX)) as u32
    }

    fn impaired(self) -> bool {
        self.players >= MIN_PLAYERS && (self.delayed >= 5000
            || (self.paths.count >= MIN_PLAYERS
                && self.paths.impaired >= self.paths.count.div_ceil(2)
                && self.paths.impaired >= self.players.div_ceil(2)))
    }
}

#[derive(Default)]
struct Totals {
    diagnostics: CapacityDiagnostics,
    turns: u64,
    late: u64,
    work_us: u64,
    worker_us: u64,
    players: u64,
    delayed: u64,
    thinned: u64,
}

pub(crate) struct Turn {
    pub shards: ShardPeaks,
    pub now: u64,
    pub tick: TickHealth,
    pub worker_us: u64,
    pub players: usize,
    pub delayed: usize,
    pub bytes: u64,
    pub egress: EgressHealth,
    pub share: Option<EgressShare>,
}

pub(crate) struct Monitor {
    previous: Option<(u64, usize, TickHealth)>,
    node: NodeId,
    period_ms: u64,
    cpu_mcpu: u32,
    connections: u32,
    since: u64,
    bytes: u64,
    totals: Totals,
    history: [Window; WINDOWS],
    count: usize,
    pressure: Option<CapacityPressure>,
}

impl Monitor {
    pub fn new(node: NodeId, period_ms: u64, cap: NodeCapacity, connections: usize) -> Self {
        Self {
            previous: None,
            node,
            period_ms: period_ms.max(10),
            cpu_mcpu: cap.safe_cpu_ceiling_mcpu(),
            connections: connections.clamp(8, u32::MAX as usize) as u32,
            since: 0,
            bytes: 0,
            totals: Totals::default(),
            history: [Window::default(); WINDOWS],
            count: 0,
            pressure: None,
        }
    }

    pub fn observe(&mut self, t: Turn, telemetry: &Telemetry) {
        self.observe_groups(t, telemetry, None);
    }

    /// A node with independent clocks provides its actual maximum group
    /// interval and affected population. Do not attribute one stall to all.
    pub fn observe_groups(&mut self, t: Turn, telemetry: &Telemetry, groups: Option<(u64, usize)>) {
        let a = &mut self.totals;
        let d = &mut a.diagnostics;
        d.shards.merge(t.shards);
        if let Some((last, players, tick)) = self.previous.replace((t.now, t.players, t.tick)) {
            let gap = t.now.saturating_sub(last);
            let missed = t.tick.missed_deadlines.saturating_sub(tick.missed_deadlines);
            let recovered = t.tick.recovered_steps.saturating_sub(tick.recovered_steps);
            d.missed_deadlines = d.missed_deadlines.saturating_add(missed);
            d.recovered_steps = d.recovered_steps.saturating_add(recovered);
            let stalled = missed > recovered || gap >= self.period_ms.saturating_mul(2);
            let (gap, active) = groups.unwrap_or((gap, if stalled { t.players.min(players) } else { 0 }));
            d.max_turn_gap_ms = d.max_turn_gap_ms.max(gap);
            // At most one mark per window, including prolonged group stalls.
            // Catch-up cannot undo a long wait experienced live.
            if active > 0 {
                d.stalled_windows = 1;
                d.affected_players = d.affected_players.max(active);
            }
        }
        a.turns += 1;
        a.late += u64::from(t.tick.last_lateness_ms >= self.period_ms / 2);
        a.work_us = a.work_us.saturating_add(t.tick.last_work_us);
        a.worker_us = a.worker_us.saturating_add(t.worker_us);
        a.players = a.players.saturating_add(t.players as u64);
        a.delayed = a.delayed.saturating_add(t.delayed.min(t.players) as u64);
        a.thinned += u64::from(t.egress.coordinate_stride > 1);
        let elapsed = t.now.saturating_sub(self.since);
        if elapsed < 1000 {
            return;
        }
        self.since = t.now;
        let bytes = t.bytes.wrapping_sub(std::mem::replace(&mut self.bytes, t.bytes));
        let a = std::mem::take(&mut self.totals);
        let paths = std::mem::take(&mut *telemetry.paths.lock().expect("path counters"));
        let storage = telemetry.sample_storage(self.node, elapsed > STALE_MS);
        if elapsed > STALE_MS {
            self.count = 0;
            self.pressure = None;
            *telemetry.latest.lock().expect("capacity") = None;
            return;
        }
        let worker = ratio(a.worker_us, elapsed * u64::from(self.cpu_mcpu.max(1)));
        let players = (a.players / a.turns).min(u64::from(u32::MAX)) as u32;
        let mut diagnostics = a.diagnostics;
        diagnostics.storage = storage;
        diagnostics.dense_combat_windows = u8::from(diagnostics.shards.dense(players));
        let primary = ratio(a.work_us, elapsed * 1000);
        let window = Window {
            players,
            diagnostics,
            compute: worker.max(primary),
            primary, worker,
            late: ratio(a.late, a.turns),
            kbps: (bytes.saturating_mul(8) / elapsed).min(u64::from(u32::MAX)) as u32,
            target: t.egress.target_kbps,
            shared: t.share.map_or(0, |s| ratio(s.group_measured_kbps, s.group_safe_kbps.into())),
            group_growth_kbps: t.share.map(Window::group_growth),
            delayed: ratio(a.delayed, a.players),
            paths,
            thinned: t.egress.coordinate_stride > 1 || a.thinned >= a.turns.div_ceil(2),
        };
        if let Some(report) = self.assess(t.now, window) {
            telemetry.publish(self.node, report, self.planning());
        }
    }

    fn assess(&mut self, now: u64, window: Window) -> Option<CapacityReport> {
        self.history.rotate_left(1);
        self.history[WINDOWS - 1] = window;
        self.count = (self.count + 1).min(WINDOWS);
        if self.count < WINDOWS {
            return None;
        }
        let mut diagnostics = CapacityDiagnostics::default();
        for w in &self.history { diagnostics.merge(w.diagnostics); }
        // Storage already applies its own hysteresis. Do not re-average
        // live backlog or count a completion in several windows.
        diagnostics.storage = window.diagnostics.storage;
        // Median load rejects one-off downloads, pauses and retransmission spikes.
        let median = |f: fn(Window) -> u32| {
            let mut values = self.history.map(f);
            values.sort_unstable();
            values[WINDOWS / 2]
        };
        let compute = median(|w| w.compute);
        let late = median(|w| w.late);
        let egress = median(Window::egress);
        let shared = median(|w| w.shared);
        let delayed = median(|w| w.delayed);
        let impaired = median(|w| u32::from(w.impaired())) != 0;
        // Freeze growth immediately, then wait for a majority of normal windows.
        let thinned = window.thinned || median(|w| u32::from(w.thinned)) != 0;
        let typical = median(|w| w.players);
        let connections = ratio(typical.into(), self.connections.into());
        let active = |cause, load, high, low| {
            load >= if self.pressure == Some(cause) { low } else { high }
        };
        use CapacityPressure::*;
        self.pressure = if active(Connections, connections, 8000, 7000) {
            Some(Connections)
        } else if active(Cpu, compute, 8000, 7000) {
            Some(Cpu)
        } else if active(Scheduling, late, 2500, 1000) || diagnostics.recurring_stalls() {
            Some(Scheduling)
        } else if active(SharedEgress, shared, 8000, 7000) {
            Some(SharedEgress)
        } else if active(Egress, egress, 8000, 7000) {
            Some(Egress)
        } else if impaired {
            Some(Network)
        } else {
            None
        };

        let usable = |w: &Window| w.comparable(window.players);
        let recommended_players = if self.cpu_mcpu == 0 || !usable(&window)
            || self.history.iter().filter(|w| usable(w)).count() < 4
        {
            None
        } else {
            // Scale each window with its own player count, then take the median.
            // Never infer more than 50% growth from sparse or idle traffic.
            let estimate = median(Window::projected_players);
            let cap = (u64::from(self.connections) * 8 / 10) as u32;
            let mut total = estimate.min(cap).min(window.players.saturating_add(window.players / 2));
            // Throttled traffic understates demand. Late wakeups and poor paths
            // are not evidence that adding CPU or bandwidth would help.
            if self.pressure.is_some() || thinned {
                total = total.min(window.players);
            }
            Some(total)
        };
        let mut paths = Paths::default();
        for w in &self.history {
            paths.merge(w.paths);
        }
        let storage = diagnostics.storage.protecting();
        let estimate = CapacityAssessment {
            observed_ms: now,
            players: window.players,
            recommended_players: if storage {
                Some(recommended_players.unwrap_or(window.players).min(window.players))
            } else { recommended_players },
            pressure: if storage { Some(CapacityPressure::Storage) } else { self.pressure },
            compute_bps: compute,
            motion_thinned: thinned,
            late_turns_bps: late,
            payload_kbps: median(|w| w.kbps),
            target_kbps: window.target,
            delayed_players_bps: delayed,
            quic: paths.summary(),
        };
        Some(CapacityReport { estimate, diagnostics })
    }
}
