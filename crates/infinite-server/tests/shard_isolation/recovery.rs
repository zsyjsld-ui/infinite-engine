use super::*;
use infinite_cluster::{
    ClusterDirector, FederationPeerRegistry, GameArchetype, HomeRewardPolicy, MapScalingMode,
    RealmTrustTier, WorldMapTopologyController,
    durable::{DurableCluster, MapImage, RecoveryPhase},
};
use infinite_protocol::federation::{
    CarriedCharacterSummary, CrossRealmMode, FederatedAttestationWire, RealmId,
};
use infinite_server::{
    multi_room_daemon::recovery::{RecoveryError, recover_world_maps},
    sovereign_store::DurableSovereignLedger,
};
use std::{fs, path::Path};

fn issue(dir: &Path) -> (FederationPeerRegistry, FederatedAttestationWire) {
    let mut home = FederationPeerRegistry::new(RealmId(10), [11; 32]);
    let mut away = FederationPeerRegistry::new(RealmId(20), [12; 32]);
    home.upsert_peer(
        RealmId(20),
        "away",
        [17; 32],
        RealmTrustTier::NormalizedMegaEvent,
    );
    away.upsert_peer(
        RealmId(10),
        "home",
        [17; 32],
        RealmTrustTier::NormalizedMegaEvent,
    );
    let mut ledger = ledger(dir);
    let (_, p) = ledger
        .stage_issue_passport(
            &home,
            77,
            "guest".into(),
            RealmId(20),
            1001,
            GameArchetype::MazeTowerDefense,
            CrossRealmMode::FairTemplate,
            0,
            CarriedCharacterSummary::empty_template(),
            100,
            60000,
        )
        .unwrap();
    ledger.shutdown().unwrap();
    let mut receipt = FederatedAttestationWire {
        attestation_id: 18,
        outbound_grant_id: p.outbound_grant_id,
        host_realm: RealmId(20),
        player: p.player,
        target_lease_id: p.target_lease_id,
        archetype_code: p.archetype_code,
        mode: p.mode,
        placement_rank: 1,
        waves_or_objectives_cleared: 10,
        raw_honor_points: 100,
        mmr_delta: 1,
        duration_ms: 1000,
        completed_ms: 2000,
        host_to_home_mac: [0; 32],
    };
    away.sign_outbound_attestation(&mut receipt).unwrap();
    (home, receipt)
}

fn ledger(dir: &Path) -> DurableSovereignLedger {
    DurableSovereignLedger::open_or_create(
        dir.join("ledger"),
        [29; 16],
        RealmId(10),
        HomeRewardPolicy::default(),
    )
    .unwrap()
}

fn check(
    image: &MapImage,
    home: &FederationPeerRegistry,
    ledger: &DurableSovereignLedger,
) -> Result<(), String> {
    let receipt = FederatedAttestationWire::decode(&image.bytes[4..]).unwrap();
    ledger
        .confirms_redemption(home, &receipt)
        .then_some(())
        .ok_or_else(|| "pending receipt".into())
}

fn load(
    image: &MapImage,
    app: &Arc<App>,
) -> Result<(WorldShardSpec, Box<dyn BattleApplication>), String> {
    assert_eq!(
        app.restore_hp,
        u32::from_le_bytes(image.bytes[..4].try_into().unwrap())
    );
    Ok((world_spec(), Box::new(LocalApp(app.clone()))))
}

pub(super) async fn fail(host: &UnifiedEdgeHost, app: &App) {
    app.fail.store(true, Ordering::SeqCst);
    timeout(Duration::from_secs(3), async {
        while host.failed_world_maps().is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn live_sibling_survives_two_failures_and_only_confirmed_settlement_is_restored() {
    let dir = std::env::temp_dir().join(format!(
        "infinite-recovery-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    let (home, receipt) = issue(&dir);
    let cfg = |id| UnifiedEdgeConfig::loopback_2c_5m(NodeId(id), [7; 32]);
    let a = UnifiedEdgeHost::start(cfg(1)).await.unwrap();
    let b = UnifiedEdgeHost::start(cfg(2)).await.unwrap();
    let hosts = [&a, &b];
    let path = dir.join("director");
    let mut c = DurableCluster::create(
        &path,
        [24; 16],
        ClusterDirector::new(10000),
        WorldMapTopologyController::default(),
    )
    .unwrap();
    let broken = Arc::new(App::default());
    let live = Arc::new(App::default());
    let map = MapId(1);
    let ch = ChannelId::PRIMARY;
    let mode = MapScalingMode::default_dynamic_channels;
    let owner = c.register_map(map, "main", mode(), a.node_id(), 0).unwrap();
    let sibling = c
        .register_map(MapId(2), "sibling", mode(), a.node_id(), 0)
        .unwrap();
    mount(&a, 1, owner.epoch, &broken).unwrap();
    mount(&a, 2, sibling.epoch, &live).unwrap();
    let neighbor = c
        .register_map(MapId(3), "neighbor", mode(), b.node_id(), 0)
        .unwrap();
    let neighbor_app = Arc::new(App::default());
    mount(&b, 3, neighbor.epoch, &neighbor_app).unwrap();
    let admit = |c: &mut DurableCluster, now| {
        for h in hosts {
            c.reconcile_node(
                h.node_id(),
                h.ws_endpoint(),
                cfg(h.node_id().0).capacity,
                &h.control_inventory().unwrap(),
                &[],
                now,
            )
            .unwrap();
        }
    };
    admit(&mut c, 0);
    let mut bytes = 137u32.to_le_bytes().to_vec();
    bytes.extend_from_slice(&receipt.encode());
    let saved = c.save_map_image(owner, 9, &bytes, 1).unwrap();
    let ticket = |h: &UnifiedEdgeHost, id| {
        h.issue_direct_map_entry_session(id, id + 1000, map, ch, 60000)
            .unwrap()
            .token_bytes
    };
    let stale = ticket(&a, 20);
    let mut active = open(&a, ticket(&a, 21), true).await;
    fail(&a, &broken).await;
    let calls = live.calls.load(Ordering::SeqCst);
    let mut store = ledger(&dir);
    // A valid signed receipt alone cannot authorize recovery or grant credit.
    let outcomes = recover_world_maps(
        &mut c,
        &hosts,
        || 2,
        |img| check(img, &home, &store),
        |_| panic!("loader before reconciliation"),
    )
    .unwrap();
    assert!(
        matches!(&outcomes[..],[r] if matches!(r.result,Err(RecoveryError::Reconciliation(_))))
    );
    assert!(c.route(map, None, 2).is_none());
    assert!(c.route(MapId(2), None, 2).is_some());
    assert!(
        b.issue_direct_map_entry_session(22, 3000, map, ch, 60000)
            .is_err()
    );
    let reserved = c.authority(owner.key).unwrap();
    assert_eq!(reserved.node, b.node_id());
    assert_eq!(
        c.map_recoveries().unwrap(),
        [(reserved, RecoveryPhase::Restoring)]
    );
    timeout(Duration::from_secs(2), async {
        while let Some(Ok(frame)) = active.next().await {
            if frame.is_close() {
                break;
            }
        }
        while live.calls.load(Ordering::SeqCst) <= calls {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    // Commit at home, lose the reply, then restart both persistence owners.
    store.stage_redeem_attestation(&home, &receipt).unwrap();
    store.shutdown().unwrap();
    drop(c);
    let mut store = ledger(&dir);
    let balance = store.confirmed_balance(77);
    assert!(balance.total_currency > 0);
    let mut c = DurableCluster::open(&path, [24; 16], Duration::from_secs(1)).unwrap();
    admit(&mut c, 3);
    let retry = recover_world_maps(
        &mut c,
        &hosts,
        || 4,
        |img| check(img, &home, &store),
        |_| Err("loader offline".into()),
    )
    .unwrap();
    assert!(matches!(
        retry[0].result,
        Err(RecoveryError::Application(_))
    ));
    assert!(c.route(map, None, 4).is_none());
    assert_eq!(c.authority(owner.key), Some(reserved));
    let restored = || {
        Arc::new(App {
            restore_hp: 137,
            ..App::default()
        })
    };
    let second = restored();
    // Pause at the publication boundary. A normal admission must not wait
    // for the control worker, and the staged simulation must stay asleep.
    let (enter, wait) = std::sync::mpsc::channel();
    let (done, resume) = std::sync::mpsc::channel();
    let result = std::thread::scope(|scope| {
        let target = &b;
        let app = &neighbor_app;
        scope.spawn(move || {
            wait.recv_timeout(Duration::from_secs(3)).unwrap();
            let count = app.calls.load(Ordering::SeqCst);
            assert!(
                target
                    .issue_direct_map_entry_session(40, 4000, map, ch, 60000)
                    .is_err()
            );
            assert!(
                target
                    .issue_direct_map_entry_session(41, 4001, MapId(3), ch, 60000)
                    .is_ok()
            );
            let until = std::time::Instant::now() + Duration::from_secs(2);
            while app.calls.load(Ordering::SeqCst) == count {
                assert!(std::time::Instant::now() < until);
                std::thread::sleep(Duration::from_millis(10));
            }
            done.send(()).unwrap();
        });
        let ready = std::cell::Cell::new(false);
        recover_world_maps(
            &mut c,
            &hosts,
            || {
                if ready.replace(false) {
                    enter.send(()).unwrap();
                    resume.recv_timeout(Duration::from_secs(3)).unwrap();
                    assert_eq!(second.calls.load(Ordering::SeqCst), 0);
                }
                5
            },
            |img| check(img, &home, &store),
            |img| {
                ready.set(true);
                load(img, &second)
            },
        )
        .unwrap()
    });
    let stamp = result[0].result.as_ref().unwrap();
    assert_eq!(stamp.authority, reserved);
    assert_eq!(stamp.digest, saved.digest);
    assert!(c.save_map_image(owner, 10, b"stale", 5).is_err());
    assert_eq!(c.route(map, None, 5).unwrap().authority_node, b.node_id());
    let hp = |host: &UnifiedEdgeHost| {
        host.with_world_map_shard_mut(map, ch, |s| {
            let m = s.runtime().movement();
            m.world()
                .health(m.view(89).unwrap().entity)
                .unwrap()
                .current
        })
        .unwrap()
    };
    assert_eq!(hp(&b), 137);
    let _old = open(&b, stale.clone(), false).await;
    let _fresh = open(&b, ticket(&b, 23), true).await;
    let later = ticket(&b, 24);
    fail(&b, &second).await;
    let third = restored();
    let result = recover_world_maps(
        &mut c,
        &hosts,
        || 6,
        |img| check(img, &home, &store),
        |img| load(img, &third),
    )
    .unwrap();
    let latest = result[0].result.as_ref().unwrap();
    assert_eq!(latest.authority.node, a.node_id());
    assert!(latest.authority.epoch > reserved.epoch);
    assert_eq!(hp(&a), 137);
    let _first_epoch = open(&a, stale, false).await;
    let _second_epoch = open(&a, later, false).await;
    let _current = open(&a, ticket(&a, 25), true).await;
    assert!(
        recover_world_maps(
            &mut c,
            &hosts,
            || 7,
            |_| panic!("reconciled twice"),
            |_| panic!("loaded twice")
        )
        .unwrap()
        .is_empty()
    );
    assert!(store.stage_redeem_attestation(&home, &receipt).is_err());
    assert_eq!(store.confirmed_redeemed_count(), 1);
    assert_eq!(store.confirmed_balance(77), balance);
    store.shutdown().unwrap();
    a.shutdown().await;
    b.shutdown().await;
    drop(c);
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_destination_expiring_during_installation_never_simulates_or_admits() {
    let path = std::env::temp_dir().join(format!(
        "infinite-expired-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut c = DurableCluster::create(
        &path,
        [25; 16],
        ClusterDirector::new(1000),
        WorldMapTopologyController::default(),
    )
    .unwrap();
    let cfg = |id| UnifiedEdgeConfig::loopback_2c_5m(NodeId(id), [3; 32]);
    let map = MapId(8);
    let ch = ChannelId::PRIMARY;
    let owner = c
        .register_map(
            map,
            "isolated",
            MapScalingMode::default_dynamic_channels(),
            NodeId(1),
            0,
        )
        .unwrap();
    let mut source = infinite_cluster::durable::Inventory::empty(owner.node);
    source.maps.insert(owner.key, owner.epoch);
    c.reconcile_node(owner.node, "ws://source", cfg(1).capacity, &source, &[], 0)
        .unwrap();
    c.save_map_image(owner, 1, &137u32.to_le_bytes(), 1)
        .unwrap();
    c.fence_map(owner).unwrap();
    let b = UnifiedEdgeHost::start(cfg(2)).await.unwrap();
    c.reconcile_node(
        b.node_id(),
        b.ws_endpoint(),
        cfg(2).capacity,
        &b.control_inventory().unwrap(),
        &[],
        1,
    )
    .unwrap();
    let app = Arc::new(App {
        restore_hp: 137,
        ..App::default()
    });
    let now = std::cell::Cell::new(2);
    let outcome = recover_world_maps(
        &mut c,
        &[&b],
        || now.get(),
        |_| Ok(()),
        |image| {
            now.set(2000);
            load(image, &app)
        },
    )
    .unwrap();
    assert!(matches!(
        outcome[0].result,
        Err(RecoveryError::Control(
            infinite_cluster::durable::ControlError::Unavailable
        ))
    ));
    let retired = c.authority(owner.key).unwrap();
    assert_eq!(
        c.map_recoveries().unwrap(),
        [(retired, RecoveryPhase::Isolated)]
    );
    assert!(c.route(map, None, 2000).is_none());
    assert!(
        b.issue_direct_map_entry_session(7, 22, map, ch, 60000)
            .is_err()
    );
    assert_eq!(b.mounted_world_map_count(), 0);
    assert_eq!(app.calls.load(Ordering::SeqCst), 0);
    assert_eq!(b.pool_memory_and_dormancy_stats().0, 0);
    b.shutdown().await;
    drop(c);
    fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn delayed_management_messages_cannot_replace_or_restart_a_generation() {
    use infinite_cluster::durable::{ImageStamp, Inventory};
    let path = std::env::temp_dir().join(format!(
        "infinite-activation-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let cfg = |id| UnifiedEdgeConfig::loopback_2c_5m(NodeId(id), [3; 32]);
    let b = UnifiedEdgeHost::start(cfg(2)).await.unwrap();
    let mut c = DurableCluster::create(
        &path,
        [26; 16],
        ClusterDirector::new(1000),
        WorldMapTopologyController::default(),
    )
    .unwrap();
    let owner = c
        .register_map(
            MapId(1),
            "world",
            MapScalingMode::default_dynamic_channels(),
            NodeId(1),
            0,
        )
        .unwrap();
    let mut source = Inventory::empty(owner.node);
    source.maps.insert(owner.key, owner.epoch);
    c.reconcile_node(owner.node, "ws://a", cfg(1).capacity, &source, &[], 0)
        .unwrap();
    c.reconcile_node(
        b.node_id(),
        b.ws_endpoint(),
        cfg(2).capacity,
        &b.control_inventory().unwrap(),
        &[],
        0,
    )
    .unwrap();
    c.save_map_image(owner, 1, &137u32.to_le_bytes(), 1)
        .unwrap();
    c.fence_map(owner).unwrap();
    let image = c.plan_map_recovery(owner, 2, |_, _| true).unwrap();
    let stamp = image.stamp;
    let demand = c.map_lease(owner.key).unwrap().demand;
    let epoch = stamp.authority.epoch;
    let app = Arc::new(App {
        restore_hp: 137,
        ..App::default()
    });
    let conflict = || {
        assert!(mount(&b, 1, epoch + 1, &app).is_err());
        assert!(
            b.prepare_world_recovery(
                &image,
                demand,
                |_| panic!("duplicate check"),
                |_| panic!("duplicate load")
            )
            .is_err()
        );
    };
    b.prepare_world_recovery(
        &image,
        demand,
        |_| Ok(()),
        |img| {
            // A competing management operation during application initialization
            // fails immediately, without deadlocking or replacing the reservation.
            conflict();
            load(img, &app)
        },
    )
    .unwrap();
    let wrong = ImageStamp {
        revision: stamp.revision + 1,
        ..stamp
    };
    assert!(b.activate_world_recovery(wrong).is_err());
    assert!(!b.cancel_world_recovery(wrong));
    assert!(mount(&b, 1, epoch + 1, &app).is_err());
    assert!(
        b.prepare_world_recovery(
            &image,
            WorkloadDemand::moba_arena(2),
            |_| panic!(),
            |_| panic!()
        )
        .is_err()
    );
    assert!(b.world_map_shard_id(MapId(1), ChannelId::PRIMARY).is_none());
    assert_eq!(app.calls.load(Ordering::SeqCst), 0);
    c.authorize_map_activation(stamp, b.ws_endpoint(), 3)
        .unwrap();
    drop(c);
    // The start request never arrived. Reopen and let the regular worker
    // complete the durable decision without invoking either callback again.
    let mut c = DurableCluster::open(&path, [26; 16], Duration::from_secs(1)).unwrap();
    c.reconcile_node(
        b.node_id(),
        b.ws_endpoint(),
        cfg(2).capacity,
        &b.control_inventory().unwrap(),
        &[],
        4,
    )
    .unwrap();
    let outcome = recover_world_maps(
        &mut c,
        &[&b],
        || 5,
        |_| panic!("duplicate check"),
        |_| panic!("duplicate load"),
    )
    .unwrap();
    assert_eq!(outcome[0].result.as_ref().unwrap(), &stamp);
    assert!(c.route(MapId(1), None, 6).is_some());
    let id = b.world_map_shard_id(MapId(1), ChannelId::PRIMARY).unwrap();
    assert_eq!(b.activate_world_recovery(stamp).unwrap(), stamp);
    assert_eq!(b.world_map_shard_id(MapId(1), ChannelId::PRIMARY), Some(id));
    assert!(!b.cancel_world_recovery(stamp));
    assert!(b.unmount_open_world_pack_shard(MapId(1), ChannelId::PRIMARY, epoch));
    assert!(
        b.prepare_world_recovery(&image, demand, |_| panic!("retired"), |_| panic!("retired"))
            .is_err()
    );
    assert!(b.activate_world_recovery(stamp).is_err());
    mount(&b, 1, epoch + 1, &app).unwrap();
    assert!(b.activate_world_recovery(stamp).is_err());
    assert!(!b.cancel_world_recovery(stamp));
    b.shutdown().await;
    drop(c);
    fs::remove_dir_all(path).unwrap();
}
