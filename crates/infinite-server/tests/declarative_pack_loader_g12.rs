use std::{
    fs,
    num::{NonZeroU32, NonZeroUsize},
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use infinite_cluster::{
    ClusterDirector, GamePackManifest, MapId, NodeCapacity, NodeId, PackManifestError,
    ResourceQuadrant, WorldMapTopologyController,
};
use infinite_core::{CadenceTiming, DynamicObstacleError, DynamicWorldObstacleError, GridPosition};
use infinite_runtime::{ControlToken, TargetedAttack};
use infinite_server::{
    pack_loader::{PackMatchOutcome, PackRegistry, TowerBuildError},
    world_worker_pool::{BattleWorldShard, MultiWorldWorkerPool},
};
use tokio::sync::mpsc;

fn temp_dir(tag: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.local/g12-test-tmp");
    fs::create_dir_all(&base).unwrap();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = base.join(format!("{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

const ATHENA_TOML: &str = r#"
[pack]
id = "guard_athena_4p"
title = "守护雅典娜·四门神话"
version = "1.2.0"
archetype = "hero_defense"
cross_realm_mode = "fair_template"
min_players = 1
max_players = 4

[map]
width = 32
height = 32
cell_size = 128
rpg_swarm_nav = true
player_spawns = [[15, 16], [16, 15], [16, 17], [17, 16]]
shared_goals = [[16, 16]]

[rules]
vip_core_hp = 50000
vip_core_regen_per_sec = 25
vip_core_cell = [16, 16]
starting_gold = 500
fair_player_hp = 1500
fair_player_attack = 60
fair_player_defense = 12
fair_player_speed = 3200

[[lanes]]
name = "north_gate"
spawn_cell = [16, 1]
waypoints = [[16, 16]]

[[lanes]]
name = "south_gate"
spawn_cell = [16, 30]
waypoints = [[16, 16]]

[[lanes]]
name = "west_gate"
spawn_cell = [1, 16]
waypoints = [[16, 16]]

[[lanes]]
name = "east_gate"
spawn_cell = [30, 16]
waypoints = [[16, 16]]

[[waves]]
wave = 1
count = 40
spawn_interval_ticks = 4
prep_ticks = 10
hp = 120
speed = 1600
attack = 20
bounty_gold = 15
"#;

const GEM_TD_TOML: &str = include_str!("fixtures/gem_td.toml");

const BRAWL_20P_TOML: &str = r#"
[pack]
id = "pudge_brawl_20p"
title = "屠夫钩肥20人狂欢"
version = "1.0.0"
archetype = "party_brawl"
cross_realm_mode = "fair_template"
min_players = 6
max_players = 20

[map]
width = 24
height = 24
cell_size = 128
rpg_swarm_nav = false
static_blocked_rects = [[11, 2, 12, 21]]
player_spawns = [[5, 12], [18, 12]]
"#;

const SHABAK_WORLD_MAP_TOML: &str = r#"
[pack]
id = "world_shabak_palace"
title = "沙巴克攻城皇宫"
version = "1.0.0"
archetype = "open_world_map"
cross_realm_mode = "normalized_bracket"
min_players = 1
max_players = 450

[map]
width = 40
height = 40
cell_size = 128
player_spawns = [[20, 35], [20, 5]]
shared_goals = [[20, 20]]

[rules]
persistent_map_id = 701
scaling_mode = "single_world_fanout"
control_policy = "auto"
bracket_max_hp = 5000
bracket_max_attack = 180
bracket_max_defense = 60
"#;

#[test]
fn directory_pack_discovery_preflight_validation_and_auto_2d_workload_profiling_work() {
    let dir = temp_dir("packs-dir");
    fs::write(dir.join("01_athena.toml"), ATHENA_TOML).unwrap();
    fs::write(dir.join("02_gem_td.toml"), GEM_TD_TOML).unwrap();
    fs::write(dir.join("03_brawl.toml"), BRAWL_20P_TOML).unwrap();
    fs::write(dir.join("04_shabak.toml"), SHABAK_WORLD_MAP_TOML).unwrap();

    let mut registry = PackRegistry::new();
    let count = registry.load_directory(&dir).unwrap();
    assert_eq!(count, 4);

    // 1. Automatic 2D `(CPU, 5M BW)` classification without manual mCPU/kbps tuning:
    let athena_bw2 = registry.workload_demand("guard_athena_4p", true).unwrap();
    let td_bw2 = registry.workload_demand("gem_td_maze", true).unwrap();
    let brawl_g7 = registry.workload_demand("pudge_brawl_20p", false).unwrap();
    let brawl_bw2 = registry.workload_demand("pudge_brawl_20p", true).unwrap();

    let cap = NodeCapacity::standard_2c_5m();
    assert_eq!(athena_bw2.classify_quadrant(cap), ResourceQuadrant::CpuHeavyLowBw);
    assert_eq!(td_bw2.classify_quadrant(cap), ResourceQuadrant::CpuHeavyLowBw);
    assert_eq!(brawl_g7.classify_quadrant(cap), ResourceQuadrant::BwHeavyLowCpu);
    assert!(
        brawl_bw2.egress_kbps < brawl_g7.egress_kbps,
        "Bandwidth 2.0 mode must automatically shrink estimated egress demand"
    );

    // 2. Persistent Open-World `.toml` maps automatically sync into `WorldMapTopologyController`!
    let mut director = ClusterDirector::new(5_000);
    director.register_node(NodeId(1), "ws://127.0.0.1:19001/ws", cap, 0);
    let mut topo = WorldMapTopologyController::default();
    let synced = registry.sync_open_world_maps_into_topology(&mut topo, NodeId(1));
    assert_eq!(synced, 1);
    let route = topo
        .route_player_to_map(&director, MapId(701), None)
        .unwrap();
    assert_eq!(route.authority_node, NodeId(1));

    // 3. A broken `.toml` pack whose static wall completely seals a lane MUST be rejected at parse time!
    let broken_sealed_toml = r#"
[pack]
id = "broken_map"
title = "死路坏地图"
archetype = "maze_td"
min_players = 1
max_players = 2

[map]
width = 12
height = 12
cell_size = 128
static_blocked_rects = [[6, 0, 6, 11]]
player_spawns = [[1, 1]]

[[lanes]]
name = "sealed_lane"
spawn_cell = [2, 6]
waypoints = [[10, 6]]
"#;
    let err = GamePackManifest::parse_toml(broken_sealed_toml).unwrap_err();
    assert!(matches!(err, PackManifestError::Validation { field: "lanes", .. }));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn declarative_gem_td_pack_runs_2x2_maze_building_chain_towers_and_reaches_victory_on_worker_pool() {
    let mut registry = PackRegistry::new();
    registry.register_toml_str("gem_td.toml", GEM_TD_TOML).unwrap();
    registry.register_toml_str("athena.toml", ATHENA_TOML).unwrap();

    let (gem_shard, gem_handle) = registry
        .instantiate_battle_shard("gem_td_maze", 1, "room-gem-1")
        .unwrap();
    let (athena_shard, _athena_handle) = registry
        .instantiate_battle_shard("guard_athena_4p", 2, "room-athena-2")
        .unwrap();

    let mut pool = MultiWorldWorkerPool::new(NonZeroUsize::new(2).unwrap());
    pool.insert_shard(gem_shard, 262_144).unwrap();
    pool.insert_shard(athena_shard, 262_144).unwrap();

    // Attach Player 1 (with inflated home-server 99999 HP!) onto Gem TD (`FairTemplate` clamps to 1200 HP!):
    let (pkt_tx, _pkt_rx) = mpsc::channel(64);
    pool.with_shard_mut(1, |s| {
        let bs = s.as_any_mut().downcast_mut::<BattleWorldShard>().unwrap();
        let n32 = |v| NonZeroU32::new(v).unwrap();
        let atk = TargetedAttack {
            skill: 0,
            timing_ms: CadenceTiming {
                cooldown: 800,
                recovery: None,
            },
            windup_ms: 0,
            range: 384,
            damage: n32(999),
            require_sight: false,
        };
        let (ent, _, _) = bs
            .attach_player(
                101,
                ControlToken { id: 101, epoch: 1 },
                GridPosition { x: 128, y: 128 },
                3200,
                n32(99_999),
                atk,
                pkt_tx,
            )
            .unwrap();
        let clamped_hp = bs
            .runtime()
            .movement()
            .world()
            .health(ent)
            .unwrap()
            .maximum
            .get();
        assert_eq!(
            clamped_hp, 1_200,
            "Declarative FairTemplate pack must automatically clamp player max HP to 1200"
        );
    })
    .unwrap();

    // Build TWO 2x2 Chain-Lightning Towers (`cost = 120 * 2 = 240 <= 400 starting_gold`) flanking the lane!
    let r1 = gem_handle.enqueue_build_tower(101, 1, 6, 6);
    let r2 = gem_handle.enqueue_build_tower(101, 1, 12, 9);
    // Also attempt an ILLEGAL 2x2 tower right on top of `spawn_cell = [2, 8]` -> MUST reject with OverlapsAnchorCell!
    let r_illegal = gem_handle.enqueue_build_tower(101, 1, 2, 8);

    pool.step_all_once(50).unwrap();
    assert_eq!(*r1.lock().unwrap(), Some(Ok(())));
    assert_eq!(*r2.lock().unwrap(), Some(Ok(())));
    assert_eq!(
        *r_illegal.lock().unwrap(),
        Some(Err(TowerBuildError::ObstacleRejected(
            DynamicWorldObstacleError::Topology(DynamicObstacleError::OverlapsAnchorCell)
        )))
    );

    let snap_after_build = gem_handle.snapshot();
    assert_eq!(snap_after_build.towers_built, 2);
    assert_eq!(snap_after_build.player_gold.get(&101), Some(&160));

    // Advance simulation until both declarative waves are cleared by the 2x2 chain-lightning towers!
    for step in 2..=220u64 {
        pool.step_all_once(step * 50).unwrap();
        if gem_handle.snapshot().outcome == PackMatchOutcome::Victory {
            break;
        }
    }

    let final_snap = gem_handle.snapshot();
    assert_eq!(
        final_snap.outcome,
        PackMatchOutcome::Victory,
        "declarative Gem TD room must clear both waves and reach Victory (got {final_snap:?})"
    );
    assert_eq!(final_snap.creeps_slain, 12);
    pool.with_shard_mut(1, |s| {
        let shard = s.as_any_mut().downcast_mut::<BattleWorldShard>().unwrap();
        assert_eq!(shard.runtime().movement().world().len(), 1, "only the player remains after tower kills");
    }).unwrap();
    assert!(
        *final_snap.player_gold.get(&101).unwrap() > 160,
        "slain wave creeps must award bounty gold to the tower builder"
    );

    pool.shutdown();
}

#[test]
fn waves_resume_after_capacity_returns_and_retire_every_creep() {
    use infinite_server::world_worker_pool::ManagedWorldShard;
    let mut pack = String::from(r#"
[pack]
id = "waves"
title = "waves"
version = "1"
archetype = "hero_defense"
min_players = 1
max_players = 1
[map]
width = 16
height = 16
cell_size = 128
player_spawns = [[2,2]]
[rules]
vip_core_hp = 10000
vip_core_regen_per_sec = 0
vip_core_cell = [7,7]
[[lanes]]
name = "short_lane"
spawn_cell = [7,4]
waypoints = [[7,7]]
"#);
    for wave in 1..=10 {
        pack.push_str(&format!("\n[[waves]]\nwave = {wave}\ncount = 10\nspawn_interval_ticks = 1\nprep_ticks = 1\nhp = 10\nspeed = 3200\nattack = 1\nbounty_gold = 0\n"));
    }
    let mut registry = PackRegistry::new();
    registry.register_toml_str("waves", &pack).unwrap();
    let (mut shard, handle) = registry.instantiate_battle_shard("waves", 4, "waves").unwrap();
    // Keep the first spawn pending for longer than the normal clear timeout.
    let amount = NonZeroU32::new(1).unwrap();
    let attack = TargetedAttack {
        skill: 0,
        timing_ms: CadenceTiming { cooldown: 1, recovery: None },
        windup_ms: 0,
        range: 128,
        damage: amount,
        require_sight: false,
    };
    let count = shard.runtime().npc_birth_room();
    for id in 1..=count as u64 {
        shard.runtime_mut().attach(ControlToken { id, epoch: 1 }, GridPosition { x: 320, y: 320 }, 3200, 1, amount, attack).unwrap();
    }
    for tick in 1..=1100 {
        shard.step_tick(tick, tick * 50, 262_144).unwrap();
    }
    assert_eq!(handle.snapshot().current_wave, 1);
    assert_eq!(handle.snapshot().outcome, PackMatchOutcome::InProgress);
    assert_eq!(handle.snapshot().vip_core_hp, Some((10_000, 10_000)));
    for id in 1..=count as u64 {
        shard.runtime_mut().despawn_attached(ControlToken { id, epoch: 1 }).unwrap();
    }
    let mut result = handle.snapshot();
    for tick in 1101..=10_000 {
        shard.step_tick(tick, tick * 50, 262_144).unwrap();
        result = handle.snapshot();
        if result.outcome != PackMatchOutcome::InProgress { break; }
    }
    let (hp, maximum) = result.vip_core_hp.unwrap();
    assert_eq!(result.outcome, PackMatchOutcome::Victory);
    assert_eq!(maximum - hp, 100);
    assert_eq!(shard.runtime().movement().world().len(), 0);
}

#[test]
fn account_overlapping_a_wave_controller_can_join_in_either_order_and_reconnect() {
    use infinite_server::world_worker_pool::{ManagedWorldShard, ShardAccount};
    for player_first in [false, true] {
        let mut registry = PackRegistry::new();
        registry.register_toml_str("gem", GEM_TD_TOML).unwrap();
        let (mut shard, handle) = registry.instantiate_battle_shard("gem_td_maze", 1, "collision").unwrap();
        let identity = ShardAccount::Local(800_001);
        let join = |shard: &mut BattleWorldShard, id, epoch| {
            let (tx, rx) = mpsc::channel(128);
            let hp = NonZeroU32::new(100).unwrap();
            let attack = TargetedAttack { skill: 0, timing_ms: CadenceTiming { cooldown: 500, recovery: None },
                windup_ms: 0, range: 200, damage: hp, require_sight: false };
            let (entity, _, _) = shard.attach_player(id, ControlToken { id, epoch }, GridPosition { x:128,y:128 },
                3200, hp, attack, tx).unwrap();
            (entity, rx)
        };
        let early = player_first.then(|| { let id = shard.account_handle(identity); join(&mut shard, id, 1) });
        for tick in 1..=16 {
            shard.step_tick(tick, tick * 50, 262_144).unwrap();
            if handle.snapshot().active_creeps != 0 { break; }
        }
        assert!(handle.snapshot().active_creeps > 0);
        let id = shard.account_handle(identity);
        let creep = shard.runtime().movement().view(if player_first {800_002} else {800_001}).unwrap().entity;
        let (player, _rx) = early.unwrap_or_else(|| join(&mut shard, id, 1));
        assert_ne!(player, creep);
        shard.detach_player(id).unwrap();
        assert_eq!(shard.account_handle(identity), id);
        assert_eq!(join(&mut shard, id, 2).0, player);
        assert!(shard.runtime().movement().world().health(creep).is_ok());
    }
}

#[test]
fn terminal_matches_reject_commands_from_handles_and_wire() {
    use infinite_protocol::application::{command, decode_reply, Command};
    use infinite_server::{pack_loader::PackCommand, world_worker_pool::ManagedWorldShard};
    for outcome in [PackMatchOutcome::Victory, PackMatchOutcome::DefeatVipDestroyed] {
        let mut registry = PackRegistry::new();
        let pack = if outcome == PackMatchOutcome::Victory { GEM_TD_TOML.to_owned() } else {
            GEM_TD_TOML.replace("vip_core_hp = 500", "vip_core_hp = 1").replace("damage = 60", "damage = 1")
        };
        registry.register_toml_str("test", &pack).unwrap();
        let (mut shard, handle) = registry.instantiate_battle_shard("gem_td_maze", 1, "terminal").unwrap();
        let (tx, mut rx) = mpsc::channel(128);
        let hp = NonZeroU32::new(100).unwrap();
        let attack = TargetedAttack { skill: 0, timing_ms: CadenceTiming { cooldown: 500, recovery: None },
            windup_ms: 0, range: 200, damage: hp, require_sight: false };
        shard.attach_player(101, ControlToken { id: 101, epoch: 1 }, GridPosition::default(), 3200, hp, attack, tx).unwrap();
        handle.enqueue_build_tower(101, 1, 6, 6);
        handle.enqueue_build_tower(101, 1, 12, 9);
        for tick in 1..=300 {
            shard.step_tick(tick, tick * 50, 262_144).unwrap();
            while rx.try_recv().is_ok() {}
            if handle.snapshot().outcome != PackMatchOutcome::InProgress { break; }
        }
        let end = handle.snapshot();
        assert_eq!(end.outcome, outcome);
        let geometry = |s: &BattleWorldShard| s.runtime().movement().world().collision_map().unwrap().geometry_epoch();
        let epoch = geometry(&shard);
        for (i, (kind, argument, action)) in [
            (100, (1<<16) | (6<<8) | 10, PackCommand::BuildTower { account_id: 101, tower_id: 1, cell_x: 6, cell_y: 10 }),
            (101, (6<<16) | 6, PackCommand::SellTower { account_id: 101, cell_x: 6, cell_y: 6 }),
            (102, 0, PackCommand::ActivateFortification),
        ].into_iter().enumerate() {
            assert_eq!(*handle.enqueue_command(action).lock().unwrap(), Some(Err(TowerBuildError::MatchFinished)));
            let wire = command(Command { epoch: 1, sequence: i as u64+1, kind, argument }).unwrap();
            shard.process_client_packet(101, &wire, 16_000).unwrap();
            assert_eq!(decode_reply(&rx.try_recv().unwrap()).unwrap().status, 1);
        }
        shard.step_tick(301, 16_050, 262_144).unwrap();
        assert_eq!(geometry(&shard), epoch);
        assert_eq!(handle.snapshot(), end);
    }
}

#[test]
fn empty_wave_room_runs_until_final_and_remains_readable_asleep() {
    use infinite_server::world_worker_pool::ManagedWorldShard;
    for (hp, expected) in [(500, PackMatchOutcome::Victory), (1, PackMatchOutcome::DefeatVipDestroyed)] {
        let mut registry = PackRegistry::new();
        registry.register_toml_str("room", &GEM_TD_TOML.replace("vip_core_hp = 500", &format!("vip_core_hp = {hp}"))).unwrap();
        let (shard, handle) = registry.instantiate_battle_shard("gem_td_maze",1,"room").unwrap();
        assert!(!shard.is_dormant());
        let mut pool = MultiWorldWorkerPool::new(NonZeroUsize::new(1).unwrap());
        pool.insert_shard(shard, 262_144).unwrap();
        for i in 1..=300 {
            assert_eq!(pool.step_all_once(i*50).unwrap().active_shards_stepped, 1);
            if handle.snapshot().outcome != PackMatchOutcome::InProgress { break; }
        }
        let end = handle.snapshot();
        assert_eq!(end.outcome, expected);
        for i in 301..=310 {
            let report = pool.step_all_once(i*50).unwrap();
            assert_eq!((report.active_shards_stepped, report.dormant_shards_skipped), (0,1));
        }
        assert_eq!(handle.snapshot(), end);
        assert!(pool.remove_shard(1).is_some());
        assert_eq!(handle.snapshot(), end);
        pool.shutdown();
    }
}

#[test]
fn occupied_terrain_rejects_full_and_partial_tower_footprints() {
    use infinite_server::world_worker_pool::ManagedWorldShard;
    let source = GEM_TD_TOML.replace("[0, 0, 19, 0]", "[0, 0, 19, 1]");
    let mut registry = PackRegistry::new();
    registry.register_toml_str("walls", &source).unwrap();
    let (mut room, handle) = registry.instantiate_battle_shard("gem_td_maze", 1, "walls").unwrap();
    for (tick, y) in [(1, 0), (2, 1)] {
        let build = handle.enqueue_build_tower(101, 1, 5, y);
        handle.enqueue_sell_tower(101, 5, y);
        room.step_tick(tick, tick * 50, 262144).unwrap();
        assert_eq!(*build.lock().unwrap(), Some(Err(TowerBuildError::OccupiedTerrain)));
        assert!(room.runtime().movement().world().collision_map().unwrap().is_cell_blocked(5, y).unwrap());
        assert_eq!(handle.snapshot().towers_built, 0);
        assert!(handle.snapshot().player_gold.is_empty());
    }
}

#[test]
fn building_cannot_cut_a_later_required_lane_segment() {
    use infinite_server::world_worker_pool::ManagedWorldShard;
    let source = GEM_TD_TOML.replace("[0, 0, 19, 0]", "[0, 7, 19, 7]")
        .replace("[0, 15, 19, 15]", "[0, 9, 19, 9]").replace("tower_footprint = 2", "tower_footprint = 1");
    let mut registry = PackRegistry::new();
    registry.register_toml_str("lane", &source).unwrap();
    let (mut room, handle) = registry.instantiate_battle_shard("gem_td_maze", 1, "lane").unwrap();
    let epoch = room.runtime().movement().world().collision_map().unwrap().geometry_epoch();
    let build = handle.enqueue_build_tower(101, 1, 13, 8);
    room.step_tick(1, 50, 262144).unwrap();
    assert_eq!(*build.lock().unwrap(), Some(Err(TowerBuildError::ObstacleRejected(
        infinite_core::DynamicWorldObstacleError::Topology(DynamicObstacleError::BlocksRequiredPath)))));
    let map = room.runtime().movement().world().collision_map().unwrap();
    assert_eq!(map.geometry_epoch(), epoch);
    assert!(!map.is_cell_blocked(13, 8).unwrap());
    assert!(map.can_reach_all_origins(&[(10, 8)], &[(17, 8)], 320).unwrap());
    assert_eq!(handle.snapshot().towers_built, 0);
    assert!(handle.snapshot().player_gold.is_empty());
}

#[test]
fn online_tower_commands_cover_large_coordinates_and_retry_once() {
    use infinite_protocol::application::{Command, Request, decode_reply};
    use infinite_server::world_worker_pool::ManagedWorldShard;
    let map = GEM_TD_TOML.replace("width = 20", "width = 512").replace("starting_gold = 400", "starting_gold = 1000");
    let mut registry = PackRegistry::new();
    registry.register_toml_str("wide", &map).unwrap();
    let (mut shard, handle) = registry.instantiate_battle_shard("gem_td_maze", 1, "wide").unwrap();
    let (tx, mut rx) = mpsc::channel(128);
    let hp = NonZeroU32::new(100).unwrap();
    let attack = TargetedAttack { skill: 0, timing_ms: CadenceTiming { cooldown: 500, recovery: None },
        windup_ms: 0, range: 200, damage: hp, require_sight: false };
    shard.attach_player(101, ControlToken {id:101, epoch:1}, GridPosition::default(), 3200, hp, attack, tx).unwrap();
    for (i, (kind, argument, extra, status)) in [
        (100, (1<<16)|(255<<8)|4, None, 0),
        (103, (256<<16)|8, Some(1), 0),
        (103, (510<<16)|4, Some(1), 0),
        (103, (511<<16)|8, Some(1), 1),
    ].into_iter().enumerate() {
        let request = Request {command:Command {epoch:1, sequence:i as u64+1, kind, argument}, extra};
        let wire = request.encode().unwrap();
        assert_eq!(Request::decode(&wire).unwrap(), request);
        for _ in 0..2 {
            shard.process_client_packet(101, &wire, 50).unwrap();
            assert_eq!(decode_reply(&rx.try_recv().unwrap()).unwrap().status, status);
        }
    }
    shard.step_tick(1,50,262144).unwrap();
    let map = shard.runtime().movement().world().collision_map().unwrap();
    for (x,y) in [(255,4),(256,8),(511,5)] { assert!(map.is_cell_blocked(x,y).unwrap()); }
    assert_eq!(handle.snapshot().towers_built,3);
    assert_eq!(handle.snapshot().player_gold[&101],640);
}

#[test]
fn idle_spawn_and_maximum_refund_survive_a_build_sell_cycle() {
    use infinite_server::world_worker_pool::ManagedWorldShard;
    let source = GEM_TD_TOML.replace("starting_gold = 400", "starting_gold = 4294967295")
        .replace("cost_gold = 120", "cost_gold = 4294967295");
    let mut registry = PackRegistry::new();
    registry.register_toml_str("spawn", &source).unwrap();
    let (mut shard, handle) = registry.instantiate_battle_shard("gem_td_maze", 1, "spawn").unwrap();
    let blocked = handle.enqueue_build_tower(101, 1, 2, 2);
    let build = handle.enqueue_build_tower(101, 1, 6, 6);
    handle.enqueue_sell_tower(101, 6, 6);
    shard.step_tick(1, 50, 262144).unwrap();
    assert_eq!(*blocked.lock().unwrap(), Some(Err(TowerBuildError::OverlapsPlayerSpawn)));
    assert_eq!(*build.lock().unwrap(), Some(Ok(())));
    assert_eq!(handle.snapshot().player_gold[&101], 3_221_225_471);
    let hp = NonZeroU32::new(100).unwrap();
    let attack = TargetedAttack { skill: 0, timing_ms: CadenceTiming { cooldown: 500, recovery: None },
        windup_ms: 0, range: 200, damage: hp, require_sight: false };
    let (tx, _rx) = mpsc::channel(128);
    shard.attach_player(102, ControlToken {id:102, epoch:1}, GridPosition::default(), 3200, hp, attack, tx).unwrap();
}

#[test]
fn duplicate_pack_ids_report_the_conflicting_section() {
    for (source, kind, id) in [
        (GEM_TD_TOML.replace("wave = 2", "").replace("wave = 1", "wave = 2"), "wave", 2),
        (format!("{GEM_TD_TOML}\n[[towers]]\nid = 1"), "tower", 1),
    ] {
        assert!(matches!(GamePackManifest::parse_toml(&source), Err(PackManifestError::Syntax { line, detail })
            if line > 1 && detail == format!("duplicate {kind} id {id}")));
    }
}

#[test]
fn guest_admission_applies_map_policy_to_actor_vitals_attributes_and_movement() {
    use infinite_cluster::NormalizedGuestStats;
    use infinite_server::world_worker_pool::ShardAccount;
    for (mode, expected) in [("normalized_bracket", (800, 50, 15, 2880)),
        ("trusted_alliance_raw", (800, 50, 15, 2880)), ("fair_template", (1500,60,12,3200))] {
        let source = ATHENA_TOML.replace("fair_template",mode);
        let mut registry = PackRegistry::new();
        registry.register_toml_str("guest", &source).unwrap();
        let (mut shard, _) = registry.instantiate_battle_shard("guard_athena_4p", 1, "guest").unwrap();
        let account = shard.account_handle(ShardAccount::from_parts(42,Some(10)));
        let attack = TargetedAttack { skill:0, timing_ms:CadenceTiming{cooldown:500,recovery:None},
            windup_ms:0,range:200,damage:NonZeroU32::MIN,require_sight:false };
        for epoch in 1..=2 {
            let stats = NormalizedGuestStats { profession_code:1,effective_max_hp:800,effective_attack:50,
                effective_defense:15,effective_move_speed_bps:9000 };
            let (tx, _rx) = mpsc::channel(128);
            let (entity,_,_) = shard.attach_guest(account,ControlToken{id:account,epoch},GridPosition::default(),stats,attack,tx).unwrap();
            let movement = shard.runtime().movement();
            let attrs = movement.world().combat_attributes(entity).unwrap();
            let vital = movement.world().health(entity).unwrap();
            assert_eq!((attrs.maximum_health.get(),attrs.attack,attrs.defense,movement.view(account).unwrap().speed),expected, "{mode}");
            assert_eq!((vital.current,vital.maximum.get()),(expected.0,expected.0));
        }
    }
}

#[test]
fn wire_sale_and_fortification_receipts_match_committed_actions() {
    use infinite_protocol::application::{Command, Request, decode_reply};
    use infinite_server::world_worker_pool::ManagedWorldShard;
    let mut registry = PackRegistry::new();
    registry.register_toml_str("actions", GEM_TD_TOML).unwrap();
    let (mut room, handle) = registry.instantiate_battle_shard("gem_td_maze", 1, "actions").unwrap();
    let attack = TargetedAttack { skill:0, timing_ms:CadenceTiming{cooldown:500,recovery:None},
        windup_ms:0,range:200,damage:NonZeroU32::MIN,require_sight:false };
    let mut receivers = std::collections::HashMap::new();
    for id in [101,102] {
        let (tx,rx) = mpsc::channel(128);
        room.attach_player(id, ControlToken{id,epoch:1}, GridPosition::default(), 3200, NonZeroU32::MIN, attack, tx).unwrap();
        receivers.insert(id,rx);
    }
    let mut statuses = Vec::new();
    let cell = (6 << 16) | 6;
    for (id, sequence, kind, argument) in [
        (101,1,100,(1<<16)|(6<<8)|6), (102,1,101,cell), (101,2,101,cell),
        (101,3,101,cell), (101,4,102,0), (101,5,102,0),
    ] {
        let wire = Request {command:Command {epoch:1,sequence,kind,argument},extra:None}.encode().unwrap();
        let mut replies = Vec::new();
        for _ in 0..2 {
            room.process_client_packet(id,&wire,50).unwrap();
            replies.push(decode_reply(&receivers.get_mut(&id).unwrap().try_recv().unwrap()).unwrap());
        }
        assert_eq!(replies[0], replies[1]);
        statuses.push(replies[0].status);
    }
    assert_eq!(statuses, [0,1,0,1,0,1]);
    room.step_tick(1,50,262144).unwrap();
    assert_eq!(handle.snapshot().towers_built,0);
    assert_eq!(handle.snapshot().player_gold[&101],370);
    assert_eq!(handle.snapshot().player_gold[&102],400);
}

#[test]
fn failed_directory_import_is_retryable_and_preserves_existing_packs() {
    use infinite_server::pack_loader::PackLoaderError;
    let dir = temp_dir("retry-directory");
    let mut registry = PackRegistry::new();
    registry.register_toml_str("existing", ATHENA_TOML).unwrap();
    fs::write(dir.join("01_gem.toml"), GEM_TD_TOML).unwrap();
    let second = dir.join("02_brawl.toml");
    for invalid in [ATHENA_TOML.to_string(), format!("{BRAWL_20P_TOML}\n[[waves]]\ncount = 2")] {
        fs::write(&second, invalid).unwrap();
        let result = registry.load_directory(&dir);
        assert!(matches!(result, Err(PackLoaderError::DuplicatePackId(_)) | Err(PackLoaderError::Manifest{..})));
        assert_eq!(registry.len(), 1);
        assert!(registry.get("guard_athena_4p").is_some());
        assert!(registry.get("gem_td_maze").is_none());
    }
    fs::write(second, BRAWL_20P_TOML).unwrap();
    assert_eq!(registry.load_directory(&dir).unwrap(), 2);
    assert_eq!(registry.len(), 3);
}
