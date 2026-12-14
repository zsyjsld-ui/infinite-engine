use std::num::{NonZeroU16, NonZeroU32};
use infinite_client::{battle::BattleClient, visibility::RemoteSet};
use infinite_core::{
    CadenceGrace, CadenceTiming, CollisionMap, CombatConnections, DirectionRemainder,
    GridPosition as P, MAX_MOTION_WINDOW_PACKETS, NetworkBudget, NetworkConfig, PathPlanner,
    SpatialFrame, SyncSender, ViewRect, World, WriteProgress,
};
use infinite_protocol::{asset::MapAsset, battle as wire, wire as motion};
use infinite_runtime::{
    AttackSkill, AreaRule, AreaShape, BattleInput as I, BattlePhase, BattleRuntime, BattleSkill,
    CastCommand, ChasePolicy, Config, ControlToken as T, Input, MovementRuntime, TargetedAttack,
};

fn n32(v: u32) -> NonZeroU32 {
    NonZeroU32::new(v).unwrap()
}

fn n16(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v).unwrap()
}

fn pack_asset_with_rects(w: u32, h: u32, cell: u32, rects: &[(u32, u32, u32, u32)]) -> Vec<u8> {
    let mut b = b"IPACKMAP-V1:sync_suite\0".to_vec();
    for v in [w, h, cell, rects.len() as u32] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    for &(x0, y0, x1, y1) in rects {
        for v in [x0, y0, x1, y1] {
            b.extend_from_slice(&v.to_le_bytes());
        }
    }
    b
}

fn default_attack(range: u32, windup_ms: u32) -> TargetedAttack {
    TargetedAttack {
        skill: 0,
        timing_ms: CadenceTiming {
            cooldown: 400,
            recovery: None,
        },
        windup_ms,
        range,
        damage: n32(25),
        require_sight: true,
    }
}

fn owner_packet(b: &BattleRuntime, id: u64) -> Vec<u8> {
    let mv = b.movement().view(id).unwrap();
    let meta = b.view(id).unwrap().into();
    let sample_us = b.movement().tick().0 * 50_000;
    wire::owner(
        meta,
        &motion::state(mv, b.movement().checkpoint(id).unwrap().as_ref(), sample_us),
    )
    .unwrap()
}

#[test]
fn p0_1_sliding_window_streams_full_20hz_under_200ms_rtt_and_cumulative_acks() {
    let mk_map = || CollisionMap::new(P { x: 0, y: 0 }, n32(32), n32(32), n32(256)).unwrap();
    let map = mk_map();
    let mut world = World::with_map(infinite_core::DEFAULT_TICK_MS, mk_map());
    let owner = world.spawn(P { x: 512, y: 512 }).unwrap();
    let runner = world.spawn(P { x: 1024, y: 1024 }).unwrap();
    world.move_to(runner, P { x: 7500, y: 1024 }, n16(3200)).unwrap();

    let view = ViewRect {
        min: P { x: 0, y: 0 },
        max: P { x: 8000, y: 4000 },
    };

    // 1. Legacy 1-packet Stop-and-Wait sender under 200ms (4-tick) RTT:
    let mut legacy_sender = SyncSender::new_compact_v3(77, None);
    let mut legacy_frame = SpatialFrame::new(n32(256));
    let mut legacy_world = World::with_map(infinite_core::DEFAULT_TICK_MS, mk_map());
    let _ = legacy_world.spawn(P { x: 512, y: 512 }).unwrap();
    let legacy_runner = legacy_world.spawn(P { x: 1024, y: 1024 }).unwrap();
    legacy_world.move_to(legacy_runner, P { x: 7500, y: 1024 }, n16(3200)).unwrap();
    let mut legacy_remote = RemoteSet::new(77, owner);
    let mut legacy_in_flight_acks: Vec<(u64, [u8; 20])> = Vec::new();
    let mut legacy_sent = 0usize;
    for tick in 1..=16u64 {
        legacy_world.advance_tick().unwrap();
        legacy_frame.capture(&legacy_world).unwrap();
        for (_, ack) in legacy_in_flight_acks.iter().filter(|(due, _)| *due == tick) {
            legacy_sender.acknowledge_packet(ack).unwrap();
        }
        legacy_in_flight_acks.retain(|(due, _)| *due > tick);
        if let Ok(Some(pkt)) = legacy_sender.prepare(&legacy_frame, view) {
            let bytes = pkt.to_vec();
            let ack = legacy_remote.apply(&bytes, &map, tick * 50_000).unwrap();
            legacy_in_flight_acks.push((tick + 4, ack));
            legacy_sent += 1;
        }
    }
    assert!(
        legacy_sent <= 5,
        "1-packet Stop-and-Wait under 200ms RTT stalls down to <= 5 packets in 16 ticks, got {legacy_sent}"
    );

    // 2. New Sliding-Window CombatConnections + MotionPeer (`MAX_MOTION_WINDOW_PACKETS = 16`):
    let mut net = CombatConnections::new(900, NetworkConfig::default()).unwrap();
    net.configure_motion_bandwidth_v2(true, None);
    net.configure_motion_window(MAX_MOTION_WINDOW_PACKETS);
    let conn = net.connect().unwrap();
    let stream = net.status(conn).unwrap().stream;
    net.set_motion_view(conn, view).unwrap();

    let mut remote = RemoteSet::new(stream, owner);
    let mut frame = SpatialFrame::new(n32(256));
    let mut delayed_acks: Vec<(u64, [u8; 20])> = Vec::new();
    let mut delivered_packets: Vec<Vec<u8>> = Vec::new();
    let mut notices = Vec::new();

    for tick in 1..=16u64 {
        world.advance_tick().unwrap();
        frame.capture(&world).unwrap();

        // Deliver only every 3rd ACK after a 200ms (4-tick) RTT delay (testing cumulative ACK pruning!):
        for (_, ack) in delayed_acks.iter().filter(|(due, _)| *due == tick) {
            net.acknowledge(conn, ack).unwrap();
        }
        delayed_acks.retain(|(due, _)| *due > tick);

        let mut wire_buf = Vec::new();
        let mut budget = NetworkBudget { work: 16, bytes: 16_384 };
        let mut total_pkts = 0usize;
        while budget.work > 0 {
            let report = net
                .poll_with_motion(tick * 50, &frame, &mut budget, &mut notices, |_, part| {
                    wire_buf.extend_from_slice(part);
                    WriteProgress::Written(part.len())
                })
                .unwrap();
            assert!(notices.is_empty(), "unexpected notices: {notices:?}");
            total_pkts += report.packets;
            if report.writes == 0 {
                break;
            }
        }
        assert!(
            total_pkts >= 1,
            "tick {tick} must stream non-blockingly at full 20Hz"
        );
        let mut cursor = 0usize;
        let mut fresh_applied = false;
        while cursor < wire_buf.len() {
            let len = u32::from_le_bytes(wire_buf[cursor..cursor + 4].try_into().unwrap()) as usize;
            let payload = wire_buf[cursor + 4..cursor + 4 + len].to_vec();
            cursor += 4 + len;
            assert_eq!(&payload[..3], b"IS\x03");
            let seq = u64::from_le_bytes(payload[12..20].try_into().unwrap());
            let ack = remote.apply(&payload, &map, tick * 50_000).unwrap();
            if seq == tick {
                fresh_applied = true;
                delivered_packets.push(payload);
                if tick % 3 == 0 || tick == 16 {
                    delayed_acks.push((tick + 4, ack));
                }
            }
        }
        assert!(fresh_applied, "fresh sequence {tick} must be emitted immediately on tick {tick}");
    }

    assert_eq!(
        delivered_packets.len(),
        16,
        "sliding window must deliver all 16/16 ticks (full 20Hz) despite 200ms RTT"
    );
    // Exact historical packet replay on windowed Replica returns cumulative ACK without OutOfOrder fault:
    let dup_ack = remote.apply(&delivered_packets[2], &map, 850_000).unwrap();
    let latest_seq = u64::from_le_bytes(dup_ack[12..20].try_into().unwrap());
    assert_eq!(latest_seq, 16, "duplicate historical packet must emit cumulative ACK=16");
}

#[test]
fn p0_2_remote_timeline_jitter_buffer_and_120ms_dead_reckoning_eliminate_walk_stop_walk() {
    let mk_walled_map = || {
        let mut m = CollisionMap::new(P { x: 0, y: 0 }, n32(32), n32(32), n32(256)).unwrap();
        // Place a vertical wall at cell x = 14 (`x = 3584..3840`) to also verify wall-safe dead reckoning.
        for cy in 0..32 {
            m.set_blocked(14, cy, true).unwrap();
        }
        m.prepare_navigation();
        m.prepare_target_selection();
        m
    };
    let map = mk_walled_map();

    let mut world = World::with_map(infinite_core::DEFAULT_TICK_MS, mk_walled_map());
    let owner = world.spawn(P { x: 256, y: 512 }).unwrap();
    let monster = world.spawn(P { x: 1024, y: 1024 }).unwrap();
    world.move_to(monster, P { x: 3450, y: 1024 }, n16(3200)).unwrap();

    let mut sender = SyncSender::new_compact_v3(55, None);
    sender.set_window_capacity(MAX_MOTION_WINDOW_PACKETS);
    let mut remote = RemoteSet::new(55, owner);
    let mut frame = SpatialFrame::new(n32(256));
    let view = ViewRect {
        min: P { x: 0, y: 0 },
        max: P { x: 5000, y: 3000 },
    };

    // Initial baseline at t = 0:
    frame.capture(&world).unwrap();
    let pkt0 = sender.prepare(&frame, view).unwrap().unwrap().to_vec();
    remote.apply(&pkt0, &map, 0).unwrap();
    remote.sample(&map, 0, 8192).unwrap();

    // Generate 8 server ticks (400ms), injecting jitter AND stalling ticks 4 & 5 until t = 310ms (110ms gap!):
    let arrival_times_us = [
        55_000u64,  // tick 1 (+5ms jitter)
        118_000,    // tick 2 (+18ms jitter)
        142_000,    // tick 3 (-8ms jitter)
        310_000,    // tick 4 (stalled 110ms!)
        312_000,    // tick 5 (arrives in burst right after stall!)
        345_000,    // tick 6
        405_000,    // tick 7
        450_000,    // tick 8
    ];
    let mut scheduled: Vec<(u64, Vec<u8>)> = Vec::new();
    for (i, &arrive_us) in arrival_times_us.iter().enumerate() {
        let _ = i;
        world.advance_tick().unwrap();
        frame.capture(&world).unwrap();
        let pkt = sender.prepare(&frame, view).unwrap().unwrap().to_vec();
        scheduled.push((arrive_us, pkt));
    }

    let mut next_pkt = 0usize;
    let mut prev_x = 1024i32;
    let mut freeze_frames_during_stall = 0usize;
    for frame_idx in 1..=28u64 {
        let now_us = frame_idx * 16_000; // 62.5 FPS render loop
        while next_pkt < scheduled.len() && scheduled[next_pkt].0 <= now_us {
            remote.apply(&scheduled[next_pkt].1, &map, scheduled[next_pkt].0).unwrap();
            next_pkt += 1;
        }
        let (samples, _) = remote.sample(&map, now_us, 8192).unwrap();
        let m = samples.iter().find(|s| s.entity == monster).unwrap();
        assert!(map.is_walkable(m.position), "sampled position must always remain walkable");
        assert!(
            m.position.x >= prev_x,
            "timeline + dead reckoning must move monotonically without backward snap at t={now_us}us ({prev_x} -> {})",
            m.position.x
        );
        // Check the 142ms..304ms packet-loss gap: dead reckoning (<=120ms) + buffered timeline must keep moving!
        if (160_000..=288_000).contains(&now_us) && m.position.x == prev_x {
            freeze_frames_during_stall += 1;
        }
        prev_x = m.position.x;
    }
    assert_eq!(
        freeze_frames_during_stall, 0,
        "monster must have 0 freeze frames across a 110ms packet stall thanks to jitter buffer + 120ms dead reckoning"
    );

    // Now verify dead reckoning into the wall at x = 3584 never clips into blocked cell 14:
    let mut wall_world = World::with_map(infinite_core::DEFAULT_TICK_MS, mk_walled_map());
    let wall_owner = wall_world.spawn(P { x: 256, y: 512 }).unwrap();
    let charger = wall_world.spawn(P { x: 3400, y: 1024 }).unwrap();
    wall_world.move_to(charger, P { x: 3560, y: 1024 }, n16(4000)).unwrap();
    let mut s2 = SyncSender::new_compact_v3(56, None);
    s2.set_window_capacity(8);
    let mut r2 = RemoteSet::new(56, wall_owner);
    let mut f2 = SpatialFrame::new(n32(256));
    f2.capture(&wall_world).unwrap();
    r2.apply(s2.prepare(&f2, view).unwrap().unwrap(), &map, 0).unwrap();
    r2.sample(&map, 0, 8192).unwrap();
    wall_world.advance_tick().unwrap();
    f2.capture(&wall_world).unwrap();
    r2.apply(s2.prepare(&f2, view).unwrap().unwrap(), &map, 50_000).unwrap();
    for step in 1..=20u64 {
        let (out, _) = r2.sample(&map, 50_000 + step * 16_000, 8192).unwrap();
        let pos = out.iter().find(|s| s.entity == charger).unwrap().position;
        assert!(
            map.is_walkable(pos) && pos.x < 3584,
            "dead reckoning must stop cleanly against wall at x < 3584, got {:?}",
            pos
        );
    }
}

#[test]
fn p1_3_server_lag_comp_180ms_hits_moving_target_and_blocks_post_teleport_hits() {
    let raw = pack_asset_with_rects(64, 64, 256, &[]);
    let map = MapAsset::decode(&raw).unwrap();
    let mr = MovementRuntime::new(map.map, Config::default()).unwrap();
    let mut b = BattleRuntime::new(
        mr,
        8,
        CadenceGrace {
            maximum: 80,
            divisor: n32(10),
        },
        ChasePolicy {
            route_updates_per_step: 8,
            ..ChasePolicy::default()
        },
    )
    .unwrap();
    b.set_catchup_enabled(true);

    // Register instant melee/point AoE skill #10 (`range = 600`, `GroundCircle radius = 160`)
    let atk_prof = default_attack(600, 0);
    let player_tok = T { id: 1, epoch: 1 };
    let mob_tok = T { id: 2, epoch: 1 };
    let blink_tok = T { id: 3, epoch: 1 };

    let _player = b
        .attach(player_tok, P { x: 2000, y: 2000 }, 3200, 200, n32(200), atk_prof)
        .unwrap();
    let mob = b
        .attach(mob_tok, P { x: 2560, y: 2000 }, 3600, 200, n32(200), atk_prof)
        .unwrap();
    let blinker = b
        .attach(blink_tok, P { x: 2000, y: 2480 }, 3200, 200, n32(200), atk_prof)
        .unwrap();

    // Mark `mob` as autonomous PvE monster (180ms cap) while `blinker` is PvP player (150ms cap):
    b.enable_autonomy(infinite_runtime::AutonomyConfig::default()).unwrap();
    b.register_monster(
        mob_tok,
        infinite_core::AiSenses {
            aggro_radius: 1200,
            leash_radius: 3000,
            bonus_radius: 1500,
            attack_range: 600,
            attack_break_range: 700,
        },
    )
    .unwrap();

    let aoe_skill = BattleSkill::Attack(AttackSkill {
        profile: TargetedAttack {
            skill: 10,
            timing_ms: CadenceTiming {
                cooldown: 200,
                recovery: None,
            },
            windup_ms: 0,
            range: 900,
            damage: n32(30),
            require_sight: true,
        },
        area: Some(AreaRule {
            shape: AreaShape::GroundCircle { radius: n32(140) },
            target_mask: 1,
            scale_per_mille: [1000, 1000, 1000, 1000],
            overlap_direction: P { x: 1, y: 0 },
        }),
        physical: None,
        resource_cost: 0,
    });
    b.grant_skill(player_tok, aoe_skill).unwrap();
    b.set_area_target(mob, 1, 1).unwrap();
    b.set_area_target(blinker, 1, 2).unwrap();

    // Monster sprints East away from player (`x = 2560` -> `2740` -> `2920` -> `3100` over 150ms = 3 ticks):
    b.submit(mob_tok, 1, I::Move(Input::Direction { x: 32767, y: 0 }))
        .unwrap();
    for _ in 0..3 {
        b.step().unwrap();
        b.clear_feedback();
    }
    let live_mob_pos = b.movement().world().position(mob).unwrap();
    assert!(
        live_mob_pos.x > 2900,
        "monster already ran well outside 600 range: {:?}",
        live_mob_pos
    );

    // 1. Ground-targeted instant AoE aimed at `(2580, 2000)` where monster was 150ms ago (<= 180ms PvE cap):
    b.submit_cast(
        player_tok,
        1,
        CastCommand::CastPoint {
            skill_id: 10,
            flags: 0,
            aim: P { x: 2580, y: 2000 },
        },
    )
    .unwrap();
    b.step().unwrap();
    b.clear_feedback();
    let hp_after_rewound_hit = b.movement().world().health(mob).unwrap().current;
    assert_eq!(
        hp_after_rewound_hit, 170,
        "150ms historical position within 180ms PvE lag-comp cap must register hit"
    );

    // 2. Advance another 5 ticks (250ms > 180ms cap) so `(2580, 2000)` ages out of the 180ms window:
    for _ in 0..5 {
        b.step().unwrap();
        b.clear_feedback();
    }
    b.submit_cast(
        player_tok,
        2,
        CastCommand::CastPoint {
            skill_id: 10,
            flags: 0,
            aim: P { x: 2580, y: 2000 },
        },
    )
    .unwrap();
    b.step().unwrap();
    b.clear_feedback();
    assert_eq!(
        b.movement().world().health(mob).unwrap().current,
        170,
        "positions older than 180ms must be strictly rejected"
    );

    // 3. Anti-Blink / Teleport gate: `blinker` sits in range at `(2000, 2480)` (`dist = 480 <= 900`),
    //    then `relocate`s (teleports) out to `(2000, 4500)` right before cast lands on `(2000, 2480)`!
    for _ in 0..5 {
        b.step().unwrap();
        b.clear_feedback();
    }
    assert_eq!(b.movement().world().health(blinker).unwrap().current, 200);
    b.relocate(blink_tok, P { x: 2000, y: 4500 }).unwrap();
    b.submit_cast(
        player_tok,
        3,
        CastCommand::CastPoint {
            skill_id: 10,
            flags: 0,
            aim: P { x: 2000, y: 2480 },
        },
    )
    .unwrap();
    b.step().unwrap();
    b.clear_feedback();
    assert_eq!(
        b.movement().world().health(blinker).unwrap().current,
        200,
        "motion_revision bump on relocate/blink must immediately invalidate pre-teleport lag-comp hits!"
    );
}

#[test]
fn p1_4_velocity_led_chase_intercepts_fleeing_target_and_preserves_route_carry() {
    let raw = pack_asset_with_rects(64, 64, 256, &[]);
    let map = MapAsset::decode(&raw).unwrap();
    let mr = MovementRuntime::new(map.map, Config::default()).unwrap();
    let mut b = BattleRuntime::new(
        mr,
        4,
        CadenceGrace {
            maximum: 80,
            divisor: n32(10),
        },
        ChasePolicy {
            repath_ticks: 3,
            retarget_distance: 48,
            route_updates_per_step: 4,
        },
    )
    .unwrap();
    b.set_catchup_enabled(true);

    let chaser_tok = T { id: 1, epoch: 1 };
    let runner_tok = T { id: 2, epoch: 1 };
    let melee = default_attack(320, 50);
    let _chaser = b
        .attach(chaser_tok, P { x: 2000, y: 2450 }, 3600, 100, n32(100), melee)
        .unwrap();
    let runner = b
        .attach(runner_tok, P { x: 2350, y: 2000 }, 2400, 100, n32(100), melee)
        .unwrap();

    // Runner sprints East continuously while chaser initiates `Attack(runner)` from South-West:
    b.submit(runner_tok, 1, I::Move(Input::Direction { x: 32767, y: 0 }))
        .unwrap();
    b.step().unwrap();
    b.clear_feedback();
    assert!(
        b.movement().entity_velocity_per_s(runner).unwrap().0 > 1800,
        "server velocity tracker must measure runner's eastward velocity"
    );

    b.submit(chaser_tok, 1, I::Attack(runner)).unwrap();
    let mut landed_hit = false;
    for _ in 0..32 {
        b.step().unwrap();
        b.clear_feedback();
        if b.movement().world().health(runner).unwrap().current < 100 {
            landed_hit = true;
            break;
        }
        assert_ne!(
            b.view(1).unwrap().phase,
            BattlePhase::Unreachable,
            "velocity-led pursuit must never stall or fail"
        );
    }
    assert!(landed_hit, "velocity-led pursuit must intercept fleeing target and land melee hit");
}

#[test]
fn p2_5_curved_steering_preserves_subpixel_remainder_with_exact_client_server_parity() {
    // 1. Pure math check: 50 micro-turns of ~2.5° each at 10ms slices must retain >99% full speed
    //    (whereas zeroing DirectionRemainder every 10ms loses ~25-40% of distance!).
    let speed = 3233u16;
    let slice_us = 10_000u32;
    let mut rem_preserved = DirectionRemainder::default();
    let mut rem_wiped = DirectionRemainder::default();
    let mut dist_preserved = 0.0f64;
    let mut dist_wiped = 0.0f64;
    for step in 0..80 {
        let angle = (step as f64) * 0.035; // ~2.0° per step
        let dx = (angle.cos() * 32767.0).trunc() as i16;
        let dy = (angle.sin() * 32767.0).trunc() as i16;
        if step > 0 {
            rem_preserved.rotate_towards(dx, dy);
            rem_wiped = DirectionRemainder::default();
        }
        let dp = rem_preserved
            .displacement(i32::from(dx), i32::from(dy), speed, slice_us)
            .unwrap();
        let dw = rem_wiped
            .displacement(i32::from(dx), i32::from(dy), speed, slice_us)
            .unwrap();
        dist_preserved += ((dp.x as f64).powi(2) + (dp.y as f64).powi(2)).sqrt();
        dist_wiped += ((dw.x as f64).powi(2) + (dw.y as f64).powi(2)).sqrt();
    }
    let expected_dist = (speed as f64) * 0.80;
    assert!(
        dist_preserved >= expected_dist * 0.985,
        "rotate_towards must preserve >=98.5% arc speed (got {dist_preserved:.1} vs expected {expected_dist:.1}, wiped={dist_wiped:.1})"
    );
    assert!(
        dist_preserved > dist_wiped + 15.0,
        "rotate_towards must recover lost sub-unit carry ({dist_preserved:.1} vs wiped {dist_wiped:.1})"
    );

    // 2. Full client-server lockstep parity check across throttled 50ms curved steering updates:
    let raw = pack_asset_with_rects(64, 64, 256, &[]);
    let map = MapAsset::decode(&raw).unwrap();
    let hash = map.hash;
    let mr = MovementRuntime::new(map.map, Config::default()).unwrap();
    let mut b = BattleRuntime::new(
        mr,
        4,
        CadenceGrace {
            maximum: 80,
            divisor: n32(10),
        },
        ChasePolicy {
            route_updates_per_step: 4,
            ..ChasePolicy::default()
        },
    )
    .unwrap();
    b.set_catchup_enabled(true);
    let owner = b
        .attach(
            T { id: 1, epoch: 7 },
            P { x: 4000, y: 4000 },
            3233,
            100,
            n32(100),
            default_attack(400, 50),
        )
        .unwrap();
    let mut c = BattleClient::new(MapAsset::decode(&raw).unwrap());
    c.set_catchup_mode(true);
    c.receive(
        &wire::welcome(&wire::Welcome {
            epoch: 7,
            actor: 1,
            instance: 1,
            map: hash,
            stream: 10,
            owner,
            targets: vec![],
        })
        .unwrap(),
        0,
    )
    .unwrap();
    c.receive(&owner_packet(&b, 1), 0).unwrap();

    for tick in 0..12u64 {
        let now_us = tick * 50_000;
        let angle = (tick as f64) * 0.08; // ~4.6° per 50ms (20Hz right-drag throttle cadence)
        let dx = (angle.cos() * 32767.0).trunc() as i16;
        let dy = (angle.sin() * 32767.0).trunc() as i16;
        let seq = tick + 1;
        let pkt = c
            .command_at(seq, I::Move(Input::Direction { x: dx, y: dy }), now_us)
            .unwrap();
        c.commit(&pkt, now_us).unwrap();
        let (decoded, stamp16) = wire::decode_command_stamped(&pkt).unwrap();
        b.submit_stamped(T { id: 1, epoch: 7 }, decoded.sequence, decoded.input, stamp16)
            .unwrap();
        b.step().unwrap();
        b.clear_feedback();
        c.receive(&owner_packet(&b, 1), (tick + 1) * 50_000).unwrap();
        let sample = c.movement_mut().sample((tick + 1) * 50_000).unwrap();
        assert_eq!(
            sample.replay_error_squared,
            0,
            "client and server directional remainder rotation must have 0 replay error at tick {tick}"
        );
    }
}

#[test]
fn p2_6_controlled_route_string_pulling_cuts_staircase_waypoints_with_client_server_parity() {
    // Solid vertical wall at cells x = 10..=11, y = 2..=20 forcing detour around y = 21
    // and a long diagonal across open courtyard where raw A* emits 45°/90° stairs.
    let raw = pack_asset_with_rects(64, 64, 256, &[(10, 2, 11, 20)]);
    let map = MapAsset::decode(&raw).unwrap().map;
    let map_asset = MapAsset::decode(&raw).unwrap();
    let start = P { x: 6 * 256 + 128, y: 8 * 256 + 128 };
    let goal = P { x: 24 * 256 + 128, y: 15 * 256 + 128 };

    let mut planner = PathPlanner::default();
    let unsmoothed = planner.plan(&map, start, goal).unwrap();
    let smoothed = planner.plan_smoothed(&map, start, goal).unwrap();

    let path_len = |pts: &[P]| -> f64 {
        let mut cur = start;
        let mut sum = 0.0f64;
        for &p in pts {
            sum += (((p.x - cur.x) as f64).powi(2) + ((p.y - cur.y) as f64).powi(2)).sqrt();
            cur = p;
        }
        sum
    };
    let raw_len = path_len(unsmoothed.waypoints());
    let smooth_len = path_len(smoothed.waypoints());
    assert!(
        smoothed.waypoints().len() < unsmoothed.waypoints().len() && smooth_len + 120.0 < raw_len,
        "any-angle string-pulling must reduce both waypoint count and Euclidean path length (smoothed={} len={smooth_len:.1} vs raw={} len={raw_len:.1})",
        smoothed.waypoints().len(),
        unsmoothed.waypoints().len()
    );
    let mut prev = start;
    for &wp in smoothed.waypoints() {
        assert!(
            map.is_walkable(wp) && map.segment_is_clear(prev, wp),
            "every string-pulled shortcut segment must pass exact collision raycast: {prev:?} -> {wp:?}"
        );
        prev = wp;
    }

    // Verify controlled RouteGoal in BattleClient and BattleRuntime produces identical string-pulled checkpoints:
    let hash = map_asset.hash;
    let mr = MovementRuntime::new(map_asset.map, Config::default()).unwrap();
    let mut b = BattleRuntime::new(
        mr,
        4,
        CadenceGrace {
            maximum: 80,
            divisor: n32(10),
        },
        ChasePolicy {
            route_updates_per_step: 4,
            ..ChasePolicy::default()
        },
    )
    .unwrap();
    b.set_catchup_enabled(true);
    let owner = b
        .attach(
            T { id: 1, epoch: 3 },
            start,
            3200,
            100,
            n32(100),
            default_attack(400, 50),
        )
        .unwrap();
    let mut c = BattleClient::new(MapAsset::decode(&raw).unwrap());
    c.set_catchup_mode(true);
    c.receive(
        &wire::welcome(&wire::Welcome {
            epoch: 3,
            actor: 1,
            instance: 1,
            map: hash,
            stream: 12,
            owner,
            targets: vec![],
        })
        .unwrap(),
        0,
    )
    .unwrap();
    c.receive(&owner_packet(&b, 1), 0).unwrap();

    let pkt = c.command_at(1, I::Move(Input::RouteGoal(goal)), 0).unwrap();
    c.commit(&pkt, 0).unwrap();
    let (decoded, stamp16) = wire::decode_command_stamped(&pkt).unwrap();
    b.submit_stamped(T { id: 1, epoch: 3 }, decoded.sequence, decoded.input, stamp16)
        .unwrap();
    b.step().unwrap();
    b.clear_feedback();

    let server_cp = b
        .movement()
        .checkpoint(1)
        .unwrap()
        .expect("server smoothed route checkpoint");
    assert_eq!(
        server_cp.waypoints,
        smoothed.waypoints(),
        "controlled RouteGoal must install the exact string-pulled waypoints"
    );
    c.receive(&owner_packet(&b, 1), 50_000).unwrap();
    let s = c.movement_mut().sample(50_000).unwrap();
    assert_eq!(s.replay_error_squared, 0);
}

#[test]
fn wt_1_isd1_datagram_cipher_survives_35pct_loss_out_of_order_and_blocks_replays() {
    use infinite_protocol::security::{
        SecurityError, SessionKeyMaterial, WireCipher,
    };

    let keys = SessionKeyMaterial::derive(
        &[0x42; 32],
        [0x19; 16],
        9001,
        7,
        &[0xAB; 16],
    );
    let mut client = WireCipher::new_client(keys);
    let mut server = WireCipher::new_server(keys);

    // Interleave reliable `ISG1` stream frames with lossy, reordered `ISD1` UDP datagrams:
    let rel1 = client.seal(b"NA01-stream-1", 111).unwrap();
    let mut dgrams = Vec::new();
    for i in 1u32..=80 {
        let payload = format!("NB01-move-dgram-{i:03}").into_bytes();
        let sealed = client.seal_datagram(&payload, i * 7).unwrap();
        dgrams.push((i, payload, sealed));
    }
    let rel2 = client.seal(b"NA01-stream-2", 222).unwrap();

    // Drop ~35% of UDP datagrams and reorder surviving pairs out-of-order (within 64-packet window):
    let mut delivered: Vec<(u32, Vec<u8>, Vec<u8>)> = dgrams
        .into_iter()
        .filter(|(i, _, _)| (i * 37) % 100 >= 35)
        .collect();
    for chunk in delivered.chunks_mut(3) {
        if chunk.len() == 3 {
            chunk.swap(0, 2);
        }
    }

    assert_eq!(server.open(&rel1).unwrap().payload, b"NA01-stream-1");
    let mut opened_count = 0usize;
    for (i, expected_plain, wire) in &delivered {
        let opened = server.open_datagram(wire).expect("out-of-order surviving UDP datagram must open");
        assert_eq!(&opened.payload, expected_plain);
        assert_eq!(opened.witness, i * 7);
        // Immediate replay of the exact same datagram MUST be blocked by the 64-bit replay bitmap!
        assert_eq!(
            server.open_datagram(wire).unwrap_err(),
            SecurityError::ReplayOrOutOfOrder
        );
        opened_count += 1;
    }
    assert!(opened_count >= 45, "at least ~65% of 80 datagrams delivered");
    // Reliable stream nonce remained 100% unaffected by 35% dropped & reordered datagrams!
    assert_eq!(server.open(&rel2).unwrap().payload, b"NA01-stream-2");
}

#[test]
fn wt_2_confirmed_baseline_is_v3_datagrams_decode_zero_hol_under_35pct_loss_and_1000ms_rtt() {
    use infinite_core::{Replica, SpatialFrame, SyncSender, ViewRect, World};
    use std::collections::VecDeque;

    let mut world = World::default();
    let mut entities = Vec::new();
    for i in 0..24i32 {
        entities.push(
            world
                .spawn(P {
                    x: 500 + i * 48,
                    y: 500 + (i % 6) * 48,
                })
                .unwrap(),
        );
    }
    let view = ViewRect {
        min: P { x: 0, y: 0 },
        max: P { x: 8000, y: 8000 },
    };

    let mut frame = SpatialFrame::new(n32(512));
    let mut sender = SyncSender::new_compact_v3(77, None);
    sender.set_datagram_mode(true);
    let mut replica = Replica::new_windowed(77);
    replica.set_datagram_mode(true);

    // Tick 0: initial reset rides reliable BiStream.
    frame.capture(&world).unwrap();
    let reset_pkt = sender.prepare(&frame, view).unwrap().unwrap().to_vec();
    assert_eq!(reset_pkt[3], 1, "first IS v3 frame is reset");
    let init_rep = replica.apply(&reset_pkt).unwrap();
    assert!(!init_rep.duplicate);

    // Queue delayed ACKs by 20 ticks (`1,000ms` RTT = `500ms` one-way delay * 2!) and drop 35% of ACKs + 35% of S2C datagrams!
    let mut ack_pipe: VecDeque<(u64, [u8; 20])> = VecDeque::new();
    ack_pipe.push_back((20, init_rep.acknowledgement()));

    let mut decoded_datagrams = 0usize;
    let mut dropped_datagrams = 0usize;
    let mut seed = 0x9E37_79B9u32;

    for tick in 1u64..=80 {
        while ack_pipe.front().is_some_and(|(deliver_tick, _)| *deliver_tick <= tick) {
            let (_, ack) = ack_pipe.pop_front().unwrap();
            sender.acknowledge_packet(&ack).unwrap();
        }

        world.advance_tick().unwrap();
        for (idx, &e) in entities.iter().enumerate() {
            let cur = world.position(e).unwrap();
            let dx = if idx % 2 == 0 { 48 } else { -32 };
            let dy = if idx % 3 == 0 { 24 } else { 16 };
            world
                .set_position(
                    e,
                    P {
                        x: (cur.x + dx).clamp(64, 7900),
                        y: (cur.y + dy).clamp(64, 7900),
                    },
                )
                .unwrap();
        }
        frame.capture(&world).unwrap();

        let pkt = sender
            .prepare(&frame, view)
            .expect("datagram_mode SyncSender must never stall with WaitingForAck")
            .expect("entities moved this tick")
            .to_vec();
        assert_eq!(pkt[3], 0, "zero full-snapshot resets needed during 35% loss + 1000ms RTT!");

        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        let drop_s2c = (seed % 100) < 35;
        if drop_s2c && tick < 80 {
            dropped_datagrams += 1;
            continue;
        }

        // Surviving datagram MUST decode immediately on arrival with 0ms Head-of-Line wait
        // and match the exact authoritative World positions of this tick!
        let rep = replica
            .apply(&pkt)
            .expect("surviving confirmed-baseline IS v3 datagram must decode immediately");
        assert!(!rep.duplicate);
        let mut expected: Vec<_> = world.motion_states().collect();
        expected.sort_unstable_by_key(|s| (s.entity.index, s.entity.generation));
        assert_eq!(replica.states(), expected.as_slice());
        decoded_datagrams += 1;

        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        if (seed % 100) >= 35 {
            ack_pipe.push_back((tick + 20, rep.acknowledgement()));
        }
    }

    assert!(dropped_datagrams >= 20, "simulated ~35% dropped S2C UDP datagrams");
    assert!(decoded_datagrams >= 45, "all surviving S2C UDP datagrams decoded immediately");
}

#[test]
fn wt_3_route_goal_post_arrival_and_midwalk_retargeting_grants_smooth_catchup_zero_snap() {
    let raw = pack_asset_with_rects(64, 64, 256, &[]);
    let map = MapAsset::decode(&raw).unwrap();
    let hash = map.hash;
    let mr = MovementRuntime::new(map.map, Config::default()).unwrap();
    let mut b = BattleRuntime::new(
        mr,
        4,
        CadenceGrace {
            maximum: 80,
            divisor: n32(10),
        },
        ChasePolicy {
            route_updates_per_step: 4,
            ..ChasePolicy::default()
        },
    )
    .unwrap();
    b.set_catchup_enabled(true);
    let tok = T { id: 1, epoch: 1 };
    let owner = b
        .attach(
            tok,
            P { x: 1000, y: 1000 },
            3200,
            100,
            n32(100),
            default_attack(400, 50),
        )
        .unwrap();

    let mut c = BattleClient::new(MapAsset::decode(&raw).unwrap());
    c.set_catchup_mode(true);
    c.set_datagram_mode(true);
    c.receive(
        &wire::welcome(&wire::Welcome {
            epoch: 1,
            actor: 1,
            instance: 1,
            map: hash,
            stream: 5,
            owner,
            targets: vec![],
        })
        .unwrap(),
        0,
    )
    .unwrap();

    // Idle 10 ticks (500ms) so `bank_us` fills to max (500ms):
    for _ in 0..10 {
        b.step().unwrap();
        b.clear_feedback();
    }
    let mut now_us = 500_000u64;
    c.receive(&owner_packet(&b, 1), now_us).unwrap();

    // Phase 1: Walk to `RouteGoal(A)` (`x = 1640, y = 1000`, 4 ticks = 200ms) and ARRIVE (`Phase::Arrived`),
    // then rest for 10 ticks (500ms) so `settled_goal` refills `bank_us` while `a.intent` is still `RouteGoal(A)`!
    let goal_a = P { x: 1640, y: 1000 };
    let p1 = c.command_at(1, I::Move(Input::RouteGoal(goal_a)), now_us).unwrap();
    c.commit(&p1, now_us).unwrap();
    let (cmd1, st1) = wire::decode_command_stamped(&p1).unwrap();
    b.submit_stamped(tok, cmd1.sequence, cmd1.input, st1).unwrap();
    for _ in 0..14 {
        b.step().unwrap();
        b.clear_feedback();
        now_us += 50_000;
        let _ = c.movement_mut().sample(now_us).unwrap();
    }
    c.receive(&owner_packet(&b, 1), now_us).unwrap();
    assert_eq!(b.movement().view(1).unwrap().phase, infinite_runtime::Phase::Arrived);

    // Phase 2: Right-click `RouteGoal(B)` (`x = 4200, y = 1000`), but packet is delayed 350ms (7 ticks) by packet loss!
    let goal_b = P { x: 4200, y: 1000 };
    let p2 = c.command_at(2, I::Move(Input::RouteGoal(goal_b)), now_us).unwrap();
    c.commit(&p2, now_us).unwrap();
    for _ in 0..7 {
        b.step().unwrap();
        b.clear_feedback();
        now_us += 50_000;
        let _ = c.movement_mut().sample(now_us).unwrap();
    }
    let client_before_ack = c.movement_mut().sample(now_us).unwrap().presentation;
    assert!(client_before_ack.x > 2500, "client predicted smoothly toward goal B");

    // Delayed `RouteGoal(B)` finally arrives at server: MUST trigger catch-up backlog (> 250ms) even after `RouteGoal(A)` Arrived!
    let (cmd2, st2) = wire::decode_command_stamped(&p2).unwrap();
    b.submit_stamped(tok, cmd2.sequence, cmd2.input, st2).unwrap();
    b.step().unwrap();
    b.clear_feedback();
    now_us += 50_000;

    let view_after_b = b.movement().view(1).unwrap();
    assert!(
        view_after_b.catchup_backlog_us >= 250_000,
        "post-Arrived RouteGoal(B) must grant catch-up backlog, got {}us",
        view_after_b.catchup_backlog_us
    );
    c.receive(&owner_packet(&b, 1), now_us).unwrap();
    let client_after_ack = c.movement_mut().sample(now_us).unwrap().presentation;
    assert!(
        client_after_ack.x >= client_before_ack.x,
        "client presentation must NEVER snap backward on post-Arrived RouteGoal catch-up ({:?} -> {:?})",
        client_before_ack,
        client_after_ack
    );

    // Phase 3: Finish catching up & refilling bank_us while still walking toward `RouteGoal(B)`,
    // then retarget mid-walk to `RouteGoal(C)` (`x = 5000, y = 4500`) under 200ms (4-tick) loss delay,
    // and also deliver an out-of-order older UDP `Owner` datagram to verify zero pullback!
    let mut far_b = P { x: 9000, y: 1000 };
    let p2_ext = c.command_at(3, I::Move(Input::RouteGoal(far_b)), now_us).unwrap();
    c.commit(&p2_ext, now_us).unwrap();
    let (cmd2_ext, st2_ext) = wire::decode_command_stamped(&p2_ext).unwrap();
    b.submit_stamped(tok, cmd2_ext.sequence, cmd2_ext.input, st2_ext).unwrap();
    let mut stale_owner_pkt = Vec::new();
    for step_idx in 0..14 {
        b.step().unwrap();
        b.clear_feedback();
        now_us += 50_000;
        if step_idx == 10 {
            stale_owner_pkt = owner_packet(&b, 1);
        }
        c.receive(&owner_packet(&b, 1), now_us).unwrap();
        let _ = c.movement_mut().sample(now_us).unwrap();
    }
    // Deliver reordered older UDP `Owner` datagram: must be ignored without pulling display back!
    let before_stale = c.movement_mut().sample(now_us).unwrap().presentation;
    c.receive(&stale_owner_pkt, now_us).unwrap();
    let after_stale = c.movement_mut().sample(now_us).unwrap().presentation;
    assert_eq!(
        before_stale, after_stale,
        "reordered older UDP Owner datagram must be ignored without visual snap"
    );

    // Mid-walk retarget to `RouteGoal(C)` (`90°` turn south) delayed by 4 ticks (200ms):
    far_b.y = 6000;
    let p3 = c.command_at(4, I::Move(Input::RouteGoal(far_b)), now_us).unwrap();
    c.commit(&p3, now_us).unwrap();
    for _ in 0..4 {
        b.step().unwrap();
        b.clear_feedback();
        now_us += 50_000;
        let _ = c.movement_mut().sample(now_us).unwrap();
    }
    let (cmd3, st3) = wire::decode_command_stamped(&p3).unwrap();
    b.submit_stamped(tok, cmd3.sequence, cmd3.input, st3).unwrap();
    b.step().unwrap();
    b.clear_feedback();
    let view_after_c = b.movement().view(1).unwrap();
    assert!(
        view_after_c.catchup_backlog_us > 0,
        "mid-walk RouteGoal(B)->RouteGoal(C) retargeting under loss must grant catch-up credit"
    );
}

#[test]
fn wt_4_sustained_15_clicks_have_zero_false_penalty_while_combat_lag_switch_flushes_trip_cheat_flag() {
    let raw = pack_asset_with_rects(96, 96, 256, &[]);
    let map = MapAsset::decode(&raw).unwrap();
    let hash = map.hash;
    let mr = MovementRuntime::new(map.map, Config::default()).unwrap();
    let mut b = BattleRuntime::new(
        mr,
        8,
        CadenceGrace {
            maximum: 80,
            divisor: n32(10),
        },
        ChasePolicy {
            route_updates_per_step: 8,
            ..ChasePolicy::default()
        },
    )
    .unwrap();
    b.set_catchup_enabled(true);
    let tok = T { id: 77, epoch: 1 };
    let dummy_tok = T { id: 88, epoch: 1 };
    let owner = b
        .attach(
            tok,
            P { x: 2000, y: 2000 },
            3200,
            500,
            n32(500),
            default_attack(18_000, 50),
        )
        .unwrap();
    let dummy = b
        .attach(
            dummy_tok,
            P { x: 18_000, y: 2000 },
            3200,
            5000,
            n32(5000),
            default_attack(400, 50),
        )
        .unwrap();

    let mut c = BattleClient::new(MapAsset::decode(&raw).unwrap());
    c.set_catchup_mode(true);
    c.set_datagram_mode(true);
    c.receive(
        &wire::welcome(&wire::Welcome {
            epoch: 1,
            actor: 77,
            instance: 1,
            map: hash,
            stream: 9,
            owner,
            targets: vec![dummy],
        })
        .unwrap(),
        0,
    )
    .unwrap();
    let mut now_us = 0u64;
    c.receive(&owner_packet(&b, 77), now_us).unwrap();

    // Part A: 15 consecutive right-click `RouteGoal`s (alternating short post-arrival clicks and
    // mid-walk 90-degree retargets) where EVERY click is delayed by 8 ticks (`400ms` packet loss)!
    // Must produce ZERO false-positive sawtooth penalty and ZERO backward snap/drag-back!
    let mut seq = 1u64;
    let mut cur_target = P { x: 2000, y: 2000 };
    for click_idx in 0..15u64 {
        let dir = match click_idx % 4 {
            0 => (1i32, 0i32),
            1 => (0, 1),
            2 => (-1, 0),
            _ => (0, -1),
        };
        let leg_dist = if click_idx % 2 == 0 { 1600 } else { 3600 };
        cur_target = P {
            x: (cur_target.x + dir.0 * leg_dist).clamp(1200, 20_000),
            y: (cur_target.y + dir.1 * leg_dist).clamp(1200, 20_000),
        };
        let start_pos = c.movement_mut().sample(now_us).unwrap().presentation;
        let pkt = c
            .command_at(seq, I::Move(Input::RouteGoal(cur_target)), now_us)
            .unwrap();
        c.commit(&pkt, now_us).unwrap();
        seq += 1;

        let mut max_along = 0i64;
        // Hold packet in flight for 8 ticks (400ms stall) while client predicts and receives server Owner snapshots:
        for stall_tick in 0..8 {
            b.step().unwrap();
            b.clear_feedback();
            now_us += 50_000;
            if stall_tick % 2 == 1 {
                c.receive(&owner_packet(&b, 77), now_us).unwrap();
            }
            let pos = c.movement_mut().sample(now_us).unwrap().presentation;
            let along = i64::from(pos.x - start_pos.x) * i64::from(dir.0)
                + i64::from(pos.y - start_pos.y) * i64::from(dir.1);
            assert!(
                along + 32 >= max_along,
                "click #{click_idx} dragged backward during stall: {max_along} -> {along}"
            );
            max_along = max_along.max(along);
        }

        // Deliver delayed RouteGoal packet:
        let (decoded, st) = wire::decode_command_stamped(&pkt).unwrap();
        b.submit_stamped(tok, decoded.sequence, decoded.input, st)
            .unwrap();

        let post_ticks = if click_idx % 2 == 0 { 8 } else { 5 };
        for _ in 0..post_ticks {
            b.step().unwrap();
            b.clear_feedback();
            now_us += 50_000;
            c.receive(&owner_packet(&b, 77), now_us).unwrap();
            let pos = c.movement_mut().sample(now_us).unwrap().presentation;
            let along = i64::from(pos.x - start_pos.x) * i64::from(dir.0)
                + i64::from(pos.y - start_pos.y) * i64::from(dir.1);
            assert!(
                along + 48 >= max_along,
                "click #{click_idx} dragged backward after server reconciliation: {max_along} -> {along}"
            );
            max_along = max_along.max(along);
        }
    }

    assert!(
        !b.movement().controller_lag_penalized(77) && b.drain_sawtooth_penalties().is_empty(),
        "15 consecutive lagged RouteGoal clicks & mid-walk turns must NEVER false-trip lag-switch penalty!"
    );

    // Part B: 3 deliberate Fake-Lag Combat Flush bursts (8-tick silence -> backdated move + immediate Attack flush!)
    // MUST trip `controller_lag_penalized(77)` and emit `[77]` from `drain_sawtooth_penalties()`!
    for _strike in 0..3 {
        b.submit_stamped(tok, seq, I::Move(Input::Stop), 0).unwrap();
        seq += 1;
        for _ in 0..14 {
            b.step().unwrap();
            b.clear_feedback();
        }
        // 8 ticks of silence already elapsed (>= 7-tick stall threshold); dump backdated move + immediate Attack:
        let server_ms = (b.movement().tick().0 + 1) * 50;
        let backdated_stamp = (((server_ms + 60_000 - 400) % 60_000) as u16) + 1;
        b.submit_stamped(
            tok,
            seq,
            I::Move(Input::Direction { x: 32767, y: 0 }),
            backdated_stamp,
        )
        .unwrap();
        seq += 1;
        b.submit(tok, seq, I::Attack(dummy)).unwrap();
        seq += 1;
        b.step().unwrap();
        b.clear_feedback();
    }

    assert!(
        b.movement().controller_lag_penalized(77),
        "3 stall + immediate combat-flush bursts must trip sawtooth lag penalty"
    );
    assert_eq!(
        b.drain_sawtooth_penalties(),
        vec![77],
        "tripped combat lag-switch controller must drain once for guard cheat tagging"
    );
    assert!(b.drain_sawtooth_penalties().is_empty());
}

// 180 units per tick. At 200 ms, the uncalibrated 150 ms PvP lookback
// corresponds to x=2180. Passing through x=2360 later is not a hit.
fn point_replay(stop: bool, aim_x: i32) -> u32 {
    let map = MapAsset::decode(&pack_asset_with_rects(64, 64, 256, &[])).unwrap();
    let mr = MovementRuntime::new(map.map, Config::default()).unwrap();
    let mut b = BattleRuntime::new(mr, 8, CadenceGrace { maximum: 80, divisor: n32(10) },
        ChasePolicy { route_updates_per_step: 8, ..ChasePolicy::default() }).unwrap();
    b.set_catchup_enabled(true);
    let caster = T { id: 1, epoch: 1 };
    let runner = T { id: 2, epoch: 1 };
    let profile = default_attack(1100, 0);
    b.attach(caster, P { x: 1800, y: 2000 }, 3200, 200, n32(200), profile).unwrap();
    let target = b.attach(runner, P { x: 2000, y: 2000 }, 3600, 200, n32(200), profile).unwrap();
    b.grant_skill(caster, BattleSkill::Attack(AttackSkill {
        profile: TargetedAttack { skill: 10, damage: n32(30), ..profile },
        area: Some(AreaRule {
            shape: AreaShape::GroundCircle { radius: n32(16) },
            target_mask: 1, scale_per_mille: [1000; 4], overlap_direction: P { x: 1, y: 0 },
        }),
        physical: None, resource_cost: 0,
    })).unwrap();
    b.set_area_target(target, 1, 1).unwrap();
    b.submit(runner, 1, I::Move(Input::Direction { x: 32767, y: 0 })).unwrap();
    for i in 0..4 {
        if i == 3 && stop { b.submit(runner, 2, I::Move(Input::Stop)).unwrap(); }
        b.step().unwrap();
        b.clear_feedback();
    }
    assert_eq!(b.movement().active_moving_controllers(), usize::from(!stop));
    b.submit_cast(caster, 1, CastCommand::CastPoint {
        skill_id: 10, flags: 0, aim: P { x: aim_x, y: 2000 },
    }).unwrap();
    b.step().unwrap();
    b.movement().world().health(target).unwrap().current
}

#[test]
fn point_rewind_finds_a_recent_stop() {
    assert_eq!(point_replay(true, 2180), 170);
}

#[test]
fn point_rewind_cannot_pick_a_favorable_crossing() {
    assert_eq!(point_replay(false, 2360), 200);
}
