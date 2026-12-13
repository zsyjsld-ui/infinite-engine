use super::*;
use tokio::{io::{self, AsyncReadExt}, net::TcpStream, time::Instant};

// Relay real authenticated TCP bytes. Cut once in the middle of a data
// frame, without inspecting plaintext or introducing a test transport.
async fn disrupted(g: &Group, upload: bool, cut: u64, probe: bool) -> (Group, JoinHandle<u64>) {
    let mut candidate = g.clone();
    let origin = candidate.members[0].address;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    candidate.members[0].address = listener.local_addr().unwrap();
    let job = tokio::spawn(async move {
        if probe {
            let (mut a, _) = listener.accept().await.unwrap();
            let mut b = TcpStream::connect(origin).await.unwrap();
            let _ = io::copy_bidirectional(&mut a, &mut b).await;
        }
        let mut traffic = 0;
        for limit in [cut, u64::MAX] {
            let (a, _) = listener.accept().await.unwrap();
            let b = TcpStream::connect(origin).await.unwrap();
            a.set_nodelay(true).unwrap();
            b.set_nodelay(true).unwrap();
            let (mut from, mut to) = if upload { (a,b) } else { (b,a) };
            let (input,mut reply) = from.split();
            let (mut back,mut output) = to.split();
            let mut input = input.take(limit);
            tokio::select! {
                result = io::copy(&mut input, &mut output) => { result.unwrap(); }
                _ = io::copy(&mut back, &mut reply) => {}
            }
            traffic += limit - input.limit();
            if limit != u64::MAX { assert_eq!(input.limit(), 0); }
        }
        traffic
    });
    (candidate, job)
}

#[tokio::test]
async fn interrupted_full_upload_and_download_resume_at_authenticated_offsets() {
    let mut lab = Lab::new(Layout::Critical).await;
    let (_, new) = images(&lab);
    let q = install(1, new.mark, new.bytes.clone(), &new.rows);
    let (g, tx) = disrupted(&lab.group, true, 381_000, true).await;
    let state = timeout(Duration::from_secs(15), send(&g, 0, &q)).await.unwrap().unwrap().state;
    let up = tx.await.unwrap();
    assert_eq!(state.mark, new.mark);
    let (g, rx) = disrupted(&lab.group, false, 517_000, false).await;
    let read = Request::new(FETCH, 1, new.mark);
    let reply = timeout(Duration::from_secs(15), stream::pull(&g, 0, &read, state)).await.unwrap().unwrap();
    let down = rx.await.unwrap();
    assert_eq!(reply.body, new.bytes);
    let stats = g.snapshot_transfers();
    eprintln!("stream full {} upload {up} download {down} {stats:?}", new.bytes.len());
    assert_eq!((stats.streams, stats.resumed), (2, 2));
    assert!(stats.resumed_bytes > 800_000);
    for wire in [up, down] {
        assert!(wire > new.bytes.len() as u64 && wire < new.bytes.len() as u64 + 64 * 1024);
    }
    lab.stop().await;
}

#[tokio::test]
async fn resumed_patch_reuses_blocks_and_never_publishes_the_prefix() {
    let mut lab = Lab::new(Layout::Critical).await;
    let (old, new) = changed_images(&lab, 6);
    let base = Request::new(INSTALL, 1, old.mark).data(old.bytes);
    let previous = call(&lab.group, 0, &base).await.unwrap().state;
    let (g, tx) = disrupted(&lab.group, true, 211_000, true).await;
    let q = install(1, new.mark, new.bytes.clone(), &new.rows);
    g.tail.flow.configure(6_000);
    let job = tokio::spawn(async move { repair(&g, 0, &q).await });
    let g = &lab.group;
    let mut pulses = 0;
    while !job.is_finished() {
        let pulse = Request::new(PULSE, 1, old.mark);
        let reply = timeout(RPC, call(g, 0, &pulse)).await.unwrap().unwrap();
        if reply.state.mark == new.mark { break; }
        assert_eq!((reply.state,reply.code), (previous, YES));
        pulses += 1;
        sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(job.await.unwrap().unwrap().code, YES);
    let up = tx.await.unwrap();
    let stats = g.snapshot_transfers();
    eprintln!("stream patch {} upload {up}, {pulses} independent pulses {stats:?}",new.bytes.len());
    assert!(pulses >= 3 && matches!(stats.send_kbps, Some(1..=3_000)));
    assert_eq!((stats.delta_installs, stats.resumed), (1,1));
    assert!(up < new.bytes.len() as u64 / 2);
    let reply = call(g, 0, &Request::new(FETCH,1,new.mark)).await.unwrap();
    assert_eq!(reply.body,new.bytes);
    lab.stop().await;
}

#[tokio::test]
async fn paused_stream_cannot_block_a_promise_or_publish_across_terms() {
    let mut lab = Lab::new(Layout::Critical).await;
    let (_, new) = images(&lab);
    let q = install(1, new.mark, new.bytes, &new.rows);
    let g = lab.group.clone();
    let mut link = crate::EgressHealth {
        target_kbps: 5_000, payload_kbps: 4_000, coordinate_stride: 1, saturated: true,
    };
    g.tail.flow.observe(link, false);
    let start = Instant::now();
    let job = tokio::spawn(async move { repair(&g, 0, &q).await });
    let g = &lab.group;
    sleep(Duration::from_millis(250)).await;
    assert!(!job.is_finished());
    let empty = JournalMark::initial(g.history).unwrap();
    let prepare = Request::new(PREPARE, 2, empty);
    let fenced = timeout(RPC, call(g, 0, &prepare)).await.unwrap().unwrap();
    assert_eq!((fenced.code, fenced.state.promise, fenced.state.mark), (YES,2,empty));
    link.saturated = false;
    link.payload_kbps = 0;
    g.tail.flow.observe(link, false);
    let result = job.await.unwrap().unwrap();
    assert_eq!((result.code,result.state),(0,fenced.state));
    assert_eq!(g.snapshot_transfers().full, 0);
    eprintln!("new promise during stream, stale upload refused in {:?}",start.elapsed());
    lab.stop().await;
}

#[tokio::test]
async fn lost_commit_reply_is_not_a_vote_and_does_not_trigger_a_retry() {
    let mut lab = Lab::new(Layout::Critical).await;
    let (_, new) = images(&lab);
    let q = install(1, new.mark, new.bytes.clone(), &new.rows);
    let mut g = lab.group.clone();
    let origin = g.members[0].address;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    g.members[0].address = listener.local_addr().unwrap();
    let windows = q.body.len().div_ceil(128 * 1024);
    let proxy = tokio::spawn(async move {
        let (mut a, _) = listener.accept().await.unwrap();
        let mut b = TcpStream::connect(origin).await.unwrap();
        let (mut from, mut client) = a.split();
        let (mut back, mut server) = b.split();
        // Forward the challenge, authenticated start and each window ACK.
        // Wait until the voter has actually emitted the final reply.
        let replies = async {
            let mut prefix = [0; 32+73+4];
            use tokio::io::AsyncWriteExt;
            for n in [12, 32+73+4].into_iter().chain(std::iter::repeat_n(32, windows)) {
                back.read_exact(&mut prefix[..n]).await.unwrap();
                client.write_all(&prefix[..n]).await.unwrap();
            }
            back.read_u8().await.unwrap();
        };
        tokio::select! {
            _ = replies => {}
            _ = io::copy(&mut from, &mut server) => panic!("sender disconnected before commit"),
        }
        drop(a);
        assert!(timeout(Duration::from_millis(550), listener.accept()).await.is_err());
    });
    assert!(matches!(stream::push(&g,0,&q,false).await, Err(Error::Transport)));
    proxy.await.unwrap();
    assert_eq!(g.snapshot_transfers().streams, 0);
    let reply = call(&lab.group, 0, &Request::new(FETCH, 1, new.mark)).await.unwrap();
    assert_eq!(reply.body, new.bytes);
    lab.stop().await;
}
