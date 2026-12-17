//! One pacer per group. One budget, one network meter and one capacity
//! report per node. No group takes the accounting lock while running a shard.
use super::*;
use crate::{ShardPeaks, TickHealth, adaptive::TickPacer, capacity::{Monitor, Turn}, egress::EgressController};

#[derive(Clone, Copy, Default)]
struct Lane {
    previous_ms: Option<u64>,
    last_finish_ms: u64,
    reported_through_ms: u64,
    health: TickHealth,
    active: usize,
    delayed: usize,
    effort: PackingEffort,
}

#[derive(Default)]
struct Pending {
    work_ns: u64,
    longest_us: u64,
    late_ms: u64,
    gap_ms: u64,
    affected: usize,
    peaks: ShardPeaks,
}

impl Lane {
    fn completed(&mut self, step: &Step, now: u64, period: u64, pending: &mut Pending) {
        if let Some(prior) = self.previous_ms {
            let gap = step.start.saturating_sub(prior);
            let missed = step.health.missed_deadlines.saturating_sub(self.health.missed_deadlines);
            let recovered = step.health.recovered_steps.saturating_sub(self.health.recovered_steps);
            pending.gap_ms = pending.gap_ms.max(gap);
            // If a peer has already observed the stall, the eventual late
            // wake must not mark another window just for resuming.
            if prior >= self.reported_through_ms && (missed > recovered || gap >= period.saturating_mul(2)) {
                pending.affected = pending.affected.max(self.active.min(step.active));
            }
        }
        self.previous_ms = Some(step.start);
        self.last_finish_ms = now;
        self.health = step.health;
        self.active = step.active;
        self.delayed = step.delayed;
    }

    fn check_progress(&mut self, now: u64, period: u64, pending: &mut Pending) -> bool {
        // A callback may still be blocked when other groups close a window.
        // Only a sustained absence of progress can stand in for a late wake.
        let silence = now.saturating_sub(self.last_finish_ms);
        if self.active > 0 && silence >= period.saturating_mul(5).max(500) {
            pending.gap_ms = pending.gap_ms.max(silence);
            pending.affected = pending.affected.max(self.active);
            self.reported_through_ms = now;
            return true;
        }
        false
    }
}

struct Node {
    lanes: Vec<Lane>,
    period: u64,
    next_sample: u64,
    next_report: u64,
    pending: Pending,
    egress: EgressController,
    packing: packing::Controller,
    work: crate::adaptive::WorkBudget,
    safe_mcpu: u32,
    monitor: Monitor,
}

impl Node {
    fn prepare(&mut self, host: &EdgeDaemonShared, index: usize, now: u64, effort: PackingEffort) -> (u8, bool, crate::MotionQuality) {
        self.lanes[index].effort = effort;
        // Any live coordinator can advance the node clock, even if the
        // first map is busy. Read the cumulative byte counter only once.
        if now >= self.next_sample {
            self.next_sample = now - now % self.period + self.period;
            let director = host.bandwidth.current_share();
            self.egress.set_share(director, now);
            // A director already apportions its shared uplink. Do not
            // divide its allocation again or feed a local share into it.
            host.machine.configure(self.egress.health.target_kbps);
            if director.is_none() {
                self.egress.health.target_kbps = self.egress.health.target_kbps.min(host.machine.foreground_limit());
            }
            let bytes = host.bytes_sent_total.load(Ordering::Relaxed);
            self.egress.set_join_burst(host.admission.protecting(now));
            let total = self.work.sample(now, host.edge_transform_ns.load(Ordering::Relaxed), self.safe_mcpu);
            let effort = self.lanes.iter().fold(total, |level, lane| level.max(lane.effort));
            self.egress.set_cpu_busy(effort != PackingEffort::Full || self.lanes.iter().any(|l| l.health.under_pressure));
            self.egress.excess = host.ws_excess.load(Ordering::Relaxed);
            let event = self.egress.sample(now, bytes);
            let snapshot = self.egress.snapshot();
            let health = snapshot.effective;
            self.packing.observe(&host.packing, now, bytes, health, effort);
            *host.egress_health.lock().expect("egress health") = snapshot;
            if let Some(state) = event {
                host.bandwidth.publish(crate::BandwidthNotice {
                    node_id: host.node_id, state, health, shared: self.egress.current_share(),
                });
            }
        }
        (self.egress.effective_health().coordinate_stride, self.egress.motion_headroom(), self.egress.motion_quality())
    }

    fn finish(&mut self, host: &EdgeDaemonShared, index: usize, step: Step) {
        // Completion time is monotonic even when groups finish out of order.
        let now = if self.lanes.len() == 1 { step.start } else { host.now_ms() };
        let p = &mut self.pending;
        let health = step.health;
        self.lanes[index].completed(&step, now, self.period, p);
        self.work.completed(step.work_ns);
        p.work_ns = p.work_ns.saturating_add(step.work_ns);
        p.longest_us = p.longest_us.max(health.last_work_us);
        p.late_ms = p.late_ms.max(health.last_lateness_ms);
        p.peaks.merge(step.peaks);

        if now < self.next_report { return; }
        self.next_report = now - now % self.period + self.period;
        let mut p = std::mem::take(p);
        let mut tick = TickHealth { last_work_us: p.longest_us, last_lateness_ms: p.late_ms, ..Default::default() };
        let (mut players, mut delayed) = (0, 0);
        let mut stalled = 0u8;
        for (i, l) in self.lanes.iter_mut().enumerate() {
            if l.check_progress(now, self.period, &mut p) {
                stalled |= 1 << i;
            }
            // Each group contributes its latest population once. Step cost
            // above is a delta, never the previous cost of a stalled group.
            players += l.active;
            delayed += l.delayed;
            tick.under_pressure |= l.health.under_pressure;
            tick.missed_deadlines = tick.missed_deadlines.saturating_add(l.health.missed_deadlines);
            tick.recovered_steps = tick.recovered_steps.saturating_add(l.health.recovered_steps);
            tick.pressure_events = tick.pressure_events.saturating_add(l.health.pressure_events);
        }
        host.assessment.set_stalled_groups(stalled);
        *host.tick_health.lock().expect("tick health") = tick;
        // Use measured pressure, never the gate's own refusal counters.
        host.ingress.observe(tick.under_pressure || self.egress.snapshot().measured.saturated);
        self.egress.record_motion(players, delayed);
        let turn = Turn {
            now, tick, players, delayed, worker_us: p.work_ns.div_ceil(1000), shards: p.peaks,
            bytes: host.bytes_sent_total.load(Ordering::Relaxed),
            egress: self.egress.effective_health(), share: self.egress.current_share(),
        };
        host.machine.observe(turn.bytes, turn.worker_us, turn.egress, tick.under_pressure,
            || host.assessment.storage.health());
        if self.lanes.len() == 1 {
            self.monitor.observe(turn, &host.assessment);
        } else {
            self.monitor.observe_groups(turn, &host.assessment, Some((p.gap_ms, p.affected)));
        }
    }
}

struct Step {
    start: u64,
    health: TickHealth,
    active: usize,
    delayed: usize,
    work_ns: u64,
    peaks: ShardPeaks,
}

fn run(host: Arc<EdgeDaemonShared>, index: usize, period: u64, node: Arc<Mutex<Node>>) {
    let mut pacer = TickPacer::new(period, host.now_ms());
    // Sample the engine scheduler itself, including catch-up work. Never run a second tick loop.
    let mut window = TickPressure::default();
    let mut window_start = Instant::now();
    let mut sequence = 0u64;
    while !*host.stopping.borrow() {
        let delay = pacer.next_ms.saturating_sub(host.now_ms());
        if delay != 0 {
            std::thread::park_timeout(Duration::from_millis(delay));
            continue;
        }
        let started = Instant::now();
        let turn = host.simulation_turn.lanes[index].blocking_lock();
        if *host.stopping.borrow() { break; }
        let start = host.now_ms();
        let late = start.saturating_sub(pacer.next_ms);
        let succeeded;
        let wake = pacer.wake(start);
        let (stride, headroom, quality) = node.lock().expect("node budget").prepare(&host, index, start, pacer.packing_effort());
        if index == 0 { host.retire_migrations(); }
        let (active, delayed);
        let mut work_ns;
        let mut peaks;
        {
            let Ok(mut pool) = host.pool.pools[index].lock() else { break };
            pool.set_tick_pressure(pacer.health.under_pressure);
            pool.set_motion_schedule(stride, headroom, quality);
            let failures = pool.failures().len();
            work_ns = pool.step_isolated(wake.first_ms).sum_shard_cpu_ns;
            peaks = pool.step_peaks;
            (active, delayed) = pool.motion_feedback();
            if let Some(ms) = pacer.recover(wake, started.elapsed().as_micros() as u64) {
                work_ns = work_ns.saturating_add(pool.step_isolated(ms).sum_shard_cpu_ns);
                peaks.merge(pool.step_peaks);
            }
            succeeded = failures == pool.failures().len();
            if window_start.elapsed() >= Duration::from_secs(5) {
                window.battle_phase_ns = pool.take_battle_phase_times();
            }
        }
        host.sim_busy_us_delta.fetch_add(work_ns.div_ceil(1000), Ordering::Relaxed);
        pacer.finish(host.now_ms(), started.elapsed().as_micros() as u64);
        node.lock().expect("node budget").finish(&host, index, Step {
            start, health: pacer.health, active, delayed, work_ns, peaks,
        });
        drop(turn);
        let elapsed = started.elapsed().as_nanos() as u64;
        sequence += 1;
        if let Some(tx) = host.tick_samples.get() {
            let _ = tx.send(TickSample { sequence, elapsed_us: elapsed / 1_000,
                start_late_us: late * 1_000, succeeded });
        }
        window.wall_ns += elapsed;
        window.max_ns = window.max_ns.max(elapsed);
        window.over_budget += u64::from(elapsed > period * 1_000_000);
        window.shard_ns += work_ns;
        window.ticks += 1;
        window.errors += u64::from(!succeeded);
        if window_start.elapsed() >= Duration::from_secs(5) {
            window.window_ms = window_start.elapsed().as_millis() as u64;
            host.tick_pressure.lock().expect("tick pressure")[index] = Some(std::mem::take(&mut window));
            window_start = Instant::now();
        }
    }
}

pub(super) fn start(host: &Arc<EdgeDaemonShared>, period: u64, monitor: Monitor, egress: EgressController, safe_mcpu: u32)
    -> Result<Vec<std::thread::JoinHandle<()>>, String>
{
    let count = host.pool.len();
    host.tick_pressure.lock().expect("tick pressure").resize(count, None);
    let node = Arc::new(Mutex::new(Node {
        lanes: vec![Lane::default(); count], period, monitor, egress,
        work: Default::default(), safe_mcpu,
        packing: Default::default(), next_sample: 0, next_report: 0, pending: Default::default(),
    }));
    let mut tasks: Vec<std::thread::JoinHandle<()>> = Vec::with_capacity(count);
    for i in 0..count {
        let shared = Arc::clone(host);
        let state = Arc::clone(&node);
        let runtime = tokio::runtime::Handle::current();
        let task = std::thread::Builder::new().name(format!("world-coordinator-{i}")).spawn(move || {
            let _runtime = runtime.enter();
            run(shared, i, period, state);
        });
        match task {
            Ok(t) => tasks.push(t),
            Err(e) => {
                host.stopping.send_replace(true);
                for t in tasks { t.thread().unpark(); let _ = t.join(); }
                return Err(format!("spawn world coordinator: {e}"));
            }
        }
    }
    Ok(tasks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peers_report_a_blocked_group_without_recounting_its_return() {
        let step = |start, active, missed_deadlines| Step {
            start, active, delayed: 0, work_ns: 10, peaks: ShardPeaks::default(),
            health: TickHealth { missed_deadlines, ..Default::default() },
        };
        let mut lane = Lane::default();
        let mut p = Pending::default();
        lane.completed(&step(50, 16, 0), 51, 50, &mut p);
        lane.check_progress(550, 50, &mut p);
        assert_eq!(p.affected, 0);
        for now in [1000, 2000] {
            let mut window = Pending::default();
            lane.check_progress(now, 50, &mut window);
            assert_eq!((window.affected, window.gap_ms), (16, now - 51));
        }
        lane.completed(&step(100, 16, 0), 2010, 50, &mut p);
        lane.completed(&step(2010, 16, 37), 2011, 50, &mut p);
        assert_eq!((p.affected, p.gap_ms), (0, 1910));
        lane.completed(&step(2160, 12, 39), 2161, 50, &mut p);
        assert_eq!(p.affected, 12);
        lane.completed(&step(2210, 0, 39), 2211, 50, &mut p);
        let mut idle = Pending::default();
        lane.check_progress(8000, 50, &mut idle);
        assert_eq!(idle.affected, 0);
    }
}
