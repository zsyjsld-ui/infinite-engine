use std::num::{NonZeroU16, NonZeroU32};
use std::time::Instant;
use infinite_core::{
    AttributeBuff, BuffModifiers, CombatFrame, CombatReplica, CombatSyncConfig, CombatSyncSender,
    ComponentFields, ComponentFrame, ComponentKey, ComponentKind, ComponentRecord,
    ComponentReplica, ComponentScope, ComponentSender, GridPosition, PeriodicEffect, PeriodicKind,
    PeriodicRefresh, Replica, SPATIAL_PROJECTION_BASE, SpatialFrame, SyncSender, ViewRect, World,
};

fn nz(v: u32) -> NonZeroU32 {
    NonZeroU32::new(v).unwrap()
}

fn pos(x: i32, y: i32) -> GridPosition {
    GridPosition { x, y }
}

#[test]
fn spatial_projections_stay_out_of_world_is_ic_while_replicating_in_ip() {
    let mut world = World::default();
    let mut actors = Vec::new();
    for i in 0..4 {
        let e = world.spawn(pos(1000 + i * 100, 1000)).unwrap();
        world.configure_health(e, 100, nz(100)).unwrap();
        actors.push(e);
    }

    let mut proj_ids = Vec::new();
    for i in 0..32u32 {
        let mut fields = ComponentFields::default();
        fields.set(0, actors[0].index).unwrap();
        fields.set(1, actors[0].generation).unwrap();
        fields.set(3, 1000 + (i as i32 * 25) as u32).unwrap();
        fields.set(4, 1000).unwrap();
        fields.set(5, 2000).unwrap();
        fields.set(6, 1000).unwrap();
        fields.set(7, 1200).unwrap();
        let record = ComponentRecord {
            key: ComponentKey {
                kind: ComponentKind::Projectile,
                instance: 0,
            },
            scope: ComponentScope::Nearby,
            fields,
        };
        let pid = world
            .spawn_spatial_component(pos(1000 + (i as i32) * 25, 1000), record)
            .unwrap();
        assert!(pid.index >= SPATIAL_PROJECTION_BASE);
        assert!(pid.index < 16_777_216, "must stay below guard decoy floor");
        assert_eq!(pid.generation, 1);
        proj_ids.push(pid);
    }

    // Zero projectile entities in World, IS (SpatialFrame), and IC (CombatFrame).
    assert_eq!(world.len(), 4);
    assert_eq!(world.spatial_component_count(), 32);

    world.advance_tick().unwrap();

    let view = ViewRect {
        min: pos(0, 0),
        max: pos(4096, 4096),
    };

    let mut is_frame = SpatialFrame::new(nz(256));
    is_frame.capture(&world).unwrap();
    let mut is_sender = SyncSender::new(1);
    let mut is_replica = Replica::new(1);
    let is_pkt = is_sender.prepare(&is_frame, view).unwrap().unwrap().to_vec();
    is_replica.apply(&is_pkt).unwrap();
    assert_eq!(is_replica.states().len(), 4);

    let mut ic_frame = CombatFrame::new_milliseconds(nz(256));
    ic_frame
        .capture_milliseconds(&world, &[], &[])
        .unwrap();
    let mut ic_sender =
        CombatSyncSender::new_treatments_milliseconds(1, CombatSyncConfig::default()).unwrap();
    let mut ic_replica = CombatReplica::new_treatments_milliseconds(1);
    ic_sender.observe(&ic_frame, view).unwrap();
    let ic_pkt = ic_sender.prepare().unwrap().unwrap().to_vec();
    ic_replica.apply(&ic_pkt).unwrap();
    assert_eq!(ic_replica.states().len(), 4);

    // All 32 projectiles replicate through IP (ComponentFrame / ComponentSender / ComponentReplica).
    let mut ip_frame = ComponentFrame::new(nz(256));
    ip_frame.capture(&world).unwrap();
    let mut ip_sender = ComponentSender::new_with_definitions(1, None);
    let mut ip_replica = ComponentReplica::new_with_definitions(1);
    let ip_pkt = ip_sender.prepare(&ip_frame, view).unwrap().unwrap().to_vec();
    let ip_ack = ip_replica.apply(&ip_pkt).unwrap().acknowledgement();
    ip_sender.acknowledge_packet(&ip_ack).unwrap();
    assert_eq!(
        ip_replica
            .states()
            .iter()
            .filter(|s| s.record.key.kind == ComponentKind::Projectile)
            .count(),
        32
    );

    // Unchanged update emits 0 dirty revisions -> None packet.
    let existing = ip_replica
        .states()
        .iter()
        .find(|s| s.entity == proj_ids[0])
        .unwrap()
        .record;
    world.advance_tick().unwrap();
    assert!(
        !world
            .set_spatial_component(proj_ids[0], pos(1000, 1000), existing)
            .unwrap()
    );
    ip_frame.capture(&world).unwrap();
    assert!(ip_sender.prepare(&ip_frame, view).unwrap().is_none());

    // Moving a spatial projection outside the view removes it cleanly; despawn + respawn bumps generation.
    let narrow_view = ViewRect {
        min: pos(950, 950),
        max: pos(1010, 1050),
    };
    let mut narrow_sender = ComponentSender::new_with_definitions(2, None);
    let mut narrow_replica = ComponentReplica::new_with_definitions(2);
    let pkt1 = narrow_sender
        .prepare(&ip_frame, narrow_view)
        .unwrap()
        .unwrap()
        .to_vec();
    let ack1 = narrow_replica.apply(&pkt1).unwrap().acknowledgement();
    narrow_sender.acknowledge_packet(&ack1).unwrap();
    assert_eq!(narrow_replica.states().len(), 1);
    assert_eq!(narrow_replica.states()[0].entity, proj_ids[0]);

    world.advance_tick().unwrap();
    world
        .set_spatial_component_position(proj_ids[0], pos(3000, 1000))
        .unwrap();
    ip_frame.capture(&world).unwrap();
    let pkt2 = narrow_sender
        .prepare(&ip_frame, narrow_view)
        .unwrap()
        .unwrap()
        .to_vec();
    let ack2 = narrow_replica.apply(&pkt2).unwrap().acknowledgement();
    narrow_sender.acknowledge_packet(&ack2).unwrap();
    assert!(narrow_replica.states().is_empty());

    world.advance_tick().unwrap();
    for &pid in &proj_ids {
        world.despawn_spatial_component(pid).unwrap();
    }
    assert_eq!(world.spatial_component_count(), 0);
    ip_frame.capture(&world).unwrap();
    let ip_rm = ip_sender.prepare(&ip_frame, view).unwrap().unwrap().to_vec();
    ip_replica.apply(&ip_rm).unwrap();
    assert!(ip_replica.states().is_empty());

    let recycled = world
        .spawn_spatial_component(pos(1000, 1000), existing)
        .unwrap();
    assert_eq!(recycled.generation, 2);
}

#[test]
fn incremental_spatial_capture_matches_full_capture_across_1000_stationary_and_structural_churn() {
    let mut world = World::default();
    let mut entities = Vec::with_capacity(1004);
    for i in 0..1004usize {
        let p = pos(256 + ((i % 40) as i32) * 192, 256 + ((i / 40) as i32) * 192);
        let e = world.spawn(p).unwrap();
        world.configure_health(e, 100, nz(100)).unwrap();
        entities.push(e);
    }

    world.advance_tick().unwrap();

    let mut inc_frame = SpatialFrame::new(nz(256));
    let mut full_frame = SpatialFrame::new(nz(256));

    // Initial bootstrap builds full spatial index.
    let initial_updated = inc_frame.capture_incremental(&world).unwrap();
    full_frame.capture(&world).unwrap();
    assert_eq!(initial_updated, 1004);

    let view = ViewRect {
        min: pos(0, 0),
        max: pos(4096, 4096),
    };
    let mut inc_sender = SyncSender::new(11);
    let mut full_sender = SyncSender::new(11);
    let mut inc_rep = Replica::new(11);
    let mut full_rep = Replica::new(11);

    let p_inc = inc_sender.prepare(&inc_frame, view).unwrap().unwrap().to_vec();
    let p_full = full_sender.prepare(&full_frame, view).unwrap().unwrap().to_vec();
    assert_eq!(p_inc, p_full);
    let ack = inc_rep.apply(&p_inc).unwrap().acknowledgement();
    full_rep.apply(&p_full).unwrap();
    inc_sender.acknowledge_packet(&ack).unwrap();
    full_sender.acknowledge_packet(&ack).unwrap();

    // Move only 4 active actors across 25 ticks (crossing cell boundaries); 1,000 stay asleep.
    let mut inc_ns = 0u128;
    let mut full_ns = 0u128;
    for step in 1..=25i32 {
        world.advance_tick().unwrap();
        for (m, &e) in entities.iter().take(4).enumerate() {
            let np = pos(256 + step * 95 + (m as i32) * 64, 256 + step * 55);
            world.set_position(e, np).unwrap();
        }

        let t0 = Instant::now();
        let touched = inc_frame.capture_incremental(&world).unwrap();
        inc_ns += t0.elapsed().as_nanos();
        assert_eq!(touched, 4, "only the 4 dirty movers should be re-indexed");

        let t1 = Instant::now();
        full_frame.capture(&world).unwrap();
        full_ns += t1.elapsed().as_nanos();

        let pkt_i = inc_sender.prepare(&inc_frame, view).unwrap().unwrap().to_vec();
        let pkt_f = full_sender.prepare(&full_frame, view).unwrap().unwrap().to_vec();
        assert_eq!(pkt_i, pkt_f);
        let ack = inc_rep.apply(&pkt_i).unwrap().acknowledgement();
        full_rep.apply(&pkt_f).unwrap();
        inc_sender.acknowledge_packet(&ack).unwrap();
        full_sender.acknowledge_packet(&ack).unwrap();
    }

    // Structural despawn triggers safe full rebuild once, then resumes O(k) incremental updates.
    world.advance_tick().unwrap();
    world.despawn(entities[500]).unwrap();
    let rebuilt = inc_frame.capture_incremental(&world).unwrap();
    full_frame.capture(&world).unwrap();
    assert_eq!(rebuilt, 1003);
    let pkt_i = inc_sender.prepare(&inc_frame, view).unwrap().unwrap().to_vec();
    let pkt_f = full_sender.prepare(&full_frame, view).unwrap().unwrap().to_vec();
    assert_eq!(pkt_i, pkt_f);
    let ack = inc_rep.apply(&pkt_i).unwrap().acknowledgement();
    full_rep.apply(&pkt_f).unwrap();
    inc_sender.acknowledge_packet(&ack).unwrap();
    full_sender.acknowledge_packet(&ack).unwrap();

    world.advance_tick().unwrap();
    world.set_position(entities[0], pos(3000, 3000)).unwrap();
    assert_eq!(inc_frame.capture_incremental(&world).unwrap(), 1);
    full_frame.capture(&world).unwrap();

    let pkt_i = inc_sender.prepare(&inc_frame, view).unwrap().unwrap().to_vec();
    let pkt_f = full_sender.prepare(&full_frame, view).unwrap().unwrap().to_vec();
    assert_eq!(pkt_i, pkt_f);

    println!(
        "CORE_INCREMENTAL_CAPTURE_METRICS {{\"entities\":1004,\"movers\":4,\"ticks\":25,\"incremental_total_ns\":{inc_ns},\"full_total_ns\":{full_ns}}}"
    );
}

#[test]
fn zero_alloc_effect_and_component_diffing_skips_unchanged_revisions() {
    let mut world = World::default();
    let e = world.spawn(pos(512, 512)).unwrap();
    world.configure_health(e, 500, nz(500)).unwrap();
    world
        .configure_attributes(
            e,
            infinite_core::CombatAttributes {
                attack: 50,
                break_power: 10,
                defense: 20,
                maximum_health: nz(500),
                maximum_resource: 100,
                level: NonZeroU16::new(1).unwrap(),
            },
        )
        .unwrap();

    let mut mods = BuffModifiers::default();
    mods.flat[0] = 25;
    world
        .apply_buff(AttributeBuff {
            source: e,
            target: e,
            key: 11,
            duration: NonZeroU16::new(100).unwrap(),
            modifiers: mods,
        })
        .unwrap();
    world
        .apply_periodic(PeriodicEffect {
            source: e,
            target: e,
            key: 22,
            kind: PeriodicKind::Damage,
            amount: nz(15),
            first_delay: 10,
            interval: NonZeroU16::new(10).unwrap(),
            pulses: NonZeroU16::new(4).unwrap(),
            refresh: PeriodicRefresh::Replace,
        })
        .unwrap();

    assert!(
        world
            .publish_effect_components(e, ComponentScope::Owner)
            .unwrap()
    );
    world.advance_tick().unwrap();
    let mut frame = ComponentFrame::new(nz(256));
    frame.capture(&world).unwrap();

    let view = ViewRect {
        min: pos(0, 0),
        max: pos(2048, 2048),
    };
    let mut sender = ComponentSender::new_with_definitions(5, Some(e));
    let mut replica = ComponentReplica::new_with_definitions(5);
    let initial = sender.prepare(&frame, view).unwrap().unwrap().to_vec();
    let ack = replica.apply(&initial).unwrap().acknowledgement();
    sender.acknowledge_packet(&ack).unwrap();
    assert_eq!(replica.states().len(), 2);

    // 50 unchanged republishes must return false (0 dirty marks) and emit 0 wire bytes.
    for _ in 0..50 {
        assert!(
            !world
                .publish_effect_components(e, ComponentScope::Owner)
                .unwrap()
        );
        world.advance_tick().unwrap();
        frame.capture(&world).unwrap();
        assert!(sender.prepare(&frame, view).unwrap().is_none());
    }
}
