//! Zero-dependency, `#![forbid(unsafe_code)]`, WASM-compatible Declarative `.toml` Game/RPG Map Pack
//! parser, geometric preflight validator, and automatic 2D `(CPU, Bandwidth)` `WorkloadDemand` profiler.
//!
//! Enables external server owners and War3 RPG map authors to define new modes (*Defense of Athena*,
//! *Gem TD / Element TD*, *5v5 DotA*, *20p Party Brawl*, or *Shabak Siege / Split Cave* open-world maps)
//! purely via `.toml` manifests without recompiling engine code.

use std::num::NonZeroU32;

use infinite_core::{
    ChainBounceSpec, CollisionMap, GridPosition, SHARED_GOAL_CAPACITY, TargetPriority, WaveSpec,
};
use infinite_protocol::federation::CrossRealmMode;

use crate::{
    GameArchetype, MapControlPolicy, MapScalingMode, WorkloadDemand,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PackManifestError {
    Syntax { line: usize, detail: String },
    Validation { field: &'static str, detail: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockedCellRect {
    pub x0: u32,
    pub y0: u32,
    pub x1: u32,
    pub y1: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackLaneSpec {
    pub name: String,
    pub spawn_cell: (u32, u32),
    pub waypoints: Vec<(u32, u32)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackWaveSpec {
    pub wave: u16,
    pub count: u16,
    pub spawn_interval_ticks: u16,
    pub prep_ticks: u16,
    pub hp: u32,
    pub speed: u16,
    pub attack: u32,
    pub bounty_gold: u32,
}

impl PackWaveSpec {
    pub fn to_core_wave(self) -> WaveSpec {
        WaveSpec {
            wave_number: self.wave,
            prep_duration_ms: u32::from(self.prep_ticks) * 50,
            total_spawns: self.count,
            spawn_interval_ms: u32::from(self.spawn_interval_ticks.max(1)) * 50,
            clear_timeout_ms: 45_000,
            is_boss_wave: self.count <= 2 && self.hp >= 2_000,
            max_early_bonus: self.bounty_gold.saturating_mul(2),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackTowerSpec {
    pub id: u16,
    pub name: String,
    pub cost_gold: u32,
    pub range_units: u32,
    pub cooldown_ms: u32,
    pub damage: u32,
    pub priority: TargetPriority,
    pub chain_bounces: u8,
    pub chain_retention_bps: u16,
}

impl PackTowerSpec {
    pub fn chain_spec(&self) -> ChainBounceSpec {
        ChainBounceSpec {
            initial_damage: self.damage,
            max_bounces: self.chain_bounces,
            bounce_radius_units: (self.range_units * 3 / 4).max(256),
            damage_retention_bps: self.chain_retention_bps,
            allow_repeat_targets: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackRulesSpec {
    pub vip_core_hp: Option<u32>,
    pub vip_core_regen_per_sec: u32,
    pub vip_core_cell: Option<(u32, u32)>,
    pub starting_gold: u32,
    pub allow_dynamic_maze_towers: bool,
    pub tower_footprint_cells: u8,
    pub scaling_mode: MapScalingMode,
    pub control_policy: MapControlPolicy,
    pub persistent_map_id: Option<u32>,
    pub fair_player_hp: u32,
    pub fair_player_attack: u32,
    pub fair_player_defense: u32,
    pub fair_player_speed: u16,
    pub bracket_max_hp: u32,
    pub bracket_max_attack: u32,
    pub bracket_max_defense: u32,
}

impl Default for PackRulesSpec {
    fn default() -> Self {
        Self {
            vip_core_hp: None,
            vip_core_regen_per_sec: 0,
            vip_core_cell: None,
            starting_gold: 300,
            allow_dynamic_maze_towers: false,
            tower_footprint_cells: 2,
            scaling_mode: MapScalingMode::default_dynamic_channels(),
            control_policy: MapControlPolicy::Auto,
            persistent_map_id: None,
            fair_player_hp: 1_200,
            fair_player_attack: 40,
            fair_player_defense: 8,
            fair_player_speed: 3_200,
            bracket_max_hp: 6_000,
            bracket_max_attack: 220,
            bracket_max_defense: 80,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackMapSpec {
    pub width: u32,
    pub height: u32,
    pub cell_size: u32,
    pub rpg_swarm_nav: bool,
    pub static_blocked_rects: Vec<BlockedCellRect>,
    pub player_spawns: Vec<(u32, u32)>,
    pub shared_goals: Vec<(u32, u32)>,
}

impl Default for PackMapSpec {
    fn default() -> Self {
        Self {
            width: 32,
            height: 32,
            cell_size: 128,
            rpg_swarm_nav: true,
            static_blocked_rects: Vec::new(),
            player_spawns: vec![(4, 4)],
            shared_goals: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GamePackManifest {
    pub pack_id: String,
    pub title: String,
    pub version: String,
    pub archetype: GameArchetype,
    pub cross_realm_mode: CrossRealmMode,
    pub min_players: u16,
    pub max_players: u16,
    pub map: PackMapSpec,
    pub rules: PackRulesSpec,
    pub lanes: Vec<PackLaneSpec>,
    pub waves: Vec<PackWaveSpec>,
    pub towers: Vec<PackTowerSpec>,
}

fn check_unique_ids(kind: &str, entries: impl Iterator<Item = (u16, usize)>) -> Result<(), PackManifestError> {
    let mut seen = std::collections::HashSet::new();
    for (id, line) in entries {
        if !seen.insert(id) {
            return Err(PackManifestError::Syntax { line, detail: format!("duplicate {kind} id {id}") });
        }
    }
    Ok(())
}

impl GamePackManifest {
    /// Parse and geometrically preflight-validate a `.toml` manifest string.
    pub fn parse_toml(source: &str) -> Result<Self, PackManifestError> {
        let statements = lex_toml_statements(source)?;
        let mut manifest = Self {
            pack_id: String::new(),
            title: String::new(),
            version: "1.0.0".into(),
            archetype: GameArchetype::HeroDefense,
            cross_realm_mode: CrossRealmMode::FairTemplate,
            min_players: 1,
            max_players: 4,
            map: PackMapSpec::default(),
            rules: PackRulesSpec::default(),
            lanes: Vec::new(),
            waves: Vec::new(),
            towers: Vec::new(),
        };

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Section {
            Root,
            Pack,
            Map,
            Rules,
            Lane(usize),
            Wave(usize),
            Tower(usize),
        }

        let mut wave_lines = Vec::new();
        let mut tower_lines = Vec::new();
        let mut sec = Section::Root;
        for (line_no, raw) in statements {
            if raw.starts_with("[[") && raw.ends_with("]]") {
                let name = raw[2..raw.len() - 2].trim();
                sec = match name {
                    "lanes" => {
                        manifest.lanes.push(PackLaneSpec {
                            name: format!("lane_{}", manifest.lanes.len() + 1),
                            spawn_cell: (1, 1),
                            waypoints: Vec::new(),
                        });
                        Section::Lane(manifest.lanes.len() - 1)
                    }
                    "waves" => {
                        let next_w = u16::try_from(manifest.waves.len() + 1).map_err(|_| PackManifestError::Syntax {
                            line: line_no, detail: "too many [[waves]] entries".into(),
                        })?;
                        wave_lines.push(line_no);
                        manifest.waves.push(PackWaveSpec {
                            wave: next_w,
                            count: 20,
                            spawn_interval_ticks: 8,
                            prep_ticks: 60,
                            hp: 150,
                            speed: 1_600,
                            attack: 10,
                            bounty_gold: 10,
                        });
                        Section::Wave(manifest.waves.len() - 1)
                    }
                    "towers" => {
                        let next_id = u16::try_from(manifest.towers.len() + 1).map_err(|_| PackManifestError::Syntax {
                            line: line_no, detail: "too many [[towers]] entries".into(),
                        })?;
                        tower_lines.push(line_no);
                        manifest.towers.push(PackTowerSpec {
                            id: next_id,
                            name: format!("Tower {next_id}"),
                            cost_gold: 100,
                            range_units: 768,
                            cooldown_ms: 900,
                            damage: 35,
                            priority: TargetPriority::MostProgressToGoal,
                            chain_bounces: 0,
                            chain_retention_bps: 8_500,
                        });
                        Section::Tower(manifest.towers.len() - 1)
                    }
                    _ => {
                        return Err(PackManifestError::Syntax {
                            line: line_no,
                            detail: format!("unknown table array [[{name}]]"),
                        });
                    }
                };
                continue;
            }
            if raw.starts_with('[') && raw.ends_with(']') {
                let name = raw[1..raw.len() - 1].trim();
                sec = match name {
                    "pack" => Section::Pack,
                    "map" => Section::Map,
                    "rules" => Section::Rules,
                    _ => {
                        return Err(PackManifestError::Syntax {
                            line: line_no,
                            detail: format!("unknown section [{name}]"),
                        });
                    }
                };
                continue;
            }

            let Some((k_raw, v_raw)) = raw.split_once('=') else {
                return Err(PackManifestError::Syntax {
                    line: line_no,
                    detail: "expected key = value".into(),
                });
            };
            let key = k_raw.trim();
            let val = v_raw.trim();

            match sec {
                Section::Root | Section::Pack => match key {
                    "id" => manifest.pack_id = parse_str(val, line_no)?,
                    "title" => manifest.title = parse_str(val, line_no)?,
                    "version" => manifest.version = parse_str(val, line_no)?,
                    "archetype" => manifest.archetype = parse_archetype(&parse_str(val, line_no)?, line_no)?,
                    "cross_realm_mode" => {
                        manifest.cross_realm_mode =
                            parse_cross_realm_mode(&parse_str(val, line_no)?, line_no)?
                    }
                    "min_players" => manifest.min_players = parse_unsigned(val, key, line_no)?,
                    "max_players" => manifest.max_players = parse_unsigned(val, key, line_no)?,
                    _ => {
                        return Err(PackManifestError::Syntax {
                            line: line_no,
                            detail: format!("unknown [pack] key '{key}'"),
                        });
                    }
                },
                Section::Map => match key {
                    "width" => manifest.map.width = parse_unsigned(val, key, line_no)?,
                    "height" => manifest.map.height = parse_unsigned(val, key, line_no)?,
                    "cell_size" => manifest.map.cell_size = parse_unsigned(val, key, line_no)?,
                    "rpg_swarm_nav" => manifest.map.rpg_swarm_nav = parse_bool(val, line_no)?,
                    "static_blocked_rects" => {
                        manifest.map.static_blocked_rects = parse_rect_list(val, key, line_no)?
                    }
                    "player_spawns" => manifest.map.player_spawns = parse_pair_list(val, key, line_no)?,
                    "shared_goals" => manifest.map.shared_goals = parse_pair_list(val, key, line_no)?,
                    _ => {
                        return Err(PackManifestError::Syntax {
                            line: line_no,
                            detail: format!("unknown [map] key '{key}'"),
                        });
                    }
                },
                Section::Rules => match key {
                    "vip_core_hp" => manifest.rules.vip_core_hp = Some(parse_unsigned(val, key, line_no)?),
                    "vip_core_regen_per_sec" => {
                        manifest.rules.vip_core_regen_per_sec = parse_unsigned(val, key, line_no)?
                    }
                    "vip_core_cell" => manifest.rules.vip_core_cell = Some(parse_pair(val, key, line_no)?),
                    "starting_gold" => manifest.rules.starting_gold = parse_unsigned(val, key, line_no)?,
                    "allow_dynamic_maze_towers" => {
                        manifest.rules.allow_dynamic_maze_towers = parse_bool(val, line_no)?
                    }
                    "tower_footprint" => {
                        manifest.rules.tower_footprint_cells = parse_unsigned(val, key, line_no)?
                    }
                    "scaling_mode" => {
                        manifest.rules.scaling_mode = match parse_str(val, line_no)?.as_str() {
                            "single_world_fanout" => MapScalingMode::default_single_world_siege(),
                            "dynamic_channel_split" => MapScalingMode::default_dynamic_channels(),
                            other => {
                                return Err(PackManifestError::Syntax {
                                    line: line_no,
                                    detail: format!("unknown scaling_mode '{other}'"),
                                });
                            }
                        }
                    }
                    "control_policy" => {
                        manifest.rules.control_policy = match parse_str(val, line_no)?.as_str() {
                            "auto" => MapControlPolicy::Auto,
                            "manual" | "manual_dedicated" => {
                                MapControlPolicy::ManualPinnedDedicated { preferred_node: None }
                            }
                            "manual_colocated" => MapControlPolicy::ManualPinnedColocated,
                            other => {
                                return Err(PackManifestError::Syntax {
                                    line: line_no,
                                    detail: format!("unknown control_policy '{other}'"),
                                });
                            }
                        }
                    }
                    "persistent_map_id" => {
                        manifest.rules.persistent_map_id = Some(parse_unsigned(val, key, line_no)?)
                    }
                    "fair_player_hp" => manifest.rules.fair_player_hp = parse_unsigned(val, key, line_no)?,
                    "fair_player_attack" => {
                        manifest.rules.fair_player_attack = parse_unsigned(val, key, line_no)?
                    }
                    "fair_player_defense" => {
                        manifest.rules.fair_player_defense = parse_unsigned(val, key, line_no)?
                    }
                    "fair_player_speed" => {
                        manifest.rules.fair_player_speed = parse_unsigned(val, key, line_no)?
                    }
                    "bracket_max_hp" => manifest.rules.bracket_max_hp = parse_unsigned(val, key, line_no)?,
                    "bracket_max_attack" => {
                        manifest.rules.bracket_max_attack = parse_unsigned(val, key, line_no)?
                    }
                    "bracket_max_defense" => {
                        manifest.rules.bracket_max_defense = parse_unsigned(val, key, line_no)?
                    }
                    _ => {
                        return Err(PackManifestError::Syntax {
                            line: line_no,
                            detail: format!("unknown [rules] key '{key}'"),
                        });
                    }
                },
                Section::Lane(idx) => {
                    let lane = &mut manifest.lanes[idx];
                    match key {
                        "name" => lane.name = parse_str(val, line_no)?,
                        "spawn_cell" => lane.spawn_cell = parse_pair(val, key, line_no)?,
                        "waypoints" => lane.waypoints = parse_pair_list(val, key, line_no)?,
                        _ => {
                            return Err(PackManifestError::Syntax {
                                line: line_no,
                                detail: format!("unknown [[lanes]] key '{key}'"),
                            });
                        }
                    }
                }
                Section::Wave(idx) => {
                    let wave = &mut manifest.waves[idx];
                    match key {
                        "wave" => wave.wave = parse_unsigned(val, key, line_no)?,
                        "count" => wave.count = parse_unsigned(val, key, line_no)?,
                        "spawn_interval_ticks" => {
                            wave.spawn_interval_ticks = parse_unsigned(val, key, line_no)?
                        }
                        "prep_ticks" => wave.prep_ticks = parse_unsigned(val, key, line_no)?,
                        "hp" => wave.hp = parse_unsigned(val, key, line_no)?,
                        "speed" => wave.speed = parse_unsigned(val, key, line_no)?,
                        "attack" => wave.attack = parse_unsigned(val, key, line_no)?,
                        "bounty_gold" => wave.bounty_gold = parse_unsigned(val, key, line_no)?,
                        _ => {
                            return Err(PackManifestError::Syntax {
                                line: line_no,
                                detail: format!("unknown [[waves]] key '{key}'"),
                            });
                        }
                    }
                }
                Section::Tower(idx) => {
                    let t = &mut manifest.towers[idx];
                    match key {
                        "id" => t.id = parse_unsigned(val, key, line_no)?,
                        "name" => t.name = parse_str(val, line_no)?,
                        "cost_gold" => t.cost_gold = parse_unsigned(val, key, line_no)?,
                        "range_units" => t.range_units = parse_unsigned(val, key, line_no)?,
                        "cooldown_ms" => t.cooldown_ms = parse_unsigned(val, key, line_no)?,
                        "damage" => t.damage = parse_unsigned(val, key, line_no)?,
                        "priority" => t.priority = parse_priority(&parse_str(val, line_no)?, line_no)?,
                        "chain_bounces" => t.chain_bounces = parse_unsigned(val, key, line_no)?,
                        "chain_retention_bps" => {
                            t.chain_retention_bps = parse_unsigned(val, key, line_no)?
                        }
                        _ => {
                            return Err(PackManifestError::Syntax {
                                line: line_no,
                                detail: format!("unknown [[towers]] key '{key}'"),
                            });
                        }
                    }
                }
            }
        }

        check_unique_ids("wave", manifest.waves.iter().map(|w| w.wave).zip(wave_lines))?;
        check_unique_ids("tower", manifest.towers.iter().map(|t| t.id).zip(tower_lines))?;
        manifest.validate_and_preflight_map()?;
        Ok(manifest)
    }

    pub fn cell_center(&self, cx: u32, cy: u32) -> GridPosition {
        let cs = self.map.cell_size as i32;
        GridPosition {
            x: (cx as i32) * cs + cs / 2,
            y: (cy as i32) * cs + cs / 2,
        }
    }

    /// Construct and prepare the authoritative `CollisionMap` defined by this manifest, verifying
    /// walkability of all spawns/waypoints/VIP cores and connectivity of every lane!
    pub fn build_collision_map(&self) -> Result<CollisionMap, PackManifestError> {
        let w = NonZeroU32::new(self.map.width).ok_or_else(|| PackManifestError::Validation {
            field: "map.width",
            detail: "width must be > 0".into(),
        })?;
        let h = NonZeroU32::new(self.map.height).ok_or_else(|| PackManifestError::Validation {
            field: "map.height",
            detail: "height must be > 0".into(),
        })?;
        let cs = NonZeroU32::new(self.map.cell_size).ok_or_else(|| PackManifestError::Validation {
            field: "map.cell_size",
            detail: "cell_size must be > 0".into(),
        })?;
        let mut cmap =
            CollisionMap::new(GridPosition::default(), w, h, cs).map_err(|e| PackManifestError::Validation {
                field: "map",
                detail: format!("invalid map geometry: {e:?}"),
            })?;

        for rect in &self.map.static_blocked_rects {
            if rect.x0 > rect.x1
                || rect.y0 > rect.y1
                || rect.x1 >= self.map.width
                || rect.y1 >= self.map.height
            {
                return Err(PackManifestError::Validation {
                    field: "map.static_blocked_rects",
                    detail: format!("rect {:?} out of map bounds {}x{}", rect, self.map.width, self.map.height),
                });
            }
            for cy in rect.y0..=rect.y1 {
                for cx in rect.x0..=rect.x1 {
                    cmap.set_blocked(cx, cy, true).unwrap();
                }
            }
        }
        cmap.prepare_navigation();
        Ok(cmap)
    }

    /// Deterministic 32-byte SHA-256 fingerprint of this `.toml` pack's static collision layout
    /// so server `NB01::Welcome` and client `MapAsset` agree without shipping custom binary blobs.
    pub fn map_hash(&self) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        Sha256::digest(self.browser_map_bytes()).into()
    }

    /// Static square-grid geometry for the browser MapAsset decoder.
    pub fn browser_map_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"IPACKMAP-V1:");
        out.extend_from_slice(self.pack_id.as_bytes());
        out.push(0);
        for word in [self.map.width, self.map.height, self.map.cell_size, self.map.static_blocked_rects.len() as u32] {
            out.extend_from_slice(&word.to_le_bytes());
        }
        for rect in &self.map.static_blocked_rects {
            for word in [rect.x0, rect.y0, rect.x1, rect.y1] {
                out.extend_from_slice(&word.to_le_bytes());
            }
        }
        out
    }

    pub fn build_map_asset(&self) -> Result<infinite_protocol::asset::MapAsset, PackManifestError> {
        Ok(infinite_protocol::asset::MapAsset {
            map: self.build_collision_map()?,
            hash: self.map_hash(),
        })
    }

    fn validate_and_preflight_map(&self) -> Result<(), PackManifestError> {
        if self.pack_id.is_empty() {
            return Err(PackManifestError::Validation {
                field: "pack.id",
                detail: "pack id must not be empty".into(),
            });
        }
        if self.min_players == 0 || self.min_players > self.max_players || self.max_players > 1000 {
            return Err(PackManifestError::Validation {
                field: "pack.max_players",
                detail: "invalid player bounds".into(),
            });
        }
        if self.lanes.is_empty() && self.waves.iter().any(|wave| wave.count > 0) {
            return Err(PackManifestError::Validation {
                field: "lanes",
                detail: "waves with creeps require a spawn lane".into(),
            });
        }
        if self.map.player_spawns.is_empty() {
            return Err(PackManifestError::Validation {
                field: "map.player_spawns",
                detail: "at least one player spawn cell is required".into(),
            });
        }
        if self.map.shared_goals.len() > SHARED_GOAL_CAPACITY {
            return Err(PackManifestError::Validation {
                field: "map.shared_goals",
                detail: format!("shared_goals exceeds SHARED_GOAL_CAPACITY ({SHARED_GOAL_CAPACITY})"),
            });
        }
        if !(1..=2).contains(&self.rules.tower_footprint_cells) {
            return Err(PackManifestError::Validation {
                field: "rules.tower_footprint",
                detail: "tower_footprint must be 1 (1x1) or 2 (War3 2x2)".into(),
            });
        }

        let cmap = self.build_collision_map()?;
        for &(sx, sy) in &self.map.player_spawns {
            if sx >= self.map.width
                || sy >= self.map.height
                || !cmap.is_walkable(self.cell_center(sx, sy))
            {
                return Err(PackManifestError::Validation {
                    field: "map.player_spawns",
                    detail: format!("player spawn ({sx}, {sy}) is out of bounds or blocked"),
                });
            }
        }
        for &(gx, gy) in &self.map.shared_goals {
            if gx >= self.map.width
                || gy >= self.map.height
                || !cmap.is_walkable(self.cell_center(gx, gy))
            {
                return Err(PackManifestError::Validation {
                    field: "map.shared_goals",
                    detail: format!("shared goal ({gx}, {gy}) is out of bounds or blocked"),
                });
            }
        }
        if let Some((vx, vy)) = self.rules.vip_core_cell {
            if vx >= self.map.width
                || vy >= self.map.height
                || !cmap.is_walkable(self.cell_center(vx, vy))
            {
                return Err(PackManifestError::Validation {
                    field: "rules.vip_core_cell",
                    detail: format!("vip_core_cell ({vx}, {vy}) is out of bounds or blocked"),
                });
            }
        }

        let max_cells = (self.map.width as usize)
            .saturating_mul(self.map.height as usize)
            .max(1);
        for lane in &self.lanes {
            if lane.waypoints.is_empty() {
                return Err(PackManifestError::Validation {
                    field: "lanes.waypoints",
                    detail: format!("lane '{}' must have at least one waypoint", lane.name),
                });
            }
            let mut prev = lane.spawn_cell;
            for &wp in &lane.waypoints {
                let reachable = cmap
                    .can_reach_all_origins(&[prev], &[wp], max_cells)
                    .map_err(|e| PackManifestError::Validation {
                        field: "lanes",
                        detail: format!("lane '{}' invalid anchor {:?} -> {:?}: {e:?}", lane.name, prev, wp),
                    })?;
                if !reachable {
                    return Err(PackManifestError::Validation {
                        field: "lanes",
                        detail: format!(
                            "lane '{}' path from {:?} to {:?} is sealed by static obstacles",
                            lane.name, prev, wp
                        ),
                    });
                }
                prev = wp;
            }
        }
        Ok(())
    }

    /// Collect `(origins, goals)` anchor pairs across all declared lanes for dynamic tower anti-seal checks.
    pub fn lane_anchor_pairs(&self) -> (Vec<(u32, u32)>, Vec<(u32, u32)>) {
        let mut origins = Vec::new();
        let mut goals = Vec::new();
        for lane in &self.lanes {
            if !origins.contains(&lane.spawn_cell) {
                origins.push(lane.spawn_cell);
            }
            for &wp in &lane.waypoints {
                if !goals.contains(&wp) {
                    goals.push(wp);
                }
            }
        }
        (origins, goals)
    }

    /// Zero-tuning automatic 2D `(CPU, 5M Bandwidth)` `WorkloadDemand` derivation for `ClusterDirector`
    /// and `FederationHub`. Server owners write gameplay parameters; the engine computes cluster placement!
    pub fn derive_workload_demand(&self, bandwidth_v2: bool) -> WorkloadDemand {
        let peak_wave_per_lane = self
            .waves
            .iter()
            .map(|w| u32::from(w.count))
            .max()
            .unwrap_or(0);
        let lane_count = (self.lanes.len() as u32).max(1);
        let concurrent_creeps = peak_wave_per_lane.saturating_mul(lane_count).min(1_200);
        let tower_complexity_bonus = if self.towers.iter().any(|t| t.chain_bounces > 0) {
            80u32
        } else {
            0
        };

        let mut demand = match self.archetype {
            GameArchetype::HeroDefense => {
                WorkloadDemand::hero_defense_athena(self.max_players, concurrent_creeps.max(80) as u16)
            }
            GameArchetype::MazeTowerDefense => {
                let est_towers = u32::from(self.max_players) * 28;
                let mut d = WorkloadDemand::maze_tower_defense(self.max_players, est_towers as u16);
                d.cpu_millicores = d
                    .cpu_millicores
                    .saturating_add(tower_complexity_bonus)
                    .saturating_add(concurrent_creeps / 3);
                d
            }
            GameArchetype::MobaArena => WorkloadDemand::moba_arena(self.max_players),
            GameArchetype::CoopRaidRpg => WorkloadDemand::coop_raid_rpg(self.max_players),
            GameArchetype::PartyBrawlSurvival => {
                WorkloadDemand::party_brawl_survival(self.max_players)
            }
            GameArchetype::OpenWorldDedicatedMap | GameArchetype::OpenWorldColocatedBundle => {
                let direct = self.max_players.min(if bandwidth_v2 { 300 } else { 150 });
                WorkloadDemand::dedicated_open_world_map(
                    self.max_players,
                    concurrent_creeps as u16,
                    direct,
                )
            }
            GameArchetype::OpenWorldGatewayShard => {
                if bandwidth_v2 {
                    WorkloadDemand::open_world_gateway_slice_v2(self.max_players)
                } else {
                    WorkloadDemand::open_world_gateway_slice(self.max_players)
                }
            }
            GameArchetype::Custom(_) => WorkloadDemand {
                archetype: self.archetype,
                expected_players: self.max_players,
                cpu_millicores: 120 + u32::from(self.max_players) * 8 + concurrent_creeps,
                egress_kbps: u32::from(self.max_players) * 28,
                ingress_kbps: u32::from(self.max_players) * 10,
                memory_mib: 48,
                migratable: false,
            },
        };

        // Apply G9 Bandwidth 2.0 (~59% wire egress & ~50% wire ingress reduction) to network-bound modes!
        if bandwidth_v2 && !matches!(self.archetype, GameArchetype::OpenWorldGatewayShard) {
            demand.egress_kbps = ((demand.egress_kbps * 45) / 100).max(24);
            demand.ingress_kbps = ((demand.ingress_kbps * 52) / 100).max(12);
        }
        demand
    }
}

// ============================================================================
// Minimal Strict Zero-Dependency TOML Lexer & Value Parsers
// ============================================================================

fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut prev_escape = false;
    for (idx, ch) in line.char_indices() {
        if ch == '"' && !prev_escape {
            in_quotes = !in_quotes;
        }
        if ch == '#' && !in_quotes {
            return &line[..idx];
        }
        prev_escape = ch == '\\' && !prev_escape;
    }
    line
}

fn bracket_balance(s: &str) -> i32 {
    let mut depth = 0i32;
    let mut in_quotes = false;
    let mut prev_escape = false;
    for ch in s.chars() {
        if ch == '"' && !prev_escape {
            in_quotes = !in_quotes;
        } else if !in_quotes {
            if ch == '[' {
                depth += 1;
            } else if ch == ']' {
                depth -= 1;
            }
        }
        prev_escape = ch == '\\' && !prev_escape;
    }
    depth
}

fn lex_toml_statements(source: &str) -> Result<Vec<(usize, String)>, PackManifestError> {
    let mut out = Vec::new();
    let mut acc = String::new();
    let mut start_line = 1usize;
    let mut depth = 0i32;

    for (idx, raw_line) in source.lines().enumerate() {
        let line_no = idx + 1;
        let cleaned = strip_comment(raw_line).trim();
        if cleaned.is_empty() {
            continue;
        }
        if acc.is_empty() {
            start_line = line_no;
            acc.push_str(cleaned);
            depth = bracket_balance(cleaned);
        } else {
            acc.push(' ');
            acc.push_str(cleaned);
            depth += bracket_balance(cleaned);
        }
        if depth < 0 {
            return Err(PackManifestError::Syntax {
                line: line_no,
                detail: "unmatched closing ']'".into(),
            });
        }
        if depth == 0 {
            out.push((start_line, std::mem::take(&mut acc)));
        }
    }
    if !acc.is_empty() {
        return Err(PackManifestError::Syntax {
            line: start_line,
            detail: "unclosed '[' array literal".into(),
        });
    }
    Ok(out)
}

fn parse_str(v: &str, line: usize) -> Result<String, PackManifestError> {
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        Ok(v[1..v.len() - 1].to_string())
    } else {
        Err(PackManifestError::Syntax {
            line,
            detail: format!("expected quoted string, got '{v}'"),
        })
    }
}

fn parse_unsigned<T: std::str::FromStr>(v: &str, key: &str, line: usize) -> Result<T, PackManifestError> {
    let cleaned: String = v.chars().filter(|&c| c != '_').collect();
    cleaned.parse::<T>().map_err(|_| PackManifestError::Syntax {
        line,
        detail: format!("{key}: '{v}' is not a valid {}", std::any::type_name::<T>()),
    })
}

fn parse_bool(v: &str, line: usize) -> Result<bool, PackManifestError> {
    match v {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(PackManifestError::Syntax {
            line,
            detail: format!("expected true/false, got '{v}'"),
        }),
    }
}

fn split_top_level_array(v: &str, line: usize) -> Result<Vec<&str>, PackManifestError> {
    let t = v.trim();
    if !t.starts_with('[') || !t.ends_with(']') {
        return Err(PackManifestError::Syntax {
            line,
            detail: format!("expected '[...]' array, got '{v}'"),
        });
    }
    let inner = t[1..t.len() - 1].trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (idx, ch) in inner.char_indices() {
        match ch {
            '[' => depth += 1,
            ']' => depth -= 1,
            ',' if depth == 0 => {
                let piece = inner[start..idx].trim();
                if !piece.is_empty() {
                    items.push(piece);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() {
        items.push(tail);
    }
    Ok(items)
}

fn parse_pair(v: &str, key: &str, line: usize) -> Result<(u32, u32), PackManifestError> {
    let elems = split_top_level_array(v, line)?;
    if elems.len() != 2 {
        return Err(PackManifestError::Syntax {
            line,
            detail: format!("expected [x, y] pair, got '{v}'"),
        });
    }
    Ok((
        parse_unsigned(elems[0], key, line)?,
        parse_unsigned(elems[1], key, line)?,
    ))
}

fn parse_pair_list(v: &str, key: &str, line: usize) -> Result<Vec<(u32, u32)>, PackManifestError> {
    let elems = split_top_level_array(v, line)?;
    let mut out = Vec::with_capacity(elems.len());
    for item in elems {
        out.push(parse_pair(item, key, line)?);
    }
    Ok(out)
}

fn parse_rect_list(v: &str, key: &str, line: usize) -> Result<Vec<BlockedCellRect>, PackManifestError> {
    let elems = split_top_level_array(v, line)?;
    let mut out = Vec::with_capacity(elems.len());
    for item in elems {
        let nums = split_top_level_array(item, line)?;
        if nums.len() != 4 {
            return Err(PackManifestError::Syntax {
                line,
                detail: format!("expected [x0, y0, x1, y1] rect, got '{item}'"),
            });
        }
        out.push(BlockedCellRect {
            x0: parse_unsigned(nums[0], key, line)?,
            y0: parse_unsigned(nums[1], key, line)?,
            x1: parse_unsigned(nums[2], key, line)?,
            y1: parse_unsigned(nums[3], key, line)?,
        });
    }
    Ok(out)
}

fn parse_archetype(s: &str, line: usize) -> Result<GameArchetype, PackManifestError> {
    match s {
        "hero_defense" => Ok(GameArchetype::HeroDefense),
        "maze_td" => Ok(GameArchetype::MazeTowerDefense),
        "moba_arena" => Ok(GameArchetype::MobaArena),
        "coop_raid" => Ok(GameArchetype::CoopRaidRpg),
        "party_brawl" => Ok(GameArchetype::PartyBrawlSurvival),
        "open_world_map" => Ok(GameArchetype::OpenWorldDedicatedMap),
        other => Err(PackManifestError::Syntax {
            line,
            detail: format!("unknown archetype '{other}'"),
        }),
    }
}

fn parse_cross_realm_mode(s: &str, line: usize) -> Result<CrossRealmMode, PackManifestError> {
    match s {
        "fair_template" => Ok(CrossRealmMode::FairTemplate),
        "normalized_bracket" => Ok(CrossRealmMode::NormalizedBracket),
        "trusted_alliance_raw" => Ok(CrossRealmMode::TrustedAllianceRaw),
        other => Err(PackManifestError::Syntax {
            line,
            detail: format!("unknown cross_realm_mode '{other}'"),
        }),
    }
}

fn parse_priority(s: &str, line: usize) -> Result<TargetPriority, PackManifestError> {
    match s {
        "closest" => Ok(TargetPriority::Closest),
        "most_progress" => Ok(TargetPriority::MostProgressToGoal),
        "lowest_hp" => Ok(TargetPriority::LowestHealth),
        "highest_hp" => Ok(TargetPriority::HighestHealth),
        "moba_protect" => Ok(TargetPriority::MobaTowerProtectAllies),
        other => Err(PackManifestError::Syntax {
            line,
            detail: format!("unknown tower priority '{other}'"),
        }),
    }
}

#[cfg(test)]
mod numeric_bounds {
    use super::*;
    #[test]
    fn reports_original_field_value_and_line_for_out_of_range_numbers() {
        for (section, field, value) in [
            ("[pack]", "max_players", "65_537"), ("[map]", "width", "4294967296"),
            ("[rules]", "tower_footprint", "256"), ("[[waves]]", "count", "65536"),
            ("[[towers]]", "id", "65536"), ("[map]", "static_blocked_rects", "[[0,0,4294967296,2]]"),
            ("[[lanes]]", "waypoints", "[[0,4294967296]]"),
        ] {
            let error = GamePackManifest::parse_toml(&format!("{section}\n{field} = {value}")).unwrap_err();
            let PackManifestError::Syntax { line, detail } = error else { panic!("{error:?}") };
            assert_eq!(line, 2);
            assert!(detail.contains(field) && detail.contains(if value.starts_with('[') {"4294967296"} else {value}), "{detail}");
        }
        assert_eq!(parse_unsigned::<u16>("65_535", "id", 1).unwrap(), u16::MAX);
    }
}
