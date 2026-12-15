//! Evidence must come from a completed transport handshake. Neither raw
//! connection volume nor a failed retry can suspend a source by itself.
use super::{Duration, HashMap, IngressStats, Instant, IpAddr, VecDeque};
use std::collections::BTreeSet;

const WATCH: Duration = Duration::from_secs(30);
const MIN_SPAN: Duration = Duration::from_secs(2);
const PAUSE: Duration = Duration::from_secs(60);
const RECENT: Duration = Duration::from_secs(60);
const STRIKES: u8 = 8;
const MAX_TRACKED: usize = 4096;

struct Record {
    until: Instant,
    strikes: u8,
    suspended: bool,
}

#[derive(Default)]
pub(super) struct Protection {
    records: HashMap<IpAddr, Record>,
    expiry: BTreeSet<(Instant, IpAddr)>,
    // One bucket per second, independent of the number of refusals.
    refusals: VecDeque<(Instant, u64)>,
    last_sample: Option<Instant>,
    busy: u8,
    clear: u8,
}

impl Protection {
    pub(super) fn expire(&mut self, now: Instant, stats: &mut IngressStats) {
        while let Some(&(until, key)) = self.expiry.first() {
            if until > now { break; }
            self.expiry.pop_first();
            if self.records.remove(&key).expect("tracked source").suspended {
                stats.suspended -= 1;
            }
        }
        while self.refusals.front().is_some_and(|(at, _)| now.duration_since(*at) >= RECENT) {
            stats.recent_rejections -= self.refusals.pop_front().unwrap().1;
        }
    }

    pub(super) fn refuse(&mut self, now: Instant, stats: &mut IngressStats) {
        self.expire(now, stats);
        if self.refusals.back().is_none_or(|(at, _)| now.duration_since(*at) >= Duration::from_secs(1)) {
            self.refusals.push_back((now, 0));
        }
        self.refusals.back_mut().unwrap().1 += 1;
        stats.recent_rejections += 1;
    }

    pub(super) fn blocked(&self, key: IpAddr) -> bool {
        self.records.get(&key).is_some_and(|r| r.suspended)
    }

    pub(super) fn strike(&mut self, now: Instant, key: IpAddr, stats: &mut IngressStats) {
        self.expire(now, stats);
        if let Some(record) = self.records.get_mut(&key) {
            // A delayed reply from an already open socket cannot extend a ban.
            if record.suspended { return; }
            record.strikes = record.strikes.saturating_add(1);
            if record.strikes >= STRIKES && now.duration_since(record.until - WATCH) >= MIN_SPAN {
                self.expiry.remove(&(record.until, key));
                record.until = now + PAUSE;
                record.suspended = true;
                self.expiry.insert((record.until, key));
                stats.suspended += 1;
                stats.suspensions += 1;
            }
        } else if self.records.len() < MAX_TRACKED {
            let until = now + WATCH;
            self.records.insert(key, Record { until, strikes: 1, suspended: false });
            self.expiry.insert((until, key));
        } else {
            // Never evict an active suspension or deny an unrelated player
            // to make space. The original connection limits still apply.
            stats.untracked += 1;
        }
    }

    pub(super) fn observe(&mut self, now: Instant, pressure: bool, stats: &mut IngressStats) {
        if let Some(last) = self.last_sample {
            let gap = now.duration_since(last);
            if gap < Duration::from_secs(1) { return; }
            if gap >= Duration::from_secs(3) {
                self.busy = 0;
                self.clear = 0;
            }
        }
        self.last_sample = Some(now);
        self.expire(now, stats);
        if pressure {
            self.clear = 0;
            self.busy = self.busy.saturating_add(1);
            if self.busy >= 3 && !stats.reduced {
                stats.reduced = true;
                stats.reductions += 1;
            }
        } else {
            self.busy = 0;
            self.clear = self.clear.saturating_add(1);
            if self.clear >= 10 { stats.reduced = false; }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{Gate, source};
    use crate::cluster_edge::EdgeAdmissionError;
    use infinite_cluster::TicketVerifyError;

    #[test]
    fn suspension_is_local_fixed_and_does_not_poison_future_admissions() {
        let start = Instant::now();
        let gate = Gate::new(512);
        let mut state = gate.0.lock().unwrap();
        let key = "192.0.2.1".parse().unwrap();
        let other = "192.0.2.2".parse().unwrap();
        let at = |s| start + Duration::from_secs(s);
        let mut report = |now| {
            let super::super::State { protection, stats, .. } = &mut *state;
            protection.strike(now, key, stats);
        };
        for _ in 0..STRIKES { report(start); }
        assert!(state.accept(at(1), Some(key)));
        state.release(key, true);
        let super::super::State { protection, stats, .. } = &mut *state;
        protection.strike(at(2), key, stats);
        protection.strike(at(30), key, stats);
        assert!(!state.accept(at(61), Some(key)));
        assert!(state.accept(at(61), Some(other)));
        assert_eq!((state.stats.suspended, state.stats.suspensions, state.stats.rejected_suspended), (1, 1, 1));
        assert!(state.accept(at(62), Some(key)));
        assert_eq!((state.stats.suspended, state.stats.recent_rejections), (0, 1));
        assert!(state.accept(at(121), None));
        assert_eq!(state.stats.recent_rejections, 0);
    }

    #[test]
    fn capacity_expiry_and_private_proxies_cannot_suspend_players() {
        let gate = Gate::new(512);
        let proxy = "10.0.0.2".parse().unwrap();
        let ip = "192.0.2.2".parse().unwrap();
        for _ in 0..32 {
            let pending = gate.open(ip, proxy).unwrap();
            for error in [
                EdgeAdmissionError::NodeNotAcceptingNewWorkloads,
                EdgeAdmissionError::Ticket(TicketVerifyError::Expired),
                EdgeAdmissionError::Ticket(TicketVerifyError::WrongNode),
                EdgeAdmissionError::EpochMismatch, EdgeAdmissionError::RoomFull,
                EdgeAdmissionError::UnknownLease,
            ] { pending.denied(&error); }
            gate.open(proxy, proxy).unwrap().denied(&EdgeAdmissionError::Ticket(TicketVerifyError::InvalidSignature));
            gate.rate_disconnect(source(proxy, true));
            gate.full();
        }
        assert!(gate.0.lock().unwrap().protection.records.is_empty());
        assert_eq!(gate.stats().invalid_signatures, 32);
        assert_eq!(gate.stats().rate_disconnects, 32);
        gate.open(ip, proxy).unwrap().denied(&EdgeAdmissionError::Ticket(TicketVerifyError::InvalidSignature));
        gate.rate_disconnect(Some(ip));
        assert_eq!(gate.0.lock().unwrap().protection.records[&ip].strikes, 2);
    }

    #[test]
    fn watch_records_are_bounded_and_expire_without_more_violations() {
        let mut p = Protection::default();
        let mut s = IngressStats::default();
        let now = Instant::now();
        for i in 0..MAX_TRACKED+10 {
            p.strike(now, IpAddr::from((i as u32).to_be_bytes()), &mut s);
        }
        assert_eq!((p.records.len(),p.expiry.len(),s.untracked), (MAX_TRACKED, MAX_TRACKED, 10));
        p.observe(now + WATCH, false, &mut s);
        assert!(p.records.is_empty() && p.expiry.is_empty());
    }

    #[test]
    fn require_sustained_pressure_and_independent_recovery_samples() {
        let mut p = Protection::default();
        let mut s = IngressStats { opens_per_second: 512, ..Default::default() };
        let now = Instant::now();
        let at = |n| now + Duration::from_secs(n);
        for n in [0,0,1,6,7] { p.observe(at(n), true, &mut s); }
        assert_eq!(s.current_limit(),512);
        p.observe(at(8), true, &mut s);
        assert_eq!(s.current_limit(),256);
        for n in 9..18 { p.observe(at(n), false, &mut s); }
        assert!(s.reduced);
        p.observe(at(18), true, &mut s);
        for n in 19..29 {
            p.refuse(at(n), &mut s);
            p.observe(at(n), false, &mut s);
        }
        assert_eq!((s.current_limit(),s.reductions,s.recent_rejections), (512,1,10));
    }
}
