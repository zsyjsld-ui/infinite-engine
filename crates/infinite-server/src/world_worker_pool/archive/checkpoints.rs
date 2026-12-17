//! Live checkpoints use the same exclusive writer as final retirement. Keep
//! only deadlines and coverage here. Serialization and hashing run off-tick.
use super::*;

const INTERVAL: Duration = Duration::from_millis(crate::capacity::storage::CHECKPOINT_INTERVAL_MS);
const COALESCE: Duration = Duration::from_millis(250);

struct Track {
    epoch: u64,
    due: Instant,
    covered: Instant,
    verified: bool,
}

#[derive(Default)]
pub(super) struct Checkpoints {
    tracked: BTreeMap<u64, Track>,
    due: BTreeSet<(Instant, u64)>,
    coverage: BTreeSet<(Instant, u64)>,
    next_batch: Option<Instant>,
    origin: Option<Instant>,
    pub unprotected: usize,
    pub written: u64,
    pub unchanged: u64,
    pub capture_errors: u64,
    pub pressured: bool,
}

// Pull first captures into common slots without delaying any role or
// changing the 15 s interval after capture. A shard keeps its own phase.
// Subsequent captures in one batch already share the same deadline.
fn first_deadline(origin: Instant, now: Instant, original: Instant) -> Instant {
    let aligned = origin + Duration::from_secs(original.duration_since(origin).as_secs());
    aligned.max(now + Duration::from_secs(1)).min(original)
}

impl Checkpoints {
    pub fn admit(&mut self, token: ControlToken, map: MapId, channel: ChannelId) {
        let id = token.id;
        let now = Instant::now();
        // Spread a login wave across maps and players. Fast repeated joins
        // cannot keep pushing the first deadline into the future.
        let key = id ^ (u64::from(map.0) << 32) ^ (u64::from(channel.0) << 16);
        let spread = key.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 52;
        let original = now + Duration::from_millis(1000 + spread * 4000 / 4096);
        let origin = *self.origin.get_or_insert(now);
        let mut due = first_deadline(origin, now, original);
        if let Some(old) = self.remove(id) { due = due.min(old.due); }
        self.tracked.insert(id, Track { epoch: token.epoch, due, covered: now, verified: false });
        self.due.insert((due, id));
        self.coverage.insert((now, id));
        self.unprotected += 1;
    }

    fn remove(&mut self, id: u64) -> Option<Track> {
        let old = self.tracked.remove(&id)?;
        self.due.remove(&(old.due, id));
        self.coverage.remove(&(old.covered, id));
        if !old.verified { self.unprotected -= 1; }
        Some(old)
    }

    pub fn retire(&mut self, id: u64) { self.remove(id); }

    pub fn verified(&mut self, job: &Write) {
        let Some(t) = self.tracked.get_mut(&job.id) else { return };
        if t.epoch != job.token.epoch { return; }
        self.coverage.remove(&(t.covered, job.id));
        // A receipt covers the capture instant, not the time disk I/O ended.
        t.covered = job.queued_at;
        self.coverage.insert((t.covered, job.id));
        if !t.verified { self.unprotected -= 1; }
        t.verified = true;
    }

    pub fn oldest(&self) -> Option<Instant> {
        self.coverage.first().map(|&(when, _)| when)
    }

    pub fn retained_bytes(&self) -> usize {
        self.tracked.len() * (std::mem::size_of::<(u64, Track)>() + 2 * std::mem::size_of::<(Instant, u64)>())
    }

    pub fn next(&self) -> Option<Instant> {
        let &(due, _) = self.due.first()?;
        Some(self.next_batch.map_or(due, |next| next.max(due)))
    }

    fn take_due(&mut self, now: Instant) -> Option<u64> {
        let &(due, id) = self.due.first()?;
        if due > now { return None; }
        self.due.pop_first();
        let t = self.tracked.get_mut(&id).expect("checkpoint deadline");
        t.due = now + INTERVAL;
        self.due.insert((t.due, id));
        Some(id)
    }
}

impl BattleWorldShard {
    // At a simulation boundary. Do not add optional work ahead of a queued
    // retirement or while a disk error is waiting for a retry.
    pub(in crate::world_worker_pool) fn checkpoint_due(&mut self, now: Instant) {
        let Some(a) = &mut self.archive else { return };
        if a.error.is_some() || a.needs_poll() || a.drain.strong_count() != 0
            || a.checkpoints.next().is_none_or(|due| due > now) { return; }
        a.checkpoints.next_batch = Some(now + COALESCE);
        if a.writer.full() { return; }
        let limit = if a.checkpoints.pressured { 8 } else { BATCH };
        let clock_ms = self.runtime.movement().tick().0.saturating_mul(50);
        for _ in 0..limit {
            let Some(id) = a.checkpoints.take_due(now) else { break };
            let Some(&(token, _)) = self.retained_players.get(&id) else {
                a.checkpoints.retire(id);
                continue;
            };
            match self.runtime.snapshot_player(token) {
                Ok(image) => a.enqueue(id, self.accounts.identity_for_handle(id), token,
                    clock_ms, Arc::new(image), true),
                Err(_) => a.checkpoints.capture_errors = a.checkpoints.capture_errors.saturating_add(1),
            }
        }
        a.poll(&mut self.offline);
        // When a full batch was overdue, continue next turn instead of
        // waiting another coalescing interval or taking an unbounded burst.
        if a.checkpoints.due.first().is_some_and(|(due, _)| *due <= now) {
            a.checkpoints.next_batch = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_deadlines_merge_without_delaying_the_original_capture() {
        let origin = Instant::now();
        let mut slots = BTreeSet::new();
        for i in 0..4000 {
            let now = origin + Duration::from_millis(i % 1000);
            let original = now + Duration::from_millis(1000 + i);
            let due = first_deadline(origin, now, original);
            assert!(due >= now + Duration::from_secs(1) && due <= original);
            assert!(original.duration_since(due) < Duration::from_secs(1));
            if i >= 1000 { slots.insert(due); }
        }
        assert_eq!(slots.len(), 4);
    }
}
