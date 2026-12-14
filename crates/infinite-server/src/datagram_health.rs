//! A path belongs to one authenticated session. No extra probe packets are generated.
use infinite_protocol::bundle;
mod timing;
use timing::{Keys, Timing};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Transition { None, Slower, Recovered }

const ACK_GRACE_MS: u64 = 1200;
// A further loss after a skipped sample can leave the client without
// an authoritative position for several hundred milliseconds.
const SPARSE_OWNER_MS: u64 = 150;
const MIN_COOLDOWN_MS: u64 = 8000;
const MAX_COOLDOWN_MS: u64 = 60_000;

#[derive(Default)]
pub(crate) struct DatagramHealth {
    last_owner_ms: Option<u64>,
    pending_since: Option<u64>,
    sent: u32,
    window_start: Option<u64>,
    attempts: u32,
    progress: u32,
    retry_at: Option<u64>,
    cooldown_ms: u64,
    timing: Timing,
    confirming: bool,
}

impl DatagramHealth {
    /// The first owner snapshot completes admission. An idle client could
    /// otherwise wait another second for a replacement after a single loss.
    /// Keep it on the welcome stream, even inside a compressed worker batch.
    pub fn split(
        &mut self,
        packet: Vec<u8>,
        max_datagram: usize,
        now: u64,
    ) -> Result<(bundle::SplitFrames, bool), bundle::BundleError> {
        let mut last_owner = self.last_owner_ms;
        let mut fallback = false;
        let mut eligible = Keys::default();
        let mut reliable = Keys::default();
        let sparse = std::cell::Cell::new(false);
        // Before the normal loss detector takes over, keep a paired action
        // receipt with its combat events when datagram ACKs are overdue.
        let delayed = self.pending_since.is_some_and(|start| {
            (SPARSE_OWNER_MS..ACK_GRACE_MS).contains(&now.saturating_sub(start))
        });
        let combat = std::cell::Cell::new(false);
        let owner = std::cell::Cell::new(false);
        let parts = bundle::split_for_datagram(
            packet,
            |frame| {
                // IC v1..v9 carry the event count after the vital-state count.
                if delayed && frame.len() >= 40 && frame.starts_with(b"IC")
                    && (1..=9).contains(&frame[2]) && frame[38..40] != [0, 0]
                {
                    combat.set(true);
                }
                if !crate::webtransport_gateway::is_unreliable_motion_subframe(frame) {
                    return false;
                }
                if frame.starts_with(b"NB01") {
                    owner.set(true);
                    let Some(last) = last_owner.replace(now) else {
                        reliable.include(frame);
                        return false; // First owner stays with the welcome.
                    };
                    if now.saturating_sub(last) >= SPARSE_OWNER_MS {
                        sparse.set(true);
                    }
                }
                eligible.include(frame);
                true
            },
            |size| {
                // Keep the sparse owner and its coalesced motion together on
                // the stream. Splitting would add another envelope and packet
                // at the exact moment the link is already falling behind.
                if sparse.get() || (combat.get() && owner.get())
                    || max_datagram < 96 || size + 36 > max_datagram
                {
                    return false;
                }
                let sparse_acks = self.attempts >= 12 && self.progress.saturating_mul(2) < self.attempts;
                if self.retry_at.is_none() && self.timing.compare(now, sparse_acks) {
                    return false;
                }
                fallback = !self.try_send(now);
                !fallback
            },
        )?;
        if parts.datagram.is_some() {
            self.timing.sent(eligible, true, now);
        } else {
            reliable.merge(eligible);
        }
        self.timing.sent(reliable, false, now);
        self.last_owner_ms = last_owner;
        Ok((parts, fallback))
    }

    // Reserve a datagram only for a real MTU-sized motion candidate.
    // During recovery, allow one candidate through and stream the rest until ACK.
    pub fn try_send(&mut self, now: u64) -> bool {
        if let Some(deadline) = self.retry_at {
            if now < deadline {
                return false;
            }
        }
        if let Some(start) = self.pending_since {
            let probing = self.retry_at.is_some();
            if (probing || self.sent >= 3) && now.saturating_sub(start) >= ACK_GRACE_MS {
                self.failed(now);
                return false;
            }
            if probing {
                return false;
            }
        }
        // Intermittent success can mask severe shaping. Require both a
        // full observation period and enough traffic to avoid classifying idle peers.
        if now.saturating_sub(*self.window_start.get_or_insert(now)) >= 3000 {
            let scarce = self.progress.saturating_mul(5) < self.attempts;
            let better_stream = self.progress.saturating_mul(2) < self.attempts
                && self.timing.reliable_is_timely(now);
            if self.attempts >= 24 && (scarce || better_stream) {
                self.failed(now);
                return false;
            }
            self.window_start = Some(now);
            self.attempts = 0;
            self.progress = 0;
        }
        self.attempts = self.attempts.saturating_add(1);
        self.pending_since.get_or_insert(now);
        self.sent = self.sent.saturating_add(1);
        true
    }

    pub fn failed(&mut self, now: u64) {
        self.timing.reset_datagrams();
        self.confirming = false;
        self.cooldown_ms = (self.cooldown_ms * 2).clamp(MIN_COOLDOWN_MS, MAX_COOLDOWN_MS);
        self.retry_at = Some(now.saturating_add(self.cooldown_ms));
        self.window_start = None;
        self.attempts = 0;
        self.progress = 0;
        self.pending_since = None;
        self.sent = 0;
    }

    // Both channels are authenticated before this call. Stream feedback
    // supplies a baseline, never a datagram success.
    pub fn observe(&mut self, plain: &[u8], datagram: bool, now: u64) -> Transition {
        let Some(age) = self.timing.receipt(plain, datagram, now) else { return Transition::None; };
        if !datagram { return Transition::None; }
        if self.retry_at.is_some() {
            if self.pending_since.is_none() { return Transition::None; }
            if age >= ACK_GRACE_MS || self.timing.worse(now, age) {
                self.failed(now);
                return Transition::None;
            }
            self.pending_since = None;
            self.sent = 0;
            if !self.confirming {
                self.confirming = true;
                self.retry_at = Some(now.saturating_add(250));
                return Transition::None;
            }
            self.confirming = false;
            self.retry_at = None;
            self.cooldown_ms = 0;
            self.window_start = None;
            self.attempts = 0;
            self.progress = 0;
            return Transition::Recovered;
        }
        if self.timing.persistently_slow(now, age) {
            self.failed(now);
            return Transition::Slower;
        }
        self.progress = self.progress.saturating_add(1);
        self.pending_since = None;
        self.sent = 0;
        Transition::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use infinite_protocol::{battle, bundle::CombinedAck};

    pub(super) fn motion(seq: u64) -> Vec<u8> {
        let mut buf = b"IS\x03\0".to_vec();
        buf.extend_from_slice(&1u64.to_le_bytes());
        buf.extend_from_slice(&seq.to_le_bytes());
        buf
    }

    pub(super) fn ack(seq: u64) -> [u8; 20] {
        CombinedAck { stream_id: 1, motion_ia_seq: Some(seq), ..Default::default() }.ia_frame().unwrap()
    }

    pub(super) fn send(path: &mut DatagramHealth, seq: u64, now: u64) -> bool {
        path.split(motion(seq), 1100, now).unwrap().0.datagram.is_some()
    }

    #[test]
    fn initial_owner_uses_the_welcome_stream_and_frequent_updates_use_datagrams() {
        for kind in [129, 131] {
            let mut path = DatagramHealth::default();
            let owner = [b'N', b'B', b'0', b'1', kind, 0, 0, 0];
            let motion = b"IS\x03\x00";
            let welcome = b"NB01\x80\0\0\0";
            let (before, _) = path.split(welcome.to_vec(), 1100, 0).unwrap();
            assert_eq!(before.reliable.unwrap(), welcome);
            let packet = bundle::encode_coalesced_or_single(&[&owner[..], motion]).unwrap();
            let (first, fallback) = path.split(packet, 1100, 1).unwrap();
            assert!(!fallback);
            let frames = |wire: Vec<u8>| {
                let mut list = Vec::new();
                bundle::visit_coalesced_subframes::<bundle::BundleError, _>(&wire, |frame| {
                    list.push(frame.to_vec());
                    Ok(())
                }).unwrap();
                list
            };
            assert_eq!(frames(first.reliable.unwrap()), [owner.to_vec()]);
            assert_eq!(frames(first.datagram.unwrap()), [motion.to_vec()]);
            let (next, _) = path.split(owner.to_vec(), 1100, 2).unwrap();
            assert_eq!(next.datagram.unwrap(), owner);
            let mut reconnect = DatagramHealth::default();
            let (first, fallback) = reconnect.split(owner.to_vec(), 1100, 3).unwrap();
            assert_eq!(first.reliable.unwrap(), owner);
            assert!(!fallback);
            assert_eq!(reconnect.attempts, 0);
        }
    }

    #[test]
    fn sparse_owner_is_protected_without_spending_the_next_datagram_probe() {
        for kind in [129, 131] {
            let mut path = DatagramHealth::default();
            let owner = [b'N', b'B', b'0', b'1', kind, 0, 0, 0];
            let motion = b"IS\x03\x00";
            let batch = bundle::encode_coalesced_or_single(&[&owner[..], motion]).unwrap();
            path.split(owner.to_vec(), 1100, 0).unwrap();
            assert!(path.split(owner.to_vec(), 1100, 149).unwrap().0.datagram.is_some());
            path.failed(150);
            // An invalid packet cannot move the sampling clock.
            assert!(path.split(b"ITB1".to_vec(), 1100, 8100).is_err());
            let (protected, fallback) = path.split(owner.to_vec(), 1100, 8150).unwrap();
            assert_eq!(protected.reliable.unwrap(), owner);
            assert!(!fallback);
            assert_eq!(path.attempts, 0);
            let (parts, fallback) = path.split(batch.clone(), 1100, 8300).unwrap();
            assert!(!fallback);
            assert_eq!(parts.reliable.unwrap(), batch);
            assert!(parts.datagram.is_none());
            assert_eq!(path.attempts, 0);
            let (probe, _) = path.split(self::motion(2), 1100, 8350).unwrap();
            assert_eq!(probe.datagram.unwrap(), self::motion(2));
            assert_eq!(path.attempts, 1);
            let ack = CombinedAck { stream_id: 1, motion_ia_seq: Some(2), ..Default::default() };
            path.observe(&ack.ia_frame().unwrap(), true, 8370);
            assert!(path.split(owner.to_vec(), 1100, 8400).unwrap().0.datagram.is_none());
            assert!(send(&mut path, 3, 8620));
            assert_eq!(path.observe(&self::ack(3), true, 8650), Transition::Recovered);
        }
    }

    #[test]
    fn late_feedback_keeps_owner_with_events_without_blocking_recovery_probes() {
        for reverse in [false, true] {
            let mut path = DatagramHealth::default();
            let owner = b"NB01\x83\0\0\0";
            let mut combat = [0u8; 40];
            combat[..3].copy_from_slice(b"IC\x09");
            let batch = |ic: &[u8]| {
                let mut frames = [&owner[..], ic];
                if reverse { frames.reverse(); }
                bundle::encode_coalesced_or_single(&frames).unwrap()
            };
            let vitals = batch(&combat);
            combat[38] = 1;
            let events = batch(&combat);
            path.split(owner.to_vec(), 1100, 0).unwrap();
            let healthy = path.split(events.clone(), 1100, 50).unwrap().0;
            assert!(healthy.reliable.is_some() && healthy.datagram.is_some());
            assert!(path.split(owner.to_vec(), 1100, 150).unwrap().0.datagram.is_some());
            let (late, fallback) = path.split(events.clone(), 1100, 200).unwrap();
            assert_eq!(late.reliable.unwrap(), events);
            assert!(!fallback && late.datagram.is_none());
            assert_eq!(path.attempts, 2);
            assert!(path.split(vitals, 1100, 250).unwrap().0.datagram.is_some());
            for now in (350..1250).step_by(100) {
                assert!(path.split(events.clone(), 1100, now).unwrap().0.datagram.is_none());
            }
            assert!(path.split(events.clone(), 1100, 1250).unwrap().1);
            path.split(events.clone(), 1100, 9200).unwrap();
            assert!(path.split(events.clone(), 1100, 9250).unwrap().0.datagram.is_some());
            path.observe(&battle::acknowledge(1, 1, 0), true, 9275);
            assert!(path.split(events, 1100, 9300).unwrap().0.datagram.is_none());
            assert!(path.retry_at.is_some());
        }
    }

    #[test]
    fn loss_is_session_local_and_duplicate_ack_does_not_clear_a_stall() {
        let mut bad = DatagramHealth::default();
        let mut good = DatagramHealth::default();
        bad.observe(&ack(1), true, 0);
        for i in 0..=12 {
            assert_eq!(send(&mut bad, i + 2, i * 100), i < 12);
            assert!(send(&mut good, i + 1, i * 100));
            bad.observe(b"IACK", true, i * 100);
            bad.observe(&ack(1), true, i * 100);
            if i % 5 == 0 {
                good.observe(&ack(i + 1), true, i * 100);
            }
        }
        assert!(bad.try_send(9200));
        assert!(!bad.try_send(9300));
        assert!(!bad.try_send(10_400)); // failed probe, double cooldown
        assert!(!bad.try_send(26_399));
        assert!(send(&mut bad, 20, 26_400));
        bad.observe(&ack(5), true, 26_401);
        bad.observe(&ack(20), false, 26_402);
        assert!(!send(&mut bad, 21, 26_403));
        bad.observe(&ack(20), true, 26_420);
        assert!(!send(&mut bad, 22, 26_669));
        assert!(send(&mut bad, 23, 26_670));
        bad.observe(&ack(20), true, 26_680);
        assert!(!send(&mut bad, 24, 26_681));
        assert_eq!(bad.observe(&ack(23), true, 26_700), Transition::Recovered);
        assert!(send(&mut bad, 25, 26_701));
    }

    #[test]
    fn sparse_progress_cannot_mask_persistent_loss() {
        let mut path = DatagramHealth::default();
        for i in 0..30 {
            assert!(send(&mut path, i + 1, i * 100));
            if i % 10 == 9 {
                path.observe(&ack(i + 1), true, i * 100);
            }
        }
        assert!(!path.try_send(3000));
        assert!(!path.try_send(10_999));
        assert!(path.try_send(11_000));
    }

    #[test]
    fn idle_gaps_do_not_trigger_fallback_and_motion_acks_restore_service() {
        let mut path = DatagramHealth::default();
        assert!(path.try_send(0));
        assert!(path.try_send(5000));
        path.failed(5000);
        assert!(!path.try_send(12_999));
        assert!(send(&mut path, 2, 13_000));
        let ack = CombinedAck { stream_id: 1, motion_ia_seq: Some(2), ..Default::default() };
        path.observe(&ack.ia_frame().unwrap(), true, 13_001);
        assert!(!send(&mut path, 3, 13_002));
        assert!(send(&mut path, 4, 13_251));
        let combined = CombinedAck { stream_id: 1, motion_ia_seq: Some(4), ..Default::default() };
        assert_eq!(path.observe(&combined.encode().unwrap(), true, 13_290), Transition::Recovered);
        assert!(send(&mut path, 5, 13_300));
    }
}

#[cfg(test)]
mod replay;
