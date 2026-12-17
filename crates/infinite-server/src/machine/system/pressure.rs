//! The counters cover the whole host, including proxies and unrelated traffic.
//! A bad sample must never close admission or imply one player lost a packet.
use super::Interval;

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Protection {
    pub steal: bool,
    pub retransmit: bool,
    pub burst: bool,
    pub recovering: bool,
}

impl Protection {
    pub fn active(self) -> bool { self.steal || self.retransmit || self.burst }

    // Preserve existing hard stops and a trickle for ongoing background work.
    pub fn bulk(self, available: u32) -> u32 {
        available.div_ceil(if self.active() { 8 } else if self.recovering { 2 } else { 1 })
    }
}

#[cfg(any(target_os = "linux", test))]
#[derive(Default)]
pub(super) struct Tracker {
    prior: [bool; 3],
    until: [u64; 3],
    last: Option<u64>,
}

#[cfg(any(target_os = "linux", test))]
impl Tracker {
    pub(super) fn sample(&mut self, now: u64, s: Interval, ceiling: u32) -> Protection {
        if self.last.is_some_and(|prev| !(100..=500).contains(&now.saturating_sub(prev))) {
            *self = Self::default();
        }
        self.last = Some(now);

        let steal = s.steal.filter(|_| s.busy.is_some_and(|busy| busy >= 65)).unwrap_or(0);
        let (out, retries) = s.tcp.unwrap_or_default();
        let tcp = |min: u64, per_mille: u128| out >= 128 && retries >= min
            && u128::from(retries) * 1000 >= u128::from(out) * per_mille;
        let load = if ceiling == 0 { 0 } else {
            u64::from(s.tx.unwrap_or(0)) * 100 / u64::from(ceiling)
        };
        let warn = [steal >= 8, tcp(6, 5), load >= 90];
        let acute = [steal >= 15, tcp(10, 10), load >= 100];
        for i in 0..3 {
            if acute[i] || (warn[i] && self.prior[i]) {
                self.until[i] = now.saturating_add(1200);
            }
        }
        self.prior = warn;
        let [steal, retransmit, burst] = self.until.map(|end| now < end);
        let end = *self.until.iter().max().unwrap();
        let recovering = end != 0 && now >= end && now < end.saturating_add(1000);
        Protection { steal, retransmit, burst, recovering }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_steal_and_short_wire_burst_are_independent_and_expire() {
        let mut t = Tracker::default();
        let sample = Interval { busy: Some(88), steal: Some(32), ..Default::default() };
        let p = t.sample(200, sample, 4400);
        assert!(p.steal && !p.burst && !p.retransmit);
        assert_eq!(p.bulk(800), 100);
        assert_eq!(p.bulk(0), 0);
        let wire = Interval { tx: Some(5516), ..Default::default() };
        assert!(t.sample(400, wire, 4400).burst);
        for i in 3..=6 { t.sample(i*200, Interval::default(), 4400); }
        let p = t.sample(1400, Interval::default(), 4400);
        assert!(!p.steal && p.burst);
        let p = t.sample(1600, Interval::default(), 4400);
        assert!(p.recovering && !p.active());
        assert_eq!(p.bulk(800), 400);
        for i in 9..=12 { t.sample(i*200, Interval::default(), 4400); }
        assert_eq!(t.sample(2600, Interval::default(), 4400), Protection::default());
    }

    #[test]
    fn ignore_low_volume_single_moderate_spikes_and_stale_history() {
        let mut t = Tracker::default();
        let tcp = |out, retries| Interval { tcp: Some((out, retries)), ..Default::default() };
        assert!(!t.sample(200, tcp(20, 15), 4400).active());
        assert!(!t.sample(400, tcp(1855, 10), 4400).active());
        assert!(!t.sample(600, Interval::default(), 4400).active());
        assert!(!t.sample(800, tcp(1000, 6), 4400).active());
        assert!(t.sample(1000, tcp(1000, 6), 4400).retransmit);
        assert_eq!(t.sample(2200, Interval::default(), 4400), Protection::default());
        assert!(t.sample(2400, tcp(1091, 17), 4400).retransmit);
    }

    #[test]
    fn missing_capacity_and_spare_cpu_do_not_cause_false_alarms() {
        let mut t = Tracker::default();
        let spare = Interval { busy: Some(30), steal: Some(20), tx: Some(6000), tcp: None };
        for i in 1..=4 { assert!(!t.sample(i*200, spare, 0).active()); }
        let warm = Interval { busy: Some(90), steal: Some(10), tx: Some(4096), tcp: None };
        assert!(!t.sample(1000, warm, 4400).active());
        let pressure = t.sample(1200, warm, 4400);
        assert!(pressure.steal && pressure.burst);
    }
}
