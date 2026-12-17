use super::*;
use crate::quorum::tests::Lab;
use infinite_store::{RecordKey, critical::{Operation, Transaction, Update}};

struct Image {
    mark: JournalMark,
    rows: Records,
    bytes: Vec<u8>,
}

impl Image {
    fn capture(log: &CriticalJournal) -> Self {
        let rows = log.backend().records().clone();
        let mark = log.backend().mark();
        let bytes = replica::image(mark, &rows).unwrap();
        Self { mark, rows, bytes }
    }
}

// Insert a variable-length row near the beginning, and change one large
// record. Fixed offsets alone would lose all the unchanged suffix blocks.
mod streaming;

fn images(lab: &Lab) -> (Image, Image) {
    changed_images(lab, 0)
}

fn changed_images(lab: &Lab, extra: u64) -> (Image, Image) {
    let mut log = CriticalJournal::create(lab.dir.join("source"), lab.group.history).unwrap();
    let put = |seq: u64, id, old, size| Transaction::new(
        Operation { stream: 1, sequence: seq },
        vec![Update { key: RecordKey { table: 2, id }, expected_revision: old,
            value: Some(vec![seq as u8; size].into()) }], Arc::from([])).unwrap();
    for i in 1..=16 { log.commit(&put(i, i + 1, 0, 60 * 1024)).unwrap(); }
    let old = Image::capture(&log);
    log.commit(&put(17, 1, 0, 377)).unwrap();
    log.commit(&put(18, 9, 8, 57 * 1024)).unwrap();
    for i in 0..extra {
        log.commit(&put(19+i, 10+i, 9+i, 57 * 1024)).unwrap();
    }
    (old, Image::capture(&log))
}

fn patch(base: &Base, new: &Image) -> Vec<u8> {
    blocks::encode(&new.bytes, &replica::image_blocks(&new.rows), &base.manifest().unwrap()).unwrap()
}

#[tokio::test]
async fn shifted_records_round_trip_and_invalid_or_uneconomical_patches_fail_closed() {
    let mut lab = Lab::new(Layout::Critical).await;
    let (old, new) = images(&lab);
    let base = Base::new(old.mark, &old.rows).unwrap();
    let encoded = patch(&base, &new);
    assert!(encoded.len() < new.bytes.len() / 10);
    let rebuilt = base.apply(&encoded).unwrap();
    assert_eq!(rebuilt, new.bytes);
    assert_eq!(replica::verify(&rebuilt, new.mark, b"").unwrap(), new.rows);
    assert!(replica::verify(&rebuilt, old.mark, b"").is_err());
    assert!(replica::verify(&rebuilt, new.mark, b"world-v1").is_err());
    assert!(base.apply(&encoded[..encoded.len()-1]).is_none());
    assert!(base.apply(&[encoded.as_slice(), &[0,0]].concat()).is_none());
    for at in [0, 7, 8, 36, encoded.len()-1] {
        let mut corrupt = encoded.clone();
        corrupt[at] ^= 0x80;
        assert!(base.apply(&corrupt).is_none());
    }
    let mut repeated = encoded[..40].to_vec();
    for _ in 0..9000 { repeated.extend(0u16.to_le_bytes()); }
    assert!(base.apply(&repeated).is_none());
    let ranges = replica::image_blocks(&new.rows);
    for bad in [vec![], vec![0; 31], vec![1; 32], vec![0; MAX_MANIFEST + 32]] {
        assert!(blocks::encode(&new.bytes, &ranges, &bad).is_none());
    }
    let small = Base::new(old.mark, &Records::new()).unwrap();
    assert!(small.manifest().is_none());
    lab.stop().await;
}

#[tokio::test]
async fn takeover_reuses_only_the_local_promise_and_installs_missing_blocks_on_the_lagging_voter() {
    let mut lab = Lab::new(Layout::Critical).await;
    let (old, new) = images(&lab);
    lab.down(2).await;
    lab.down(0).await;
    // The candidate owns only member 0. Member 1 must be contacted over TCP.
    let g = Group::new(lab.group.history, Layout::Critical, lab.group.members.clone()).unwrap();
    let listener = TcpListener::bind(g.members[0].address).await.unwrap();
    let voter = g.open_replica(0, lab.dir.join("0"), listener).await.unwrap();
    for (i, image) in [&old, &new].into_iter().enumerate() {
        let q = Request::new(INSTALL, 1, image.mark).data(image.bytes.clone());
        assert_eq!(call(&g, i, &q).await.unwrap().code, YES);
    }
    sleep(replica::QUIET + Duration::from_millis(30)).await;
    let leader = g.acquire().await.unwrap();
    assert_eq!(leader.mark, new.mark);
    assert_eq!(leader.rows, new.rows);
    let stats = g.snapshot_transfers();
    assert_eq!((stats.local, stats.delta_fetches, stats.delta_installs, stats.full), (0, 1, 1, 0));
    assert_eq!(stats.image_bytes, 2 * new.bytes.len() as u64);
    assert!(stats.payload_bytes < stats.image_bytes / 10);
    eprintln!("sparse takeover + repair {stats:?}");
    let q = Request::new(FETCH, leader.term, leader.mark);
    for i in 0..2 {
        let reply = call(&g, i, &q).await.unwrap();
        assert_eq!(reply.body, new.bytes);
        assert_eq!(reply.state.accepted, leader.term);
    }
    drop(leader);
    sleep(replica::QUIET + Duration::from_millis(30)).await;
    let next = g.acquire().await.unwrap();
    assert_eq!(next.rows, new.rows);
    assert_eq!(g.snapshot_transfers().local, 1);
    assert_eq!(g.snapshot_transfers().payload_bytes, stats.payload_bytes);
    drop(next);
    voter.shutdown().await;
    lab.stop().await;
}

#[tokio::test]
async fn patch_requires_same_base_and_live_term_and_never_publishes_damaged_data() {
    let mut lab = Lab::new(Layout::Critical).await;
    let (old, new) = images(&lab);
    let g = &lab.group;
    let request = Request::new(INSTALL, 3, old.mark).data(old.bytes.clone());
    let previous = call(g, 0, &request).await.unwrap().state;
    let base = Base::new(old.mark, &old.rows).unwrap();
    let mut body = old.mark.sequence.to_le_bytes().to_vec();
    body.extend(old.mark.digest);
    body.extend(patch(&base, &new));
    let q = Request::new(INSTALL_BLOCKS, 3, new.mark);
    for at in [0, 8, 40, body.len()-1] {
        let mut bad = body.clone();
        bad[at] ^= 1;
        let reply = call(g, 0, &q.clone().data(bad)).await.unwrap();
        assert_eq!((reply.code, reply.state), (NEED_FULL, previous));
    }
    let next = install(4, new.mark, new.bytes.clone(), &new.rows);
    assert_eq!(send(g, 0, &next).await.unwrap().code, YES);
    let stale = call(g, 0, &q.data(body)).await.unwrap();
    assert_eq!(stale.code, 0);
    assert_eq!((stale.state.mark, stale.state.promise), (new.mark, 4));
    let request = Request::new(FETCH_BLOCKS, 3, old.mark).data(base.manifest().unwrap());
    assert_eq!(call(g, 0, &request).await.unwrap().code, 0);
    lab.stop().await;
}

#[tokio::test]
async fn unsupported_probe_and_empty_peer_fall_back_to_full_images() {
    let mut lab = Lab::new(Layout::Critical).await;
    let (_, new) = images(&lab);
    let q = install(1, new.mark, new.bytes.clone(), &new.rows);
    let g = &lab.group;
    // A blank peer advertises no useful blocks.
    assert_eq!(send(g, 1, &q).await.unwrap().code, YES);
    assert_eq!(g.snapshot_transfers().full, 1);
    let fetch = Request::new(FETCH_BLOCKS, 1, new.mark).data(vec![0; 32]);
    let reply = call(g, 1, &fetch).await.unwrap();
    assert_eq!(reply.code, YES);
    assert_eq!(reply.body, new.bytes);

    // Simulate a legacy replica closing both read-only probes, then accepting a
    // normal authenticated INSTALL. Never send it a partial image.
    lab.down(2).await;
    let g = &lab.group;
    let listener = TcpListener::bind(g.members[2].address).await.unwrap();
    let identity = g.identity(2).unwrap();
    let key = g.members[2].key;
    let local = Arc::new(local_write::LocalVoter::new(Voter::open(lab.dir.join("2"), identity).unwrap(),g.layout));
    let target = local.clone();
    let legacy = tokio::spawn(async move {
        for _ in 0..2 { drop(listener.accept().await.unwrap()); }
        let (socket, _) = listener.accept().await.unwrap();
        wire::handle(socket, identity, key, target, Arc::new(stream::Station::new(Arc::default()))).await.unwrap();
    });
    assert_eq!(timeout(RPC, send(g, 2, &q)).await.unwrap().unwrap().code, YES);
    legacy.await.unwrap();
    assert_eq!(g.snapshot_transfers().full, 2);
    assert_eq!(local.lock().unwrap().fetch(1, new.mark).unwrap(), new.bytes);
    drop(local);
    lab.stop().await;
}
