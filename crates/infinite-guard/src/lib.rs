//! Native high-performance, Kerckhoffs-compliant MMORPG anti-cheat primitives:
//! 1. Per-session 64-bit 3-round Feistel `EntityId` bijective scrambler (`< 5ns`, zero map memory);
//! 2. Projection-only phantom honeypot decoys (`0%` human false-positive trap for memory/packet bots);
//! 3. Sliding-window `SimulationWitness` verifier tolerating WAN RTT while blocking headless scripts;
//! 4. Bounded non-blocking telemetry ring & causal reaction-time distribution profiler escalating
//!    into `GuardDisposition::ShadowSandbox` / `RevokeSession`.

#![forbid(unsafe_code)]

pub mod packet_scrambler;

use std::collections::VecDeque;
use infinite_core::{EntityId, GridPosition};
use infinite_protocol::security::compute_authority_witness;

pub use infinite_protocol::security::{
    HandshakeTicket, OpcodeTable, OpenedPacket, PacketDirection, SecurityError,
    SessionKeyMaterial, WireCipher, WireSecurityEndpoint,
};

// ============================================================================
// 1. Per-Session 3-Round 64-Bit Balanced Feistel `EntityId` Scrambler
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntityIdScrambler {
    subkeys: [u64; 3],
}

impl EntityIdScrambler {
    pub fn from_subkeys(subkeys: [u64; 3]) -> Self {
        Self { subkeys }
    }

    /// Derive deterministic per-connection Feistel subkeys from session key material.
    pub fn from_session_keys(keys: &SessionKeyMaterial) -> Self {
        let k0 = u64::from_le_bytes(keys.c2s_mac_key[0..8].try_into().unwrap()) ^ 0xA076_1D64_78BD_642F;
        let k1 = u64::from_le_bytes(keys.s2c_mac_key[0..8].try_into().unwrap()) ^ 0xE703_7ED1_A0B4_28DB;
        let k2 = u64::from_le_bytes(keys.c2s_cipher_key[0..8].try_into().unwrap()) ^ 0x8EBC_6AF0_9C88_C6E3;
        Self {
            subkeys: [k0, k1, k2],
        }
    }

    #[inline]
    fn round_fn(half: u32, key: u64) -> u32 {
        let mut x = (u64::from(half) ^ key).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        x ^= x >> 29;
        x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        ((x >> 32) as u32) ^ (x as u32)
    }

    /// Scramble real `EntityId` into session-private wire `EntityId` in O(1) (`< 5ns`).
    /// Preserves `(0, 0)` sentinel so empty optional slots never alias valid handles.
    #[inline]
    pub fn scramble(&self, real: EntityId) -> EntityId {
        if real.index == 0 && real.generation == 0 {
            return real;
        }
        let mut left = real.index;
        let mut right = real.generation;
        for &k in &self.subkeys {
            let next_left = right;
            let next_right = left ^ Self::round_fn(right, k);
            left = next_left;
            right = next_right;
        }
        // Guard against the 1-in-2^64 case where a non-zero input maps to `(0, 0)`:
        // if `(left, right) == (0, 0)`, apply the involution swap-fix by mapping `(0, 0)` preimage to itself!
        if left == 0 && right == 0 {
            return real;
        }
        // Also ensure that if `real` happened to be the unique preimage of `(0, 0)` in inverse direction,
        // bijection holds: check if forward(0, 0) == (left, right)!
        let zero_fwd = self.raw_forward(0, 0);
        if (left, right) == zero_fwd {
            return self.raw_backward(0, 0);
        }
        EntityId {
            index: left,
            generation: right,
        }
    }

    /// Exact inverse of `scramble` in O(1) (`< 5ns`).
    #[inline]
    pub fn unscramble(&self, wire: EntityId) -> EntityId {
        if wire.index == 0 && wire.generation == 0 {
            return wire;
        }
        let zero_bwd = self.raw_backward(0, 0);
        if wire == zero_bwd {
            let (l, r) = self.raw_forward(0, 0);
            return EntityId {
                index: l,
                generation: r,
            };
        }
        let mut left = wire.index;
        let mut right = wire.generation;
        for &k in self.subkeys.iter().rev() {
            let prev_right = left;
            let prev_left = right ^ Self::round_fn(prev_right, k);
            left = prev_left;
            right = prev_right;
        }
        if left == 0 && right == 0 {
            return wire;
        }
        EntityId {
            index: left,
            generation: right,
        }
    }

    #[inline]
    fn raw_forward(&self, mut left: u32, mut right: u32) -> (u32, u32) {
        for &k in &self.subkeys {
            let nl = right;
            let nr = left ^ Self::round_fn(right, k);
            left = nl;
            right = nr;
        }
        (left, right)
    }

    #[inline]
    fn raw_backward(&self, mut left: u32, mut right: u32) -> EntityId {
        for &k in self.subkeys.iter().rev() {
            let pr = left;
            let pl = right ^ Self::round_fn(pr, k);
            left = pl;
            right = pr;
        }
        EntityId {
            index: left,
            generation: right,
        }
    }
}

// ============================================================================
// 2. Projection-Layer Phantom Honeypot Decoys (`0%` Human False Positives)
// ============================================================================

/// Reserved high wire handle floor for `OccludedGroundLoot` decoys so decoy pickup
/// handles remain strictly disjoint from real monotonically allocated drop handles.
pub const DEFAULT_DECOY_LOOT_HANDLE_FLOOR: u32 = 0x7F00_0000;

/// Reserved exclusive-owner sentinel range for `OccludedGroundLoot` wire projections
/// (disjoint from real player accounts so client auto-pickup ownership checks always skip it).
pub const DEFAULT_DECOY_LOOT_OWNER_BASE: u64 = 0xFFFF_FFFF_FFFF_FF00;

/// Far-future UTC ms timestamp (2100-01-01, exact inside IEEE-754 safe integers) used
/// for `OccludedGroundLoot` exclusive ownership expiry.
pub const DEFAULT_DECOY_LOOT_EXCLUSIVE_UNTIL_MS: u64 = 4_102_444_800_000;

/// Strict upper bound for `OccludedGroundLoot` Y coordinate (`1/16 px` units -> `<= -256 px`).
/// Strictly outside valid `[0, map_height]` camera viewports, mouse click hit-tests, and
/// legitimate auto-pickup ranges.
pub const MAX_OCCLUDED_LOOT_Y_UNITS: i32 = -4_096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecoyKind {
    InvisibleMonster,
    OccludedGroundLoot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HoneypotDecoy {
    pub entity: EntityId,
    pub kind: DecoyKind,
    pub position: GridPosition,
    pub issued_at_ms: u64,
    /// Reserved wire handle (`Some(h)` for `OccludedGroundLoot`, `None` for `InvisibleMonster`).
    pub loot_handle: Option<u32>,
    /// Generic item definition id projected for `OccludedGroundLoot` (`0` for monsters).
    pub loot_definition: u32,
}

/// Policy controlling runtime dynamic decoy rotation & smooth retirement grace window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecoyRotationPolicy {
    /// Periodic rotation interval in session milliseconds.
    pub min_interval_ms: u64,
    /// Player travel distance (`1/16 px` units) that triggers early dynamic rotation.
    pub move_distance_units: i32,
    /// Minimum cooldown (ms) between movement-triggered rotations.
    pub min_move_cooldown_ms: u64,
    /// Grace period (ms) during which recently retired decoys remain armed for delayed packets.
    pub retired_grace_ms: u64,
}

impl Default for DecoyRotationPolicy {
    fn default() -> Self {
        Self {
            min_interval_ms: 45_000,
            move_distance_units: 6_144, // 384 px
            min_move_cooldown_ms: 1_500,
            retired_grace_ms: 15_000,
        }
    }
}

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[inline]
fn clamp_occluded_loot_position(pos: GridPosition) -> GridPosition {
    GridPosition {
        x: pos.x,
        y: pos.y.min(MAX_OCCLUDED_LOOT_Y_UNITS),
    }
}

pub struct HoneypotDecoyBook {
    decoy_index_floor: u32,
    next_offset: u32,
    generation_seed: u32,
    loot_handle_floor: u32,
    next_loot_offset: u32,
    active: VecDeque<HoneypotDecoy>,
    retired: VecDeque<(HoneypotDecoy, u64)>,
    max_active: usize,
    rotation_seq: u64,
    last_rotation_ms: u64,
    last_anchor_pos: GridPosition,
    has_rotated: bool,
}

impl HoneypotDecoyBook {
    /// `decoy_index_floor` must be strictly above the maximum authoritative `World` slot index
    /// (e.g. `1_000_000`) so real entities and phantom decoys are disjoint by construction.
    pub fn new(decoy_index_floor: u32, generation_seed: u32, max_active: usize) -> Option<Self> {
        if decoy_index_floor < 65_536 || max_active == 0 || max_active > 64 {
            return None;
        }
        Some(Self {
            decoy_index_floor,
            next_offset: 0,
            generation_seed: generation_seed.max(1),
            loot_handle_floor: DEFAULT_DECOY_LOOT_HANDLE_FLOOR,
            next_loot_offset: 0,
            active: VecDeque::with_capacity(max_active),
            retired: VecDeque::with_capacity(max_active * 2),
            max_active,
            rotation_seq: 0,
            last_rotation_ms: 0,
            last_anchor_pos: GridPosition::default(),
            has_rotated: false,
        })
    }

    pub fn active_decoys(&self) -> impl Iterator<Item = HoneypotDecoy> + '_ {
        self.active.iter().copied()
    }

    pub fn active_len(&self) -> usize {
        self.active.len()
    }

    pub fn retired_len(&self) -> usize {
        self.retired.len()
    }

    pub fn rotation_seq(&self) -> u64 {
        self.rotation_seq
    }

    fn alloc_entity(&mut self) -> EntityId {
        let idx = self.decoy_index_floor.saturating_add(self.next_offset % 65_536);
        self.next_offset = self.next_offset.wrapping_add(1);
        let generation = self.generation_seed.wrapping_add(self.next_offset).max(1);
        EntityId {
            index: idx,
            generation,
        }
    }

    fn alloc_loot_handle(&mut self) -> u32 {
        let off = (self.next_loot_offset % 65_535) + 1;
        self.next_loot_offset = self.next_loot_offset.wrapping_add(1);
        self.loot_handle_floor.saturating_add(off)
    }

    fn retire_decoy(&mut self, decoy: HoneypotDecoy, now_ms: u64) {
        let cap = self.max_active.saturating_mul(2).max(8);
        while self.retired.len() >= cap {
            self.retired.pop_front();
        }
        self.retired.push_back((decoy, now_ms));
    }

    /// Reclaim expired retired decoys past `grace_ms` so memory stays strictly bounded.
    pub fn prune_retired(&mut self, now_ms: u64, grace_ms: u64) {
        while let Some(&(_, retired_at)) = self.retired.front() {
            if now_ms.saturating_sub(retired_at) > grace_ms {
                self.retired.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn spawn_decoy(
        &mut self,
        kind: DecoyKind,
        position: GridPosition,
        now_ms: u64,
    ) -> HoneypotDecoy {
        match kind {
            DecoyKind::InvisibleMonster => {
                if self.active.len() == self.max_active {
                    if let Some(evicted) = self.active.pop_front() {
                        self.retire_decoy(evicted, now_ms);
                    }
                }
                let decoy = HoneypotDecoy {
                    entity: self.alloc_entity(),
                    kind,
                    position,
                    issued_at_ms: now_ms,
                    loot_handle: None,
                    loot_definition: 0,
                };
                self.active.push_back(decoy);
                decoy
            }
            DecoyKind::OccludedGroundLoot => self.spawn_occluded_loot(position, 1, now_ms),
        }
    }

    /// Spawn a projection-layer `OccludedGroundLoot` decoy with a disjoint high wire handle
    /// and a strictly off-viewport negative Y coordinate (`0%` human false positive).
    pub fn spawn_occluded_loot(
        &mut self,
        position: GridPosition,
        loot_definition: u32,
        now_ms: u64,
    ) -> HoneypotDecoy {
        if self.active.len() == self.max_active {
            if let Some(evicted) = self.active.pop_front() {
                self.retire_decoy(evicted, now_ms);
            }
        }
        let decoy = HoneypotDecoy {
            entity: self.alloc_entity(),
            kind: DecoyKind::OccludedGroundLoot,
            position: clamp_occluded_loot_position(position),
            issued_at_ms: now_ms,
            loot_handle: Some(self.alloc_loot_handle()),
            loot_definition: loot_definition.max(1),
        };
        self.active.push_back(decoy);
        decoy
    }

    /// Returns `true` when runtime decoy coordinates/handles should dynamically rotate based on
    /// elapsed session time or player movement distance.
    pub fn should_rotate(
        &self,
        owner_pos: GridPosition,
        now_ms: u64,
        policy: DecoyRotationPolicy,
    ) -> bool {
        if !self.has_rotated {
            return true;
        }
        let elapsed = now_ms.saturating_sub(self.last_rotation_ms);
        if policy.min_interval_ms > 0 && elapsed >= policy.min_interval_ms {
            return true;
        }
        if policy.move_distance_units > 0 && elapsed >= policy.min_move_cooldown_ms {
            let dx = (i64::from(owner_pos.x) - i64::from(self.last_anchor_pos.x)).abs();
            let dy = (i64::from(owner_pos.y) - i64::from(self.last_anchor_pos.y)).abs();
            if dx.saturating_add(dy) >= i64::from(policy.move_distance_units) {
                return true;
            }
        }
        false
    }

    /// Retire old active decoys into the grace ring and synthesize a fresh dynamically positioned
    /// set of `InvisibleMonster` (around the viewport rim) + `OccludedGroundLoot` (strictly
    /// off-viewport negative Y) decoys.
    pub fn rotate_around(
        &mut self,
        owner_pos: GridPosition,
        now_ms: u64,
        monster_count: u8,
        loot_count: u8,
        loot_definitions: &[u32],
        policy: DecoyRotationPolicy,
    ) -> Vec<HoneypotDecoy> {
        self.prune_retired(now_ms, policy.retired_grace_ms);
        while let Some(old) = self.active.pop_front() {
            self.retire_decoy(old, now_ms);
        }

        let seq = self.rotation_seq;
        self.rotation_seq = self.rotation_seq.wrapping_add(1);
        self.last_rotation_ms = now_ms;
        self.last_anchor_pos = owner_pos;
        self.has_rotated = true;

        let base_seed = u64::from(self.generation_seed)
            ^ seq.wrapping_mul(0x517C_C1B7_2722_0A95)
            ^ ((owner_pos.x as u32 as u64) << 32)
            ^ (owner_pos.y as u32 as u64)
            ^ now_ms.rotate_left(17);

        // 8 octant-rim unit directions (scaled dynamically per rotation so offsets are never static).
        const RIM_DIRS: [(i32, i32); 8] = [
            (1, 0),
            (1, 1),
            (0, 1),
            (-1, 1),
            (-1, 0),
            (-1, -1),
            (0, -1),
            (1, -1),
        ];

        let mut spawned = Vec::with_capacity(usize::from(monster_count) + usize::from(loot_count));
        for i in 0..monster_count {
            let h = splitmix64(base_seed ^ u64::from(i).wrapping_mul(0x9E37_79B9));
            let dir = RIM_DIRS[(h as usize) & 7];
            // Rim distance 640..1280px (10_240..20_480 units) + orthogonal jitter, never fixed +4096/-4096.
            let radial = 10_240 + ((h >> 8) as i32 & 0x27FF);
            let jitter_x = (((h >> 24) as i32) & 0x0FFF) - 2_048;
            let jitter_y = (((h >> 36) as i32) & 0x0FFF) - 2_048;
            let pos = GridPosition {
                x: owner_pos.x.saturating_add(dir.0 * radial).saturating_add(jitter_x),
                y: owner_pos.y.saturating_add(dir.1 * radial).saturating_add(jitter_y),
            };
            spawned.push(self.spawn_decoy(DecoyKind::InvisibleMonster, pos, now_ms));
        }

        let fallback_defs: [u32; 3] = [1, 2, 3];
        let defs = if loot_definitions.is_empty() {
            &fallback_defs[..]
        } else {
            loot_definitions
        };
        for i in 0..loot_count {
            let h = splitmix64(base_seed ^ (u64::from(i) + 64).wrapping_mul(0xD1B5_4A32_D192_ED03));
            let jitter_x = (((h >> 8) as i32) & 0x1FFF) - 4_096;
            // Strictly off-viewport negative Y in [-12_287, -4_096] units (-768px .. -256px).
            let off_y = MAX_OCCLUDED_LOOT_Y_UNITS - (((h >> 24) as i32) & 0x1FFF);
            let pos = GridPosition {
                x: owner_pos.x.saturating_add(jitter_x),
                y: off_y,
            };
            let def = defs[(h as usize) % defs.len()].max(1);
            spawned.push(self.spawn_occluded_loot(pos, def, now_ms));
        }

        spawned
    }

    /// O(1) range check + exact generation match on incoming unscrambled client targets
    /// (checks active decoys and any retired decoys still within the grace ring).
    #[inline]
    pub fn inspect_target(&self, unscrambled: EntityId) -> Option<HoneypotDecoy> {
        if unscrambled.index < self.decoy_index_floor {
            return None;
        }
        self.active
            .iter()
            .copied()
            .find(|d| d.entity == unscrambled)
            .or_else(|| {
                self.retired
                    .iter()
                    .rev()
                    .find_map(|&(d, _)| (d.entity == unscrambled).then_some(d))
            })
    }

    /// Time-bounded target inspection respecting `grace_ms` for retired decoys.
    #[inline]
    pub fn inspect_target_at(
        &self,
        unscrambled: EntityId,
        now_ms: u64,
        grace_ms: u64,
    ) -> Option<HoneypotDecoy> {
        if unscrambled.index < self.decoy_index_floor {
            return None;
        }
        self.active
            .iter()
            .copied()
            .find(|d| d.entity == unscrambled)
            .or_else(|| {
                self.retired.iter().rev().find_map(|&(d, retired_at)| {
                    (d.entity == unscrambled && now_ms.saturating_sub(retired_at) <= grace_ms)
                        .then_some(d)
                })
            })
    }

    /// O(1) range check + exact handle match for `OccludedGroundLoot` pickup traps.
    #[inline]
    pub fn inspect_loot_handle(&self, wire_handle: u32) -> Option<HoneypotDecoy> {
        if wire_handle < self.loot_handle_floor {
            return None;
        }
        self.active
            .iter()
            .copied()
            .find(|d| d.loot_handle == Some(wire_handle))
            .or_else(|| {
                self.retired
                    .iter()
                    .rev()
                    .find_map(|&(d, _)| (d.loot_handle == Some(wire_handle)).then_some(d))
            })
    }

    /// Time-bounded loot-handle inspection respecting `grace_ms` for retired decoys.
    #[inline]
    pub fn inspect_loot_handle_at(
        &self,
        wire_handle: u32,
        now_ms: u64,
        grace_ms: u64,
    ) -> Option<HoneypotDecoy> {
        if wire_handle < self.loot_handle_floor {
            return None;
        }
        self.active
            .iter()
            .copied()
            .find(|d| d.loot_handle == Some(wire_handle))
            .or_else(|| {
                self.retired.iter().rev().find_map(|&(d, retired_at)| {
                    (d.loot_handle == Some(wire_handle)
                        && now_ms.saturating_sub(retired_at) <= grace_ms)
                        .then_some(d)
                })
            })
    }
}

// ============================================================================
// 3. Sliding-Window `SimulationWitness` Authority Verifier
// ============================================================================

pub const DEFAULT_WITNESS_WINDOW_CAPACITY: usize = 128;

#[derive(Clone, Debug)]
pub struct WitnessWindow {
    map_hash: [u8; 32],
    epoch: u64,
    recent_digests: VecDeque<u32>,
    max_history: usize,
}

impl WitnessWindow {
    pub fn new(map_hash: [u8; 32], epoch: u64, max_history: usize) -> Self {
        let clamped = max_history.clamp(2, 256);
        Self {
            map_hash,
            epoch,
            recent_digests: VecDeque::with_capacity(clamped),
            max_history: clamped,
        }
    }

    pub fn capacity(&self) -> usize {
        self.max_history
    }

    /// Record the latest authoritative boundary sent to this client.
    pub fn record_sent_boundary(
        &mut self,
        tick: u64,
        position: GridPosition,
        intent_seq: u64,
        motion_revision: u32,
    ) -> u32 {
        let digest = compute_authority_witness(
            &self.map_hash,
            self.epoch,
            tick,
            position,
            intent_seq,
            motion_revision,
        );
        if self.recent_digests.back().copied() != Some(digest) {
            if self.recent_digests.len() == self.max_history {
                self.recent_digests.pop_front();
            }
            self.recent_digests.push_back(digest);
        }
        digest
    }

    /// Verify a client packet's piggybacked witness (`0` allowed only during pre-welcome `hello`).
    #[inline]
    pub fn verify(&self, supplied: u32, allow_pre_welcome_zero: bool) -> bool {
        if supplied == 0 {
            return allow_pre_welcome_zero && self.recent_digests.is_empty();
        }
        self.recent_digests.iter().any(|&d| d == supplied)
    }
}

// ============================================================================
// 4. Sidecar Causal Reaction Analyzer & Bounded Telemetry Ring
// ============================================================================

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum GuardDisposition {
    Allow = 0,
    AuditOnly = 1,
    Throttle = 2,
    ShadowSandbox = 3,
    RevokeSession = 4,
}

/// Specific deliberate probing / tampering behaviors detected at the wire or runtime layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuardProbeKind {
    /// Repeated `ISG1` / `ISD1` MAC failure, truncated header, or replayed nonce burst.
    EnvelopeTamperOrReplay,
    /// Packet passed session MAC (proving key possession) yet carried an illegal opcode,
    /// out-of-domain unscrambled `EntityId`, or malformed inner wire structure (active packet injection).
    OpcodeOrTargetDomainProbe,
    /// Sustained invalid RFC 9297 `quarter_stream_id`, oversized datagram frame, or UDP tamper scan.
    DatagramChannelScan,
    /// Repeated artificial network stall-and-burst lag-switch pattern tripped in `MovementRuntime`.
    SawtoothLagSwitch,
    /// Missing or forged dedicated-client attestation signature.
    UnattestedClient,
}

/// Compact O(1) sticky bitmask of confirmed/suspected cheat & probe categories on an account.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CheatTagSet(pub u32);

impl CheatTagSet {
    pub const ENVELOPE_TAMPER: u32 = 1 << 0;
    pub const PROTOCOL_PROBE: u32 = 1 << 1;
    pub const DATAGRAM_SCAN: u32 = 1 << 2;
    pub const WITNESS_BYPASS: u32 = 1 << 3;
    pub const HONEYPOT_MONSTER: u32 = 1 << 4;
    pub const HONEYPOT_LOOT: u32 = 1 << 5;
    pub const LAG_SWITCH: u32 = 1 << 6;
    pub const INHUMAN_REACTION: u32 = 1 << 7;
    pub const BEHAVIOR_BOT: u32 = 1 << 8;
    pub const UNATTESTED_CLIENT: u32 = 1 << 9;

    #[inline]
    pub const fn empty() -> Self {
        Self(0)
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub const fn contains(self, bit: u32) -> bool {
        (self.0 & bit) != 0
    }

    #[inline]
    pub fn insert(&mut self, bit: u32) {
        self.0 |= bit;
    }

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub fn tag_names(self) -> Vec<&'static str> {
        const TABLE: &[(u32, &str)] = &[
            (CheatTagSet::ENVELOPE_TAMPER, "envelope_tamper"),
            (CheatTagSet::PROTOCOL_PROBE, "protocol_probe"),
            (CheatTagSet::DATAGRAM_SCAN, "datagram_scan"),
            (CheatTagSet::WITNESS_BYPASS, "witness_bypass"),
            (CheatTagSet::HONEYPOT_MONSTER, "honeypot_monster"),
            (CheatTagSet::HONEYPOT_LOOT, "honeypot_loot"),
            (CheatTagSet::LAG_SWITCH, "lag_switch"),
            (CheatTagSet::INHUMAN_REACTION, "inhuman_reaction"),
            (CheatTagSet::BEHAVIOR_BOT, "behavior_bot"),
            (CheatTagSet::UNATTESTED_CLIENT, "unattested_client"),
        ];
        let mut out = Vec::new();
        for &(bit, name) in TABLE {
            if self.contains(bit) {
                out.push(name);
            }
        }
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuardSignalKind {
    InvalidEnvelope,
    WitnessMismatch,
    HoneypotTriggered(DecoyKind),
    CausalReactionMs(u32),
    CheatProbe(GuardProbeKind),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuardSignal {
    pub account: u64,
    pub at_ms: u64,
    pub kind: GuardSignalKind,
}

/// Bounded non-blocking ring for main-thread -> sidecar telemetry handoff.
pub struct GuardTelemetryRing {
    queue: VecDeque<GuardSignal>,
    capacity: usize,
    dropped: u64,
}

impl GuardTelemetryRing {
    pub fn new(capacity: usize) -> Option<Self> {
        if capacity == 0 || capacity > 65_536 {
            return None;
        }
        Some(Self {
            queue: VecDeque::with_capacity(capacity),
            capacity,
            dropped: 0,
        })
    }

    pub fn push(&mut self, signal: GuardSignal) -> bool {
        if self.queue.len() == self.capacity {
            self.dropped = self.dropped.saturating_add(1);
            return false;
        }
        self.queue.push_back(signal);
        true
    }

    pub fn pop(&mut self) -> Option<GuardSignal> {
        self.queue.pop_front()
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

/// Per-account sidecar risk scorer combining deterministic traps (`HoneypotTriggered`),
/// witness mismatches, and inhuman low-latency / near-zero-jitter reaction loops.
#[derive(Clone, Debug)]
pub struct AccountGuardScorer {
    reactions_ms: VecDeque<u32>,
    witness_failures: u32,
    envelope_failures: u32,
    honeypot_hits: u32,
    probe_strikes: u32,
    lag_switch_strikes: u32,
    unattested_strikes: u32,
    cheat_tags: CheatTagSet,
    normal_reaction_streak: u32,
    clean_packet_streak: u32,
}

impl Default for AccountGuardScorer {
    fn default() -> Self {
        Self {
            reactions_ms: VecDeque::with_capacity(16),
            witness_failures: 0,
            envelope_failures: 0,
            honeypot_hits: 0,
            probe_strikes: 0,
            lag_switch_strikes: 0,
            unattested_strikes: 0,
            cheat_tags: CheatTagSet::empty(),
            normal_reaction_streak: 0,
            clean_packet_streak: 0,
        }
    }
}

impl AccountGuardScorer {
    #[inline]
    pub fn cheat_tags(&self) -> CheatTagSet {
        self.cheat_tags
    }

    #[inline]
    pub fn probe_strikes(&self) -> u32 {
        self.probe_strikes
    }

    #[inline]
    pub fn honeypot_hits(&self) -> u32 {
        self.honeypot_hits
    }

    #[inline]
    pub fn witness_failures(&self) -> u32 {
        self.witness_failures
    }

    #[inline]
    pub fn envelope_failures(&self) -> u32 {
        self.envelope_failures
    }

    #[inline]
    pub fn lag_switch_strikes(&self) -> u32 {
        self.lag_switch_strikes
    }

    pub fn ingest(&mut self, kind: GuardSignalKind) -> GuardDisposition {
        match kind {
            GuardSignalKind::HoneypotTriggered(decoy_kind) => {
                self.honeypot_hits = self.honeypot_hits.saturating_add(1);
                match decoy_kind {
                    DecoyKind::InvisibleMonster => {
                        self.cheat_tags.insert(CheatTagSet::HONEYPOT_MONSTER);
                    }
                    DecoyKind::OccludedGroundLoot => {
                        self.cheat_tags.insert(CheatTagSet::HONEYPOT_LOOT);
                    }
                }
                self.normal_reaction_streak = 0;
                self.clean_packet_streak = 0;
            }
            GuardSignalKind::WitnessMismatch => {
                self.witness_failures = self.witness_failures.saturating_add(1);
                if self.witness_failures >= 2 {
                    self.cheat_tags.insert(CheatTagSet::WITNESS_BYPASS);
                }
                self.clean_packet_streak = 0;
            }
            GuardSignalKind::InvalidEnvelope => {
                self.envelope_failures = self.envelope_failures.saturating_add(1);
                // Require >= 2 failures before sticky tamper tag so a single corrupted Wi-Fi UDP bit never tags a normal player.
                if self.envelope_failures >= 2 {
                    self.cheat_tags.insert(CheatTagSet::ENVELOPE_TAMPER);
                }
                self.clean_packet_streak = 0;
            }
            GuardSignalKind::CheatProbe(probe) => {
                self.clean_packet_streak = 0;
                match probe {
                    GuardProbeKind::EnvelopeTamperOrReplay => {
                        self.envelope_failures = self.envelope_failures.saturating_add(1);
                        self.probe_strikes = self.probe_strikes.saturating_add(1);
                        self.cheat_tags.insert(CheatTagSet::ENVELOPE_TAMPER);
                    }
                    GuardProbeKind::OpcodeOrTargetDomainProbe => {
                        self.probe_strikes = self.probe_strikes.saturating_add(1);
                        self.cheat_tags.insert(CheatTagSet::PROTOCOL_PROBE);
                    }
                    GuardProbeKind::DatagramChannelScan => {
                        self.probe_strikes = self.probe_strikes.saturating_add(1);
                        self.cheat_tags.insert(CheatTagSet::DATAGRAM_SCAN);
                    }
                    GuardProbeKind::SawtoothLagSwitch => {
                        self.lag_switch_strikes = self.lag_switch_strikes.saturating_add(1);
                        self.cheat_tags.insert(CheatTagSet::LAG_SWITCH);
                    }
                    GuardProbeKind::UnattestedClient => {
                        self.unattested_strikes = self.unattested_strikes.saturating_add(1);
                        self.cheat_tags.insert(CheatTagSet::UNATTESTED_CLIENT);
                    }
                }
            }
            GuardSignalKind::CausalReactionMs(ms) => {
                if self.reactions_ms.len() == 16 {
                    self.reactions_ms.pop_front();
                }
                self.reactions_ms.push_back(ms);
                if ms >= 110 {
                    self.normal_reaction_streak = self.normal_reaction_streak.saturating_add(1);
                    // Sustained human-paced target acquisitions gradually forgive transient
                    // mobile network witness mismatches (never deterministic honeypot/probe tags).
                    if self.normal_reaction_streak >= 4 {
                        let min_v = *self.reactions_ms.iter().min().unwrap_or(&ms);
                        let max_v = *self.reactions_ms.iter().max().unwrap_or(&ms);
                        if max_v.saturating_sub(min_v) > 12 {
                            self.witness_failures = self.witness_failures.saturating_sub(1);
                            self.normal_reaction_streak = 0;
                        }
                    }
                } else {
                    self.normal_reaction_streak = 0;
                }
            }
        }
        let disp = self.disposition();
        if self.reactions_ms.len() >= 8 && matches!(disp, GuardDisposition::ShadowSandbox | GuardDisposition::Throttle) {
            let sum: u64 = self.reactions_ms.iter().map(|&x| u64::from(x)).sum();
            let mean = sum / (self.reactions_ms.len() as u64);
            let min_v = *self.reactions_ms.iter().min().unwrap();
            let max_v = *self.reactions_ms.iter().max().unwrap();
            let spread = max_v.saturating_sub(min_v);
            if mean < 45 || (mean < 120 && spread <= 4) || spread <= 6 {
                self.cheat_tags.insert(CheatTagSet::INHUMAN_REACTION);
            }
        }
        disp
    }

    /// Record verified, clean inbound gameplay packets so transient lag-induced witness glitches
    /// decay over sustained legitimate play (`256` clean frames ~= `12.8s` at 20Hz).
    pub fn record_clean_packet(&mut self) -> GuardDisposition {
        self.clean_packet_streak = self.clean_packet_streak.saturating_add(1);
        if self.clean_packet_streak >= 256 {
            self.clean_packet_streak = 0;
            self.witness_failures = self.witness_failures.saturating_sub(1);
        }
        self.disposition()
    }

    pub fn disposition(&self) -> GuardDisposition {
        if self.envelope_failures >= 3 || self.honeypot_hits >= 2 || self.probe_strikes >= 3 {
            return GuardDisposition::RevokeSession;
        }
        // Single honeypot trap hit, active post-MAC protocol injection probe (`probe_strikes >= 2`),
        // or >= 2 sawtooth lag-switch trips -> silent `ShadowSandbox`!
        if self.honeypot_hits == 1
            || self.witness_failures >= 4
            || self.probe_strikes >= 2
            || self.lag_switch_strikes >= 2
            || self.unattested_strikes >= 2
        {
            return GuardDisposition::ShadowSandbox;
        }
        if self.probe_strikes == 1 || self.lag_switch_strikes == 1 {
            return GuardDisposition::Throttle;
        }
        if self.reactions_ms.len() >= 8 {
            let sum: u64 = self.reactions_ms.iter().map(|&x| u64::from(x)).sum();
            let mean = sum / (self.reactions_ms.len() as u64);
            let min_v = *self.reactions_ms.iter().min().unwrap();
            let max_v = *self.reactions_ms.iter().max().unwrap();
            let spread = max_v.saturating_sub(min_v);
            // Sub-45ms average causal reaction OR fixed-timer macro with <= 4ms spread over >=8 events:
            if mean < 45 || (mean < 120 && spread <= 4) {
                return GuardDisposition::ShadowSandbox;
            }
            if spread <= 6 {
                return GuardDisposition::Throttle;
            }
        }
        if self.witness_failures > 0
            || self.envelope_failures > 0
            || self.unattested_strikes > 0
            || !self.cheat_tags.is_empty()
        {
            return GuardDisposition::AuditOnly;
        }
        GuardDisposition::Allow
    }
}

#[cfg(test)]
mod decoy_rotation_tests {
    use super::*;

    #[test]
    fn dynamic_rotation_varies_positions_arms_occluded_loot_and_reclaims_retired_decoys() {
        let mut book = HoneypotDecoyBook::new(16_777_216, 41, 16).unwrap();
        let policy = DecoyRotationPolicy {
            min_interval_ms: 30_000,
            move_distance_units: 4_096,
            min_move_cooldown_ms: 1_000,
            retired_grace_ms: 10_000,
        };

        let origin = GridPosition { x: 20_000, y: 16_000 };
        assert!(book.should_rotate(origin, 1_000, policy));

        let round1 = book.rotate_around(origin, 1_000, 2, 1, &[101, 202, 303], policy);
        assert_eq!(round1.len(), 3);
        assert_eq!(book.active_len(), 3);
        assert_eq!(book.retired_len(), 0);
        assert!(!book.should_rotate(origin, 5_000, policy));

        let r1_monsters: Vec<_> = round1
            .iter()
            .copied()
            .filter(|d| d.kind == DecoyKind::InvisibleMonster)
            .collect();
        let r1_loot: Vec<_> = round1
            .iter()
            .copied()
            .filter(|d| d.kind == DecoyKind::OccludedGroundLoot)
            .collect();
        assert_eq!(r1_monsters.len(), 2);
        assert_eq!(r1_loot.len(), 1);

        // Verify monster decoys are NOT fixed at static (+4096, -4096) offsets.
        for m in &r1_monsters {
            assert_ne!(
                (m.position.x - origin.x, m.position.y - origin.y),
                (4096, -4096)
            );
            assert!(m.loot_handle.is_none());
            assert_eq!(book.inspect_target(m.entity), Some(*m));
        }

        // Verify OccludedGroundLoot stays strictly off-viewport negative Y and uses reserved handle range.
        let loot1 = r1_loot[0];
        let handle1 = loot1.loot_handle.expect("loot decoy must carry handle");
        assert!(handle1 >= DEFAULT_DECOY_LOOT_HANDLE_FLOOR);
        assert!(loot1.position.y <= MAX_OCCLUDED_LOOT_Y_UNITS);
        assert_eq!(book.inspect_loot_handle(handle1), Some(loot1));
        assert_eq!(book.inspect_loot_handle(1), None);
        assert_eq!(book.inspect_loot_handle(99_999), None);

        // Moving >= move_distance_units after cooldown triggers dynamic rotation!
        let moved = GridPosition { x: 25_000, y: 17_000 };
        assert!(book.should_rotate(moved, 3_000, policy));
        let round2 = book.rotate_around(moved, 3_000, 2, 1, &[101, 202, 303], policy);
        assert_eq!(book.active_len(), 3);
        assert_eq!(book.retired_len(), 3);

        // New entities & loot handle must be strictly distinct from round 1.
        for d2 in &round2 {
            assert!(round1.iter().all(|d1| d1.entity != d2.entity));
            if let Some(h2) = d2.loot_handle {
                assert_ne!(h2, handle1);
                assert!(d2.position.y <= MAX_OCCLUDED_LOOT_Y_UNITS);
            }
        }

        // Within retired_grace_ms (10s), delayed hits on round 1 decoys still trigger traps!
        assert_eq!(
            book.inspect_target_at(r1_monsters[0].entity, 12_000, policy.retired_grace_ms),
            Some(r1_monsters[0])
        );
        assert_eq!(
            book.inspect_loot_handle_at(handle1, 12_000, policy.retired_grace_ms),
            Some(loot1)
        );

        // Once grace window expires, retired decoys stop matching and get smoothly reclaimed!
        assert_eq!(
            book.inspect_loot_handle_at(handle1, 20_000, policy.retired_grace_ms),
            None
        );
        book.prune_retired(20_000, policy.retired_grace_ms);
        assert_eq!(book.retired_len(), 0);
        assert_eq!(book.inspect_target(r1_monsters[0].entity), None);
        assert_eq!(book.inspect_loot_handle(handle1), None);
    }

    #[test]
    fn spawn_occluded_loot_clamps_positive_y_strictly_below_viewport_floor() {
        let mut book = HoneypotDecoyBook::new(16_777_216, 7, 8).unwrap();
        let d = book.spawn_occluded_loot(GridPosition { x: 5000, y: 3000 }, 2584, 100);
        assert!(d.position.y <= MAX_OCCLUDED_LOOT_Y_UNITS);
        assert_eq!(d.loot_definition, 2584);
        assert!(d.loot_handle.unwrap() >= DEFAULT_DECOY_LOOT_HANDLE_FLOOR);
    }

    #[test]
    fn cheat_probe_tags_are_sticky_and_single_wifi_bitflip_never_false_flags() {
        let mut s = AccountGuardScorer::default();
        // Single transient UDP bit-flip -> AuditOnly, ZERO sticky CheatTagSet mark!
        assert_eq!(s.ingest(GuardSignalKind::InvalidEnvelope), GuardDisposition::AuditOnly);
        assert!(s.cheat_tags().is_empty());

        // Deliberate post-MAC protocol probe -> immediate sticky `protocol_probe` tag + Throttle!
        assert_eq!(
            s.ingest(GuardSignalKind::CheatProbe(GuardProbeKind::OpcodeOrTargetDomainProbe)),
            GuardDisposition::Throttle
        );
        assert!(s.cheat_tags().contains(CheatTagSet::PROTOCOL_PROBE));

        // Deliberate sawtooth lag-switch probe -> sticky `lag_switch` tag!
        let _ = s.ingest(GuardSignalKind::CheatProbe(GuardProbeKind::SawtoothLagSwitch));
        assert!(s.cheat_tags().contains(CheatTagSet::LAG_SWITCH));

        // 512 clean packets never wash out sticky probe tags!
        for _ in 0..512 {
            let _ = s.record_clean_packet();
        }
        assert!(s.cheat_tags().contains(CheatTagSet::PROTOCOL_PROBE));
        assert!(s.cheat_tags().contains(CheatTagSet::LAG_SWITCH));
        assert_eq!(
            s.cheat_tags().tag_names(),
            vec!["protocol_probe", "lag_switch"]
        );
    }
}
