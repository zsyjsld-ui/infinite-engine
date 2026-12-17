//! Declarative Game/RPG Map Pack Registry, `BattleWorldShard` Spawner & Runtime Rule Driver (`G12`).
//!
//! Loads `.toml` manifests (`GamePackManifest`) from disk or memory with zero engine code edits:
//! - Automatically registers persistent Open-World maps into `WorldMapTopologyController` (`SingleWorldFanout`
//!   or `DynamicChannelSplit`, `Auto` or `Manual`);
//! - Instantiates playable War3 RPG / Open-World `BattleWorldShard`s ready for `MultiWorldWorkerPool`,
//!   wiring G10 (`register_shared_goal` + atomic `2x2` `mutate_dynamic_obstacles_batch` hot-rerouting),
//!   `WaveDirector`, multi-checkpoint *Gem TD* cursors, *Defense of Athena* `VipCoreState`, chain-bounce
//!   towers, and cross-realm `FairTemplate` / `NormalizedBracket` stat firewalls!

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs,
    num::{NonZeroU16, NonZeroU32},
    path::Path,
    sync::{Arc, Mutex},
};

use infinite_cluster::{
    GamePackManifest, MapId, PackManifestError, PackTowerSpec, PackWaveSpec, WorkloadDemand,
    WorldMapTopologyController,
};
use infinite_core::{
    CadenceGrace, CadenceTiming, CombatAttributes, ComponentScope, DynamicWorldObstacleError,
    EntityId, GridPosition, IndexedChainHop, NavigationConfig, SpatialTargetGrid, TargetCandidate,
    VipCoreState, WaveDirector, WavePhase,
};
use infinite_protocol::federation::CrossRealmMode;
use infinite_runtime::{
    BattleInput, BattleRuntime, ChasePolicy, Config as MovementConfig, ControlToken, Input,
    MovementRuntime, Phase, TargetedAttack,
};

use crate::{
    battle_application::{BattleApplication, GuestProfile, OwnerProjection},
    world_worker_pool::BattleWorldShard,
};

#[derive(Debug)]
pub enum PackLoaderError {
    Io(String),
    Manifest { source_name: String, error: PackManifestError },
    DuplicatePackId(String),
    UnknownPackId(String),
    RuntimeInit(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackMatchOutcome {
    InProgress,
    Victory,
    DefeatVipDestroyed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TowerBuildError {
    MatchFinished,
    DynamicTowersDisabled,
    UnknownTowerId(u16),
    InsufficientGold { have: u32, cost: u32 },
    OutOfBounds,
    OverlapsExistingTower,
    OccupiedTerrain,
    OverlapsPlayerSpawn,
    OwnedTowerNotFound,
    FortificationUnavailable,
    ObstacleRejected(DynamicWorldObstacleError),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackMatchSnapshot {
    pub pack_id: String,
    pub outcome: PackMatchOutcome,
    pub current_wave: u16,
    pub active_creeps: usize,
    pub vip_core_hp: Option<(u32, u32)>,
    pub towers_built: usize,
    /// Committed (anchor X, anchor Y, tower template) entries shared by concurrent observers.
    pub tower_cells: Arc<[(u32, u32, u16)]>,
    pub creeps_slain: u32,
    pub player_gold: BTreeMap<u64, u32>,
}

pub type PackCommandReply = Arc<Mutex<Option<Result<(), TowerBuildError>>>>;

#[derive(Clone, Copy, Debug)]
pub enum PackCommand {
    BuildTower {
        account_id: u64,
        tower_id: u16,
        cell_x: u32,
        cell_y: u32,
    },
    SellTower {
        account_id: u64,
        cell_x: u32,
        cell_y: u32,
    },
    ActivateFortification,
}

struct HandleShared {
    commands: VecDeque<(PackCommand, PackCommandReply)>,
    snapshot: PackMatchSnapshot,
}

/// Thread-safe handle returned alongside a spawned `BattleWorldShard` so transport/cluster layers
/// can issue tower build/sell/fortification actions and read match victory/defeat state cleanly.
#[derive(Clone)]
pub struct PackInstanceHandle {
    inner: Arc<Mutex<HandleShared>>,
}

impl PackInstanceHandle {
    pub fn snapshot(&self) -> PackMatchSnapshot {
        self.inner.lock().expect("pack handle mutex").snapshot.clone()
    }

    pub fn enqueue_command(&self, command: PackCommand) -> PackCommandReply {
        let mut shared = self.inner.lock().expect("pack handle mutex");
        if shared.snapshot.outcome != PackMatchOutcome::InProgress {
            return Arc::new(Mutex::new(Some(Err(TowerBuildError::MatchFinished))));
        }
        let reply = Arc::new(Mutex::new(None));
        shared.commands.push_back((command, Arc::clone(&reply)));
        reply
    }

    pub fn enqueue_build_tower(&self, account_id: u64, tower_id: u16, cell_x: u32, cell_y: u32) -> PackCommandReply {
        self.enqueue_command(PackCommand::BuildTower { account_id, tower_id, cell_x, cell_y })
    }

    pub fn enqueue_sell_tower(&self, account_id: u64, cell_x: u32, cell_y: u32) {
        self.enqueue_command(PackCommand::SellTower { account_id, cell_x, cell_y });
    }

    pub fn enqueue_activate_fortification(&self) {
        self.enqueue_command(PackCommand::ActivateFortification);
    }
}

struct LiveCreep {
    token: ControlToken,
    entity: EntityId,
    lane_idx: usize,
    waypoint_idx: usize,
    seq: u64,
    current_hp: u32,
    attack_damage: u32,
    bounty_gold: u32,
}

struct BuiltTower {
    owner_account: u64,
    spec: PackTowerSpec,
    anchor_cell: (u32, u32),
    footprint: Vec<(u32, u32)>,
    world_center: GridPosition,
    next_fire_ms: u64,
}

pub struct DeclarativePackApplication {
    manifest: GamePackManifest,
    lane_routes: Vec<Vec<(u32, u32)>>,
    wave_director: WaveDirector,
    wave_lookup: HashMap<u16, PackWaveSpec>,
    current_wave_num: u16,
    next_lane_rr: usize,
    next_creep_serial: u64,
    pending_spawns: u16,
    creeps: BTreeMap<u64, LiveCreep>,
    towers: Vec<BuiltTower>,
    vip_core: Option<VipCoreState>,
    outcome: PackMatchOutcome,
    creeps_slain: u32,
    player_gold: BTreeMap<u64, u32>,
    gold_changed: bool,
    towers_changed: bool,
    shared: Arc<Mutex<HandleShared>>,
    projections: Vec<OwnerProjection>,
    spatial_grid: SpatialTargetGrid,
    creep_ids_scratch: Vec<u64>,
    cand_cids_scratch: Vec<u64>,
    cand_damage_scratch: Vec<(u32, u64)>,
    hops_scratch: Vec<IndexedChainHop>,
}

impl DeclarativePackApplication {
    fn new(manifest: GamePackManifest) -> (Self, PackInstanceHandle) {
        let lane_routes = manifest.lanes.iter().map(|lane| {
            std::iter::once(lane.spawn_cell).chain(lane.waypoints.iter().copied()).collect()
        }).collect();
        let core_waves = manifest.waves.iter().map(|w| w.to_core_wave()).collect();
        let mut wave_lookup = HashMap::new();
        for &w in &manifest.waves {
            wave_lookup.insert(w.wave, w);
        }
        let first_wave_num = manifest.waves.first().map_or(0, |w| w.wave);
        let vip_core = manifest
            .rules
            .vip_core_hp
            .map(|hp| VipCoreState::new(hp, 5_000, 60_000));
        let world_w = manifest.map.width.saturating_mul(manifest.map.cell_size);
        let world_h = manifest.map.height.saturating_mul(manifest.map.cell_size);
        let spatial_grid = SpatialTargetGrid::new(GridPosition::default(), world_w, world_h, 512);

        let init_snap = PackMatchSnapshot {
            pack_id: manifest.pack_id.clone(),
            outcome: PackMatchOutcome::InProgress,
            current_wave: first_wave_num,
            active_creeps: 0,
            vip_core_hp: vip_core.map(|v| (v.current_hp, v.max_hp)),
            towers_built: 0,
            tower_cells: Arc::from([]),
            creeps_slain: 0,
            player_gold: BTreeMap::new(),
        };
        let shared = Arc::new(Mutex::new(HandleShared {
            commands: VecDeque::new(),
            snapshot: init_snap,
        }));
        let handle = PackInstanceHandle {
            inner: Arc::clone(&shared),
        };

        (
            Self {
                manifest,
                lane_routes,
                wave_director: WaveDirector::new(core_waves),
                wave_lookup,
                current_wave_num: first_wave_num,
                next_lane_rr: 0,
                next_creep_serial: 1,
                pending_spawns: 0,
                creeps: BTreeMap::new(),
                towers: Vec::new(),
                vip_core,
                outcome: PackMatchOutcome::InProgress,
                creeps_slain: 0,
                player_gold: BTreeMap::new(),
                gold_changed: false,
                towers_changed: false,
                shared,
                projections: Vec::new(),
                spatial_grid,
                creep_ids_scratch: Vec::with_capacity(128),
                cand_cids_scratch: Vec::with_capacity(128),
                cand_damage_scratch: Vec::with_capacity(128),
                hops_scratch: Vec::with_capacity(16),
            },
            handle,
        )
    }

    fn tower_cells(&self, cell_x: u32, cell_y: u32) -> Result<(Vec<(u32, u32)>, GridPosition), TowerBuildError> {
        let fp = u32::from(self.manifest.rules.tower_footprint_cells);
        if cell_x.checked_add(fp).is_none_or(|end| end > self.manifest.map.width)
            || cell_y.checked_add(fp).is_none_or(|end| end > self.manifest.map.height) {
            return Err(TowerBuildError::OutOfBounds);
        }
        let mut cells = Vec::with_capacity((fp * fp) as usize);
        for dy in 0..fp {
            for dx in 0..fp {
                cells.push((cell_x + dx, cell_y + dy));
            }
        }
        let cs = self.manifest.map.cell_size as i32;
        let center = GridPosition {
            x: (cell_x as i32) * cs + ((fp as i32) * cs) / 2,
            y: (cell_y as i32) * cs + ((fp as i32) * cs) / 2,
        };
        Ok((cells, center))
    }

    fn execute_build_tower(
        &mut self,
        runtime: &mut BattleRuntime,
        account_id: u64,
        tower_id: u16,
        cell_x: u32,
        cell_y: u32,
    ) -> Result<(), TowerBuildError> {
        if !self.manifest.rules.allow_dynamic_maze_towers {
            return Err(TowerBuildError::DynamicTowersDisabled);
        }
        let spec = self
            .manifest
            .towers
            .iter()
            .find(|t| t.id == tower_id)
            .cloned()
            .ok_or(TowerBuildError::UnknownTowerId(tower_id))?;

        let have = self
            .player_gold
            .get(&account_id)
            .copied()
            .unwrap_or(self.manifest.rules.starting_gold);
        if have < spec.cost_gold {
            return Err(TowerBuildError::InsufficientGold {
                have,
                cost: spec.cost_gold,
            });
        }

        let (footprint, world_center) = self.tower_cells(cell_x, cell_y)?;
        if self.manifest.map.player_spawns.iter().any(|cell| footprint.contains(cell)) {
            return Err(TowerBuildError::OverlapsPlayerSpawn);
        }
        for existing in &self.towers {
            if existing.footprint.iter().any(|c| footprint.contains(c)) {
                return Err(TowerBuildError::OverlapsExistingTower);
            }
        }

        let map = runtime.movement().world().collision_map()
            .ok_or(TowerBuildError::ObstacleRejected(DynamicWorldObstacleError::NoCollisionMap))?;
        for &(x, y) in &footprint {
            if map.is_cell_blocked(x, y).map_err(|_| TowerBuildError::OutOfBounds)? {
                return Err(TowerBuildError::OccupiedTerrain);
            }
        }

        let max_cells = (self.manifest.map.width as usize)
            .saturating_mul(self.manifest.map.height as usize)
            .max(64);
        runtime
            .mutate_dynamic_obstacles_with_paths(
                &footprint,
                true,
                infinite_core::ObstaclePaths::OrderedLanes(&self.lane_routes),
                max_cells,
                false,
            )
            .map_err(TowerBuildError::ObstacleRejected)?;

        self.update_gold(account_id, |_| have - spec.cost_gold);
        self.towers_changed = true;
        self.towers.push(BuiltTower {
            owner_account: account_id,
            spec,
            anchor_cell: (cell_x, cell_y),
            footprint,
            world_center,
            next_fire_ms: 0,
        });
        Ok(())
    }

    fn execute_sell_tower(
        &mut self,
        runtime: &mut BattleRuntime,
        account_id: u64,
        cell_x: u32,
        cell_y: u32,
    ) -> Result<(), TowerBuildError> {
        let pos = self.towers.iter()
            .position(|t| t.owner_account == account_id && t.anchor_cell == (cell_x, cell_y))
            .ok_or(TowerBuildError::OwnedTowerNotFound)?;
        let max_cells = (self.manifest.map.width as usize)
            .saturating_mul(self.manifest.map.height as usize)
            .max(64);
        runtime.mutate_dynamic_obstacles_with_paths(
            &self.towers[pos].footprint,
            false,
            infinite_core::ObstaclePaths::OrderedLanes(&self.lane_routes),
            max_cells,
            true,
        ).map_err(TowerBuildError::ObstacleRejected)?;
        self.towers_changed = true;
        let removed = self.towers.remove(pos);
        let refund = (u64::from(removed.spec.cost_gold) * 3 / 4) as u32;
        self.update_gold(account_id, |balance| balance.saturating_add(refund));
        Ok(())
    }

    fn execute_command(&mut self, runtime: &mut BattleRuntime, command: PackCommand) -> Result<(), TowerBuildError> {
        if self.outcome != PackMatchOutcome::InProgress { return Err(TowerBuildError::MatchFinished); }
        match command {
            PackCommand::BuildTower { account_id, tower_id, cell_x, cell_y } =>
                self.execute_build_tower(runtime, account_id, tower_id, cell_x, cell_y),
            PackCommand::SellTower { account_id, cell_x, cell_y } =>
                self.execute_sell_tower(runtime, account_id, cell_x, cell_y),
            PackCommand::ActivateFortification => {
                let now = runtime.movement().tick().0 * 50;
                if self.vip_core.as_mut().is_some_and(|vip| vip.activate_fortification(now)) {
                    Ok(())
                } else {
                    Err(TowerBuildError::FortificationUnavailable)
                }
            }
        }
    }

    fn update_gold(&mut self, account: u64, update: impl FnOnce(u32) -> u32) {
        use std::collections::btree_map::Entry;
        match self.player_gold.entry(account) {
            Entry::Vacant(slot) => {
                slot.insert(update(self.manifest.rules.starting_gold));
                self.gold_changed = true;
            }
            Entry::Occupied(mut slot) => {
                let next = update(*slot.get());
                if next != *slot.get() {
                    slot.insert(next);
                    self.gold_changed = true;
                }
            }
        }
    }

    fn credit_all_players(&mut self, amount: u32) {
        for balance in self.player_gold.values_mut() {
            let next = balance.saturating_add(amount);
            self.gold_changed |= *balance != next;
            *balance = next;
        }
    }

    fn publish_snapshot(&mut self) {
        let mut shared = self.shared.lock().expect("pack handle mutex");
        let snapshot = &mut shared.snapshot;
        snapshot.outcome = self.outcome;
        snapshot.current_wave = self.current_wave_num;
        snapshot.active_creeps = self.creeps.len();
        snapshot.vip_core_hp = self.vip_core.map(|vip| (vip.current_hp, vip.max_hp));
        if self.towers_changed {
            snapshot.towers_built = self.towers.len();
            snapshot.tower_cells = self.towers.iter()
                .map(|tower| (tower.anchor_cell.0, tower.anchor_cell.1, tower.spec.id)).collect();
            self.towers_changed = false;
        }
        snapshot.creeps_slain = self.creeps_slain;
        if self.gold_changed {
            snapshot.player_gold.clone_from(&self.player_gold);
            self.gold_changed = false;
        }
        if self.outcome != PackMatchOutcome::InProgress {
            let rejected = std::mem::take(&mut shared.commands);
            drop(shared);
            for (_, reply) in rejected {
                *reply.lock().expect("reply mutex") = Some(Err(TowerBuildError::MatchFinished));
            }
        }
    }

    fn spawn_one_wave_creep(&mut self, runtime: &mut BattleRuntime) -> bool {
        if runtime.npc_birth_room() == 0 {
            return false;
        }
        let lane_idx = self.next_lane_rr % self.manifest.lanes.len();
        let lane = &self.manifest.lanes[lane_idx];
        let wave_cfg = self
            .wave_lookup
            .get(&self.current_wave_num)
            .copied()
            .or_else(|| self.manifest.waves.last().copied())
            .unwrap_or(PackWaveSpec {
                wave: 1,
                count: 10,
                spawn_interval_ticks: 8,
                prep_ticks: 20,
                hp: 150,
                speed: 1600,
                attack: 10,
                bounty_gold: 10,
            });

        let token = loop {
            let id = 800_000 + self.next_creep_serial;
            self.next_creep_serial += 1;
            if !runtime.player_controller_id_reserved(id) && runtime.movement().view(id).is_err() {
                break ControlToken { id, epoch: 1 };
            }
        };
        let spawn_pos = self
            .manifest
            .cell_center(lane.spawn_cell.0, lane.spawn_cell.1);
        let max_hp = NonZeroU32::new(wave_cfg.hp.max(1)).unwrap();
        let atk = TargetedAttack {
            skill: 0,
            timing_ms: CadenceTiming {
                cooldown: 1200,
                recovery: None,
            },
            windup_ms: 0,
            range: 256,
            damage: NonZeroU32::new(wave_cfg.attack.max(1)).unwrap(),
            require_sight: false,
        };
        let Ok(entity) = runtime.attach(token, spawn_pos, wave_cfg.speed, max_hp.get(), max_hp, atk) else {
            return false;
        };
        self.next_lane_rr += 1;
        let _ = runtime.enable_components(token, ComponentScope::Nearby);
        let wp0 = lane.waypoints[0];
        let wp0_pos = self.manifest.cell_center(wp0.0, wp0.1);
        let _ = runtime.submit(token, 1, BattleInput::Move(Input::RouteGoal(wp0_pos)));

        self.creeps.insert(
            token.id,
            LiveCreep {
                token,
                entity,
                lane_idx,
                waypoint_idx: 0,
                seq: 1,
                current_hp: max_hp.get(),
                attack_damage: wave_cfg.attack.max(1),
                bounty_gold: wave_cfg.bounty_gold,
            },
        );
        true
    }
}

impl BattleApplication for DeclarativePackApplication {
    fn match_finished(&self) -> bool {
        self.outcome != PackMatchOutcome::InProgress
    }

    fn manages_population(&self) -> bool {
        true
    }
    fn preferred_spawn_position(&self, account_id: u64) -> Option<GridPosition> {
        let spawn_cell = self.manifest.map.player_spawns
            [(account_id as usize) % self.manifest.map.player_spawns.len()];
        Some(self.manifest.cell_center(spawn_cell.0, spawn_cell.1))
    }
    fn can_spawn(&self, _: usize) -> bool {
        true
    }
    fn born(&mut self, _: &[EntityId]) -> Result<(), String> {
        Ok(())
    }
    fn joined(&mut self, account_id: u64, _: EntityId) -> Result<(), String> {
        self.update_gold(account_id, |balance| balance);
        Ok(())
    }

    fn initialize(&mut self, runtime: &mut BattleRuntime) -> Result<(), String> {
        // Pin all declared shared_goals + unique final lane endpoints into G10 8-slot SharedGoals!
        for &(gx, gy) in &self.manifest.map.shared_goals {
            let _ = runtime.register_shared_goal(self.manifest.cell_center(gx, gy));
        }
        for lane in &self.manifest.lanes {
            if let Some(&(gx, gy)) = lane.waypoints.last() {
                let _ = runtime.register_shared_goal(self.manifest.cell_center(gx, gy));
            }
        }
        Ok(())
    }

    fn guest_profile(&self, stats: infinite_cluster::NormalizedGuestStats) -> GuestProfile {
        let rules = &self.manifest.rules;
        let mut profile = GuestProfile::from_approved(stats, rules.fair_player_speed);
        match self.manifest.cross_realm_mode {
            CrossRealmMode::FairTemplate => GuestProfile { hp: rules.fair_player_hp, attack: rules.fair_player_attack,
                defense: rules.fair_player_defense, speed: rules.fair_player_speed },
            CrossRealmMode::NormalizedBracket => {
                profile.hp = profile.hp.min(rules.bracket_max_hp);
                profile.attack = profile.attack.min(rules.bracket_max_attack);
                profile.defense = profile.defense.min(rules.bracket_max_defense);
                profile
            }
            CrossRealmMode::TrustedAllianceRaw => profile,
        }
    }

    fn admit_session(&mut self, runtime: &mut BattleRuntime, account_id: u64,
        token: ControlToken, entity: EntityId) -> Result<bool, String> {
        self.admit_with_guest_profile(runtime, account_id, token, entity, None)
    }

    fn admit_with_guest_profile(
        &mut self,
        runtime: &mut BattleRuntime,
        account_id: u64,
        token: ControlToken,
        entity: EntityId,
        guest: Option<GuestProfile>,
    ) -> Result<bool, String> {
        if !self.player_gold.contains_key(&account_id) {
            let spawn_cell = self.manifest.map.player_spawns
                [(account_id as usize) % self.manifest.map.player_spawns.len()];
            runtime.relocate(token, self.manifest.cell_center(spawn_cell.0, spawn_cell.1))
                .map_err(|e| format!("pack relocate: {e:?}"))?;
        }

        let n32 = |v: u32| NonZeroU32::new(v.max(1)).unwrap();
        let n16 = |v: u16| NonZeroU16::new(v.max(1)).unwrap();
        let (hp, atk, def) = if let Some(profile) = guest {
            (profile.hp, profile.attack, profile.defense)
        } else {
            match self.manifest.cross_realm_mode {
                CrossRealmMode::FairTemplate => (
                    self.manifest.rules.fair_player_hp,
                    self.manifest.rules.fair_player_attack,
                    self.manifest.rules.fair_player_defense,
                ),
                CrossRealmMode::NormalizedBracket | CrossRealmMode::TrustedAllianceRaw => (
                    self.manifest.rules.bracket_max_hp,
                    self.manifest.rules.bracket_max_attack,
                    self.manifest.rules.bracket_max_defense,
                ),
            }
        };
        let base = CombatAttributes {
            attack: atk, defense: def, break_power: 0, maximum_health: n32(hp),
            maximum_resource: 100, level: n16(1),
        };
        match runtime.movement().world().combat_attributes(entity) {
            Err(infinite_core::AttributeError::Unconfigured) => runtime.configure_attributes(token, base),
            _ => runtime.set_base_attributes(token, base),
        }.map_err(|e| format!("pack attrs: {e:?}"))?;
        runtime.resolve_attributes();
        self.update_gold(account_id, |balance| balance);
        Ok(true)
    }

    fn before_step(&mut self, runtime: &mut BattleRuntime, _players: &[EntityId]) -> Result<(), String> {
        let now_ms = runtime.movement().tick().0 * 50;

        if self.outcome != PackMatchOutcome::InProgress { return Ok(()); }
        let commands: Vec<_> = self.shared.lock().expect("pack handle mutex").commands.drain(..).collect();
        for (command, reply) in commands {
            let result = self.execute_command(runtime, command);
            *reply.lock().expect("reply mutex") = Some(result);
        }

        // 2. Step `WaveDirector` and spawn wave creeps!
        if self.pending_spawns == 0 && !self.manifest.waves.is_empty() {
            let w_out = self.wave_director.advance(50);
            if let Some(started) = w_out.wave_started {
                self.current_wave_num = started;
            }
            self.pending_spawns = w_out.spawns_due;
        }
        while self.pending_spawns > 0 && self.spawn_one_wave_creep(runtime) {
            self.pending_spawns -= 1;
        }

        // 3. Reconcile creep health (killed by players), advance multi-waypoint cursors, and apply VIP leaks!
        self.creep_ids_scratch.clear();
        self.creep_ids_scratch.extend(self.creeps.keys().copied());
        let mut leaked_damage = 0u32;
        let mut bounty_earned = 0u32;
        let arrive_dist_sq = i128::from(self.manifest.map.cell_size).pow(2);

        for idx in 0..self.creep_ids_scratch.len() {
            let cid = self.creep_ids_scratch[idx];
            let Some(creep) = self.creeps.get_mut(&cid) else { continue };
            let alive_hp = runtime
                .movement()
                .world()
                .health(creep.entity)
                .ok()
                .map_or(0, |h| h.current);
            if alive_hp == 0 {
                runtime.despawn_attached(creep.token).map_err(|e| format!("retire slain creep: {e:?}"))?;
                bounty_earned = bounty_earned.saturating_add(creep.bounty_gold);
                self.creeps_slain += 1;
                self.creeps.remove(&cid);
                continue;
            }
            creep.current_hp = alive_hp;

            if let Ok(mv_view) = runtime.movement().view(cid) {
                let lane = &self.manifest.lanes[creep.lane_idx];
                let wp = lane.waypoints[creep.waypoint_idx];
                let wp_pos = self.manifest.cell_center(wp.0, wp.1);
                let dx = i128::from(mv_view.position.x) - i128::from(wp_pos.x);
                let dy = i128::from(mv_view.position.y) - i128::from(wp_pos.y);
                if dx * dx + dy * dy <= arrive_dist_sq || mv_view.phase == Phase::Arrived {
                    if creep.waypoint_idx + 1 < lane.waypoints.len() {
                        creep.waypoint_idx += 1;
                        creep.seq += 1;
                        let next_wp = lane.waypoints[creep.waypoint_idx];
                        let next_pos = self.manifest.cell_center(next_wp.0, next_wp.1);
                        let _ = runtime.submit(
                            creep.token,
                            creep.seq,
                            BattleInput::Move(Input::RouteGoal(next_pos)),
                        );
                    } else {
                        leaked_damage = leaked_damage.saturating_add(creep.attack_damage);
                        runtime.despawn_attached(creep.token).map_err(|e| format!("retire escaped creep: {e:?}"))?;
                        self.creeps.remove(&cid);
                    }
                }
            }
        }


        // 4. Fire built towers via zero-allocation L1 `SpatialTargetGrid` + same-tick virtual-HP anti-overkill!
        let first_ready = if self.creeps.is_empty() { None } else {
            self.towers.iter().position(|tower| now_ms >= tower.next_fire_ms)
        };
        if let Some(first_ready) = first_ready {
            self.spatial_grid.clear_tick();
            self.cand_cids_scratch.clear();
            self.cand_damage_scratch.clear();

            for (&cid, c) in &self.creeps {
                if c.current_hp == 0 {
                    continue;
                }
                let Ok(pos) = runtime.movement().world().position(c.entity) else { continue };
                let lane = &self.manifest.lanes[c.lane_idx];
                let final_wp = *lane.waypoints.last().unwrap();
                let goal_pos = self.manifest.cell_center(final_wp.0, final_wp.1);
                let gx = i128::from(pos.x) - i128::from(goal_pos.x);
                let gy = i128::from(pos.y) - i128::from(goal_pos.y);
                self.spatial_grid.insert(TargetCandidate {
                    entity: c.entity,
                    position: pos,
                    current_hp: c.current_hp,
                    remaining_goal_dist_sq: (gx * gx + gy * gy) as u128,
                    is_hero: false,
                    hero_aggro_weight: 0,
                });
                self.cand_cids_scratch.push(cid);
                self.cand_damage_scratch.push((0, 0));
            }

            if !self.spatial_grid.is_empty() {
                for tower in &mut self.towers[first_ready..] {
                    if now_ms < tower.next_fire_ms {
                        continue;
                    }
                    if let Some(primary_idx) = self.spatial_grid.select_priority_target_idx(
                        tower.world_center,
                        tower.spec.range_units,
                        tower.spec.priority,
                    ) {
                        tower.next_fire_ms =
                            now_ms.saturating_add(u64::from(tower.spec.cooldown_ms));
                        self.spatial_grid.plan_chain_bounces_into(
                            primary_idx,
                            tower.spec.chain_spec(),
                            &mut self.hops_scratch,
                        );
                        for &hop in &self.hops_scratch {
                            self.spatial_grid
                                .apply_virtual_damage(hop.candidate_index, hop.damage);
                            let slot = &mut self.cand_damage_scratch[hop.candidate_index];
                            slot.0 = slot.0.saturating_add(hop.damage);
                            slot.1 = tower.owner_account;
                        }
                    }
                }

                for idx in 0..self.cand_damage_scratch.len() {
                    let (dmg, killer_acc) = self.cand_damage_scratch[idx];
                    if dmg == 0 {
                        continue;
                    }
                    let cid = self.cand_cids_scratch[idx];
                    let Some(c) = self.creeps.get_mut(&cid) else { continue };
                    if c.current_hp == 0 {
                        continue;
                    }
                    c.current_hp = c.current_hp.saturating_sub(dmg);
                    let _ = runtime.apply_trusted_damage(c.token, dmg);
                    if c.current_hp == 0 {
                        let bounty = c.bounty_gold;
                        runtime.despawn_attached(c.token).map_err(|e| format!("retire tower kill: {e:?}"))?;
                        self.creeps.remove(&cid);
                        self.creeps_slain += 1;
                        self.update_gold(killer_acc, |balance| balance.saturating_add(bounty));
                    }
                }
            }
        }

        if bounty_earned > 0 {
            let share_count = (self.player_gold.len() as u32).max(1);
            let each = (bounty_earned / share_count).max(1);
            self.credit_all_players(each);
        }

        // 5. Apply VIP base damage / regen & check Victory / Defeat!
        if let Some(vip) = &mut self.vip_core {
            if leaked_damage > 0 {
                let (_, destroyed) = vip.apply_damage(now_ms, leaked_damage);
                if destroyed {
                    self.outcome = PackMatchOutcome::DefeatVipDestroyed;
                }
            } else if self.manifest.rules.vip_core_regen_per_sec > 0 && now_ms % 1_000 == 0 {
                vip.current_hp = vip
                    .current_hp
                    .saturating_add(self.manifest.rules.vip_core_regen_per_sec)
                    .min(vip.max_hp);
            }
        }

        if self.outcome == PackMatchOutcome::InProgress && self.creeps.is_empty() && self.pending_spawns == 0 {
            if matches!(self.wave_director.phase(), WavePhase::Clearing { .. }) {
                let bonus = self.wave_director.notify_wave_cleared();
                if bonus > 0 {
                    self.credit_all_players(bonus);
                }
            }
            if !self.manifest.waves.is_empty()
                && matches!(self.wave_director.phase(), WavePhase::Victory)
            {
                self.outcome = PackMatchOutcome::Victory;
            }
        }

        self.publish_snapshot();
        Ok(())
    }

    fn observe(&mut self, _: &BattleRuntime) -> Result<(), String> {
        Ok(())
    }

    fn account_request(&mut self, runtime: &mut BattleRuntime, account_id: u64, _: ControlToken,
        request: infinite_protocol::application::Request) -> Result<infinite_protocol::application::Reply, String> {
        use infinite_protocol::application::{Reply, UNSUPPORTED};
        let command = request.command;
        let action = match (command.kind, request.extra) {
            (100, None) => PackCommand::BuildTower { account_id, tower_id: (command.argument >> 16) as u16,
                cell_x: (command.argument >> 8) & 0xff, cell_y: command.argument & 0xff },
            (101, None) => PackCommand::SellTower { account_id, cell_x: command.argument >> 16,
                cell_y: command.argument & 0xffff },
            (102, None) => PackCommand::ActivateFortification,
            (103, Some(tower_id)) => PackCommand::BuildTower { account_id, tower_id,
                cell_x: command.argument >> 16, cell_y: command.argument & 0xffff },
            _ => return Reply::new(command, UNSUPPORTED, &[]).map_err(str::to_string),
        };
        let status = u16::from(self.execute_command(runtime, action).is_err());
        Reply::new(command, status, &[]).map_err(str::to_string)
    }

    fn application_request(&mut self, runtime: &mut BattleRuntime, token: ControlToken,
        request: infinite_protocol::application::Request) -> Result<infinite_protocol::application::Reply, String> {
        self.account_request(runtime, token.id, token, request)
    }

    fn command(&mut self, runtime: &mut BattleRuntime, token: ControlToken,
        command: infinite_protocol::application::Command) -> Result<infinite_protocol::application::Reply, String> {
        self.application_request(runtime, token, infinite_protocol::application::Request {command, extra:None})
    }

    fn projections(&self) -> &[OwnerProjection] {
        &self.projections
    }
}

/// Server-wide registry of loaded `.toml` Game/RPG Map Packs.
#[derive(Default)]
pub struct PackRegistry {
    packs: BTreeMap<String, GamePackManifest>,
}

impl PackRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.packs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.packs.is_empty()
    }

    pub fn get(&self, pack_id: &str) -> Option<&GamePackManifest> {
        self.packs.get(pack_id)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &GamePackManifest)> {
        self.packs.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Parse, validate, and register a `.toml` manifest from an in-memory string.
    pub fn register_toml_str(
        &mut self,
        source_name: impl Into<String>,
        toml_source: &str,
    ) -> Result<&GamePackManifest, PackLoaderError> {
        let source_name = source_name.into();
        let manifest = GamePackManifest::parse_toml(toml_source)
            .map_err(|error| PackLoaderError::Manifest { source_name, error })?;
        if self.packs.contains_key(&manifest.pack_id) {
            return Err(PackLoaderError::DuplicatePackId(manifest.pack_id));
        }
        let id = manifest.pack_id.clone();
        self.packs.insert(id.clone(), manifest);
        Ok(self.packs.get(&id).unwrap())
    }

    /// Scan a directory and load all `.toml` pack manifests in alphabetical filename order.
    pub fn load_directory(&mut self, dir: impl AsRef<Path>) -> Result<usize, PackLoaderError> {
        let mut entries = Vec::new();
        let rd = fs::read_dir(dir.as_ref()).map_err(|e| PackLoaderError::Io(e.to_string()))?;
        for item in rd {
            let item = item.map_err(|e| PackLoaderError::Io(e.to_string()))?;
            let path = item.path();
            if path.extension().and_then(|s| s.to_str()) == Some("toml") {
                entries.push(path);
            }
        }
        entries.sort();
        let mut pending = PackRegistry::new();
        for path in entries {
            let text = fs::read_to_string(&path).map_err(|e| PackLoaderError::Io(e.to_string()))?;
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("pack.toml")
                .to_string();
            let pack = pending.register_toml_str(name, &text)?;
            if self.packs.contains_key(&pack.pack_id) {
                return Err(PackLoaderError::DuplicatePackId(pack.pack_id.clone()));
            }
        }
        let loaded = pending.len();
        self.packs.append(&mut pending.packs);
        Ok(loaded)
    }

    /// Derive the cluster scheduler's 2D `(CPU, 5M Bandwidth)` `WorkloadDemand` for `pack_id`.
    pub fn workload_demand(
        &self,
        pack_id: &str,
        bandwidth_v2: bool,
    ) -> Result<WorkloadDemand, PackLoaderError> {
        let m = self
            .packs
            .get(pack_id)
            .ok_or_else(|| PackLoaderError::UnknownPackId(pack_id.into()))?;
        Ok(m.derive_workload_demand(bandwidth_v2))
    }

    /// Automatically register all persistent Open-World map packs (`persistent_map_id` set) into
    /// a `WorldMapTopologyController` (`SingleWorldFanout` or `DynamicChannelSplit`, `Auto` or `Manual`).
    pub fn sync_open_world_maps_into_topology(
        &self,
        topology: &mut WorldMapTopologyController,
        default_colocated_node: infinite_cluster::NodeId,
    ) -> usize {
        let mut count = 0usize;
        for m in self.packs.values() {
            if let Some(map_id) = m.rules.persistent_map_id {
                let init_monsters: u16 = m
                    .waves
                    .first()
                    .map_or(0, |w| w.count.saturating_mul(m.lanes.len().max(1) as u16));
                topology.register_map(
                    MapId(map_id),
                    m.title.clone(),
                    m.rules.scaling_mode,
                    default_colocated_node,
                    init_monsters,
                );
                let _ = topology.set_control_policy(MapId(map_id), m.rules.control_policy);
                count += 1;
            }
        }
        count
    }

    /// Instantiate a ready-to-run `BattleWorldShard` (for `MultiWorldWorkerPool`) + `PackInstanceHandle`
    /// directly from a registered `.toml` pack ID!
    pub fn instantiate_battle_shard(
        &self,
        pack_id: &str,
        shard_id: u64,
        instance_label: impl Into<String>,
    ) -> Result<(Box<BattleWorldShard>, PackInstanceHandle), PackLoaderError> {
        let manifest = self
            .packs
            .get(pack_id)
            .cloned()
            .ok_or_else(|| PackLoaderError::UnknownPackId(pack_id.into()))?;
        let cmap = manifest
            .build_collision_map()
            .map_err(|error| PackLoaderError::Manifest {
                source_name: pack_id.into(),
                error,
            })?;

        let max_creeps: usize = manifest
            .waves
            .iter()
            .map(|w| w.count as usize)
            .max()
            .unwrap_or(0)
            * manifest.lanes.len().max(1);
        let max_ctrl = (manifest.max_players as usize + max_creeps + 64).clamp(64, 4096);
        let mov_cfg = MovementConfig {
            max_controllers: max_ctrl,
            commands_per_tick: max_ctrl,
            navigation_work: if manifest.map.rpg_swarm_nav { 262_144 } else { 65_536 },
            ..MovementConfig::default()
        };
        let movement = if manifest.map.rpg_swarm_nav {
            MovementRuntime::new_with_navigation_config(cmap, mov_cfg, NavigationConfig::rpg_swarm())
        } else {
            MovementRuntime::new(cmap, mov_cfg)
        }
        .map_err(|e| PackLoaderError::RuntimeInit(format!("movement init: {e:?}")))?;

        let runtime = BattleRuntime::with_hit_capacity(
            movement,
            max_ctrl,
            CadenceGrace {
                maximum: 80,
                divisor: NonZeroU32::new(10).unwrap(),
            },
            ChasePolicy::default(),
            4096,
        )
        .map_err(|e| PackLoaderError::RuntimeInit(format!("battle init: {e:?}")))?;

        let keep_awake = !manifest.waves.is_empty();
        let max_conns = (manifest.max_players as usize).max(8);
        let map_hash = manifest.map_hash();
        let (app, handle) = DeclarativePackApplication::new(manifest);
        let mut shard = BattleWorldShard::new(
            shard_id,
            instance_label,
            runtime,
            Box::new(app),
            max_conns,
            keep_awake,
        )
        .map_err(PackLoaderError::RuntimeInit)?;
        shard.set_map_hash(map_hash);

        Ok((Box::new(shard), handle))
    }
}

#[cfg(test)]
mod gold_snapshot_tests {
    use super::*;

    #[test]
    fn publishing_the_final_snapshot_resolves_commands_queued_during_that_frame() {
        let manifest = GamePackManifest::parse_toml(include_str!("../tests/fixtures/gem_td.toml")).unwrap();
        let (mut app, handle) = DeclarativePackApplication::new(manifest);
        let queued = handle.enqueue_build_tower(101, 1, 6, 6);
        assert!(queued.lock().unwrap().is_none());
        app.outcome = PackMatchOutcome::Victory;
        app.publish_snapshot();
        assert_eq!(*queued.lock().unwrap(), Some(Err(TowerBuildError::MatchFinished)));
        assert_eq!(handle.snapshot().towers_built, 0);
    }

    #[test]
    fn publish_gold_after_changes_only_and_preserve_owned_snapshots() {
        let manifest = GamePackManifest::parse_toml(include_str!("../tests/fixtures/lifecycle_map.toml")).unwrap();
        let starting = manifest.rules.starting_gold;
        let (mut app, handle) = DeclarativePackApplication::new(manifest);
        app.update_gold(1, |balance| balance);
        assert!(app.gold_changed);
        app.publish_snapshot();
        let initial = handle.snapshot();
        assert_eq!(initial.player_gold[&1], starting);
        app.update_gold(1, |balance| balance);
        assert!(!app.gold_changed);
        app.update_gold(2, |_| u32::MAX);
        app.credit_all_players(7);
        app.publish_snapshot();
        assert_eq!(handle.snapshot().player_gold[&1], starting.saturating_add(7));
        assert_eq!(handle.snapshot().player_gold[&2], u32::MAX);
        assert_eq!(initial.player_gold.len(), 1);
        assert_eq!(initial.player_gold[&1], starting);
        app.credit_all_players(0);
        assert!(!app.gold_changed);
    }
}

#[cfg(test)]
mod cooldown_tests {
    use super::*;

    #[test]
    fn cooldown_only_ticks_skip_target_grid_but_ready_towers_still_fire() {
        let src = include_str!("../tests/fixtures/gem_td.toml")
            .replace("cooldown_ms = 200", "cooldown_ms = 2000")
            .replace("speed = 2400", "speed = 1")
            .replace("hp = 80", "hp = 10000");
        let mut registry = PackRegistry::new();
        registry.register_toml_str("test", &src).unwrap();
        let (mut shard, _) = registry.instantiate_battle_shard("gem_td_maze", 1, "test").unwrap();
        let manifest = registry.get("gem_td_maze").unwrap().clone();
        let (mut app, handle) = DeclarativePackApplication::new(manifest);
        handle.enqueue_build_tower(7, 1, 6, 6);
        let mut builds = 0;
        for tick in 0..100 {
            if tick == 20 { handle.enqueue_build_tower(7, 1, 12, 9); }
            let previous: Vec<_> = app.towers.iter().map(|t| t.next_fire_ms).collect();
            app.before_step(shard.runtime_mut(), &[]).unwrap();
            let fired = app.towers.iter().enumerate().any(|(i,t)| t.next_fire_ms > *previous.get(i).unwrap_or(&0));
            assert_eq!(!app.spatial_grid.is_empty(), fired, "frame {tick}");
            builds += usize::from(fired);
            // Observe fresh construction on the next frame independently of the retained buffer.
            app.spatial_grid.clear_tick();
            shard.runtime_mut().step().unwrap();
        }
        assert_eq!(builds, 5);
        assert_eq!(app.towers.len(), 2);
    }
}
