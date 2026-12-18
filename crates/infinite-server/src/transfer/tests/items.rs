use super::*;

fn remove(id: u64, expected_revision: u64) -> Update {
    Update {
        key: key(id),
        expected_revision,
        value: None,
    }
}

fn is_conflict(error: &Error, id: u64) -> bool {
    matches!(error, Error::Storage(StoreError::Transaction(
        infinite_store::critical::Error::VersionConflict { key: conflict, .. }
    )) if *conflict == key(id))
}

#[tokio::test]
async fn competing_buyers_move_one_item_and_one_payment_even_if_the_reply_is_lost() {
    let tmp = Temp::new();
    let peer = link(7, B, listen().await.local_addr().unwrap());
    let mut store = TransferStore::create(tmp.dir(A), A, vec![peer.clone()]).unwrap();
    let db = store.client();
    // 1 = listed item, 2 = seller balance, 3 and 4 = buyer balances.
    // Each buyer's destination slot is 10 + buyer.
    db.commit_local(
        op(1, 1),
        vec![set(1, 0, 91), set(2, 0, 5), set(3, 0, 60), set(4, 0, 60)],
        Arc::from([]),
    )
    .await
    .unwrap();
    let purchase = |buyer| {
        vec![
            remove(1, 1),
            set(2, 1, 35),
            set(buyer, 1, 30),
            set(10 + buyer, 0, 91),
        ]
    };
    let buy = |buyer| db.commit_local(op(buyer, 1), purchase(buyer), Arc::from([91]));
    let (a, b) = tokio::join!(buy(3), buy(4));
    let (winner, loser) = match (a, b) {
        (Ok(Confirmation::Committed { .. }), Err(error)) if is_conflict(&error, 1) => (3, 4),
        (Err(error), Ok(Confirmation::Committed { .. })) if is_conflict(&error, 1) => (4, 3),
        result => panic!("unexpected outcomes: {result:?}"),
    };
    assert_eq!(value(&db, 1).await, (2, 0));
    assert_eq!(value(&db, 2).await, (2, 35));
    assert_eq!(value(&db, loser).await, (1, 60));
    assert_eq!(value(&db, 10 + loser).await, (0, 0));
    assert_eq!(value(&db, winner).await, (2, 30));
    assert_eq!(value(&db, 10 + winner).await, (2, 91));

    // Only the last key is stale. Even the earlier debit and removal must be rolled back.
    db.commit_local(op(1, 2), vec![set(1, 2, 92)], Arc::from([]))
        .await
        .unwrap();
    let err = db
        .commit_local(
            op(9, 1),
            vec![
                remove(1, 3),
                set(2, 2, 65),
                set(winner, 2, 0),
                set(10 + winner, 0, 92),
            ],
            Arc::from([]),
        )
        .await
        .unwrap_err();
    assert!(is_conflict(&err, 10 + winner));
    assert_eq!(value(&db, winner).await, (2, 30));
    assert_eq!(value(&db, 10 + winner).await, (2, 91));

    // Consume the item using another operation, then retry the purchase after a restart.
    db.commit_local(op(8, 1), vec![remove(10 + winner, 2)], Arc::from([]))
        .await
        .unwrap();
    store.shutdown().await.unwrap();
    let mut store = TransferStore::open_after_restart(tmp.dir(A), A, vec![peer], WAIT)
        .await
        .unwrap();
    let db = store.client();
    assert!(matches!(
        db.commit_local(op(winner, 1), purchase(winner), Arc::from([91]))
            .await
            .unwrap(),
        Confirmation::Replayed(_)
    ));
    assert_eq!(value(&db, 1).await, (3, 92));
    assert_eq!(value(&db, 2).await, (2, 35));
    assert_eq!(value(&db, winner).await, (2, 30));
    assert_eq!(value(&db, 10 + winner).await, (4, 0));
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn full_destination_keeps_the_item_pending_across_disconnect_until_capacity_returns() {
    let tmp = Temp::new();
    let (a, b) = (listen().await, listen().await);
    let (aa, bb) = (a.local_addr().unwrap(), b.local_addr().unwrap());
    let mut source = TransferStore::create(tmp.dir(A), A, vec![link(7, B, bb)]).unwrap();
    let mut target = TransferStore::create(tmp.dir(B), B, vec![link(7, A, aa)]).unwrap();
    let (db, remote) = (source.client(), target.client());
    db.commit_local(op(1, 1), vec![set(1, 0, 91)], Arc::from([]))
        .await
        .unwrap();
    remote
        .commit_local(op(1, 1), vec![set(1, 0, 55)], Arc::from([]))
        .await
        .unwrap();
    let full = Arc::new(Notify::new());
    let signal = full.clone();
    target
        .serve(b, move |view, request| {
            let signal = signal.clone();
            async move {
                let slot = view.read(key(1)).await?;
                if slot.value.is_some() {
                    signal.notify_one();
                    return Err(Error::Rejected);
                }
                let [item] = &*request.body else {
                    return Err(Error::Rejected);
                };
                Ok(vec![set(1, slot.revision, *item)])
            }
        })
        .unwrap();
    source.serve(a, reject).unwrap();
    let send = |c: TransferClient| async move {
        c.stage(op(7, 1), vec![remove(1, 1)], Arc::from([91]))
            .await
            .unwrap()
    };
    assert!(!send(db.clone()).await.replayed);
    timeout(WAIT, full.notified()).await.unwrap();
    assert_eq!(value(&db, 1).await, (2, 0));
    assert_eq!(value(&remote, 1).await, (1, 55));
    assert!(matches!(
        db.status(7).await.unwrap(),
        Status::Pending { sequence: 1, .. }
    ));
    source.shutdown().await.unwrap();

    let mut source = TransferStore::open_after_restart(tmp.dir(A), A, vec![link(7, B, bb)], WAIT)
        .await
        .unwrap();
    let db = source.client();
    assert!(send(db.clone()).await.replayed);
    assert!(matches!(
        db.status(7).await.unwrap(),
        Status::Pending { sequence: 1, .. }
    ));
    assert!(matches!(
        db.stage(op(7, 2), vec![remove(1, 2)], Arc::from([91]))
            .await,
        Err(Error::Pending)
    ));
    // Move the previous occupant to another slot. The receiver must respect the tombstone revision.
    remote
        .commit_local(op(1, 2), vec![remove(1, 1), set(2, 0, 55)], Arc::from([]))
        .await
        .unwrap();
    source.serve(listen().await, reject).unwrap();
    assert_eq!(delivered(&db, 7, 1).await, 3);
    assert!(send(db.clone()).await.replayed);
    assert_eq!(value(&db, 1).await, (2, 0));
    assert_eq!(value(&remote, 1).await, (3, 91));
    assert_eq!(value(&remote, 2).await, (2, 55));
    source.shutdown().await.unwrap();
    target.shutdown().await.unwrap();

    let mut target = TransferStore::open_after_restart(tmp.dir(B), B, vec![link(7, A, aa)], WAIT)
        .await
        .unwrap();
    assert_eq!(value(&target.client(), 1).await, (3, 91));
    assert_eq!(value(&target.client(), 2).await, (2, 55));
    target.shutdown().await.unwrap();
}
