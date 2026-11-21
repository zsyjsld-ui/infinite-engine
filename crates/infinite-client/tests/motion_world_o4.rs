use std::num::{NonZeroU16, NonZeroU32};
use infinite_client::battle::BattleClient;
use infinite_core::{
    CollisionMap, CombatFrame, ComponentFields, ComponentFrame, ComponentKey, ComponentKind,
    ComponentRecord, ComponentScope, GridPosition, HealthError, MapWork, World, DEFAULT_TICK_MS,
};
use infinite_protocol::{
    asset::MapAsset,
    battle::{self, Owner, Welcome},
    wire,
};
use infinite_runtime::{
    BattleInput, BattlePhase, Config as RuntimeConfig, ControlToken, Input, MovementRuntime,
};

#[test]
fn motion_only_world_allocates_zero_domain_columns_and_upgrades_on_demand() {
    let n = |v| NonZeroU32::new(v).unwrap();
    let make_map = || CollisionMap::new(GridPosition::default(), n(64), n(64), n(256)).unwrap();

    let mut full_world = World::with_map(DEFAULT_TICK_MS, make_map());
    let mut motion_world = World::with_motion_map(DEFAULT_TICK_MS, make_map());
    assert!(full_world.domain_columns_allocated());
    assert!(!motion_world.domain_columns_allocated());

    let mut motion_entities = Vec::new();
    for i in 0..256 {
        let pos = GridPosition {
            x: 512 + (i % 16) * 256,
            y: 512 + (i / 16) * 256,
        };
        full_world.spawn(pos).unwrap();
        motion_entities.push(motion_world.spawn(pos).unwrap());
    }

    let full_domain_bytes = full_world.domain_entity_column_capacity_bytes();
    let motion_domain_bytes = motion_world.domain_entity_column_capacity_bytes();
    println!(
        "[O4 256-entity World] full_domain_bytes={} vs motion_domain_bytes={}",
        full_domain_bytes, motion_domain_bytes
    );
    assert!(
        full_domain_bytes >= 80_000,
        "256-entity full ARPG world retains >80KB of domain columns, got {full_domain_bytes}"
    );
    assert_eq!(
        motion_domain_bytes, 0,
        "motion-only world must allocate 0 bytes across all 11 ARPG domain column families"
    );

    // Move, navigate, despawn, read domain getters, and capture frames without triggering allocation!
    let e0 = motion_entities[0];
    motion_world
        .move_to(
            e0,
            GridPosition { x: 4096, y: 4096 },
            NonZeroU16::new(3200).unwrap(),
        )
        .unwrap();
    for _ in 0..5 {
        motion_world.advance_tick().unwrap();
    }
    assert_eq!(motion_world.health(e0), Err(HealthError::Unconfigured));
    assert!(motion_world.components(e0).unwrap().is_empty());
    assert!(motion_world.shield(e0).unwrap().is_none());
    assert!(motion_world.attack_state(e0).unwrap().intent.is_none());
    let mut fx = Vec::new();
    motion_world.entity_effects(e0, &mut fx).unwrap();
    assert!(fx.is_empty());
    let _ = motion_world.map_activity(MapWork::default());

    let mut combat_frame = CombatFrame::new(n(4096));
    combat_frame.capture(&motion_world, &[]).unwrap();
    let mut comp_frame = ComponentFrame::new(n(4096));
    comp_frame.capture(&motion_world).unwrap();

    motion_world.despawn(motion_entities[128]).unwrap();
    assert!(!motion_world.domain_columns_allocated());
    assert_eq!(motion_world.domain_entity_column_capacity_bytes(), 0);

    // Transparently upgrade on first domain mutation!
    motion_world.configure_health(e0, 100, n(100)).unwrap();
    assert!(motion_world.domain_columns_allocated());
    assert_eq!(motion_world.health(e0).unwrap().current, 100);
    motion_world
        .set_component(
            e0,
            ComponentRecord {
                key: ComponentKey {
                    kind: ComponentKind::Appearance,
                    instance: 0,
                },
                scope: ComponentScope::Nearby,
                fields: ComponentFields::from_words(&[1, 2]).unwrap(),
            },
        )
        .unwrap();
    assert_eq!(motion_world.components(e0).unwrap().len(), 1);
}

#[test]
fn battle_client_prediction_replica_keeps_zero_domain_column_bytes() {
    let n = |v| NonZeroU32::new(v).unwrap();
    let make_asset = || MapAsset {
        map: CollisionMap::new(GridPosition::default(), n(64), n(64), n(256)).unwrap(),
        hash: [0xAB; 32],
    };

    let mut server_move = MovementRuntime::new(make_asset().map, RuntimeConfig::default()).unwrap();
    let token = ControlToken { id: 1, epoch: 7 };
    let owner_entity = server_move
        .attach(token, GridPosition { x: 1024, y: 1024 }, 3200)
        .unwrap();

    let mut client = BattleClient::new(make_asset());
    let welcome = battle::welcome(&Welcome {
        epoch: 7,
        actor: 1,
        instance: 55,
        map: [0xAB; 32],
        stream: 9,
        owner: owner_entity,
        targets: Vec::new(),
    })
    .unwrap();
    client.receive(&welcome, 0).unwrap();

    let view = server_move.view(1).unwrap();
    let raw_state = wire::state(view, None, 0);
    let owner_pkt = battle::owner(
        Owner {
            retired: 0,
            received: 0,
            intent: 0,
            target: None,
            phase: BattlePhase::Idle,
        },
        &raw_state,
    )
    .unwrap();
    client.receive(&owner_pkt, 0).unwrap();

    // Issue predicted RouteGoal movement and sample multiple frames.
    let cmd = client
        .command(
            1,
            BattleInput::Move(Input::RouteGoal(GridPosition { x: 3072, y: 2048 })),
        )
        .unwrap();
    client.commit(&cmd, 10_000).unwrap();
    for step in 1..=10 {
        let sample = client.movement_mut().sample(step * 25_000).unwrap();
        assert!(sample.presentation.x >= 1024);
    }

    assert_eq!(
        client.movement().domain_entity_column_capacity_bytes(),
        0,
        "BattleClient prediction World must retain 0 bytes of unused ARPG domain columns"
    );
}
