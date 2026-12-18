use super::*;

#[tokio::test]
async fn rejected_retirement_does_not_disable_the_next_election() {
    let mut lab = Lab::new(Layout::World).await;
    let mut c = config(1, lab.dir.clone());
    c.checkpoint_interval = Duration::from_secs(600);
    let mut service = candidate(&lab.group, c, Default::default());
    let old = service.wait_active(LIMIT).await.unwrap().client;
    assert!(service.retire(old.epoch() + 1, LIMIT).await.is_err());
    assert!(old.grant(PLAYER).await.is_ok());
    lab.down(1).await;
    lab.down(2).await;
    assert!(old.grant(PLAYER).await.is_err());
    assert!(!old.fence.valid());
    lab.up(1).await;
    lab.up(2).await;
    let next = service.wait_active(LIMIT).await;
    service.shutdown().await;
    lab.stop().await;
    assert!(next.is_ok_and(|s| s.client.epoch() > old.epoch()));
}

#[tokio::test]
async fn stopped_owner_cannot_certify_inventory_while_final_drain_is_retryable() {
    let mut lab = Lab::new(Layout::World).await;
    let mut service = candidate(&lab.group, config(1, lab.dir.clone()), Default::default());
    let world = service.wait_active(LIMIT).await.unwrap().client;
    let host = world.host().unwrap();
    world.command(Command::Drain).await.unwrap();
    assert!(host.world_stopping() && world.fence.ready());
    let inventory = host.control_inventory();
    // A delayed management closure must not introduce a fresh, unsaved
    // role after the final drain. Retrying Drain reuses the completed save.
    let admitted = host.with_world_map_shard_mut(MAP, CHANNEL, |shard| {
        let token = ControlToken { id: 78, epoch: 1 };
        shard.attach_default_player(token.id, token, None, mpsc::channel(2).0).is_ok()
    });
    assert!(world.grant(PLAYER).await.is_err());
    service.drain_world(LIMIT).await.unwrap();
    drop(host);
    lab.stop().await;
    assert!(inventory.is_none());
    assert_eq!(admitted, None);
}
