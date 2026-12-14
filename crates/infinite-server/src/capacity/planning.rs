//! Short-horizon sizing for the owner console. Independent of admission.
//! Keep the coordinator separate: more worker cores cannot shorten a serial turn.
use super::{Monitor, Window, MIN_PLAYERS, WINDOWS};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Planning {
    pub worker: u32,
    pub primary: u32,
    pub egress: u32,
    pub connections: u32,
    pub shared: bool,
    pub dense: bool,
}

impl Window {
    pub(super) fn comparable(&self, players: u32) -> bool {
        self.players >= MIN_PLAYERS && self.target > 0 && self.kbps > 0
            && self.compute > 0 && self.players.abs_diff(players) <= self.players.min(players) / 4
    }
}

// Each resource returns a total population, never additional capacity.
// Clamp to the current budget even if four older samples had a faster link.
impl Monitor {
    pub(super) fn planning(&self) -> Option<Planning> {
        let now = self.history[WINDOWS - 1];
        if self.count < WINDOWS || self.cpu_mcpu == 0 || !now.comparable(now.players) {
            return None;
        }
        let mut worker = [0; WINDOWS];
        let mut primary = [0; WINDOWS];
        let mut link = [0; WINDOWS];
        let mut dense_limit = u32::MAX;
        let mut dense = false;
        let mut count = 0;
        let shared = now.group_growth_kbps.is_some();
        for w in self.history {
            if !w.comparable(now.players) || w.group_growth_kbps.is_some() != shared { continue; }
            let n = u64::from(w.players);
            let cpu = |bps: u32| (n * 8000 / u64::from(bps.max(1))).min(u32::MAX.into()) as u32;
            worker[count] = cpu(w.worker);
            primary[count] = cpu(w.primary);
            let mut budget = u64::from(w.target.min(now.target)) * 8 / 10;
            if let (Some(spare), Some(latest)) = (w.group_growth_kbps, now.group_growth_kbps) {
                budget = budget.min(u64::from(w.kbps) + u64::from(spare.min(latest)));
            }
            let allowed = n * budget / u64::from(w.kbps);
            link[count] = allowed.min(u32::MAX.into()) as u32;
            if w.diagnostics.dense_combat_windows > 0 {
                dense = true;
                let pairs = u128::from(n) * u128::from(n) * u128::from(budget) / u128::from(w.kbps);
                // Even a short battle should limit growth on an otherwise quiet map.
                dense_limit = dense_limit.min(link[count]).min(pairs.isqrt().min(u32::MAX.into()) as u32);
            }
            count += 1;
        }
        if count < 4 { return None; }
        let median = |mut values: [u32; WINDOWS]| {
            values[..count].sort_unstable();
            values[(count - 1) / 2]
        };
        Some(Planning {
            worker: median(worker),
            primary: median(primary),
            egress: median(link).min(dense_limit),
            connections: self.connections,
            shared,
            dense,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capacity::CapacityDiagnostics;
    use infinite_cluster::{NodeCapacity, NodeId};

    #[test]
    fn sizing_separates_serial_work_and_reacts_to_shared_or_smaller_egress() {
        let mut m = Monitor::new(NodeId(1), 50, NodeCapacity::default(), 512);
        let w = Window { players: 60, primary: 4000, worker: 5000, compute: 5000,
            kbps: 2400, target: 4400, ..Default::default() };
        for i in 1..=5 { m.assess(i * 1000, w); }
        let p = m.planning().unwrap();
        assert_eq!((p.primary, p.worker, p.egress), (120, 96, 88));
        m.history[4].target = 3000;
        assert_eq!(m.planning().unwrap().egress, 60);
        m.history[4] = Window { group_growth_kbps: Some(60), ..w };
        assert!(m.planning().is_none());
        let shared = m.history[4];
        m.history.fill(shared);
        assert_eq!(m.planning().unwrap().egress, 61);
        m.history.fill(w);
        m.history[1].diagnostics = CapacityDiagnostics { dense_combat_windows: 1, ..Default::default() };
        let p = m.planning().unwrap();
        assert!(p.dense);
        assert_eq!(p.egress, 72);
        m.history[4].players = 7;
        assert!(m.planning().is_none());
    }
}
