use super::*;

// Only a failed initial negotiation can select a legacy command. Once a
// stream has started, stay in this protocol and within the recovery deadline.
async fn open(g: &Group, i: usize, request: &Request, max: usize) -> Result<(Channel, Response), Error> {
    let (mut socket, aad) = timeout(IDLE, wire::begin(g, i, request)).await.map_err(|_| Error::Transport)??;
    let reply = wire::response(g, i, &mut socket, &aad, max, IDLE).await?;
    Ok((Channel { socket, key: g.members[i].key, aad }, reply))
}

fn record(g: &Group, resumed: usize) {
    let mut stats = g.tail.transfers.lock().unwrap();
    stats.streams = stats.streams.saturating_add(1);
    if resumed > 0 {
        stats.resumed = stats.resumed.saturating_add(1);
        stats.resumed_bytes = stats.resumed_bytes.saturating_add(resumed as u64);
    }
}

async fn backoff(attempt: u32) {
    if attempt > 0 { sleep(Duration::from_millis(100 << (attempt - 1))).await; }
}

pub(in crate::quorum) async fn pull(g: &Group, i: usize, q: &Request, best: State)
    -> Result<Response, Error>
{
    let mut prefix: Option<Receiver> = None;
    for attempt in 0..ATTEMPTS {
        backoff(attempt).await;
        let pos = prefix.as_ref().map_or(0, |p| p.bytes.len());
        let mut body = (pos as u32).to_le_bytes().to_vec();
        body.extend_from_slice(&q.body);
        let request = Request::new(PULL, q.term, q.mark).data(body);
        let (mut ch, mut reply) = match open(g, i, &request, WINDOW).await {
            Ok(pair) => pair,
            Err(_) if attempt == 0 => {
                let legacy = call(g, i, q).await;
                if legacy.is_err() && q.kind == FETCH_BLOCKS {
                    return call(g, i, &Request::new(FETCH, q.term, q.mark)).await;
                }
                return legacy;
            }
            Err(_) => continue,
        };
        if reply.state != best { return Err(Error::NoMajority); }
        if reply.code != BEGIN {
            if prefix.is_some() { return Err(Error::NoMajority); }
            return Ok(reply);
        }
        let desc = Descriptor::parse(&reply.body)?;
        if desc.kind != YES && !(q.kind == FETCH_BLOCKS && desc.kind == PATCH) {
            return Err(Error::Transport);
        }
        let rx = prefix.get_or_insert_with(|| Receiver::new(desc));
        if rx.desc != desc { return Err(Error::Transport); }
        if ch.receive(rx, || true).await.is_err() { continue; }
        record(g, pos);
        reply.code = desc.kind;
        reply.body = std::mem::take(&mut rx.bytes);
        return Ok(reply);
    }
    Err(Error::Transport)
}

pub(in crate::quorum) async fn push(g: &Group, i: usize, q: &Request, repair: bool)
    -> Result<Response, Error>
{
    if q.body.len() < WINDOW { return call(g, i, q).await; }
    let (data, kind) = (q.body.clone(), q.kind);
    let desc = tokio::task::spawn_blocking(move || Descriptor::new(kind, &data))
        .await.map_err(|_| Error::Stopped)?;
    let request = Request::new(PUSH, q.term, q.mark).data(desc.encode());
    for attempt in 0..ATTEMPTS {
        backoff(attempt).await;
        let (mut ch, hello) = match open(g, i, &request, 4).await {
            Ok(pair) => pair,
            Err(_) if attempt == 0 => return call(g, i, q).await,
            Err(_) => continue,
        };
        if matches!(hello.code, 0 | BEHIND) { return Ok(hello); }
        if hello.code != BEGIN { return Err(Error::Transport); }
        if hello.state.promise > q.term { return Err(Error::NoMajority); }
        let pos = u32::from_le_bytes(hello.body.as_slice().try_into().map_err(|_| Error::Transport)?) as usize;
        if pos > desc.size { return Err(Error::Transport); }
        if ch.transmit(&q.body, pos, &g.tail.flow, repair).await.is_err() {
            g.tail.flow.interrupted();
            continue;
        }
        // From the very first byte of this write the outcome can be
        // ambiguous. Never retry, downgrade or infer a successful vote.
        ch.put(b'C', desc.size, &[]).await?;
        let aad = ch.context(b'R', desc.size);
        let reply = wire::response(g, i, &mut ch.socket, &aad, 0, RECOVERY).await?;
        if reply.code == YES {
            if reply.state.mark != q.mark || reply.state.promise != q.term || reply.state.accepted != q.term {
                return Err(Error::NoMajority);
            }
            record(g, pos);
        }
        return Ok(reply);
    }
    Err(Error::Transport)
}
