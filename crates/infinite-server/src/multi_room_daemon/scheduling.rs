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
            let system = crate::machine::system::snapshot();
            let pressure = system.map(|s| s.protection).unwrap_or_default();
            if pressure.steal || effort != PackingEffort::Full
                || system.and_then(|s| s.mean.cpu).is_some_and(|pct| pct >= 85)
            {
                crate::slow_frame::protect();
            }
            self.egress.protect_combat(pressure);
            let effort = if pressure.steal && !pressure.burst && !pressure.retransmit {
                effort.max(PackingEffort::Reduced)
            } else { effort };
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
        let snapshot = self.egress.snapshot();
        (snapshot.effective.coordinate_stride, self.egress.motion_headroom(), snapshot.quality)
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
        host.tick_health.lock().expect("tick health").publish(tick);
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

// One bounded arrival window per group. Hash collisions can only
// underestimate the number of participants. Copies of one input on two
// transports (or many inputs from one controller) cannot prime a wave.
#[derive(Clone, Copy, Default)]
struct Arrivals {
    first: u64,
    latest: u64,
    peers: u128,
}

impl Arrivals {
    fn record(&mut self, now: u64, id: u64) -> bool {
        let first = self.peers == 0;
        if first {
            self.first = now;
        }
        self.latest = self.latest.max(now);
        self.peers |= 1 << (id.wrapping_mul(0x9e3779b97f4a7c15) >> 57);
        first
    }
    fn clustered(self) -> bool {
        self.peers.count_ones() >= 8 && self.latest.saturating_sub(self.first) <= 18
    }
}

#[derive(Default)]
struct InputBatch {
    arrivals: Arrivals,
    early: Vec<(u64, ControlToken)>,
}

#[derive(Default)]
pub(super) struct CombatWake {
    pending: Mutex<InputBatch>,
    coordinator: std::sync::OnceLock<std::thread::Thread>,
}

impl CombatWake {
    fn notify(&self, now: u64, id: u64, early: Option<(u64, ControlToken)>) {
        let mut batch = self.pending.lock().expect("combat wake");
        let first = batch.arrivals.record(now, id);
        let mut wake = first;
        if let Some(target) = early {
            if batch.early.len() < 128 {
                wake |= batch.early.is_empty();
                batch.early.push(target);
            }
        }
        drop(batch);
        if wake {
            if let Some(thread) = self.coordinator.get() {
                thread.unpark();
            }
        }
    }
    fn take(&self) -> Arrivals {
        let mut batch = self.pending.lock().expect("combat wake");
        batch.early.clear();
        std::mem::take(&mut batch.arrivals)
    }
}
// Connection-local optimization only. The authority still checks the epoch,
// revision and sequence, even when a late copy has fallen out of this ring.
#[cfg(any(feature = "webtransport", test))]
#[derive(Default)]
pub(super) struct AttackCopies {
    recent: [Option<[u8; 40]>; 4],
    next: usize,
}

#[cfg(any(feature = "webtransport", test))]
impl AttackCopies {
    pub(super) fn forward(&mut self, bytes: Vec<u8>, deliver: impl FnOnce(Vec<u8>) -> bool) -> bool {
        let Ok(packet) = <[u8; 40]>::try_from(bytes.as_slice()) else {
            return deliver(bytes);
        };
        if !packet.starts_with(b"NB01\x02") || !matches!(packet[24], 5 | 6)
            || infinite_protocol::battle::decode_command_stamped(&packet).is_err()
        {
            return deliver(bytes);
        }
        if self.recent.contains(&Some(packet)) {
            return true;
        }
        // A congested inbox can decline the datagram. In that case the
        // ordered stream must still get its original delivery opportunity.
        if !deliver(bytes) {
            return false;
        }
        self.recent[self.next] = Some(packet);
        self.next = (self.next + 1) % self.recent.len();
        true
    }
}

fn combat_sequence(bytes: &[u8], epoch: u64) -> Option<(u64, bool)> {
    use infinite_protocol::battle::{decode_extended_command_stamped, ExtendedBattleInput};
    use infinite_runtime::BattleInput;
    if !bytes.starts_with(b"NB01\x02") {
        return None;
    }
    let (cmd, _) = decode_extended_command_stamped(bytes).ok()?;
    (cmd.epoch == epoch
        && !matches!(
            cmd.input,
            ExtendedBattleInput::Runtime(BattleInput::Move(_))
        ))
    .then_some((cmd.sequence, matches!(cmd.input,
        ExtendedBattleInput::Runtime(BattleInput::Attack(_) | BattleInput::CancelAttack))))
}

impl EdgeDaemonShared {
    // Shared by direct WS, both WT paths and the authoritative end of a
    // relay. Keep packet order, admission, per-peer limits and validation
    // in the original queue. An input hint cannot run gameplay itself.
    pub(super) fn enqueue_input(
        &self,
        shard: u64,
        token: ControlToken,
        inbox: &combat_queue::Inbox,
        bytes: Vec<u8>,
    ) -> Result<(), mpsc::error::TrySendError<Vec<u8>>> {
        let Some((seq, basic)) = combat_sequence(&bytes, token.epoch) else {
            return inbox.tx.try_send(bytes);
        };
        let permit = match inbox.tx.try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Full(_)) => {
                return Err(mpsc::error::TrySendError::Full(bytes))
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return Err(mpsc::error::TrySendError::Closed(bytes))
            }
        };
        let fresh = inbox.probe.mark(seq);
        permit.send(bytes);
        if let Some(lane) = self.pool.location(shard) {
            self.combat_wakes[lane].notify(self.now_ms(), token.id,
                (fresh && basic).then_some((shard, token)));
        }
        Ok(())
    }
}

// Borrow up to a third of one period from the next sleep. Deadlines stay
// anchored to the original grid. Return at most 4 ms per quiet turn so
// the first player after a burst doesn't pay the whole advance at once.
fn turn_deadline(pacer: &TickPacer, period: u64, last: u64, combat: bool) -> u64 {
    let due = pacer.next_ms;
    if !can_advance(pacer, period) {
        return due;
    }
    let lead = (period / 3).min(16);
    let earliest = due.saturating_sub(lead);
    let goal = if combat {
        earliest
    } else {
        last.saturating_add(period + 4).max(earliest)
    };
    goal.max(last.saturating_add(period - lead)).min(due)
}

// Centre the borrowable portion of the next turns on recent waves.
// Use an absolute phase relative to the original grid, never add
// successive errors. A burst cannot push the clock away by a full turn.
#[derive(Default)]
struct WaveClock {
    until: u64,
    shift: u64,
    goal: u64,
    peak: u32,
    crowded: bool,
}

impl WaveClock {
    // Only the standard 20 Hz clock is tuned. During a synchronized
    // fight the first packet often beats the rest by one refresh.
    // All limits refer to the FIRST packet, even under constant input.
    fn deadline(&self, pacer: &TickPacer, period: u64, last: u64, arrivals: Arrivals) -> u64 {
        let count = arrivals.peers.count_ones();
        let due = turn_deadline(pacer, period, last, count != 0);
        let warm = last < self.until;
        if (!warm && !self.crowded) || period != 50 || !can_advance(pacer, period) {
            return due;
        }
        let latest = pacer.next_ms.saturating_add((49 - self.shift).min(8));
        if count == 0 {
            return if warm {
                last.saturating_add(period + 4).min(latest)
            } else {
                due
            };
        }
        // On a large map probe for siblings before spending the lead.
        // An already complete wave doesn't need the full collection time.
        // Two early controllers can precede a large wave by an entire
        // refresh. A single controller can never request that interval.
        let gather = if count == 1 || (count < 4 && self.peak < 16) {
            if warm {
                5
            } else {
                2
            }
        } else if !warm && !arrivals.clustered() {
            2
        } else if warm && count >= self.peak {
            8
        } else {
            22
        };
        due.max(arrivals.first.saturating_add(gather))
            .min(latest)
            .min(last.saturating_add(period + 8))
    }

    fn advance(&mut self, pacer: &mut TickPacer, period: u64, now: u64, arrivals: Arrivals) {
        if period != 50 || !can_advance(pacer, period) {
            return;
        }
        if arrivals.clustered() {
            // Aim the boundary 24 ms after the centre. Once locked,
            // follow the shortest difference around the 50 ms clock:
            // a 49 -> 1 ms sample must not move the grid back 48 ms.
            let centre = arrivals.first + (arrivals.latest - arrivals.first) / 2;
            let base = pacer.next_ms - self.shift;
            let wanted = (centre % period + 24 + period - base % period) % period;
            if now >= self.until {
                self.peak = 0;
                self.goal = wanted;
            } else {
                let error = ((wanted + 75 - self.goal) % 50) as i64 - 25;
                if error.abs() > 3 {
                    self.goal = (self.goal as i64 + error.clamp(-2, 2)).clamp(0, 49) as u64;
                }
            }
            self.peak = self.peak.max(arrivals.peers.count_ones());
            self.until = now.saturating_add(600);
        }
        if now >= self.until {
            self.goal = 0;
        }
        let next = self
            .goal
            .clamp(self.shift.saturating_sub(4), self.shift + 4);
        pacer.next_ms = pacer.next_ms - self.shift + next;
        self.shift = next;
    }
}

fn can_advance(pacer: &TickPacer, period: u64) -> bool {
    let health = pacer.health;
    period >= 30
        && !health.under_pressure
        && health.last_lateness_ms < period / 4
        && health.last_work_us < period * 400
}

// Wave gathering can move the wall-clock deadline past the nominal
// tick. The next full step may still use that earlier tick as its sample.
// Defer a late owner-only pass instead of publishing time in reverse.
fn early_window(now: u64, next_tick: u64, deadline: u64) -> bool {
    now <= next_tick && deadline.saturating_sub(now) > 6
}

fn run(host: Arc<EdgeDaemonShared>, index: usize, period: u64, node: Arc<Mutex<Node>>,
    reports: Option<std::sync::mpsc::SyncSender<crate::slow_frame::Frame>>) {
    // Sample the engine scheduler itself, including catch-up work. Never run a second tick loop.
    let mut window = TickPressure::default();
    let mut window_start = Instant::now();
    let mut sequence = 0u64;
    let mut last = host.now_ms();
    let mut pacer = TickPacer::new(period, last);
    let signal = &host.combat_wakes[index];
    let mut waves = WaveClock::default();
    let _ = signal.coordinator.set(std::thread::current());
    let mut early = Vec::new();
    let mut passes = 0u64;
    let mut early_ns = 0u64;
    while !*host.stopping.borrow() {
        let now = host.now_ms();
        let mut pending = signal.pending.lock().expect("combat wake");
        let due = waves.deadline(&pacer, period, last, pending.arrivals);
        let mut delay = due.saturating_sub(now);
        // Two optional visits to the notified sessions only. Never use
        // them as simulation steps or reset the full turn's arrival window.
        // An owner-only pass needs less headroom than advancing a full
        // step. Keep the final 6 ms free and fall back on a busy group.
        if !pending.early.is_empty() && passes < 2 && period == 50
            && !pacer.health.under_pressure && pacer.health.last_work_us < 30_000
            && pacer.health.last_lateness_ms < 20 && early_window(now, pacer.next_ms, due)
        {
            let at = last.saturating_add(16 * (passes + 1));
            if now >= at {
                std::mem::swap(&mut early, &mut pending.early);
                drop(pending);
                passes = if now >= last.saturating_add(32) { 2 } else { 1 };
                let begin = Instant::now();
                if let Ok(_turn) = host.simulation_turn.lanes[index].try_lock() {
                    if *host.stopping.borrow() { break; }
                    if let Ok(mut pool) = host.pool.pools[index].try_lock() {
                        pool.process_early_attacks(&early, now, begin);
                    }
                }
                early.clear();
                early_ns += begin.elapsed().as_nanos() as u64;
                continue;
            }
            delay = delay.min(at - now);
        }
        drop(pending);
        if delay != 0 {
            std::thread::park_timeout(Duration::from_millis(delay));
            continue;
        }
        crate::slow_frame::reset();
        let started = Instant::now();
        let turn = host.simulation_turn.lanes[index].blocking_lock();
        if *host.stopping.borrow() { break; }
        let locked = Instant::now();
        let start = host.now_ms();
        let late = start.saturating_sub(pacer.next_ms);
        let succeeded;
        let batch = signal.take();
        last = start;
        let wake = pacer.wake(start);
        waves.advance(&mut pacer, period, start, batch);
        let (stride, headroom, quality) = node.lock().expect("node budget").prepare(&host, index, start, pacer.packing_effort());
        if index == 0 { host.retire_migrations(); }
        let (active, delayed);
        let mut work_ns;
        let mut peaks;
        let world;
        {
            let Ok(mut pool) = host.pool.pools[index].lock() else { break };
            pool.set_tick_pressure(pacer.health.under_pressure);
            pool.set_motion_schedule(stride, headroom, quality);
            let failures = pool.failures().len();
            // Never stamp a snapshot with a future time on an early wake.
            world = Instant::now();
            work_ns = pool.step_isolated(wake.first_ms.min(start)).sum_shard_cpu_ns;
            peaks = pool.step_peaks;
            (active, delayed) = pool.motion_feedback();
            waves.crowded = active >= 16;
            if let Some(ms) = pacer.recover(wake, started.elapsed().as_micros() as u64) {
                work_ns = work_ns.saturating_add(pool.step_isolated(ms).sum_shard_cpu_ns);
                peaks.merge(pool.step_peaks);
            }
            succeeded = failures == pool.failures().len();
            if window_start.elapsed() >= Duration::from_secs(5) {
                window.battle_phase_ns = pool.take_battle_phase_times();
            }
        }
        let done = Instant::now();
        let early_cost = early_ns;
        work_ns = work_ns.saturating_add(early_ns);
        host.sim_busy_us_delta.fetch_add(work_ns.div_ceil(1000), Ordering::Relaxed);
        pacer.finish(host.now_ms(), started.elapsed().as_micros() as u64 + early_ns.div_ceil(1000));
        early_ns = 0;
        passes = 0;
        node.lock().expect("node budget").finish(&host, index, Step {
            start, health: pacer.health, active, delayed, work_ns, peaks,
        });
        drop(turn);
        let end = Instant::now();
        let elapsed = (end - started).as_nanos() as u64;
        sequence += 1;
        crate::slow_frame::Frame::measure(index, sequence, now.saturating_sub(due), early_cost,
            succeeded, [started, locked, world, done, end]).observe(period, &reports);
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
    let reports = crate::slow_frame::reporter();
    let mut tasks: Vec<std::thread::JoinHandle<()>> = Vec::with_capacity(count);
    for i in 0..count {
        let shared = Arc::clone(host);
        let state = Arc::clone(&node);
        let reports = reports.clone();
        let runtime = tokio::runtime::Handle::current();
        let task = std::thread::Builder::new().name(format!("world-coordinator-{i}")).spawn(move || {
            let _runtime = runtime.enter();
            run(shared, i, period, state, reports);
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
    fn copies_require_success_and_identical_authenticated_command_bytes() {
        use infinite_protocol::battle::{command, Command};
        use infinite_runtime::BattleInput;
        let mut copies = AttackCopies::default();
        let packet = |epoch, sequence, revision, input| {
            command(Command { epoch, sequence, revision, input }).unwrap()
        };
        let a = packet(1, 1, 0, BattleInput::CancelAttack);
        assert!(!copies.forward(a.clone(), |_| false));
        assert!(copies.forward(a.clone(), |_| true));
        for other in [
            packet(2, 1, 0, BattleInput::CancelAttack),
            packet(1, 1, 1, BattleInput::CancelAttack),
            packet(1, 1, 0, BattleInput::Attack(infinite_core::EntityId { index: 2, generation: 1 })),
        ] {
            assert!(!copies.forward(other.clone(), |_| false));
            assert!(copies.forward(other.clone(), |_| true));
            assert!(copies.forward(other, |_| panic!("duplicate")));
        }
        assert!(copies.forward(a.clone(), |_| panic!("late duplicate")));
        assert!(copies.forward(packet(1, 2, 0, BattleInput::CancelAttack), |_| true));
        assert!(!copies.forward(a, |_| false));
        let skill = packet(1, 3, 0, BattleInput::Skill(2));
        assert!(copies.forward(skill.clone(), |_| true));
        assert!(!copies.forward(skill, |_| false));
    }

    #[test]
    fn only_current_battle_commands_hint_the_coordinator() {
        let combat_input = |bytes: &[u8], epoch| combat_sequence(bytes, epoch).is_some();
        use infinite_core::EntityId;
        use infinite_protocol::battle::{self, Command, ExtendedBattleInput, ExtendedCommand};
        use infinite_runtime::{BattleInput, Input};

        let encode = |input| {
            battle::command(Command {
                epoch: 7,
                sequence: 1,
                revision: 0,
                input,
            })
            .unwrap()
        };
        let mut attack = encode(BattleInput::Attack(EntityId {
            index: 2,
            generation: 1,
        }));
        assert!(combat_input(&attack, 7));
        assert!(!combat_input(&attack, 8));
        assert!(!combat_input(&attack[..39], 7));
        attack[16..24].fill(0);
        assert!(!combat_input(&attack, 7));
        assert!(!combat_input(&encode(BattleInput::Move(Input::Stop)), 7));
        assert!(!combat_input(&battle::acknowledge(7, 1, 1), 7));
        assert!(combat_input(&encode(BattleInput::CancelAttack), 7));
        let cast = battle::extended_command(ExtendedCommand {
            epoch: 7,
            sequence: 1,
            revision: 0,
            input: ExtendedBattleInput::CastPoint {
                skill_id: 1,
                flags: 0,
                aim_x: 1,
                aim_y: 2,
            },
        })
        .unwrap();
        assert!(combat_input(&cast, 7));
    }

    #[test]
    fn early_hints_are_bounded_and_consuming_them_preserves_wave_timing() {
        let signal = CombatWake::default();
        for id in 1..=160 {
            signal.notify(100 + id % 5, id, Some((3, ControlToken { id, epoch: id })));
        }
        {
            let mut pending = signal.pending.lock().unwrap();
            assert_eq!(pending.early.len(), 128);
            pending.early.clear();
        }
        assert!(signal.take().clustered());
        signal.notify(252, 8, Some((3, ControlToken { id: 8, epoch: 3 })));
        assert_eq!(signal.take().first, 252);
        assert!(signal.pending.lock().unwrap().early.is_empty());
    }

    #[test]
    fn early_owner_time_is_safe_for_early_late_and_recovered_steps() {
        // The wake can move after a pass (another arrival, CPU stall,
        // or a missed period). A recovered step may precede the wake.
        for now in 180..=208 {
            for delay in 0..=8 {
                let deadline = 200 + delay;
                if !early_window(now, 200, deadline) { continue; }
                for start in [now, deadline, 249, 250, 299, 350] {
                    let mut pacer = TickPacer::new(50, 200);
                    let first = pacer.wake(start).first_ms.min(start);
                    assert!(first >= now, "pass {now}, deadline {deadline}, start {start}");
                }
            }
        }
    }

    #[test]
    fn gathering_never_publishes_an_owner_newer_than_the_next_full_step() {
        let mut pacer = TickPacer::new(50, 100);
        let waves = WaveClock { crowded: true, ..Default::default() };
        let mut arrivals = Arrivals::default();
        for id in 1..=12 { arrivals.record(97, id); }
        let due = waves.deadline(&pacer, 50, 50, arrivals);
        assert_eq!(due, 108);
        assert!(early_window(99, pacer.next_ms, due));
        assert!(early_window(100, pacer.next_ms, due));
        assert!(!early_window(101, pacer.next_ms, due));
        assert!(!early_window(94, pacer.next_ms, 100));
        assert_eq!(pacer.wake(due).first_ms, 100);
    }

    #[test]
    fn bursts_cannot_multiply_turns_or_accumulate_a_clock_advance() {
        for stride in [1, 2, 3, 5, 9] {
            let mut pacer = TickPacer::new(50, 0);
            let mut last = 0;
            let signal = CombatWake::default();
            pacer.wake(0);
            for i in 1..=500 {
                if (i - 1) % stride == 0 {
                    for _ in 0..100 {
                        signal.notify(last, 1, None);
                    }
                }
                let combat = signal.take().peers != 0;
                assert_eq!(combat, (i - 1) % stride == 0);
                let turn = turn_deadline(&pacer, 50, last, combat);
                assert!((34..=54).contains(&(turn - last)));
                assert!((i * 50 - 16..=i * 50).contains(&turn));
                if stride == 5 {
                    assert_eq!(turn, i * 50 - 16 + 4 * ((i - 1) % 5));
                }
                let wake = pacer.wake(turn);
                assert_eq!(wake.first_ms, i * 50);
                assert_eq!(pacer.recover(wake, 500), None);
                pacer.finish(turn + 1, 500);
                last = turn;
            }
            assert_eq!(pacer.health.missed_deadlines, 0);
            assert_eq!(pacer.next_ms, 25050);
        }
    }

    #[test]
    fn one_controller_cannot_prime_an_extra_wait_and_pressure_cancels_it() {
        let mut arrivals = Arrivals::default();
        for i in 0..100 {
            assert_eq!(arrivals.record(40, 100), i == 0);
        }
        assert!(!arrivals.clustered());
        for i in 1..=20 {
            arrivals.record(44, i);
        }
        assert!(arrivals.clustered());
        let mut pacer = TickPacer::new(50, 0);
        pacer.wake(0);
        let clock = WaveClock {
            until: 100,
            peak: 30,
            ..Default::default()
        };
        assert_eq!(clock.deadline(&pacer, 50, 0, arrivals), 58);
        arrivals.record(61, 50);
        assert!(!arrivals.clustered());
        let mut early = Arrivals::default();
        early.record(36, 1);
        assert_eq!(clock.deadline(&pacer, 50, 0, early), 41);
        early.record(40, 1);
        assert_eq!(clock.deadline(&pacer, 50, 0, early), 41);
        early.record(40, 2);
        assert_eq!(clock.deadline(&pacer, 50, 0, early), 58);
        early.record(40, 3);
        early.record(40, 4);
        assert_eq!(clock.deadline(&pacer, 50, 0, early), 58);
        pacer.health.under_pressure = true;
        assert_eq!(clock.deadline(&pacer, 50, 0, early), 50);
        let mut custom = TickPacer::new(40, 0);
        custom.wake(0);
        assert_eq!(
            clock.deadline(&custom, 40, 0, early),
            turn_deadline(&custom, 40, 0, true)
        );
    }

    #[test]
    fn repeated_attacks_at_every_phase_keep_the_clock_bounded_then_return_to_idle() {
        for phase in 0..50 {
            let mut pacer = TickPacer::new(50, 0);
            pacer.wake(0);
            let mut waves = WaveClock::default();
            let mut last = 0;
            let mut incoming = 200 + phase;
            let mut attacks = 0;
            let mut worst = 0;
            for step in 1..=600 {
                let mut arrivals = Arrivals::default();
                waves.crowded = true;
                let idle = waves.deadline(&pacer, 50, last, arrivals);
                if incoming <= idle && attacks < 100 {
                    for id in 1..=100 {
                        arrivals.record(incoming, id);
                    }
                    attacks += 1;
                }
                let deadline = waves.deadline(&pacer, 50, last, arrivals);
                let at = if arrivals.peers == 0 {
                    deadline
                } else {
                    deadline.max(incoming)
                };
                if arrivals.peers != 0 {
                    if attacks > 12 {
                        worst = worst.max(at - incoming);
                    }
                    incoming += 200;
                }
                assert!((34..=58).contains(&(at - last)));
                pacer.wake(at);
                waves.advance(&mut pacer, 50, at, arrivals);
                assert_eq!(pacer.next_ms, (step + 1) * 50 + waves.shift);
                assert!(waves.shift < 50);
                last = at;
            }
            assert_eq!(attacks, 100);
            assert!(worst <= 18, "phase={phase}, worst={worst}");
            assert_eq!(waves.shift, 0);
            assert_eq!(pacer.health.missed_deadlines, 0);
        }
    }

    #[test]
    fn busy_late_and_short_period_worlds_keep_the_normal_deadline() {
        let mut pacer = TickPacer::new(50, 0);
        pacer.wake(0);
        assert_eq!(turn_deadline(&pacer, 50, 0, true), 34);
        pacer.finish(20, 20_000);
        assert_eq!(turn_deadline(&pacer, 50, 0, true), 50);
        pacer.wake(65);
        pacer.finish(66, 500);
        assert_eq!(turn_deadline(&pacer, 50, 65, true), 100);
        pacer.wake(100);
        pacer.health.under_pressure = true;
        assert_eq!(turn_deadline(&pacer, 50, 100, true), 150);
        let mut fast = TickPacer::new(20, 0);
        fast.wake(0);
        assert_eq!(turn_deadline(&fast, 20, 0, true), 20);
    }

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
