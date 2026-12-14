//! Block reuse is a transport optimization only. PREPARE selects the exact
//! head; neither manifests nor local rows authorize a vote or a publication.
use super::*;
pub(super) mod blocks;
use blocks::{Base, MIN_IMAGE};
pub(super) use blocks::MAX_MANIFEST;

/// Cumulative for this Group and its clones. Counts completed image exchanges
/// initiated here, including loopback, not journal appends or disk replacement.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct SnapshotTransfers {
    /// Acquisitions resolved from a local voter that agreed in PREPARE.
    pub local: u64,
    pub delta_fetches: u64,
    pub delta_installs: u64,
    pub full: u64,
    /// Equivalent full image bytes, excluding local acquisitions.
    pub image_bytes: u64,
    /// Application bodies, including manifests, excluding framing and retries.
    pub payload_bytes: u64,
    /// Completed bulk streams initiated here, including replacement reads.
    pub streams: u64,
    pub resumed: u64,
    pub resumed_bytes: u64,
    /// Most recent local bulk send budget, in decimal kilobits per second.
    pub send_kbps: Option<u32>,
}

enum Mode { Fetch, Install, Full }

impl Group {
    pub fn snapshot_transfers(&self) -> SnapshotTransfers {
        let mut stats = *self.tail.transfers.lock().unwrap();
        stats.send_kbps = self.tail.flow.last_kbps();
        stats
    }

    fn record(&self, mode: Mode, full: usize, sent: usize) {
        let mut s = self.tail.transfers.lock().unwrap();
        let count = match mode {
            Mode::Fetch => &mut s.delta_fetches,
            Mode::Install => &mut s.delta_installs,
            Mode::Full => &mut s.full,
        };
        *count = count.saturating_add(1);
        s.image_bytes = s.image_bytes.saturating_add(full as u64);
        s.payload_bytes = s.payload_bytes.saturating_add(sent as u64);
    }
}

pub(super) fn install(term: u128, mark: JournalMark, data: Vec<u8>, rows: &Records) -> Request {
    let mut q = Request::new(INSTALL, term, mark);
    if data.len() >= MIN_IMAGE {
        q.ranges = Some(Arc::new(replica::image_blocks(rows)));
    }
    q.data(data)
}

// Only use voters belonging to this group that answered this election.
// A missing or replaced local source simply disables this optimization.
async fn local_base(group: &Group, votes: &Round, best: State) -> Option<(State, Base)> {
    let (state, voter) = votes.yes.iter().filter_map(|&(i, s)| {
        let local = group.tail.local[i].lock().ok()?.upgrade()?;
        Some((s, local))
    }).max_by_key(|(s, _)| (*s == best, s.accepted, s.mark.sequence))?;
    tokio::task::spawn_blocking(move || {
        let rows = {
            let v = voter.lock().ok()?;
            if v.state().ok()? != state { return None; }
            v.snapshot(state.promise, state.mark).ok()?
        };
        Some((state, Base::new(state.mark, &rows).ok()?))
    }).await.ok()?
}

async fn verified(bytes: Vec<u8>, best: State, domain: &'static [u8], forward: bool)
    -> Result<(Records, Request), Error>
{
    tokio::task::spawn_blocking(move || {
        let rows = replica::verify(&bytes, best.mark, domain)?;
        let q = if forward { install(best.promise, best.mark, bytes, &rows) }
            else { Request::new(INSTALL, best.promise, best.mark) };
        Ok((rows, q))
    }).await.map_err(|_| Error::Stopped)?
}

pub(super) async fn recover(group: &Group, source: usize, best: State, votes: &Round, forward: bool)
    -> Result<(Records, Request), Error>
{
    let domain = group.layout.domain();
    let mut overhead = 0;
    if let Some((s, base)) = local_base(group, votes, best).await {
        if s == best {
            let result = verified(base.bytes, best, domain, forward).await?;
            let mut counters = group.tail.transfers.lock().unwrap();
            counters.local = counters.local.saturating_add(1);
            return Ok(result);
        }
        let (base, hashes) = tokio::task::spawn_blocking(move || {
            let hashes = base.manifest();
            (base, hashes)
        }).await.map_err(|_| Error::Stopped)?;
        if let Some(hashes) = hashes {
            overhead = hashes.len();
            let q = Request::new(FETCH_BLOCKS, best.promise, best.mark).data(hashes);
            let reply = stream::pull(group, source, &q, best).await?;
            if reply.state != best { return Err(Error::NoMajority); }
            let len = reply.body.len();
            match reply.code {
                PATCH => {
                    let data = tokio::task::spawn_blocking(move || base.apply(&reply.body))
                        .await.map_err(|_| Error::Stopped)?;
                    if let Some(bytes) = data {
                        let size = bytes.len();
                        if let Ok(result) = verified(bytes, best, domain, forward).await {
                            group.record(Mode::Fetch, size, overhead + len);
                            return Ok(result);
                        }
                    }
                }
                YES => {
                    let result = verified(reply.body, best, domain, forward).await?;
                    group.record(Mode::Full, len, overhead + len);
                    return Ok(result);
                }
                _ => return Err(Error::NoMajority),
            }
        }
    }
    let reply = stream::pull(group, source, &Request::new(FETCH, best.promise, best.mark), best).await?;
    if reply.code != YES || reply.state != best { return Err(Error::NoMajority); }
    let len = reply.body.len();
    let result = verified(reply.body, best, domain, forward).await?;
    group.record(Mode::Full, len, len + overhead);
    Ok(result)
}

/// Same path for a newly elected proposer and for a gap outside the replay log.
pub(super) async fn send(group: &Group, index: usize, q: &Request) -> Result<Response, Error> {
    if q.kind != INSTALL || q.body.is_empty() { return call(group, index, q).await; }
    transfer(group, index, q, false).await
}

pub(super) async fn repair(group: &Group, index: usize, q: &Request) -> Result<Response, Error> {
    transfer(group, index, q, true).await
}

async fn transfer(group: &Group, index: usize, q: &Request, background: bool) -> Result<Response, Error> {
    let mut overhead = 0;
    if let Some(ranges) = q.ranges.clone() {
        let probe = Request::new(INVENTORY, q.term, q.mark);
        if let Ok(Ok(peer)) = timeout(RPC, call(group, index, &probe)).await {
            if peer.code != YES { return Ok(peer); }
            if peer.state.promise > q.term { return Err(Error::NoMajority); }
            if peer.state.mark == q.mark {
                return call(group, index, &Request::new(INSTALL, q.term, q.mark)).await;
            }
            overhead = peer.body.len();
            let body = q.body.clone();
            let patch = tokio::task::spawn_blocking(move || {
                let mut prefix = peer.state.mark.sequence.to_le_bytes().to_vec();
                prefix.extend(peer.state.mark.digest);
                blocks::with_prefix(&body, &ranges, &peer.body, prefix)
            }).await.map_err(|_| Error::Stopped)?;
            if let Some(data) = patch {
                let len = data.len();
                let request = Request::new(INSTALL_BLOCKS, q.term, q.mark).data(data);
                // Never retry an ambiguous write, a disk error or a lost term.
                let reply = stream::push(group, index, &request, background).await?;
                if reply.code == YES { group.record(Mode::Install, q.body.len(), overhead + len); }
                if reply.code != NEED_FULL || reply.state.promise > q.term { return Ok(reply); }
            }
        }
    }
    let reply = stream::push(group, index, q, background).await?;
    if reply.code == YES { group.record(Mode::Full, q.body.len(), q.body.len() + overhead); }
    Ok(reply)
}

/// Runs on the blocking pool after the normal request authentication.
/// Keep the voter lock out of image encoding, hashing and patch assembly.
pub(super) fn respond(voter: &Shared, kind: u8, term: u128, head: JournalMark, body: &[u8])
    -> Result<(u8, State, Vec<u8>), Error>
{
    let (old, rows) = {
        let v = voter.lock().map_err(|_| Error::Stopped)?;
        let old = v.state()?;
        if term == 0 || term < old.promise || head.history != old.mark.history {
            return Ok((0, old, Vec::new()));
        }
        if v.retired_to().is_some() && kind!=FETCH_BLOCKS {return Err(Error::Stopped)}
        if kind == FETCH_BLOCKS {
            if term != old.promise || head != old.mark { return Ok((0, old, Vec::new())); }
            if body.len() > MAX_MANIFEST { return Err(Error::Transport); }
        } else {
            if old.accepted == term && head != old.mark && head.sequence <= old.mark.sequence {
                return Ok((BEHIND, old, Vec::new()));
            }
            if kind == INVENTORY {
                if !body.is_empty() { return Err(Error::Transport); }
                if old.mark == head { return Ok((YES, old, Vec::new())); }
            } else if kind == INSTALL_BLOCKS {
                if body.len() <= 40 { return Err(Error::Transport); }
                if body[..8] != old.mark.sequence.to_le_bytes() || body[8..40] != old.mark.digest {
                    return Ok((NEED_FULL, old, Vec::new()));
                }
            } else {
                return Err(Error::Transport);
            }
        }
        (old, v.snapshot(old.promise, old.mark)?)
    };

    let (code, response, image) = match kind {
        FETCH_BLOCKS => {
            let data = replica::image(head, &rows)?;
            let patch = if body.is_empty() || data.len() < MIN_IMAGE { None }
                else { blocks::encode(&data, &replica::image_blocks(&rows), body) };
            match patch {
                Some(patch) => (PATCH, patch, None),
                None => (YES, data, None),
            }
        }
        INVENTORY => {
            let hashes = Base::new(old.mark, &rows)?.manifest().unwrap_or_default();
            (YES, hashes, None)
        }
        INSTALL_BLOCKS => {
            let base = Base::new(old.mark, &rows)?;
            (NEED_FULL, Vec::new(), base.apply(&body[40..]))
        }
        _ => return Err(Error::Transport),
    };
    let mut v = voter.lock().map_err(|_| Error::Stopped)?;
    let current = v.state()?;
    if current != old {
        return Ok((if current.promise > term { 0 } else { BEHIND }, current, Vec::new()));
    }
    let Some(image) = image else { return Ok((code, old, response)); };
    // Voter::install validates the canonical checkpoint, domain, mark and
    // revision invariants before its atomic publication. No partially applied rows.
    let result = match v.install_owned(term, head, image) {
        Ok(()) => YES,
        Err(replica::Error::Invalid) => NEED_FULL,
        Err(replica::Error::Stale) => BEHIND,
        Err(replica::Error::Fenced) => 0,
        Err(e) => return Err(Error::Replica(e)),
    };
    Ok((result, v.state()?, Vec::new()))
}

#[cfg(test)]
mod tests;
