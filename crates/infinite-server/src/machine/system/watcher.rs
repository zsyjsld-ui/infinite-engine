//! One bounded sampler per process, shared by the active hosts. Never do
//! procfs reads on an executor or on a map worker. The last host owns its lifetime.
use super::{Interval, Protection, Reading};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

#[derive(Default, Clone, Copy)]
pub(crate) struct Snapshot {
    pub mean: Reading,
    pub latest: Interval,
    pub protection: Protection,
    pub tx_peak: Option<u32>,
    pub steal_peak: Option<u32>,
    pub retries_peak: Option<u64>,
}

pub(crate) type Lease = Arc<Mutex<Option<(Instant, Snapshot)>>>;
static SOURCE: Mutex<Weak<Mutex<Option<(Instant, Snapshot)>>>> = Mutex::new(Weak::new());

pub(crate) fn snapshot() -> Option<Snapshot> {
    let feed = SOURCE.lock().unwrap().upgrade()?;
    let (at, value) = (*feed.lock().unwrap())?;
    (at.elapsed() < Duration::from_millis(750)).then_some(value)
}

#[cfg(any(not(target_os = "linux"), test))]
pub(crate) fn lease() -> Option<Lease> { None }

#[cfg(all(target_os = "linux", not(test)))]
pub(crate) fn lease() -> Option<Lease> {
    let mut current = SOURCE.lock().unwrap();
    if let Some(feed) = current.upgrade() { return Some(feed); }
    let feed = Arc::new(Mutex::new(None));
    let weak = Arc::downgrade(&feed);
    std::thread::Builder::new().name("uplink-sample".into()).spawn(move || {
        let mut history = sampler::History::default();
        let origin = Instant::now();
        while weak.strong_count() > 0 {
            let read = |path| std::fs::read_to_string(path).unwrap_or_default();
            let raw = super::linux::Counters::parse(
                &read("/proc/stat"), &read("/proc/net/route"), &read("/proc/net/dev")
            ).tcp(&read("/proc/net/snmp"));
            let at = Instant::now();
            let ceiling = crate::machine::process().raw_status().ceiling_kbps;
            let value = history.push(origin.elapsed().as_millis() as u64, raw, ceiling);
            if let Some(slot) = weak.upgrade() {
                *slot.lock().unwrap() = value.map(|v| (at, v));
            } else { break; }
            std::thread::sleep(Duration::from_millis(200));
        }
    }).ok()?;
    *current = Arc::downgrade(&feed);
    Some(feed)
}

#[cfg(any(target_os = "linux", test))]
mod sampler {
    use super::super::{linux::Counters, pressure::Tracker, Interval};
    use super::Snapshot;
    use std::collections::VecDeque;

    #[derive(Default)]
    pub(super) struct History {
        raw: VecDeque<(u64, Counters)>,
        recent: VecDeque<(u64, Interval)>,
        tracker: Tracker,
    }

    impl History {
        pub(super) fn push(&mut self, now: u64, raw: Counters, ceiling: u32) -> Option<Snapshot> {
            if self.raw.back().is_some_and(|(last, _)| !(100..=500).contains(&now.saturating_sub(*last))) {
                *self = Self::default();
            }
            let Some((last, prev)) = self.raw.back() else {
                self.raw.push_back((now, raw));
                return None;
            };
            let latest = raw.interval(prev, now - last);
            // Admission keeps its longer window. Never feed a short burst
            // or the resulting protection back into the entry controller.
            let mean = self.raw.iter().rev().find(|(t, _)| now - t >= 1000)
                .map(|(t, sample)| raw.delta(sample, now - t)).unwrap_or_default();
            self.raw.push_back((now, raw));
            while self.raw.front().is_some_and(|(t, _)| now - t >= 1000) { self.raw.pop_front(); }
            self.recent.push_back((now, latest));
            while self.recent.front().is_some_and(|(t, _)| now - t >= 5000) { self.recent.pop_front(); }
            Some(Snapshot {
                mean, latest,
                protection: self.tracker.sample(now, latest, ceiling),
                tx_peak: self.recent.iter().filter_map(|(_, s)| s.tx).max(),
                steal_peak: self.recent.iter().filter_map(|(_, s)| s.steal).max(),
                retries_peak: self.recent.iter().filter_map(|(_, s)| s.tcp.map(|t| t.1)).max(),
            })
        }
    }

    #[test]
    fn peak_does_not_become_a_sustained_admission_limit() {
        let raw = |ticks, bytes| Counters::parse(
            &format!("cpu {ticks} 0 0 {ticks} 0 0 0 0"),
            "eth0 00000000 0 0003 0 0 10 00000000",
            &format!("eth0: 0 0 0 0 0 0 0 0 {bytes}"),
        );
        let mut h = History::default();
        assert!(h.push(0, raw(0, 0), 4400).is_none());
        let first = h.push(200, raw(10, 150_000), 4400).unwrap();
        assert!(first.protection.burst);
        assert_eq!(first.mean.tx, None);
        for i in 2..=27 {
            let s = h.push(i * 200, raw(i * 10, 150_000), 4400).unwrap();
            if i == 5 { assert_eq!(s.mean.tx, Some(1200)); }
            if i >= 6 { assert_eq!(s.mean.tx, Some(0)); }
            assert_eq!(s.tx_peak, Some(if i < 26 { 6000 } else { 0 }));
        }
        assert!(h.push(7000, raw(360, 300_000), 4400).is_none());
        assert_eq!(h.push(7200, raw(370, 300_000), 4400).unwrap().mean.cpu, None);
    }
}
