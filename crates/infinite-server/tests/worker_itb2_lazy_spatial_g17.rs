use std::num::{NonZeroU16, NonZeroU32};

use infinite_cluster::GamePackManifest;
use infinite_core::{
    AiError, AiEvent, AiProfile, AiSystem, AttackProfile, CadenceTiming, ChaseConfig,
    CombatQueryBudget, GridPosition, SyncError, World, MAX_SYNC_ENTITIES,
};
use infinite_client::battle::{BattleClient, Update};
use infinite_client::replica::Receipt;
use infinite_protocol::bundle::{encode_coalesced_or_single, is_coalesced_bundle};
use infinite_runtime::{BattleInput, ControlToken, Input, TargetedAttack};
use infinite_server::{pack_loader::PackRegistry, world_worker_pool::ManagedWorldShard};
use tokio::sync::mpsc;

const GEM_TD_G17_TOML: &str = r#"
[pack]
id = "gem_td_g17"
title = "G17 直通合包测试包"
version = "1.0.0"
archetype = "maze_td"
cross_realm_mode = "fair_template"
min_players = 1
max_players = 8

[map]
width = 24
height = 24
cell_size = 128
rpg_swarm_nav = true
player_spawns = [[4, 4], [5, 4], [6, 4], [7, 4]]
shared_goals = [[20, 20]]

[rules]
vip_core_hp = 1000
vip_core_cell = [20, 20]
starting_gold = 500
allow_dynamic_maze_towers = true
tower_footprint = 2
fair_player_hp = 1200
fair_player_attack = 40
fair_player_defense = 10
fair_player_speed = 3200

[[lanes]]
name = "main"
spawn_cell = [2, 12]
waypoints = [[12, 12], [20, 20]]

[[waves]]
wave = 1
count = 8
spawn_interval_ticks = 1
prep_ticks = 2
hp = 200
speed = 2400
attack = 15
bounty_gold = 25

[[towers]]
id = 1
name = "测试闪电塔"
cost_gold = 100
range_units = 2048
cooldown_ms = 200
damage = 35
priority = "most_progress"
chain_bounces = 3
chain_retention_bps = 9000
"#;

fn ai_profile() -> AiProfile {
    AiProfile {
        aggro_radius: 600,
        leash_radius: 1800,
        bonus_radius: 900,
        attack: AttackProfile {
            range: 96,
            damage: NonZeroU32::new(12).unwrap(),
            cooldown_ticks: NonZeroU16::new(4).unwrap(),
            windup_ticks: 0,
        },
        attack_break_range: 160,
        chase: ChaseConfig {
            speed: NonZeroU16::new(240).unwrap(),
            ..ChaseConfig::default()
        },
    }
}

fn setup_ai_world(player_count: usize, monster_count: usize) -> (World, Vec<infinite_core::EntityId>, Vec<infinite_core::EntityId>) {
    let mut w = World::default();
    let hp_max = NonZeroU32::new(500).unwrap();
    let mut players = Vec::with_capacity(player_count);
    for i in 0..player_count {
        let pos = GridPosition {
            x: (i as i32 % 6) * 512 + 256,
            y: (i as i32 / 6) * 512 + 256,
        };
        let p = w.spawn(pos).unwrap();
        w.configure_health(p, 500, hp_max).unwrap();
        w.register_ai_target(p, true).unwrap();
        players.push(p);
    }
    let prof = ai_profile();
    let mut monsters = Vec::with_capacity(monster_count);
    for m in 0..monster_count {
        let pos = GridPosition {
            x: (m as i32 % 16) * 192 + 128,
            y: (m as i32 / 16) * 192 + 128,
        };
        let e = w.spawn(pos).unwrap();
        w.configure_health(e, 300, hp_max).unwrap();
        w.register_ai_actor(e, prof).unwrap();
        monsters.push(e);
    }
    (w, players, monsters)
}

#[test]
fn lazy_spatial_ai_is_bit_identical_to_eager_and_avoids_frame_alloc_under_8_targets() {
    // Case A: 4 players (< 8 targets, typical RPG/TD match room) + 128 monsters
    let (mut w_eager, players_e, monsters_e) = setup_ai_world(4, 128);
    let (mut w_lazy, players_l, monsters_l) = setup_ai_world(4, 128);

    let cell = NonZeroU32::new(512).unwrap();
    let mut ai_eager = AiSystem::new(cell);
    ai_eager.set_eager_spatial_capture(true);
    let mut ai_lazy = AiSystem::new(cell);

    let mut ev_e = Vec::new();
    let mut ev_l = Vec::new();

    for tick in 0..40u64 {
        if tick > 0 {
            w_eager.advance_tick().unwrap();
            w_lazy.advance_tick().unwrap();
        }
        // Move monsters & players identically every tick
        for i in 0..4 {
            let p_pos = GridPosition {
                x: 300 + (tick as i32) * 24 + (i as i32) * 400,
                y: 300 + ((tick as i32) % 7) * 18,
            };
            w_eager.set_position(players_e[i], p_pos).unwrap();
            w_lazy.set_position(players_l[i], p_pos).unwrap();
        }
        for m in 0..128 {
            let cur_e = w_eager.position(monsters_e[m]).unwrap();
            let next_pos = GridPosition {
                x: cur_e.x + ((m as i32 % 5) - 2) * 12,
                y: cur_e.y + (((m + tick as usize) % 5) as i32 - 2) * 12,
            };
            w_eager.set_position(monsters_e[m], next_pos).unwrap();
            w_lazy.set_position(monsters_l[m], next_pos).unwrap();
        }
        let mut b_e = CombatQueryBudget::new(1_000_000);
        let mut b_l = CombatQueryBudget::new(1_000_000);
        let rep_e = ai_eager.resolve(&mut w_eager, 4096, &mut b_e, &mut ev_e).unwrap();
        let rep_l = ai_lazy.resolve(&mut w_lazy, 4096, &mut b_l, &mut ev_l).unwrap();
        assert_eq!(rep_e, rep_l, "AiReport mismatch at tick {tick}");
        assert_eq!(ev_e, ev_l, "AiEvent mismatch at tick {tick}");
    }
    // Under < 8 targets, lazy mode NEVER touched `SpatialFrame::capture`, saving 100% of frame buckets/entries!
    assert!(
        ai_lazy.retained_payload_bytes() < ai_eager.retained_payload_bytes(),
        "lazy={} should retain strictly less spatial cache than eager={}",
        ai_lazy.retained_payload_bytes(),
        ai_eager.retained_payload_bytes()
    );

    // Case B: 16 players (>= 8 targets, Open-World MMORPG map) + 128 monsters across idle aggro, chase, and target death
    let (mut w_e16, players_e16, monsters_e16) = setup_ai_world(16, 128);
    let (mut w_l16, players_l16, monsters_l16) = setup_ai_world(16, 128);
    let mut ai_e16 = AiSystem::new(cell);
    ai_e16.set_eager_spatial_capture(true);
    let mut ai_l16 = AiSystem::new(cell);

    for tick in 0..40u64 {
        if tick > 0 {
            w_e16.advance_tick().unwrap();
            w_l16.advance_tick().unwrap();
        }
        if tick == 15 {
            // Disable target #0 mid-fight to trigger lazy re-acquisition on >= 8 targets!
            w_e16.set_ai_target_eligible(players_e16[0], false).unwrap();
            w_l16.set_ai_target_eligible(players_l16[0], false).unwrap();
        }
        for i in 0..16 {
            let p_pos = GridPosition {
                x: (i as i32 % 4) * 700 + (tick as i32) * 15,
                y: (i as i32 / 4) * 700 + (tick as i32) * 10,
            };
            w_e16.set_position(players_e16[i], p_pos).unwrap();
            w_l16.set_position(players_l16[i], p_pos).unwrap();
        }
        for m in 0..128 {
            let cur = w_e16.position(monsters_e16[m]).unwrap();
            let next_pos = GridPosition {
                x: cur.x + 16,
                y: cur.y + 8,
            };
            w_e16.set_position(monsters_e16[m], next_pos).unwrap();
            w_l16.set_position(monsters_l16[m], next_pos).unwrap();
        }
        let rep_e = ai_e16
            .resolve(&mut w_e16, 4096, &mut CombatQueryBudget::new(1_000_000), &mut ev_e)
            .unwrap();
        let rep_l = ai_l16
            .resolve(&mut w_l16, 4096, &mut CombatQueryBudget::new(1_000_000), &mut ev_l)
            .unwrap();
        assert_eq!(
            (
                rep_e.tick,
                rep_e.visited,
                rep_e.processed,
                rep_e.remaining,
                rep_e.rejected,
                rep_e.deferred,
                rep_e.wake_jobs,
                rep_e.woken,
                rep_e.pending_wakes,
                rep_e.sleeping,
            ),
            (
                rep_l.tick,
                rep_l.visited,
                rep_l.processed,
                rep_l.remaining,
                rep_l.rejected,
                rep_l.deferred,
                rep_l.wake_jobs,
                rep_l.woken,
                rep_l.pending_wakes,
                rep_l.sleeping,
            ),
            "16-target AiReport state mismatch at tick {tick}"
        );
        assert!(
            rep_l.work.candidates <= rep_e.work.candidates,
            "target-only grid must never evaluate more candidates than full-world SpatialFrame"
        );
        assert_eq!(ev_e, ev_l, "16-target AiEvent mismatch at tick {tick}");
        for m in 0..128 {
            assert_eq!(
                w_e16.ai_state(monsters_e16[m]).unwrap(),
                w_l16.ai_state(monsters_l16[m]).unwrap(),
                "monster #{m} AiState mismatch at tick {tick}"
            );
        }
    }
    assert!(
        ai_l16.retained_payload_bytes() * 10 < ai_e16.retained_payload_bytes(),
        "16-target grid={}B should use <10% of full-world SpatialFrame={}B",
        ai_l16.retained_payload_bytes(),
        ai_e16.retained_payload_bytes()
    );

    // Case C: `MAX_SYNC_ENTITIES` overflow check still fires deterministically in lazy mode
    let mut w_over = World::default();
    let p_over = w_over.spawn(GridPosition { x: 0, y: 0 }).unwrap();
    w_over
        .configure_health(p_over, 100, NonZeroU32::new(100).unwrap())
        .unwrap();
    w_over.register_ai_target(p_over, true).unwrap();
    let m_over = w_over.spawn(GridPosition { x: 10, y: 10 }).unwrap();
    w_over
        .configure_health(m_over, 100, NonZeroU32::new(100).unwrap())
        .unwrap();
    w_over.register_ai_actor(m_over, ai_profile()).unwrap();
    while w_over.len() <= MAX_SYNC_ENTITIES {
        w_over.spawn(GridPosition { x: 0, y: 0 }).unwrap();
    }
    let mut ai_over = AiSystem::new(cell);
    let err = ai_over.resolve(
        &mut w_over,
        4096,
        &mut CombatQueryBudget::new(100_000),
        &mut Vec::<AiEvent>::new(),
    );
    assert_eq!(err, Err(AiError::Spatial(SyncError::LimitExceeded)));
}

#[test]
fn worker_direct_itb2_emits_single_channel_packet_and_matches_legacy_client_state() {
    let mut reg = PackRegistry::new();
    reg.register_toml_str("gem_td_g17.toml", GEM_TD_G17_TOML)
        .unwrap();
    let manifest = GamePackManifest::parse_toml(GEM_TD_G17_TOML).unwrap();

    let (mut shard_legacy, _) = reg
        .instantiate_battle_shard("gem_td_g17", 1, "legacy")
        .unwrap();
    let (mut shard_direct, _) = reg
        .instantiate_battle_shard("gem_td_g17", 1, "direct")
        .unwrap();
    shard_direct.set_worker_coalesce(true);

    let (tx_leg, mut rx_leg) = mpsc::channel(256);
    let (tx_dir, mut rx_dir) = mpsc::channel(256);

    let attack = TargetedAttack {
        skill: 0,
        timing_ms: CadenceTiming {
            cooldown: 300,
            recovery: None,
        },
        windup_ms: 0,
        range: 256,
        damage: NonZeroU32::new(40).unwrap(),
        require_sight: false,
    };
    let hp = NonZeroU32::new(1200).unwrap();
    let token = ControlToken { id: 1, epoch: 1 };

    shard_legacy
        .attach_player(101, token, GridPosition { x: 512, y: 512 }, 3200, hp, attack, tx_leg)
        .unwrap();
    shard_direct
        .attach_player(101, token, GridPosition { x: 512, y: 512 }, 3200, hp, attack, tx_dir)
        .unwrap();

    let mut bc_legacy = BattleClient::new(manifest.build_map_asset().unwrap());
    let mut bc_direct = BattleClient::new(manifest.build_map_asset().unwrap());

    let w_leg = shard_legacy.build_welcome_frame(101, 1).unwrap();
    let w_dir = shard_direct.build_welcome_frame(101, 1).unwrap();
    assert_eq!(w_leg, w_dir);

    let mut now_us = 50_000u64;
    assert!(matches!(
        bc_legacy.receive(&w_leg, now_us).unwrap(),
        Update::Movement(Receipt::Welcome)
    ));
    assert!(matches!(
        bc_direct.receive(&w_dir, now_us).unwrap(),
        Update::Movement(Receipt::Welcome)
    ));

    let mut total_legacy_mpsc_msgs = 0usize;
    let mut total_direct_mpsc_msgs = 0usize;

    for tick in 1..=25u64 {
        let now_ms = tick * 50;
        now_us = now_ms * 1000;

        if tick == 2 {
            // Start moving player via real client `NB01\x02` command + local prediction commit
            let mv_input = BattleInput::Move(Input::RouteGoal(GridPosition { x: 1600, y: 800 }));
            let mv_leg = bc_legacy.command(1, mv_input).unwrap();
            bc_legacy.commit(&mv_leg, now_us).unwrap();
            let mv_dir = bc_direct.command(1, mv_input).unwrap();
            bc_direct.commit(&mv_dir, now_us).unwrap();
            shard_legacy.process_client_packet(101, &mv_leg, now_ms).unwrap();
            shard_direct.process_client_packet(101, &mv_dir, now_ms).unwrap();
        }
        if tick == 6 {
            // Build a 2x2 dynamic tower via `NA01` (`kind=100`, tower_id=1 at cell (8, 8)) so
            // `NA01` reply + `IM\x01` map delta + `NB01\x83` + `IS\x03` + `IC` + `IP` ALL fire on the SAME tick!
            let arg = (1u32 << 16) | (8u32 << 8) | 8u32;
            let cmd = bc_legacy.application_command(1, 100, arg).unwrap();
            bc_legacy.commit_application(&cmd).unwrap();
            let cmd_dir = bc_direct.application_command(1, 100, arg).unwrap();
            bc_direct.commit_application(&cmd_dir).unwrap();
            shard_legacy.process_client_packet(101, &cmd, now_ms).unwrap();
            shard_direct.process_client_packet(101, &cmd_dir, now_ms).unwrap();
        }

        shard_legacy.step_tick(tick, now_ms, 65_536).unwrap();
        shard_direct.step_tick(tick, now_ms, 65_536).unwrap();

        let mut leg_frames = Vec::new();
        while let Ok(f) = rx_leg.try_recv() {
            leg_frames.push(f);
        }
        let mut dir_frames = Vec::new();
        while let Ok(f) = rx_dir.try_recv() {
            dir_frames.push(f);
        }

        total_legacy_mpsc_msgs += leg_frames.len();
        total_direct_mpsc_msgs += dir_frames.len();

        // Worker-direct mode MUST emit at most 1 single `Vec<u8>` over `mpsc` per player per tick!
        assert!(
            dir_frames.len() <= 1,
            "tick {tick}: expected <= 1 worker-coalesced mpsc packet, got {}",
            dir_frames.len()
        );
        if tick == 6 {
            assert!(
                leg_frames.len() >= 4,
                "tick 6: legacy should push >=4 separate mpsc frames, got {}",
                leg_frames.len()
            );
            assert_eq!(dir_frames.len(), 1);
            assert!(is_coalesced_bundle(&dir_frames[0]));
        }

        if !leg_frames.is_empty() {
            let leg_wire = encode_coalesced_or_single(&leg_frames).unwrap();
            let raw_dir = dir_frames.pop().unwrap();
            let dir_wire = if is_coalesced_bundle(&raw_dir) {
                raw_dir
            } else {
                encode_coalesced_or_single(std::slice::from_ref(&raw_dir)).unwrap()
            };
            assert_eq!(
                leg_wire, dir_wire,
                "tick {tick}: worker-coalesced wire bytes must match I/O-coalesced wire bytes!"
            );

            let (ups_leg, ack_leg) = bc_legacy.receive_coalesced(&leg_wire, now_us).unwrap();
            let (ups_dir, ack_dir) = bc_direct.receive_coalesced(&dir_wire, now_us).unwrap();
            assert_eq!(ups_leg.len(), ups_dir.len());
            assert_eq!(ack_leg, ack_dir);

            if let Some(ack) = ack_leg {
                shard_legacy.process_client_packet(101, &ack, now_ms).unwrap();
                shard_direct.process_client_packet(101, &ack, now_ms).unwrap();
            }
        }
    }

    assert!(
        total_direct_mpsc_msgs * 2 <= total_legacy_mpsc_msgs,
        "expected >=50% mpsc reduction: direct={total_direct_mpsc_msgs} vs legacy={total_legacy_mpsc_msgs}"
    );
    // Verify dynamic 2x2 obstacle at (8,8)..=(9,9) synced identically on both clients
    for dy in 0..2 {
        for dx in 0..2 {
            assert_eq!(
                bc_legacy.movement().is_map_cell_blocked(8 + dx, 8 + dy),
                Some(true)
            );
            assert_eq!(
                bc_direct.movement().is_map_cell_blocked(8 + dx, 8 + dy),
                Some(true)
            );
        }
    }
    assert_eq!(
        bc_legacy.movement().authority().unwrap().position,
        bc_direct.movement().authority().unwrap().position
    );
}

#[test]
fn reconnect_and_large_map_catchup_keep_the_replacement_session() {
    exercise_large_map_catchup(false);
}

#[test]
fn large_map_catchup_survives_disabling_and_reenabling_coalescing() {
    exercise_large_map_catchup(true);
}

fn exercise_large_map_catchup(switch_mode: bool) {
    use infinite_server::world_worker_pool::ShardAccount;
    use infinite_protocol::federation::{FederatedPlayerId, RealmId};
    let text = GEM_TD_G17_TOML.replace("width = 24", "width = 160").replace("height = 24", "height = 160");
    let mut packs = PackRegistry::new();
    packs.register_toml_str("large.toml", &text).unwrap();
    let (mut shard, _) = packs.instantiate_battle_shard("gem_td_g17", 1, "large").unwrap();
    shard.set_worker_coalesce(true);
    let guest = |realm, account| ShardAccount::Guest(FederatedPlayerId { home_realm: RealmId(realm), local_account_id: account });
    let keys = [guest(1, 1), guest(1, 1 + (1 << 40)), guest(1 + (1 << 24), 1), ShardAccount::Local(u64::MAX)];
    let ids = keys.map(|key| shard.account_handle(key));
    assert_eq!(ids.into_iter().collect::<std::collections::BTreeSet<_>>().len(), 4);
    assert_eq!(ids, keys.map(|key| shard.account_handle(key)));

    let changes: Vec<_> = (30..150).flat_map(|y| (1..151).map(move |x| (x, y))).collect();
    shard.runtime_mut().mutate_dynamic_obstacles_batch(&changes, true, &[], &[], 1, false).unwrap();
    let hp = NonZeroU32::new(100).unwrap();
    let attack = TargetedAttack { skill: 0, timing_ms: CadenceTiming { cooldown: 300, recovery: None },
        windup_ms: 0, range: 128, damage: hp, require_sight: false };
    let mut last_rx = None;
    for epoch in [1, 2] {
        let (tx, rx) = mpsc::channel(1);
        shard.attach_player(12, ControlToken { id: 12, epoch }, GridPosition::default(), 3200, hp, attack, tx).unwrap();
        last_rx = Some(rx);
    }
    assert!(!shard.detach_session(ControlToken { id: 12, epoch: 1 }).unwrap());
    let stale_ping = infinite_protocol::wire::ping(93_001);
    shard.session_inbound_sender().try_send((ControlToken { id: 12, epoch: 1 }, stale_ping)).unwrap();
    let mut rx = last_rx.unwrap();
    let manifest = GamePackManifest::parse_toml(&text).unwrap();
    let decoded = infinite_protocol::asset::MapAsset::decode(&manifest.browser_map_bytes()).unwrap();
    assert_eq!(decoded.hash, manifest.map_hash());
    let mut client = BattleClient::new(decoded);
    client.receive(&shard.build_welcome_frame(12, 1).unwrap(), 1).unwrap();
    let mut chunks = Vec::new();
    for tick in 1..=8 {
        if switch_mode && tick == 2 {
            shard.visibility_mut().set_worker_coalesce(false);
            assert!(!shard.worker_coalesce());
        }
        if switch_mode && tick == 4 {
            shard.set_worker_coalesce(true);
        }
        shard.step_tick(tick, tick*50, 1024).unwrap();
        if tick == 1 { continue; } // Force a full queue while the second chunk is pending.
        while let Ok(packet) = rx.try_recv() {
            infinite_protocol::bundle::visit_coalesced_subframes::<infinite_protocol::bundle::BundleError, _>(&packet, |frame| {
                assert!(!frame.starts_with(b"NM04\x82"), "old session ping reached the replacement");
                Ok(())
            }).unwrap();
            let (updates, _) = client.receive_coalesced(&packet, tick*50_000).unwrap();
            for update in updates {
                match update {
                    Update::MapDelta(delta) => chunks.push(delta.changes.len()),
                    Update::Movement(Receipt::Applied | Receipt::PreservedPending | Receipt::Relocated) => {
                        assert_eq!(chunks.iter().sum::<usize>(), changes.len(), "owner preceded map catch-up");
                    }
                    _ => {}
                }
            }
        }
    }
    assert_eq!(chunks, [16_384, changes.len() - 16_384]);
    assert!(client.movement().authority().is_some());
    for (x, y) in changes { assert_eq!(client.movement().is_map_cell_blocked(x,y), Some(true)); }
    assert_eq!(shard.player_count(), 1);
    assert!(shard.detach_session(ControlToken { id: 12, epoch: 2 }).unwrap());
}

#[test]
fn separate_account_and_controller_ids_route_commands_gold_and_disconnect_to_the_same_player() {
    use infinite_protocol::application::{Command, Request, decode_reply};
    let mut registry = PackRegistry::new();
    registry.register_toml_str("gem", GEM_TD_G17_TOML).unwrap();
    let (mut room, handle) = registry.instantiate_battle_shard("gem_td_g17",1,"aliases").unwrap();
    let account = 101;
    let first = ControlToken {id:7,epoch:1};
    let renewed = ControlToken {id:7,epoch:2};
    let hp = NonZeroU32::new(100).unwrap();
    let attack = TargetedAttack {skill:0,timing_ms:CadenceTiming{cooldown:500,recovery:None},
        windup_ms:0,range:128,damage:hp,require_sight:false};
    let tile = (8 << 16) | 8;
    let build = Request {command:Command {epoch:1,sequence:1,kind:103,argument:tile},extra:Some(1)}.encode().unwrap();
    let (tx, mut rx) = mpsc::channel(128);
    room.attach_player(account,first,GridPosition::default(),3200,hp,attack,tx).unwrap();
    room.session_inbound_sender().try_send((first,build)).unwrap();
    room.step_tick(1,50,65536).unwrap();
    let reply = std::iter::from_fn(||rx.try_recv().ok()).find_map(|bytes|decode_reply(&bytes).ok());
    assert_eq!(reply.map(|r|r.status),Some(0));
    assert_eq!(handle.snapshot().player_gold.iter().map(|(&id,&gold)|(id,gold)).collect::<Vec<_>>(),[(101,400)]);
    let (tx, mut replacement) = mpsc::channel(128);
    room.attach_player(account,renewed,GridPosition::default(),3200,hp,attack,tx).unwrap();
    assert!(!room.detach_session(first).unwrap());
    let sell = Request {command:Command {epoch:2,sequence:1,kind:101,argument:tile},extra:None}.encode().unwrap();
    room.session_inbound_sender().try_send((first,sell.clone())).unwrap();
    room.step_tick(2,100,65536).unwrap();
    assert_eq!(handle.snapshot().towers_built,1);
    room.session_inbound_sender().try_send((renewed,sell)).unwrap();
    room.step_tick(3,150,65536).unwrap();
    assert!(std::iter::from_fn(||replacement.try_recv().ok()).any(|b|decode_reply(&b).is_ok_and(|r|r.status==0)));
    assert_eq!(handle.snapshot().player_gold[&account],475);
    assert!(room.detach_session(renewed).unwrap());
    assert_eq!(room.player_count(),0);
}

#[test]
fn worker_flush_retries_an_accepted_frame_after_a_full_queue_without_new_input() {
    use infinite_core::ViewRect;
    use infinite_server::visibility::BattleVisibility;
    let mut output = BattleVisibility::new(1,1).unwrap();
    output.set_worker_coalesce(true);
    let (tx, mut rx) = mpsc::channel(1);
    let (id, _) = output.attach(ViewRect {min:GridPosition::default(), max:GridPosition{x:500,y:500}}, tx.clone()).unwrap();
    let packet = infinite_protocol::wire::pong(42,500);
    assert!(output.stage_frame(id,packet.clone()));
    // A second producer uses the last socket-channel slot between staging and flush.
    let earlier = infinite_protocol::wire::pong(21,250);
    tx.try_send(earlier.clone()).unwrap();
    assert_eq!(output.flush_coalesced(),0);
    assert_eq!(output.flush_coalesced(),0);
    assert_eq!(rx.try_recv().unwrap(),earlier);
    assert_eq!(output.flush_coalesced(),1);
    assert_eq!(rx.try_recv().ok(),Some(packet));
    assert_eq!(output.flush_coalesced(),0);
    assert!(rx.try_recv().is_err());
}

#[test]
fn disabling_coalescing_keeps_old_replies_ahead_of_direct_replies() {
    use infinite_protocol::wire::{ping, pong};

    for already_flushed in [false, true] {
        let mut registry = PackRegistry::new();
        registry.register_toml_str("gem", GEM_TD_G17_TOML).unwrap();
        let (mut room, _) = registry.instantiate_battle_shard("gem_td_g17", 1, "switch").unwrap();
        room.set_worker_coalesce(true);
        let hp = NonZeroU32::new(100).unwrap();
        let attack = TargetedAttack {
            skill: 0, timing_ms: CadenceTiming { cooldown: 500, recovery: None },
            windup_ms: 0, range: 128, damage: hp, require_sight: false,
        };
        let (slow_tx, mut slow) = mpsc::channel(2);
        let (fast_tx, mut fast) = mpsc::channel(1);
        for (id, tx) in [(1, slow_tx.clone()), (2, fast_tx)] {
            room.attach_player(id, ControlToken { id, epoch: 1 }, GridPosition::default(),
                3200, hp, attack, tx).unwrap();
        }
        room.process_client_packet(1, &ping(11), 1).unwrap();
        room.process_client_packet(1, &ping(12), 2).unwrap();
        let old_bundle = encode_coalesced_or_single(&[pong(11, 1000), pong(12, 2000)]).unwrap();
        for n in [1, 2] { slow_tx.try_send(pong(n, 0)).unwrap(); }
        if already_flushed { assert_eq!(room.visibility_mut().flush_coalesced(), 0); }

        room.set_worker_coalesce(false);
        room.process_client_packet(2, &ping(21), 3).unwrap();
        assert_eq!(fast.try_recv().unwrap(), pong(21, 3000));
        for n in [1, 2] { assert_eq!(slow.try_recv().unwrap(), pong(n, 0)); }
        room.process_client_packet(1, &ping(13), 4).unwrap();
        assert_eq!(slow.try_recv().unwrap(), old_bundle, "already flushed: {already_flushed}");
        assert_eq!(slow.try_recv().unwrap(), pong(13, 4000));
        assert_eq!(room.visibility_mut().flush_coalesced(), 0);
        assert!(slow.try_recv().is_err());
    }
}

#[test]
fn disabled_visibility_poll_retries_a_full_bundle_without_new_input() {
    use infinite_core::{NetworkBudget, ViewRect};
    use infinite_protocol::wire::pong;
    use infinite_server::visibility::BattleVisibility;

    let mut output = BattleVisibility::new(1, 1).unwrap();
    let (tx, mut rx) = mpsc::channel(1);
    let (id, _) = output.attach(ViewRect { min: GridPosition::default(), max: GridPosition { x: 500, y: 500 } }, tx.clone()).unwrap();
    output.set_worker_coalesce(true);
    let frames = [pong(1, 50), pong(2, 100)];
    for frame in &frames { assert!(output.stage_frame(id, frame.clone())); }
    tx.try_send(pong(0, 0)).unwrap();
    output.set_worker_coalesce(false);
    output.poll(50, &mut NetworkBudget { work: 8, bytes: 65536 }).unwrap();
    assert_eq!(rx.try_recv().unwrap(), pong(0, 0));
    output.poll(100, &mut NetworkBudget { work: 8, bytes: 65536 }).unwrap();
    assert_eq!(rx.try_recv().ok(), Some(encode_coalesced_or_single(&frames).unwrap()));
    assert_eq!(output.flush_coalesced(), 0);
}

#[test]
fn hybrid_rejected_cast_is_reported_only_once_per_session() {
    use infinite_protocol::battle::{self, ExtendedBattleInput, ExtendedCommand, ServerFrame};

    let mut registry = PackRegistry::new();
    registry.register_toml_str("gem", GEM_TD_G17_TOML).unwrap();
    let (mut room, _) = registry.instantiate_battle_shard("gem_td_g17", 1, "hybrid").unwrap();
    let hp = NonZeroU32::new(100).unwrap();
    let attack = TargetedAttack {
        skill: 0, timing_ms: CadenceTiming { cooldown: 500, recovery: None },
        windup_ms: 0, range: 128, damage: hp, require_sight: false,
    };
    for epoch in 1..=2 {
        let (tx, mut rx) = mpsc::channel(128);
        let token = ControlToken { id: 1, epoch };
        let (entity, _, _) = room.attach_player(
            1, token, GridPosition::default(), 3200, hp, attack, tx,
        ).unwrap();
        room.set_peer_datagram_mode(1, true).unwrap();
        let revision = room.runtime().movement().world().motion_revision(entity).unwrap();
        let cmd = battle::extended_command(ExtendedCommand {
            epoch, revision, sequence: 1,
            input: ExtendedBattleInput::CastPoint { skill_id: 999, flags: 0, aim_x: 10, aim_y: 20 },
        }).unwrap();
        room.process_client_packet(1, &cmd, 1).unwrap();
        room.process_client_packet(1, &cmd, 2).unwrap();
        room.step_tick(epoch, epoch * 50, 65536).unwrap();
        let mut rejections = 0;
        while let Ok(packet) = rx.try_recv() {
            infinite_protocol::bundle::visit_coalesced_subframes::<
                infinite_protocol::bundle::BundleError, _
            >(&packet, |sub| {
                if matches!(battle::decode_server(sub), Ok(ServerFrame::Rejected { sequence: 1, .. })) {
                    rejections += 1;
                }
                Ok(())
            }).unwrap();
        }
        assert_eq!(rejections, 1);
    }
}
