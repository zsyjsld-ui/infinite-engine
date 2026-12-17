//! A world with its entire quorum in this process can distinguish an
//! exclusive disk write from a lost peer. This observation only proves
//! exclusion. It is never an APPEND response or an authorisation to read.
use super::*;

const MAX_WRITE: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, PartialEq, Eq)]
struct Writing {
    term: u128,
    previous: JournalMark,
    digest: [u8; 32],
}

impl Writing {
    fn new(term: u128, previous: JournalMark, frame: &[u8]) -> Self {
        Self { term, previous, digest: Sha256::digest(frame).into() }
    }
}

pub(super) struct LocalVoter {
    inner: Mutex<Voter>,
    world: bool,
    writing: Mutex<Option<Writing>>,
    #[cfg(test)]
    pub(super) pause: Mutex<Option<Duration>>,
}

impl std::ops::Deref for LocalVoter {
    type Target = Mutex<Voter>;
    fn deref(&self) -> &Self::Target { &self.inner }
}

impl LocalVoter {
    pub(super) fn new(voter: Voter, layout: Layout) -> Self {
        Self {
            inner: Mutex::new(voter),
            world: layout == Layout::World,
            writing: Mutex::new(None),
            #[cfg(test)]
            pause: Mutex::new(None),
        }
    }

    // The caller holds the voter mutex throughout. No election, handoff or
    // competing write can pass while the marker is visible.
    pub(super) fn append(&self, voter: &mut Voter, term: u128, head: JournalMark, bytes: &[u8])
        -> Result<(), replica::Error>
    {
        if !self.world { return voter.append(term, bytes); }
        voter.pulse(term, head)?;
        let key = Writing::new(term, head, bytes);
        *self.writing.lock().unwrap() = Some(key);
        let guard = Exclusion { voter, term, marker: &self.writing };
        #[cfg(test)]
        if let Some(delay) = self.pause.lock().unwrap().take() { std::thread::sleep(delay); }
        guard.voter.append(term, bytes)
    }
}

struct Exclusion<'a> {
    voter: &'a mut Voter,
    term: u128,
    marker: &'a Mutex<Option<Writing>>,
}

impl Drop for Exclusion<'_> {
    fn drop(&mut self) {
        // Start the full quiet interval AFTER the last possible observation,
        // including on a failed write. A stopped journal rejects prepares.
        *self.marker.lock().unwrap() = None;
        let _ = self.voter.hold(self.term);
    }
}

impl Group {
    fn local_writers(&self, key: Writing) -> bool {
        let mut matches = 0;
        for (index, slot) in self.tail.local.iter().enumerate() {
            if self.relocated(index) { return false; }
            let Some(voter) = slot.try_lock().ok().and_then(|v| v.upgrade()) else { return false };
            if voter.writing.try_lock().is_ok_and(|w| *w == Some(key)) {
                matches += 1;
            }
        }
        matches >= 2
    }

    pub(super) async fn write_or_round(&self, q: Request, alive: &Fence, proof: &mut fence::Start)
        -> Result<Round, Error>
    {
        if self.layout != Layout::World || q.kind != APPEND ||
            self.tail.local.iter().enumerate().any(|(i,v)| self.relocated(i)
                || !v.try_lock().is_ok_and(|slot| slot.strong_count() != 0))
        {
            return self.round(q).await;
        }
        let key = Writing::new(q.term, q.mark, &q.body);
        let request = self.contact_until(q, [true; 3], MAX_WRITE);
        tokio::pin!(request);
        let start = tokio::time::Instant::now();
        let mut deadline = start + RPC;
        loop {
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => return Err(Error::NoMajority),
                result = &mut request => return result,
                _ = sleep(BEAT) => {
                    // Use the time BEFORE observing both holders. A stalled
                    // supervisor cannot revive an expired generation.
                    let now = tokio::time::Instant::now();
                    let observed = fence::Start::now();
                    if !alive.valid() { return Err(Error::Stopped); }
                    if self.local_writers(key) {
                        if !alive.renew(observed) { return Err(Error::Stopped); }
                        *proof = observed;
                        deadline = (now + RPC).min(start + MAX_WRITE);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quorum::tests::Lab;

    #[tokio::test]
    async fn proof_requires_matching_local_writers_and_current_membership() {
        let mut lab = Lab::new(Layout::World).await;
        let g = &lab.group;
        let head = JournalMark::initial(g.history).unwrap();
        let key = Writing::new(7, head, &[1]);
        let set = |i: usize, value| {
            let voter = g.tail.local[i].lock().unwrap().upgrade().unwrap();
            *voter.writing.lock().unwrap() = value;
        };
        set(0, Some(key));
        assert!(!g.local_writers(key));
        set(1, Some(Writing::new(7, head, &[2])));
        assert!(!g.local_writers(key));
        set(1, Some(Writing::new(8, head, &[1])));
        assert!(!g.local_writers(key));
        set(1, Some(key));
        assert!(g.local_writers(key));
        set(1, None);
        assert!(!g.local_writers(key));
        set(2, Some(key));
        g.route_vote(1, "127.0.0.1:1234".parse().unwrap()).unwrap();
        assert!(!g.local_writers(key));
        lab.stop().await;
    }
}
