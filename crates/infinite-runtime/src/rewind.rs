//! Read-only combat lookback. Movement credit and client input stamps do not
//! determine the target pose, and the live world is never moved for a query.
use super::*;

const TICK_MS: u64 = DEFAULT_TICK_MS.get() as u64;
const SAMPLE_TTL_TICKS: u64 = 3000 / TICK_MS;

impl MovementRuntime {
    /// Supply a round trip measured on one server clock, including ACK batching.
    pub fn observe_owner_rtt(&mut self, token: ControlToken, rtt_ms: u64) -> bool {
        if !self.catchup_enabled || rtt_ms > 1000 { return false; }
        let now = self.world.tick().0;
        let Some(a) = self.actors.get_mut(&token.id) else { return false; };
        if a.epoch != token.epoch || a.is_autonomous { return false; }
        let filtered = match a.ack_rtt {
            Some((old, at)) if now.saturating_sub(at) < SAMPLE_TTL_TICKS =>
                (3 * u64::from(old) + rtt_ms + 2) / 4,
            _ => rtt_ms,
        };
        a.ack_rtt = Some((filtered as u16, now));
        true
    }

    pub(crate) fn rewind_budget_ms(&self, source: ControllerId, target: Option<ControllerId>, now_ms: u64) -> u64 {
        let Some(a) = self.actors.get(&source) else { return 0; };
        let tick = now_ms / TICK_MS;
        if !self.catchup_enabled || a.is_autonomous || tick < a.lag_penalty_until_tick {
            return 0;
        }
        let pvp = target.and_then(|id| self.actors.get(&id)).is_some_and(|t| !t.is_autonomous);
        let cap = if pvp { LAG_COMP_PVP_REWIND_MS } else { LAG_COMP_PVE_REWIND_MS };
        // Remote state travels out and the cast travels back. Include only the
        // minimum playout buffer, independent of the negotiated motion detail.
        match a.ack_rtt {
            Some((rtt, at)) if tick.saturating_sub(at) < SAMPLE_TTL_TICKS =>
                (u64::from(rtt) + TICK_MS).min(cap),
            Some(_) => TICK_MS,
            None => cap, // compatibility for runtimes without a transport
        }
    }

    pub(super) fn settle_motion(&mut self, id: ControllerId) {
        self.remove_moving_controller(id);
        if !self.catchup_enabled { return; }
        if let Some(a) = self.actors.get(&id).filter(|a| a.history_len > 1) {
            let end = a.history[a.history_head as usize].at_ms;
            self.recent_stops.insert(id, end.saturating_add(LAG_COMP_PVE_REWIND_MS));
        }
    }

    pub(super) fn rewind_candidates(&self, now_ms: u64) -> impl Iterator<Item=ControllerId> + '_ {
        self.moving_controllers.iter().copied().chain(
            self.recent_stops.iter().filter(move |(_, end)| **end >= now_ms).map(|(&id, _)| id)
        )
    }

    pub(crate) fn historical_target_matches(
        &self, source: ControllerId, entity: EntityId, now_ms: u64,
        predicate: impl FnOnce(GridPosition) -> bool,
    ) -> Option<GridPosition> {
        let id = self.control_for(entity)?.id;
        let age = self.rewind_budget_ms(source, Some(id), now_ms);
        if age == 0 { return None; }
        let target = self.actors.get(&id)?;
        let rev = self.world.motion_revision(entity).ok()?;
        let map = self.world.collision_map()?;
        let (a, b) = target.bracket(now_ms.saturating_sub(age), rev)?;
        let pos = if a.at_ms == b.at_ms || a.pos == b.pos {
            a.pos
        } else {
            let dt = b.at_ms.checked_sub(a.at_ms)?;
            if dt > TICK_MS { return None; }
            let t = (now_ms.saturating_sub(age) - a.at_ms) as i64;
            let lerp = |x: i32, y: i32| {
                (i64::from(x) + (i64::from(y) - i64::from(x)) * t / dt as i64) as i32
            };
            GridPosition { x: lerp(a.pos.x, b.pos.x), y: lerp(a.pos.y, b.pos.y) }
        };
        // Reject straight-line shortcuts across corners on turn/route ticks.
        (predicate(pos) && map.is_walkable(pos)
            && (a.pos == b.pos || map.segment_is_clear(a.pos, b.pos))).then_some(pos)
    }
}

impl Controller {
    // Never extrapolate past a sample or search for a more favorable time.
    fn bracket(&self, at: u64, rev: u32) -> Option<(HistorySample, HistorySample)> {
        let mut next = None;
        for step in 0..self.history_len as usize {
            let i = (self.history_head as usize + LAG_COMP_HISTORY_SLOTS - step) % LAG_COMP_HISTORY_SLOTS;
            let s = self.history[i];
            if s.motion_revision != rev { break; }
            if s.at_ms == at { return Some((s, s)); }
            if s.at_ms < at { return Some((s, next?)); }
            next = Some(s);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU32;

    const SOURCE: ControlToken = ControlToken { id: 1, epoch: 1 };
    const TARGET: ControlToken = ControlToken { id: 2, epoch: 1 };

    fn setup(wall: bool) -> (MovementRuntime, EntityId) {
        let n = |v| NonZeroU32::new(v).unwrap();
        let mut map = CollisionMap::new(GridPosition { x: 0, y: 0 }, n(64), n(64), n(256)).unwrap();
        map.set_blocked(4, 3, wall).unwrap();
        let mut r = MovementRuntime::new(map, Config::default()).unwrap();
        r.set_catchup_enabled(true);
        r.attach(SOURCE, GridPosition { x: 512, y: 800 }, 3200).unwrap();
        let e = r.attach(TARGET, GridPosition { x: 800, y: 800 }, 3200).unwrap();
        (r, e)
    }

    #[test]
    fn measured_time_selects_one_subtick_and_rejects_a_wall_or_gap() {
        for (wall, step, expected) in [(false, 50, Some(956)), (true, 50, None), (false, 100, None)] {
            let (mut r, e) = setup(wall);
            let rev = r.world.motion_revision(e).unwrap();
            let a = r.actors.get_mut(&2).unwrap();
            a.record_history_sample(step, rev, GridPosition { x: 1400, y: 800 }, true);
            assert!(r.observe_owner_rtt(SOURCE, 25));
            let mut calls = 0;
            let result = r.historical_target_matches(1, e, 88, |_| { calls += 1; true });
            assert_eq!(result.map(|p| p.x), expected);
            assert!(calls <= 1);
            assert!(r.historical_target_matches(1, e, 200, |_| true).is_none());
        }
    }

    #[test]
    fn clock_is_epoch_bound_capped_smoothed_and_expires() {
        let (mut r, _) = setup(false);
        let budget = |r: &MovementRuntime| r.rewind_budget_ms(1, Some(2), r.tick().0 * TICK_MS);
        assert!(!r.observe_owner_rtt(ControlToken { id: 1, epoch: 2 }, 100));
        assert!(!r.observe_owner_rtt(SOURCE, 1001));
        assert!(r.observe_owner_rtt(SOURCE, 20));
        assert!(r.observe_owner_rtt(SOURCE, 60));
        assert_eq!(budget(&r), 80);
        r.observe_owner_rtt(SOURCE, 800);
        assert_eq!(budget(&r), 150);
        r.actors.get_mut(&2).unwrap().is_autonomous = true;
        assert_eq!(budget(&r), 180);
        assert_eq!(r.rewind_budget_ms(2, Some(1), 0), 0);
        for _ in 0..SAMPLE_TTL_TICKS { r.step().unwrap(); }
        assert_eq!(budget(&r), TICK_MS);
        r.observe_owner_rtt(SOURCE, 35);
        assert_eq!(budget(&r), 85);
        r.renew(ControlToken { id: 1, epoch: 2 }).unwrap();
        assert!(!r.observe_owner_rtt(SOURCE, 95));
        assert!(r.actors[&1].ack_rtt.is_none());
        r.actors.get_mut(&1).unwrap().lag_penalty_until_tick = 100;
        assert_eq!(budget(&r), 0);
        r.set_catchup_enabled(false);
        assert_eq!(r.rewind_budget_ms(1, None, 10_000), 0);
    }

    #[test]
    fn recent_stop_has_one_slot_and_expires_without_another_command() {
        let (mut r, e) = setup(false);
        let rev = r.world.motion_revision(e).unwrap();
        r.actors.get_mut(&2).unwrap().record_history_sample(50, rev, GridPosition { x: 900, y: 800 }, true);
        for _ in 0..2 {
            r.ensure_moving_controller(2);
            assert_eq!(r.rewind_candidates(100).collect::<Vec<_>>(), [2]);
            r.settle_motion(2);
            assert_eq!(r.rewind_candidates(100).collect::<Vec<_>>(), [2]);
        }
        assert_eq!(r.rewind_candidates(231).count(), 0);
        for _ in 0..6 { r.step().unwrap(); }
        assert!(r.recent_stops.is_empty());
        r.settle_motion(2);
        r.detach(2).unwrap();
        assert!(r.recent_stops.is_empty());
    }
}
