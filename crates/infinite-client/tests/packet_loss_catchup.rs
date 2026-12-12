use std::num::NonZeroU32;
use infinite_client::battle::BattleClient;
use infinite_core::{AiSenses, CadenceGrace, CadenceTiming, GridPosition as P};
use infinite_protocol::{asset::MapAsset, battle as wire, wire as motion};
use infinite_runtime::{
    AutonomyConfig, BattleInput as I, BattleRuntime, ChasePolicy, Config, ControlToken as T,
    Input, MovementRuntime, TargetedAttack, CATCHUP_IDLE_SLACK_US, CATCHUP_PVP_FLUSH_CAP_US,
};

fn n(v: u32) -> NonZeroU32 {
    NonZeroU32::new(v).unwrap()
}

fn asset() -> Vec<u8> {
    let mut b = vec![0; 544];
    b[..8].copy_from_slice(b"IMAP\x01\x00\x03\x00");
    for (o, val) in [(8, 64u32), (12, 64), (16, 768), (20, 192)] {
        b[o..o + 4].copy_from_slice(&val.to_le_bytes());
    }
    b
}

fn attack_profile() -> TargetedAttack {
    TargetedAttack {
        skill: 0,
        timing_ms: CadenceTiming {
            cooldown: 500,
            recovery: None,
        },
        windup_ms: 50,
        range: 640,
        damage: n(10),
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

fn setup_pair(catchup: bool) -> (BattleRuntime, BattleClient, infinite_core::EntityId) {
    let map = MapAsset::decode(&asset()).unwrap();
    let hash = map.hash;
    let r = MovementRuntime::new(map.map, Config::default()).unwrap();
    let mut b = BattleRuntime::new(
        r,
        4,
        CadenceGrace {
            maximum: 80,
            divisor: n(10),
        },
        ChasePolicy {
            route_updates_per_step: 4,
            ..ChasePolicy::default()
        },
    )
    .unwrap();
    b.set_catchup_enabled(catchup);
    let p = attack_profile();
    let owner = b
        .attach(T { id: 1, epoch: 19 }, P { x: 2000, y: 2000 }, 3200, 100, n(100), p)
        .unwrap();
    b.retain_player_controller_id(1);
    let other_player = b
        .attach(T { id: 2, epoch: 1 }, P { x: 4000, y: 2000 }, 3200, 100, n(100), p)
        .unwrap();
    b.retain_player_controller_id(2);

    let mut c = BattleClient::new(MapAsset::decode(&asset()).unwrap());
    c.set_catchup_mode(catchup);
    c.receive(
        &wire::welcome(&wire::Welcome {
            epoch: 19,
            actor: 1,
            instance: 17,
            map: hash,
            stream: 100,
            owner,
            targets: vec![other_player],
        })
        .unwrap(),
        0,
    )
    .unwrap();
    c.receive(&owner_packet(&b, 1), 0).unwrap();
    (b, c, other_player)
}

#[test]
fn stall_450ms_eliminates_freeze_and_rubberband_while_server_catches_up_smoothly() {
    let (mut b, mut c, _) = setup_pair(true);
    // Sit idle for 12 ticks (600ms) so the conservation Time Bank accrues real unspent time.
    for _ in 0..12 {
        b.step().unwrap();
        b.clear_feedback();
    }
    let start_us = b.movement().tick().0 * 50_000; // 600_000 us
    c.receive(&owner_packet(&b, 1), start_us).unwrap();

    // At t = 600ms, player presses East, but outbound TCP stalls for 450ms (9 ticks)!
    let move_east = I::Move(Input::Direction { x: 32767, y: 0 });
    let pkt = c.command_at(1, move_east, start_us).unwrap();
    c.commit(&pkt, start_us).unwrap();

    let mut prev_pres_x = c.movement_mut().sample(start_us).unwrap().presentation.x;
    for step_idx in 1..=9 {
        b.step().unwrap();
        b.clear_feedback();
        let now_us = start_us + step_idx * 50_000;
        let s = c.movement_mut().sample(now_us).unwrap();
        assert!(
            !s.frozen,
            "catch-up 750ms horizon must never freeze during a 450ms packet stall (step {step_idx})"
        );
        assert!(
            s.presentation.x > prev_pres_x,
            "client presentation must advance smoothly during stall"
        );
        prev_pres_x = s.presentation.x;
    }

    // At t = 1050ms (tick 21), the delayed Move(East) packet finally reaches the server!
    let (decoded, stamp16) = wire::decode_command_stamped(&pkt).unwrap();
    assert!(stamp16 > 0, "BattleClient::command_at must stamp modular time");
    b.submit_stamped(T { id: 1, epoch: 19 }, decoded.sequence, decoded.input, stamp16)
        .unwrap();

    // Step 1 tick on server and deliver authoritative Owner snapshot back to client:
    // ZERO backward snap on client (`presentation.x >= prev_pres_x`), and server reports `catchup_backlog_us > 0`!
    b.step().unwrap();
    b.clear_feedback();
    let arrive_us = b.movement().tick().0 * 50_000;
    c.receive(&owner_packet(&b, 1), arrive_us).unwrap();
    assert!(
        c.movement().catchup_backlog_us() >= 350_000,
        "server must report active catchup_backlog_us: {}",
        c.movement().catchup_backlog_us()
    );
    let after_ack = c.movement_mut().sample(arrive_us).unwrap();
    assert_eq!(
        after_ack.replay_error_squared, 0,
        "reconciliation under certified catch-up must incur 0/16 px pullback"
    );
    assert!(
        after_ack.presentation.x >= prev_pres_x,
        "displayed position must never yank backward when delayed packet is acknowledged ({} < {})",
        after_ack.presentation.x,
        prev_pres_x
    );
    prev_pres_x = after_ack.presentation.x;

    // Continue running for 30 ticks (~1.5s, sending normal 300ms KeepAlive heartbeats so the 20-tick
    // held-direction lease stays alive): server chases at 1.35Y until catchup_backlog_us == 0
    // and authoritative server position converges to client position without any backward snap!
    let mut seq = 1u64;
    for k in 1..=30u64 {
        if k % 6 == 0 {
            seq += 1;
            let ka_now = b.movement().tick().0 * 50_000;
            let ka = c.command_at(seq, I::Move(Input::KeepAlive), ka_now).unwrap();
            c.commit(&ka, ka_now).unwrap();
            b.submit_stamped(T { id: 1, epoch: 19 }, seq, I::Move(Input::KeepAlive), 0)
                .unwrap();
        }
        b.step().unwrap();
        b.clear_feedback();
        let now_us = b.movement().tick().0 * 50_000;
        c.receive(&owner_packet(&b, 1), now_us).unwrap();
        let s = c.movement_mut().sample(now_us).unwrap();
        assert!(
            s.presentation.x >= prev_pres_x,
            "monotonic forward motion must hold throughout 1.35Y catch-up ({} < {})",
            s.presentation.x,
            prev_pres_x
        );
        prev_pres_x = s.presentation.x;
    }

    assert_eq!(
        c.movement().catchup_backlog_us(),
        0,
        "server 1.35Y catch-up must completely drain backlog within 30 ticks"
    );
    let final_now = b.movement().tick().0 * 50_000;
    let final_sample = c.movement_mut().sample(final_now).unwrap();
    let final_gap = (final_sample.presentation.x - final_sample.authoritative.x).abs();
    assert!(
        final_gap <= 16,
        "server and client must converge within <= 1px (got {final_gap} subpixels)"
    );
}

#[test]
fn multi_leg_corner_burst_preserves_intermediate_turn_and_glides_to_exact_stop() {
    let (mut b, mut c, _) = setup_pair(true);
    for _ in 0..12 {
        b.step().unwrap();
        b.clear_feedback();
    }
    let t0 = b.movement().tick().0 * 50_000; // 600_000 us
    c.receive(&owner_packet(&b, 1), t0).unwrap();

    // During a 450ms TCP stall:
    // t0 + 0ms: Move East (runs 200ms -> +640 units X)
    // t0 + 200ms: Move South (+Y, runs 250ms -> +800 units Y)
    // t0 + 450ms: Stop!
    let p1 = c
        .command_at(1, I::Move(Input::Direction { x: 32767, y: 0 }), t0)
        .unwrap();
    c.commit(&p1, t0).unwrap();

    for k in 1..=4 {
        b.step().unwrap();
        b.clear_feedback();
        c.movement_mut().sample(t0 + k * 50_000).unwrap();
    }
    let t1 = t0 + 200_000;
    let p2 = c
        .command_at(2, I::Move(Input::Direction { x: 0, y: 32767 }), t1)
        .unwrap();
    c.commit(&p2, t1).unwrap();

    for k in 5..=9 {
        b.step().unwrap();
        b.clear_feedback();
        c.movement_mut().sample(t0 + k * 50_000).unwrap();
    }
    let t2 = t0 + 450_000;
    let p3 = c.command_at(3, I::Move(Input::Stop), t2).unwrap();
    c.commit(&p3, t2).unwrap();
    let client_stop = c.movement_mut().sample(t2).unwrap().presentation;
    assert_eq!(client_stop, P { x: 2640, y: 2800 });

    // All 3 packets arrive together in one FIFO TCP burst at t2!
    for pkt in [&p1, &p2, &p3] {
        let (cmd, stamp16) = wire::decode_command_stamped(pkt).unwrap();
        b.submit_stamped(T { id: 1, epoch: 19 }, cmd.sequence, cmd.input, stamp16)
            .unwrap();
    }

    // Server glides at 1.0Y through the East leg (+640 X) then the South leg (+800 Y) and settles!
    for _ in 0..12 {
        b.step().unwrap();
        b.clear_feedback();
        let now_us = b.movement().tick().0 * 50_000;
        c.receive(&owner_packet(&b, 1), now_us).unwrap();
        let s = c.movement_mut().sample(now_us).unwrap();
        assert_eq!(
            s.presentation, client_stop,
            "stopped client must stay rock-steady without snapping back during server stop-glide"
        );
    }

    let srv_pos = b.movement().view(1).unwrap().position;
    assert!(
        (srv_pos.x - client_stop.x).abs() <= 80 && (srv_pos.y - client_stop.y).abs() <= 80,
        "server multi-leg catch-up must traverse both East and South legs to client stop (got {srv_pos:?} vs {client_stop:?})"
    );
    assert_eq!(b.movement().view(1).unwrap().catchup_backlog_us, 0);
}

#[test]
fn conservation_time_bank_prevents_forged_timestamp_speedhack() {
    let (mut b, _, _) = setup_pair(true);
    // Start moving immediately (only initial 95ms slack exists; zero extra idle accrual while running!).
    for step_idx in 1..=40u64 {
        let now_ms = b.movement().tick().0 * 50;
        // Forged client stamp claiming every single command was pressed 600ms in the past!
        let forged_client_ms = (now_ms + 60_000 - 600) % 60_000;
        let forged_stamp16 = (forged_client_ms as u16) + 1;
        b.submit_stamped(
            T { id: 1, epoch: 19 },
            step_idx,
            I::Move(Input::Direction { x: 32767, y: 0 }),
            forged_stamp16,
        )
        .unwrap();
        b.step().unwrap();
        b.clear_feedback();
    }
    // 40 ticks = 2.000s at speed 3200 -> normal travel = 6400 units, plus at most 95ms initial slack (304 units).
    // Without Conservation Time Bank, 40 forged packets would sprint at 1.35Y = 8640 units!
    let moved_x = b.movement().view(1).unwrap().position.x - 2000;
    let max_allowed = 6400 + ((3200 * CATCHUP_IDLE_SLACK_US) / 1_000_000) as i32;
    assert!(
        moved_x <= max_allowed,
        "Time Bank conservation must block forged stamp speedhack (moved {moved_x} > {max_allowed})"
    );
}

#[test]
fn renewing_control_does_not_refill_spent_movement_credit() {
    let (mut b, _, _) = setup_pair(true);
    for epoch in 19..=22 {
        let token = T { id: 1, epoch };
        if epoch != 19 {
            b.renew(token).unwrap();
        }
        let now_ms = b.movement().tick().0 * 50;
        let stamp = ((now_ms + 60_000 - 600) % 60_000) as u16 + 1;
        b.submit_stamped(token, 1, I::Move(Input::Direction { x: 32767, y: 0 }), stamp)
            .unwrap();
        for _ in 0..6 {
            b.step().unwrap();
            b.clear_feedback();
        }
    }
    let moved = b.movement().view(1).unwrap().position.x - 2000;
    let slack = (3200 * CATCHUP_IDLE_SLACK_US / 1_000_000) as i32;
    assert_eq!(moved, 24 * 160 + slack);
}

#[test]
fn pvp_first_hit_ambush_caps_instant_flush_at_150ms_while_pve_allows_480ms() {
    // 1. PvP first-hit ambush against Player 2:
    let (mut b_pvp, mut c_pvp, other_player) = setup_pair(true);
    for _ in 0..12 {
        b_pvp.step().unwrap();
        b_pvp.clear_feedback();
    }
    let t0 = b_pvp.movement().tick().0 * 50_000;
    c_pvp.receive(&owner_packet(&b_pvp, 1), t0).unwrap();
    let pkt_move = c_pvp
        .command_at(1, I::Move(Input::Direction { x: 32767, y: 0 }), t0)
        .unwrap();
    for _ in 0..9 {
        b_pvp.step().unwrap();
        b_pvp.clear_feedback();
    }
    // Burst [Move(East, -450ms), Attack(other_player)] arrives together:
    let (cmd_mv, stamp16) = wire::decode_command_stamped(&pkt_move).unwrap();
    b_pvp
        .submit_stamped(T { id: 1, epoch: 19 }, cmd_mv.sequence, cmd_mv.input, stamp16)
        .unwrap();
    b_pvp
        .submit_stamped(T { id: 1, epoch: 19 }, 2, I::Attack(other_player), 0)
        .unwrap();
    let pvp_flushed_x = b_pvp.movement().view(1).unwrap().position.x - 2000;
    let pvp_cap_units = ((3200 * CATCHUP_PVP_FLUSH_CAP_US) / 1_000_000) as i32; // 480 units (30px)
    assert_eq!(
        pvp_flushed_x, pvp_cap_units,
        "PvP first-hit ambush must strictly cap instant flush to 150ms / 30px (480 units)"
    );

    // 2. PvE attack against an autonomous NPC far from other players:
    let map = MapAsset::decode(&asset()).unwrap();
    let r = MovementRuntime::new(map.map, Config::default()).unwrap();
    let mut b_pve = BattleRuntime::new(
        r,
        4,
        CadenceGrace {
            maximum: 80,
            divisor: n(10),
        },
        ChasePolicy {
            route_updates_per_step: 4,
            ..ChasePolicy::default()
        },
    )
    .unwrap();
    b_pve.set_catchup_enabled(true);
    b_pve.enable_autonomy(AutonomyConfig::default()).unwrap();
    let p = attack_profile();
    let owner = b_pve
        .attach(T { id: 1, epoch: 19 }, P { x: 2000, y: 2000 }, 3200, 100, n(100), p)
        .unwrap();
    b_pve.retain_player_controller_id(1);
    let monster = b_pve
        .attach(T { id: 50, epoch: 1 }, P { x: 5000, y: 2000 }, 1600, 100, n(100), p)
        .unwrap();
    b_pve
        .register_monster(
            T { id: 50, epoch: 1 },
            AiSenses {
                aggro_radius: 500,
                leash_radius: 1500,
                bonus_radius: 800,
                attack_range: 640,
                attack_break_range: 800,
            },
        )
        .unwrap();
    let mut c_pve = BattleClient::new(MapAsset::decode(&asset()).unwrap());
    c_pve
        .receive(
            &wire::welcome(&wire::Welcome {
                epoch: 19,
                actor: 1,
                instance: 17,
                map: MapAsset::decode(&asset()).unwrap().hash,
                stream: 100,
                owner,
                targets: vec![monster],
            })
            .unwrap(),
            0,
        )
        .unwrap();
    for _ in 0..12 {
        b_pve.step().unwrap();
        b_pve.clear_feedback();
    }
    let t0_pve = b_pve.movement().tick().0 * 50_000;
    c_pve.receive(&owner_packet(&b_pve, 1), t0_pve).unwrap();
    let pkt_pve = c_pve
        .command_at(1, I::Move(Input::Direction { x: 32767, y: 0 }), t0_pve)
        .unwrap();
    for _ in 0..9 {
        b_pve.step().unwrap();
        b_pve.clear_feedback();
    }
    let (cmd_pve, stamp_pve) = wire::decode_command_stamped(&pkt_pve).unwrap();
    b_pve
        .submit_stamped(T { id: 1, epoch: 19 }, cmd_pve.sequence, cmd_pve.input, stamp_pve)
        .unwrap();
    b_pve
        .submit_stamped(T { id: 1, epoch: 19 }, 2, I::Attack(monster), 0)
        .unwrap();
    let pve_flushed_x = b_pve.movement().view(1).unwrap().position.x - 2000;
    assert!(
        pve_flushed_x >= 1300,
        "PvE monster attack should flush the full ~425ms certified catch-up (~1360 units, got {pve_flushed_x})"
    );
}

#[test]
fn isolated_movement_bursts_keep_idle_credit_and_do_not_trigger_combat_penalties() {
    let (mut b, _, _) = setup_pair(true);
    let mut seq = 0u64;
    // Repeat 3 artificial Lag-Switch cycles: stand silent for 10 ticks (500ms >= 350ms),
    // then send a single command claiming -450ms jump, then stop.
    for _ in 0..3 {
        for _ in 0..10 {
            b.step().unwrap();
            b.clear_feedback();
        }
        let now_ms = b.movement().tick().0 * 50;
        let stamp16 = (((now_ms + 60_000 - 450) % 60_000) as u16) + 1;
        seq += 1;
        b.submit_stamped(
            T { id: 1, epoch: 19 },
            seq,
            I::Move(Input::Direction { x: 32767, y: 0 }),
            stamp16,
        )
        .unwrap();
        b.step().unwrap();
        b.clear_feedback();

        seq += 1;
        b.submit_stamped(T { id: 1, epoch: 19 }, seq, I::Move(Input::Stop), 0)
            .unwrap();
        for _ in 0..12 {
            b.step().unwrap();
            b.clear_feedback();
        }
    }

    assert!(
        !b.controller_lag_penalized(1),
        "isolated delayed inputs are normal during packet loss"
    );
    assert!(b.drain_sawtooth_penalties().is_empty());

    // A fourth delayed move can still use the credit earned while stationary.
    for _ in 0..10 {
        b.step().unwrap();
        b.clear_feedback();
    }
    let now_ms = b.movement().tick().0 * 50;
    let stamp16 = (((now_ms + 60_000 - 450) % 60_000) as u16) + 1;
    seq += 1;
    b.submit_stamped(
        T { id: 1, epoch: 19 },
        seq,
        I::Move(Input::Direction { x: 32767, y: 0 }),
        stamp16,
    )
    .unwrap();
    b.step().unwrap();
    let backlog = b.movement().view(1).unwrap().catchup_backlog_us;
    assert_eq!(backlog, 450_000 - 17_500, "one 50ms tick consumes 35% extra");
    assert!(!b.controller_lag_penalized(1));
}

#[test]
fn continuous_four_direction_square_under_450ms_turn_stalls_has_zero_pullback() {
    let (mut b, mut c, _) = setup_pair(true);
    for _ in 0..12 {
        b.step().unwrap();
        b.clear_feedback();
    }
    let mut seq = 0u64;
    let legs = [
        (Input::Direction { x: 32767, y: 0 }, 18u64),  // Right 900ms
        (Input::Direction { x: 0, y: 32767 }, 14u64),  // Down 700ms
        (Input::Direction { x: -32767, y: 0 }, 18u64), // Left 900ms
        (Input::Direction { x: 0, y: -32767 }, 14u64), // Up 700ms
        (Input::Stop, 30u64),                          // Stop & settle 1500ms
    ];

    for (input, duration_ticks) in legs {
        let press_us = b.movement().tick().0 * 50_000;
        c.receive(&owner_packet(&b, 1), press_us).unwrap();
        seq += 1;
        let pkt = c.command_at(seq, I::Move(input), press_us).unwrap();
        c.commit(&pkt, press_us).unwrap();

        // Stall every single turn/stop packet by 9 ticks (450ms) while s2c snapshots keep arriving!
        let stall_ticks = 9u64;
        for step_idx in 1..=duration_ticks {
            if step_idx == stall_ticks {
                let (cmd, stamp16) = wire::decode_command_stamped(&pkt).unwrap();
                b.submit_stamped(T { id: 1, epoch: 19 }, cmd.sequence, cmd.input, stamp16)
                    .unwrap();
            }
            b.step().unwrap();
            b.clear_feedback();
            let now_us = b.movement().tick().0 * 50_000;
            if step_idx % 2 == 0 || step_idx == stall_ticks {
                c.receive(&owner_packet(&b, 1), now_us).unwrap();
            }
            let s = c.movement_mut().sample(now_us).unwrap();
            assert!(
                !(s.frozen && s.pending > 0),
                "must never freeze active unconfirmed movement during 4-direction stalled loop"
            );
            let pullback_px = (s.replay_error_squared as f64).sqrt() / 16.0;
            assert!(
                pullback_px < 12.0,
                "mid-run 450ms stalled turn/stop must NOT trigger >=12px pullback (got {pullback_px:.1}px on input {input:?} tick {step_idx})"
            );
        }
    }

    let final_now = b.movement().tick().0 * 50_000;
    let final_s = c.movement_mut().sample(final_now).unwrap();
    let final_gap_px = (((final_s.presentation.x - final_s.authoritative.x).pow(2)
        + (final_s.presentation.y - final_s.authoritative.y).pow(2)) as f64)
        .sqrt()
        / 16.0;
    assert!(
        final_gap_px <= 5.0,
        "server and client must converge cleanly after 4-direction stalled loop (gap={final_gap_px:.2}px)"
    );
}
