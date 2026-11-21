//! Classic Warcraft III RPG & Open-World MMORPG workload profiles and 2D `(CPU, Bandwidth)` taxonomy.

use crate::telemetry::NodeCapacity;

/// Canonical multiplayer game workload archetypes supported by a hybrid Infinite Engine cluster.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GameArchetype {
    /// Stateless/migratable Open-World MMORPG edge gateway slice (`ISG1` crypto + VPC relay).
    /// Ultra-low CPU, high egress bandwidth; acts as "liquid bandwidth ballast".
    OpenWorldGatewayShard,
    /// Hero Defense / Base Survival (e.g. *Defense of Athena*, *Guard JianGe*, *TianDiJie*).
    /// 1-8 players vs hundreds of pathing wave creeps & bosses -> **Extreme CPU, Very Low BW**.
    HeroDefense,
    /// Maze / Line Tower Defense (e.g. *Element TD*, *Gem TD*, *Legion TD*, *Green Circle TD*).
    /// 1-8 players, dense tower auto-targeting, chain/pierce projectiles, anti-block maze checks -> **High CPU, Low BW**.
    MazeTowerDefense,
    /// Competitive Lane MOBA / Hero Arena (e.g. *DotA*, *ChengHai 3C*, *ZhenSan*, *Footmen Frenzy*).
    /// 6-12 players, multi-lane creeps, server Fog-of-War & tower aggro -> **Med-High CPU, Med BW**.
    MobaArena,
    /// Co-op Campaign / Boss Raid ORPG (e.g. *XianZhiXiaDao*, *Twilight's Eve*).
    /// 2-6 players, scripted boss phases & dungeon triggers -> **Med CPU, Very Low BW**.
    CoopRaidRpg,
    /// Asymmetric Builder Survival & High-Player Party Brawl (e.g. *Troll & Elves*, *Vampirism*,
    /// *Pudge Wars*, *Warlock*, *Sheep Tag*).
    /// 12-24 real players in tight shared sight with minimal AI -> **Low CPU, High BW**.
    PartyBrawlSurvival,
    /// Shared persistent Open-World map bundle (10-30 low/medium-load maps co-located on one host).
    OpenWorldColocatedBundle,
    /// Isolated persistent Open-World hot map or dynamic channel (`单列地图 / 攻城图 / 高密练级谷 / 2线`).
    OpenWorldDedicatedMap,
    /// Application-defined custom mode identifier.
    Custom(u16),
}

impl GameArchetype {
    pub fn to_code(self) -> u16 {
        match self {
            Self::OpenWorldGatewayShard => 1,
            Self::HeroDefense => 2,
            Self::MazeTowerDefense => 3,
            Self::MobaArena => 4,
            Self::CoopRaidRpg => 5,
            Self::PartyBrawlSurvival => 6,
            Self::OpenWorldColocatedBundle => 7,
            Self::OpenWorldDedicatedMap => 8,
            Self::Custom(code) => 1000u16.saturating_add(code),
        }
    }

    pub fn from_code(code: u16) -> Self {
        match code {
            1 => Self::OpenWorldGatewayShard,
            2 => Self::HeroDefense,
            3 => Self::MazeTowerDefense,
            4 => Self::MobaArena,
            5 => Self::CoopRaidRpg,
            6 => Self::PartyBrawlSurvival,
            7 => Self::OpenWorldColocatedBundle,
            8 => Self::OpenWorldDedicatedMap,
            other => Self::Custom(other.saturating_sub(1000)),
        }
    }
}

/// Dominant resource posture relative to a reference sub-server (such as `2-Core + 5 Mbps`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceQuadrant {
    /// CPU share >= `1.6x` Bandwidth share (e.g. *Defense of Athena*, *Element TD*).
    CpuHeavyLowBw,
    /// Bandwidth share >= `1.6x` CPU share (e.g. *Open-World Gateway*, *20p Party Brawl*).
    BwHeavyLowCpu,
    /// Roughly balanced CPU and Bandwidth consumption (e.g. *5v5 MOBA*).
    Balanced,
}

/// Resource envelope of a schedulable game room or liquid gateway slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkloadDemand {
    pub archetype: GameArchetype,
    pub expected_players: u16,
    /// Reserved CPU budget in millicores (`1000` = 1 full logical core; `2000` = 2-Core CVM).
    pub cpu_millicores: u32,
    /// Expected peak sustained outbound public bandwidth in `kbps` (`5000` = 5 Mbps CVM).
    pub egress_kbps: u32,
    /// Expected inbound public bandwidth in `kbps`.
    pub ingress_kbps: u32,
    /// Working-set RAM reservation in `MiB`.
    pub memory_mib: u32,
    /// Whether live connections can be seamlessly redirected to another sub-server mid-flight.
    pub migratable: bool,
}

impl WorkloadDemand {
    /// Calibrated preset for *Defense of Athena* / *Guard JianGe* (e.g. 4 players, 600 wave monsters).
    /// High CPU (`~420-560 mCPU`), tiny egress (`~65-85 kbps` per player).
    pub fn hero_defense_athena(players: u16, max_wave_monsters: u16) -> Self {
        let p = u32::from(players.clamp(1, 12));
        let monsters = u32::from(max_wave_monsters.clamp(50, 2000));
        let cpu_millicores = 120 + monsters * 55 / 100 + p * 15;
        let egress_kbps = 40 + p * 70;
        Self {
            archetype: GameArchetype::HeroDefense,
            expected_players: p as u16,
            cpu_millicores,
            egress_kbps,
            ingress_kbps: 10 + p * 12,
            memory_mib: 48 + monsters / 25,
            migratable: false,
        }
    }

    /// Calibrated preset for *Element TD* / *Gem TD* / *Legion TD* (e.g. 4 players, 160 towers).
    /// High CPU (`~340-460 mCPU`), very low egress (`~200-320 kbps`).
    pub fn maze_tower_defense(players: u16, max_towers: u16) -> Self {
        let p = u32::from(players.clamp(1, 8));
        let towers = u32::from(max_towers.clamp(20, 800));
        let cpu_millicores = 110 + towers * 15 / 10 + p * 12;
        let egress_kbps = 32 + p * 52;
        Self {
            archetype: GameArchetype::MazeTowerDefense,
            expected_players: p as u16,
            cpu_millicores,
            egress_kbps,
            ingress_kbps: 8 + p * 10,
            memory_mib: 40 + towers / 16,
            migratable: false,
        }
    }

    /// Calibrated preset for *5v5 DotA* / *ChengHai 3C* (`6-12` players, 3 lanes + fog-of-war).
    pub fn moba_arena(players: u16) -> Self {
        let p = u32::from(players.clamp(2, 16));
        let cpu_millicores = 140 + p * 12;
        let egress_kbps = 80 + p * 50;
        Self {
            archetype: GameArchetype::MobaArena,
            expected_players: p as u16,
            cpu_millicores,
            egress_kbps,
            ingress_kbps: 20 + p * 16,
            memory_mib: 64,
            migratable: false,
        }
    }

    /// Calibrated preset for Co-op Campaign / Boss Raid ORPG (`2-6` players).
    pub fn coop_raid_rpg(players: u16) -> Self {
        let p = u32::from(players.clamp(1, 8));
        Self {
            archetype: GameArchetype::CoopRaidRpg,
            expected_players: p as u16,
            cpu_millicores: 150 + p * 18,
            egress_kbps: 45 + p * 42,
            ingress_kbps: 12 + p * 10,
            memory_mib: 52,
            migratable: false,
        }
    }

    /// Calibrated preset for *Troll & Elves* / *Pudge Wars* / *Warlock* (`12-24` players in dense sight,
    /// minimal AI monsters -> **Low CPU, High Bandwidth**).
    pub fn party_brawl_survival(players: u16) -> Self {
        let p = u32::from(players.clamp(6, 32));
        // Dense N-to-N visibility scales outbound bytes faster than CPU simulation.
        let cpu_millicores = 35 + p * 3;
        let egress_kbps = p * p * 3 + p * 18;
        Self {
            archetype: GameArchetype::PartyBrawlSurvival,
            expected_players: p as u16,
            cpu_millicores,
            egress_kbps,
            ingress_kbps: p * 15,
            memory_mib: 36 + p,
            migratable: false,
        }
    }

    /// Calibrated preset for a liquid Open-World MMORPG gateway slice (grounded in G7 empirical
    /// `3.2 GHz 2C + 5M` measurements: `175` `ISG1` encrypted connections consume `~4375 kbps` =
    /// `25 kbps/player` at `< 6-10%` dual-core CPU = `~1.1 mCPU/player`, `migratable = true`).
    pub fn open_world_gateway_slice(players: u16) -> Self {
        let p = u32::from(players.clamp(1, 200));
        Self {
            archetype: GameArchetype::OpenWorldGatewayShard,
            expected_players: p as u16,
            cpu_millicores: (p * 11 + 9) / 10,
            egress_kbps: p * 25,
            ingress_kbps: p * 4,
            memory_mib: 4 + (p + 7) / 8,
            migratable: true,
        }
    }

    /// Calibrated preset for a G9 (`Bandwidth 2.0`: `ITB2 + IS\x03 + MotionLodPolicy + NB01\x83 + IACK`)
    /// liquid Open-World gateway slice (`318` `ISG1` encrypted players on `5 Mbps` = `~15.7 kbps/player`
    /// BGP wire egress, `~0.16 mCPU/player` simulation+guard work, `migratable = true`).
    pub fn open_world_gateway_slice_v2(players: u16) -> Self {
        let p = u32::from(players.clamp(1, 350));
        Self {
            archetype: GameArchetype::OpenWorldGatewayShard,
            expected_players: p as u16,
            cpu_millicores: (p * 8 + 9) / 10,
            egress_kbps: p * 16,
            ingress_kbps: p * 12,
            memory_mib: 4 + (p + 7) / 8,
            migratable: true,
        }
    }

    /// Calibrated preset for an isolated persistent Open-World map (`单列热点地图` or `分线实例`):
    /// - `total_world_players` + `active_monsters` determine authoritative simulation CPU on the map host;
    /// - `direct_public_players` (`<= total_world_players`) determines public `5M` NIC bandwidth on the map host,
    ///   while any overflow players (`total_world_players - direct_public_players`) exit via sibling
    ///   `OpenWorldGatewayShard` VPC relays over free internal VPC!
    pub fn dedicated_open_world_map(
        total_world_players: u16,
        active_monsters: u16,
        direct_public_players: u16,
    ) -> Self {
        let total_p = u32::from(total_world_players.clamp(1, 2000));
        let direct_p = u32::from(direct_public_players.min(total_world_players));
        let relayed_p = total_p - direct_p;
        let monsters = u32::from(active_monsters);

        // Authoritative world tick + visibility + AI monsters + light VPC frame relay for overflow players.
        let cpu_millicores = 60 + (total_p * 12) / 10 + (monsters * 45) / 100 + (relayed_p * 4) / 10;
        let egress_kbps = 25 + direct_p * 25;
        Self {
            archetype: GameArchetype::OpenWorldDedicatedMap,
            expected_players: total_world_players,
            cpu_millicores,
            egress_kbps,
            ingress_kbps: 10 + direct_p * 4,
            memory_mib: 48 + monsters / 20 + total_p / 8,
            migratable: false,
        }
    }

    /// Classify this workload's 2D `(CPU, Bandwidth)` quadrant against `reference_capacity`.
    pub fn classify_quadrant(&self, reference_capacity: NodeCapacity) -> ResourceQuadrant {
        let cpu_ceil = reference_capacity.safe_cpu_ceiling_mcpu().max(1);
        let bw_ceil = reference_capacity.safe_egress_ceiling_kbps().max(1);
        let cpu_bps = (u64::from(self.cpu_millicores) * 10_000) / u64::from(cpu_ceil);
        let bw_bps = (u64::from(self.egress_kbps) * 10_000) / u64::from(bw_ceil);
        if cpu_bps * 10 >= bw_bps.max(1) * 16 {
            ResourceQuadrant::CpuHeavyLowBw
        } else if bw_bps * 10 >= cpu_bps.max(1) * 16 {
            ResourceQuadrant::BwHeavyLowCpu
        } else {
            ResourceQuadrant::Balanced
        }
    }
}
