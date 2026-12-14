//! Per-session ACK history. Only local send times and matching, channel-specific
//! acknowledgements are used. Packet formats and simulation baselines are unchanged.
use infinite_protocol::{battle, bundle::CombinedAck, state_delta::sent_identity};
use std::collections::VecDeque;

type Key = (u64, u64);
const TTL: u64 = 3000;
const CAP: usize = 32;

#[derive(Default, Clone, Copy)]
pub(super) struct Keys {
    owner: Option<Key>,
    motion: Option<Key>,
}

impl Keys {
    pub fn include(&mut self, frame: &[u8]) {
        if frame.starts_with(b"IS\x03") {
            self.motion = pair(frame);
        } else if frame.starts_with(b"NB01") {
            if let Ok(battle::ServerFrame::Owner(_, inner)) = battle::decode_server(frame) {
                self.owner = sent_identity(inner);
            }
        }
    }

    fn ack(frame: &[u8]) -> Option<Self> {
        if frame.starts_with(b"IACK") {
            let ack = CombinedAck::decode(frame).ok()?;
            Some(Self {
                owner: ack.owner_ack.map(|(epoch, tick, _)| (epoch, tick)),
                motion: ack.motion_ia_seq.map(|seq| (ack.stream_id, seq)),
            })
        } else if frame.len() == 20 && frame.starts_with(b"IA\x01\0") {
            Some(Self { motion: pair(frame), owner: None })
        } else if frame.starts_with(b"NB01\x03") {
            let (epoch, tick, _) = battle::decode_ack(frame).ok()?;
            Some(Self { owner: Some((epoch, tick)), motion: None })
        } else {
            None
        }
    }

    fn matches(&self, ack: &Self) -> bool {
        (self.owner.is_some() && self.owner == ack.owner)
            || (self.motion.is_some() && self.motion == ack.motion)
    }

    pub fn merge(&mut self, keys: Self) {
        self.owner = self.owner.or(keys.owner);
        self.motion = self.motion.or(keys.motion);
    }

    pub fn empty(&self) -> bool { self.owner.is_none() && self.motion.is_none() }
}

fn pair(frame: &[u8]) -> Option<Key> {
    let stream = u64::from_le_bytes(frame.get(4..12)?.try_into().ok()?);
    let seq = u64::from_le_bytes(frame.get(12..20)?.try_into().ok()?);
    (stream != 0 && seq != 0).then_some((stream, seq))
}

struct Sent {
    keys: Keys,
    at: u64,
    datagram: bool,
}

#[derive(Default)]
struct Estimate {
    mean: u64,
    deviation: u64,
    at: u64,
    count: u8,
}

impl Estimate {
    fn fresh(&self, now: u64) -> bool { self.count > 0 && now.saturating_sub(self.at) <= TTL }

    fn add(&mut self, now: u64, ms: u64) {
        if !self.fresh(now) {
            self.mean = ms;
            self.deviation = 0;
            self.count = 1;
        } else {
            self.deviation = (3 * self.deviation + self.mean.abs_diff(ms) + 2) / 4;
            self.mean = (7 * self.mean + ms + 4) / 8;
            self.count = self.count.saturating_add(1);
        }
        self.at = now;
    }

    fn margin(&self) -> u64 {
        80.max(self.mean / 2).max(2 * self.deviation)
    }
}

#[derive(Default)]
pub(super) struct Timing {
    history: VecDeque<Sent>,
    newest: Keys,
    stream: Estimate,
    datagram: Estimate,
    comparison: Option<u64>,
    slow_since: Option<u64>,
    slow_samples: u8,
}

impl Timing {
    pub fn sent(&mut self, keys: Keys, datagram: bool, now: u64) {
        if keys.empty() { return; }
        while self.history.front().is_some_and(|s| now.saturating_sub(s.at) > TTL)
            || self.history.len() >= CAP { self.history.pop_front(); }
        // Re-used sequence numbers cannot supply a new timing sample, even
        // across cooldowns. Keep a fresh owner in the same batch eligible.
        let mut keys = keys;
        for (key, newest, owner) in [
            (&mut keys.motion, &mut self.newest.motion, false),
            (&mut keys.owner, &mut self.newest.owner, true),
        ] {
            if let Some((id, seq)) = *key {
                if newest.is_some_and(|(prior, n)| id == prior && seq <= n) {
                    for old in self.history.iter_mut().rev() {
                        let slot = if owner { &mut old.keys.owner } else { &mut old.keys.motion };
                        if *slot == *key { *slot = None; break; }
                    }
                    *key = None;
                } else {
                    *newest = *key;
                }
            }
        }
        if !keys.empty() { self.history.push_back(Sent { keys, at: now, datagram }); }
    }

    // Consume one actual batch once, even when two subframes share an ACK.
    pub fn receipt(&mut self, plain: &[u8], datagram: bool, now: u64) -> Option<u64> {
        let ack = Keys::ack(plain)?;
        if ack.empty() { return None; }
        let index = self.history.iter().rposition(|s| s.datagram == datagram && s.keys.matches(&ack))?;
        let sent = self.history.remove(index)?;
        let age = now.checked_sub(sent.at)?;
        if age > TTL { return None; }
        if datagram { self.datagram.add(now, age); }
        else { self.stream.add(now, age); }
        Some(age)
    }

    // Compare like-for-like motion receipts. If the stream is not carrying
    // motion, occasionally route one normal candidate there, without a copy.
    pub fn reliable_is_timely(&self, now: u64) -> bool {
        self.stream.fresh(now) && self.stream.count >= 2
            && self.stream.mean + 2 * self.stream.deviation <= 150
    }

    pub fn compare(&mut self, now: u64, sparse: bool) -> bool {
        let d = &self.datagram;
        if !d.fresh(now) || d.count < 4 || (!sparse && d.mean < 180) { return false; }
        if self.stream.fresh(now) && self.stream.count >= 2
            && now.saturating_sub(self.stream.at) < 1500 { return false; }
        if self.comparison.is_some_and(|at| now.saturating_sub(at) < 500) { return false; }
        self.comparison = Some(now);
        true
    }

    pub fn worse(&self, now: u64, age: u64) -> bool {
        let s = &self.stream;
        s.fresh(now) && s.count >= 2 && age >= 180 && age > s.mean + s.margin()
    }

    pub fn persistently_slow(&mut self, now: u64, age: u64) -> bool {
        if self.slow_since.is_some_and(|start| now.saturating_sub(start) > TTL) {
            self.slow_since = None;
            self.slow_samples = 0;
        }
        if !self.worse(now, age) || self.datagram.mean < 180 {
            self.slow_samples = 0;
            self.slow_since = None;
            return false;
        }
        self.slow_samples = self.slow_samples.saturating_add(1);
        let first = *self.slow_since.get_or_insert(now);
        self.slow_samples >= 4 && now.saturating_sub(first) >= 500
    }

    pub fn reset_datagrams(&mut self) {
        self.history.retain(|s| !s.datagram);
        self.datagram = Estimate::default();
        self.slow_since = None;
        self.slow_samples = 0;
    }
}
