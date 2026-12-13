use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Upload {
    state: State,
    term: u128,
    head: JournalMark,
    desc: Descriptor,
}

// The station belongs to one voter. Only one upload can be active or
// parked, never a table of client-selected sessions or durable side files.
pub(in crate::quorum) struct Station {
    pub(in crate::quorum) permit: Arc<Semaphore>,
    flow: Arc<Flow>,
    parked: Mutex<Option<(Instant, Upload, Receiver)>>,
}

impl Station {
    pub(in crate::quorum) fn new(flow: Arc<Flow>) -> Self {
        Self { permit: Arc::new(Semaphore::new(1)), flow, parked: Mutex::default() }
    }

    fn resume(&self, key: Upload) -> Receiver {
        if let Some((until, old, rx)) = self.parked.lock().unwrap().take() {
            if until > Instant::now() && key == old { return rx; }
        }
        Receiver::new(key.desc)
    }

    fn park(self: &Arc<Self>, key: Upload, rx: Receiver) {
        if rx.bytes.is_empty() || (rx.bytes.len() == rx.desc.size && !rx.complete()) { return; }
        let until = Instant::now() + Duration::from_secs(30);
        *self.parked.lock().unwrap() = Some((until, key, rx));
        let station = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep_until(until).await;
            if let Some(station) = station.upgrade() {
                let mut slot = station.parked.lock().unwrap();
                if slot.as_ref().is_some_and(|p| p.0 <= Instant::now()) { *slot = None; }
            }
        });
    }
}

pub(in crate::quorum) async fn serve(socket: TcpStream, key: [u8; 32], aad: Vec<u8>,
    voter: Shared, station: Arc<Station>, q: Request) -> Result<(), Error>
{
    let mut ch = Channel { socket, key, aad };
    let permit = station.permit.clone().acquire_owned().await.map_err(|_| Error::Stopped)?;
    if q.kind == PULL {
        if !(4..=4+snapshot::MAX_MANIFEST).contains(&q.body.len()) { return Err(Error::Transport); }
        let offset = u32::from_le_bytes(q.body[..4].try_into().unwrap()) as usize;
        // Reproduce a deterministic body on reconnect. The client also
        // requires an identical descriptor before extending its prefix.
        let (guard, header, data) = tokio::task::spawn_blocking(move || {
            let (code, state, body) = wire::respond(&voter, FETCH_BLOCKS, q.term, q.mark, &q.body[4..])?;
            let (reply, data) = if body.len() < WINDOW {
                (wire::reply(code, state, &body), Vec::new())
            } else {
                let desc = Descriptor::new(code, &body);
                (wire::reply(BEGIN, state, &desc.encode()), body)
            };
            Ok::<_,Error>((permit, reply, data))
        }).await.map_err(|_| Error::Stopped)??;
        let _permit = guard;
        wire::write(&mut ch.socket, &ch.key, &ch.aad, header).await?;
        if offset > data.len() { return Err(Error::Transport); }
        if let Err(e) = ch.transmit(&data, offset, &station.flow, false).await {
            station.flow.interrupted();
            return Err(e);
        }
        return Ok(());
    }

    let desc = Descriptor::parse(&q.body)?;
    if !matches!(desc.kind, INSTALL | INSTALL_BLOCKS) { return Err(Error::Transport); }
    let source = voter.clone();
    let state = tokio::task::spawn_blocking(move || source.lock().map_err(|_| Error::Stopped)?
        .state().map_err(Error::from)).await.map_err(|_| Error::Stopped)??;
    if q.term == 0 || q.term < state.promise ||
        (state.accepted == q.term && q.mark != state.mark && q.mark.sequence <= state.mark.sequence) {
        let code = if q.term < state.promise || q.term == 0 { 0 } else { BEHIND };
        wire::write(&mut ch.socket, &ch.key, &ch.aad, wire::reply(code, state, &[])).await?;
        return Ok(());
    }
    let upload = Upload { state, term: q.term, head: q.mark, desc };
    let mut rx = station.resume(upload);
    let offset = (rx.bytes.len() as u32).to_le_bytes();
    let receive = async {
        wire::write(&mut ch.socket, &ch.key, &ch.aad, wire::reply(BEGIN, state, &offset)).await?;
        // Do not hold a voter across I/O or wait for its lock on the async
        // worker. A busy voter is checked again at the next frame and commit.
        ch.receive(&mut rx, || voter.try_lock().map_or(true, |v| v.state().ok() == Some(state))).await?;
        ch.get(b'C', desc.size, 0).await
    };
    if let Err(e) = receive.await {
        if !matches!(e, Error::NoMajority) { station.park(upload, rx); }
        return Err(e);
    }
    // No cursor remains once commit starts, even if the final reply is lost.
    // Voter::install independently checks the term, history and canonical
    // checkpoint. A patch also rechecks its original base under the lock.
    let out = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut v = voter.lock().map_err(|_| Error::Stopped)?;
        let now = v.state()?;
        if now != state {
            return Ok(wire::reply(if now.promise > q.term { 0 } else { BEHIND }, now, &[]));
        }
        if desc.kind == INSTALL {
            v.install_owned(q.term, q.mark, rx.bytes)?;
            return Ok(wire::reply(YES, v.state()?, &[]));
        }
        drop(v);
        let (code, current, body) = snapshot::respond(&voter, desc.kind, q.term, q.mark, &rx.bytes)?;
        Ok::<_, Error>(wire::reply(code, current, &body))
    }).await.map_err(|_| Error::Stopped)??;
    let aad = ch.context(b'R', desc.size);
    wire::write(&mut ch.socket, &ch.key, &aad, out).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn resumes_only_the_same_live_transfer_and_discards_bad_bodies() {
        let head = JournalMark::initial([1;16]).unwrap();
        let state = State { accepted: 0, promise: 1, mark: head };
        let desc = Descriptor::new(INSTALL, &vec![1; WINDOW]);
        let key = Upload { state, term: 1, head, desc };
        let station = Arc::new(Station::new(Arc::default()));
        let prefix = || {
            let mut rx = Receiver::new(desc);
            rx.bytes.extend([1; 16]);
            rx.hash.update([1; 16]);
            rx
        };
        station.park(key, prefix());
        assert_eq!(station.resume(key).bytes.len(), 16);
        for wrong in [
            Upload { term: 2, ..key },
            Upload { state: State { promise: 2, ..state }, ..key },
            Upload { head: JournalMark { sequence: 5, ..head }, ..key },
            Upload { desc: Descriptor { kind: INSTALL_BLOCKS, ..desc }, ..key },
            Upload { desc: Descriptor { hash: [9;32], ..desc }, ..key },
        ] {
            station.park(key, prefix());
            assert!(station.resume(wrong).bytes.is_empty());
        }
        station.park(key, prefix());
        station.parked.lock().unwrap().as_mut().unwrap().0 = Instant::now();
        assert!(station.resume(key).bytes.is_empty());
        let mut corrupt = prefix();
        corrupt.bytes.resize(WINDOW, 3);
        corrupt.hash.update(&corrupt.bytes[16..]);
        station.park(key, corrupt);
        assert!(station.resume(key).bytes.is_empty());
        for size in [WINDOW - 1, replica::IMAGE_LIMIT + 1] {
            assert!(Descriptor::parse(&Descriptor { size, ..desc }.encode()).is_err());
        }
    }
}
