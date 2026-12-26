//! A simultaneous fan-out of reliable, private state can consume a shared
//! route before the node-wide egress sampler sees it. Use application ACKs
//! to trim replaceable positions temporarily. Never reorder or discard a
//! private frame, change a combat event, or slow the simulation clock.

const MIN_PEERS: usize = 24;
const MIN_AGE_MS: u64 = 120;
const EXTRA_MS: u64 = 75;
const SAMPLE_WINDOW_MS: u64 = 4_000;
const EVIDENCE_MS: u64 = 600;
const HOLD_MS: u64 = 1_100;
const PROBE_MS: u64 = 900;

#[derive(Default)]
pub(super) struct Feedback {
    last: Option<u64>,
    floor: u64,
    since: u64,
    recent_min: u64,
    until: u64,
}

impl Feedback {
    pub(super) fn acknowledge(&mut self, first: u64, now: u64) {
        let Some(age) = now.checked_sub(first) else {
            return;
        };
        if self
            .last
            .is_none_or(|at| now.saturating_sub(at) >= SAMPLE_WINDOW_MS)
        {
            *self = Self {
                floor: age,
                last: Some(now),
                recent_min: age,
                since: now,
                until: 0,
            };
            return;
        }
        if self.last.is_some_and(|at| now < at) {
            return;
        }
        // Use two consecutive time buckets. A permanent RTT change
        // must eventually become the baseline even on a busy session.
        if now.saturating_sub(self.since) >= SAMPLE_WINDOW_MS {
            self.floor = self.recent_min;
            self.since = now;
            self.recent_min = age;
        }
        self.floor = self.floor.min(age);
        self.recent_min = self.recent_min.min(age);
        self.last = Some(now);
        if self.queueing(age) {
            self.until = now.saturating_add(EVIDENCE_MS);
        }
    }

    pub(super) fn retry_interval(&self, normal: u64, now: u64) -> u64 {
        // The ACK for a smaller subsequent message can reduce the retry
        // interval while the fan-out is still queued. Avoid duplicating
        // large frames during that short window. First sends are unaffected.
        if now < self.until {
            normal.max(400)
        } else {
            normal
        }
    }

    fn queueing(&self, age: u64) -> bool {
        age >= MIN_AGE_MS && age >= self.floor.saturating_add(EXTRA_MS)
    }

    fn delayed(&self, now: u64, first: Option<u64>) -> bool {
        if now < self.until {
            return true;
        }
        self.last
            .is_some_and(|at| now.saturating_sub(at) < SAMPLE_WINDOW_MS)
            && first.is_some_and(|at| self.queueing(now.saturating_sub(at)))
    }
}

#[derive(Default)]
pub(super) struct Shared {
    until: u64,
    probe_until: u64,
}

impl Shared {
    /// One vote per session regardless of the size of its private queue.
    pub(super) fn update<'a>(
        &mut self,
        now: u64,
        online: usize,
        samples: impl Iterator<Item = (&'a Feedback, Option<u64>)>,
    ) -> bool {
        if online < MIN_PEERS {
            *self = Self::default();
        } else if samples
            .filter(|(feedback, first)| feedback.delayed(now, *first))
            .nth(online.div_ceil(8) - 1)
            .is_some()
        {
            // Renewed pressure on the first recovery step means that
            // immediately returning to full detail would refill the queue.
            let retry = self.until <= now && now < self.probe_until;
            let hold = if retry { 3 * HOLD_MS } else { HOLD_MS };
            self.until = self.until.max(now.saturating_add(hold));
            self.probe_until = self.until.saturating_add(PROBE_MS);
        }
        now < self.until
    }

    pub(super) fn stride(&self, now: u64) -> u8 {
        if now < self.until {
            4
        } else if now < self.probe_until {
            2
        } else {
            1
        }
    }
}

// Only defer a contiguous suffix the application explicitly designated.
// A receipt ahead of it is offered immediately. A later urgent frame cancels
// a wait. Follow-up bulk updates inherit the original deadline.
const BULK_BYTES: usize = 640;
const BURST_BYTES: u64 = 12 * 1024;
const BYTES_PER_MS: u64 = 320;
// The ordinary window is determined by actual byte count. Only a
// backlog of about 112 KiB or more (e.g. mixed versions) can
// consume the entire window. This is not a fixed wait per update.
const MAX_DELAY_MS: u64 = 320;

pub(super) fn suffix(
    batch: &[super::PrivateDeltaEnvelope],
    eligible: impl Fn(&super::PrivateDeltaEnvelope) -> bool,
) -> Option<(usize, usize)> {
    let mut bytes = 0usize;
    let mut first = None;
    for (i, delta) in batch.iter().enumerate().rev() {
        if delta.flags != 0 || !eligible(delta) {
            break;
        }
        let len = delta.payload.len();
        bytes = bytes.saturating_add(len);
        if len >= BULK_BYTES {
            first = Some((i, bytes));
        }
    }
    first
}

#[derive(Default)]
pub(super) struct Bulk {
    ready: Vec<(u64, usize)>,
    next_ms: u64,
    cursor: usize,
}

impl Bulk {
    pub(super) fn retained_bytes(&self) -> usize {
        self.ready.capacity() * std::mem::size_of::<(u64, usize)>()
    }

    pub(super) fn begin_tick(&mut self) {
        // A map build can abort the previous dispatch before schedule().
        // Pending messages stay on the original session, never carry a
        // scheduling hint over to a replacement session for that account.
        self.ready.clear();
    }

    pub(super) fn stage(&mut self, account: u64, bytes: usize) {
        self.ready.push((account, bytes));
    }

    pub(super) fn schedule(&mut self, now: u64, mut release: impl FnMut(u64, u64)) {
        if self.ready.is_empty() {
            return;
        }
        let len = self.ready.len();
        // Split sustained waves fairly even if the host always traverses
        // accounts in the same order. Keep order inside each session.
        self.ready.rotate_left(self.cursor % len);
        // A half-turn puts the previous tail near the front. Use a
        // relatively prime step so everyone leads a repeating group.
        let step = if len % 2 == 0 {
            (len / 2 + 1) | 1
        } else {
            len.div_ceil(2)
        };
        self.cursor = self.cursor.wrapping_add(step);
        // Charge bytes instead of rounding each participant separately. An
        // oversized wave shares the full window rather than dumping the
        // whole remaining queue onto the wire at the deadline.
        let mut pending = self
            .next_ms
            .saturating_sub(now)
            .saturating_mul(BYTES_PER_MS);
        let before_last = self.ready[..len - 1]
            .iter()
            .fold(pending, |n, (_, size)| n.saturating_add(*size as u64));
        let pace = BYTES_PER_MS.max(
            before_last
                .saturating_sub(BURST_BYTES)
                .div_ceil(MAX_DELAY_MS),
        );
        for (account, bytes) in self.ready.drain(..) {
            let offset = pending.saturating_sub(BURST_BYTES).div_ceil(pace);
            release(account, now.saturating_add(offset.min(MAX_DELAY_MS)));
            pending = pending.saturating_add(bytes as u64);
        }
        let carry = pending
            .div_ceil(pace)
            .min(MAX_DELAY_MS + BURST_BYTES / BYTES_PER_MS);
        self.next_ms = now.saturating_add(carry);
    }
}

#[cfg(test)]
mod tests {
    use super::super::{PeerPrivateStream, UnackedPrivateDelta};
    use super::*;

    #[test]
    fn stable_distant_clients_and_rebased_links_do_not_trigger_queue_pressure() {
        let mut f = Feedback::default();
        for at in (0..12_000).step_by(450) {
            f.acknowledge(at, at + 400);
            assert!(!f.delayed(at + 850, Some(at + 400)));
        }
        let mut f = Feedback::default();
        f.acknowledge(0, 40);
        f.acknowledge(10_000, 10_310);
        assert!(!f.delayed(10_370, None));
        // A longer but stable route supersedes the old minimum.
        for at in (11_000..22_000).step_by(400) {
            f.acknowledge(at, at + 460);
        }
        assert!(!f.delayed(22_100, None));
    }

    #[test]
    fn one_vote_per_established_peer_and_bounded_recovery() {
        let mut f = Feedback::default();
        assert!(!f.delayed(800, Some(10)));
        f.acknowledge(0, 50);
        assert!(!f.delayed(147, Some(50)));
        assert!(f.delayed(250, Some(50)));
        let mut shared = Shared::default();
        let sample = || (&f, Some(50));
        assert!(!shared.update(250, 23, (0..23).map(|_| sample())));
        assert!(!shared.update(250, 100, (0..12).map(|_| sample())));
        assert!(shared.update(250, 100, (0..13).map(|_| sample())));
        assert!(shared.update(250 + HOLD_MS - 1, 100, std::iter::empty()));
        assert!(!shared.update(250 + HOLD_MS, 100, std::iter::empty()));
        f.acknowledge(50, 260);
        assert!(f.delayed(260, None));
        assert!(!f.delayed(260 + EVIDENCE_MS, None));
    }

    #[test]
    fn a_probe_can_back_off_without_throttling_an_idle_room() {
        let mut shared = Shared::default();
        let mut f = Feedback::default();
        f.acknowledge(0, 40);
        let charge = |control: &mut Shared, now: u64| {
            assert!(control.update(now, 32, (0..4).map(|_| (&f, Some(now - 190)))));
        };
        charge(&mut shared, 200);
        assert_eq!(shared.stride(200), 4);
        let probe = 200 + HOLD_MS;
        assert_eq!(shared.stride(probe), 2);
        charge(&mut shared, probe + 150);
        assert_eq!(shared.stride(probe + 2 * HOLD_MS), 4);
        assert_eq!(shared.stride(probe + 150 + 3 * HOLD_MS + PROBE_MS), 1);
        assert!(!shared.update(probe + 200, 2, std::iter::empty()));
        assert_eq!(shared.stride(probe + 200), 1);
    }

    #[test]
    fn only_explicit_bulk_suffixes_can_wait() {
        use super::super::PrivateDeltaEnvelope;
        let packet = |channel, flags, len| PrivateDeltaEnvelope {
            channel,
            flags,
            payload: vec![0; len],
        };
        let eligible = |p: &PrivateDeltaEnvelope| p.channel == 2;
        let mut v = vec![packet(5, 0, 5), packet(2, 0, 810), packet(2, 0, 80)];
        assert_eq!(suffix(&v, eligible), Some((1, 890)));
        assert_eq!(suffix(&v, |_| false), None);
        v.push(packet(7, 0, 4));
        assert_eq!(suffix(&v, eligible), None);
        v.push(packet(
            2,
            infinite_protocol::bundle::PRIVATE_FLAG_SNAPSHOT,
            4_000,
        ));
        assert_eq!(suffix(&v, eligible), None);
        v.push(packet(2, 0, 110));
        assert_eq!(suffix(&v, eligible), None);
    }

    #[test]
    fn previous_tick_hints_cannot_leak_across_reattachment() {
        let mut b = Bulk::default();
        b.begin_tick();
        b.stage(42, 65_536);
        // A fallible map update aborted dispatch. The old session is gone.
        b.begin_tick();
        b.stage(7, 900);
        let mut sent = Vec::new();
        b.schedule(500, |id, at| sent.push((id, at)));
        assert_eq!(sent, [(7, 500)]);
    }

    #[test]
    fn short_waves_are_free_and_sustained_waves_rotate_with_a_hard_stop() {
        let mut b = Bulk::default();
        for account in 1..=6 {
            b.stage(account, 900);
        }
        let mut n = 0;
        b.schedule(500, |_, time| {
            assert_eq!(time, 500);
            n += 1;
        });
        assert_eq!(n, 6);
        let mut leaders = std::collections::BTreeSet::new();
        for wave in 1..=10 {
            let start = 1000 * wave;
            for account in 0..10 {
                b.stage(account, 16_384);
            }
            let mut latest = start;
            let mut who = std::collections::BTreeSet::new();
            b.schedule(start, |account, time| {
                if time == start {
                    leaders.insert(account);
                }
                assert!((latest..=start + MAX_DELAY_MS).contains(&time));
                latest = time;
                assert!(who.insert(account));
            });
            assert_eq!(who.len(), 10);
            assert_eq!(latest, start + MAX_DELAY_MS);
        }
        assert_eq!(leaders.len(), 10);
        assert!(b.ready.is_empty());
    }

    #[test]
    fn oversized_waves_consume_the_window_without_a_cliff_or_lingering_debt() {
        let mut b = Bulk::default();
        for account in 0..84 {
            b.stage(account, 3_500);
        }
        let mut bins = [0; 4];
        b.schedule(1000, |_, at| {
            let delay = at.checked_sub(1000).unwrap();
            assert!(delay <= MAX_DELAY_MS);
            bins[((delay * 4) / (MAX_DELAY_MS + 1)) as usize] += 1;
        });
        assert!(bins.iter().all(|n| (14..=30).contains(n)), "{bins:?}");
        b.stage(91, 5000);
        b.schedule(2000, |_, time| assert_eq!(time, 2000));
        // Never wrap release times, even for saturated byte counters or clocks.
        for account in 0..5 {
            b.stage(account, usize::MAX);
        }
        let mut last = u64::MAX - 10;
        b.schedule(last, |_, at| {
            assert!(at >= last);
            last = at;
        });
        assert_eq!(last, u64::MAX);
    }

    #[test]
    fn wait_is_before_sequence_assignment_and_does_not_hide_retries_or_reorder() {
        use super::super::{BattleVisibility, PrivateDeltaEnvelope, ViewRect};
        use tokio::sync::mpsc;
        let mut stream = PeerPrivateStream::new(1, 7);
        let mut visibility = BattleVisibility::new(7, 1).unwrap();
        let (tx, mut rx) = mpsc::channel(1);
        let (conn, _) = visibility
            .attach(
                ViewRect {
                    min: Default::default(),
                    max: Default::default(),
                },
                tx,
            )
            .unwrap();
        let offer = || PrivateDeltaEnvelope {
            channel: 2,
            flags: 0,
            payload: vec![7; 1024],
        };
        let urgent = || PrivateDeltaEnvelope {
            channel: 3,
            flags: 0,
            payload: vec![1],
        };
        stream.queue_envelope(urgent()).unwrap();
        stream.pump_outbound(conn, &mut visibility, 0);
        let first = rx.try_recv().unwrap();
        stream.queue_envelope(offer()).unwrap();
        stream.release_ms = 320;
        stream.pump_outbound(conn, &mut visibility, 200);
        assert_eq!(rx.try_recv().unwrap(), first);
        assert_eq!(stream.next_seq, 2);
        stream.acknowledge(7, 2, 215);
        assert_eq!(stream.acked_seq, 0);
        stream.acknowledge(7, 1, 220);
        stream.pump_outbound(conn, &mut visibility, 225);
        assert!(rx.try_recv().is_err());
        // A new urgent reply cancels the delay, but cannot overtake the
        // offer. Even the full writer's unsent tail cannot be retired.
        stream.queue_envelope(urgent()).unwrap();
        stream.pump_outbound(conn, &mut visibility, 230);
        assert!(rx.try_recv().unwrap().len() > 1024);
        stream.acknowledge(7, 3, 235);
        assert_eq!(stream.acked_seq, 1);
        stream.pump_outbound(conn, &mut visibility, 240);
        assert!(rx.try_recv().unwrap().len() < 1024);
        stream.acknowledge(7, 3, 250);
        assert!(stream.unacked.is_empty());
        assert!(stream.pending.is_empty());
        stream.queue_envelope(offer()).unwrap();
        stream.release_ms = 400;
        stream.enqueue(offer(), true).unwrap();
        stream.pump_outbound(conn, &mut visibility, 399);
        assert!(rx.try_recv().is_err());
        assert_eq!(stream.release_ms, 400);
        stream.pump_outbound(conn, &mut visibility, 400);
        assert!(rx.try_recv().unwrap().len() > 1024);
        stream.pump_outbound(conn, &mut visibility, 401);
        assert!(rx.try_recv().unwrap().len() > 1024);
        stream.acknowledge(7, 5, 420);
        assert!(stream.unacked.is_empty());
        stream.queue_envelope(offer()).unwrap();
        stream.release_ms = 800;
        let mut baseline = offer();
        baseline.flags = infinite_protocol::bundle::PRIVATE_FLAG_SNAPSHOT;
        stream.enqueue(baseline, true).unwrap();
        assert_eq!(stream.release_ms, 0);
    }

    #[test]
    fn a_slow_delivery_does_not_permanently_slow_retries() {
        let mut f = Feedback::default();
        f.acknowledge(0, 25);
        f.acknowledge(25, 200);
        assert_eq!(f.retry_interval(200, 205), 400);
        assert_eq!(f.retry_interval(700, 205), 700);
        assert_eq!(f.retry_interval(200, 200 + EVIDENCE_MS), 200);
    }
    #[test]
    fn only_delivered_in_order_receipts_contribute_samples() {
        let mut stream = PeerPrivateStream::new(1, 9);
        stream.next_seq = 3;
        for seq in 1..3 {
            stream.unacked.push_back(UnackedPrivateDelta {
                seq,
                first_sent_ms: (seq == 1).then_some(10),
                last_sent_ms: (seq == 1).then_some(10),
                wire: vec![],
            });
        }
        stream.acknowledge(9, 1, 60);
        stream.acknowledge(9, 1, 800);
        stream.acknowledge(9, 2, 800);
        assert_eq!(stream.acked_seq, 1);
        let tail = stream.unacked.back_mut().unwrap();
        tail.first_sent_ms = Some(90);
        tail.last_sent_ms = Some(750);
        stream.acknowledge(18, 2, 800);
        stream.acknowledge(9, 3, 800);
        assert!(!stream.feedback.delayed(800, None));
        stream.acknowledge(9, 2, 800);
        assert!(stream.feedback.delayed(800, None));
        assert!(stream.unacked.is_empty());
        assert_eq!(stream.acked_seq, 2);
    }
}
