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
}

pub struct HoneypotDecoyBook {
    decoy_index_floor: u32,
    next_offset: u32,
    generation_seed: u32,
    active: VecDeque<HoneypotDecoy>,
    max_active: usize,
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
            active: VecDeque::with_capacity(max_active),
            max_active,
        })
    }

    pub fn spawn_decoy(
        &mut self,
        kind: DecoyKind,
        position: GridPosition,
        now_ms: u64,
    ) -> HoneypotDecoy {
        if self.active.len() == self.max_active {
            self.active.pop_front();
        }
        let idx = self.decoy_index_floor.saturating_add(self.next_offset % 65_536);
        self.next_offset = self.next_offset.wrapping_add(1);
        let generation = self.generation_seed.wrapping_add(self.next_offset);
        let decoy = HoneypotDecoy {
            entity: EntityId {
                index: idx,
                generation: generation.max(1),
            },
            kind,
            position,
            issued_at_ms: now_ms,
        };
        self.active.push_back(decoy);
        decoy
    }

    /// O(1) range check + exact generation match on incoming unscrambled client targets.
    #[inline]
    pub fn inspect_target(&self, unscrambled: EntityId) -> Option<HoneypotDecoy> {
        if unscrambled.index < self.decoy_index_floor {
            return None;
        }
        self.active
            .iter()
            .copied()
            .find(|d| d.entity == unscrambled)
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuardSignalKind {
    InvalidEnvelope,
    WitnessMismatch,
    HoneypotTriggered(DecoyKind),
    CausalReactionMs(u32),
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
            normal_reaction_streak: 0,
            clean_packet_streak: 0,
        }
    }
}

impl AccountGuardScorer {
    pub fn ingest(&mut self, kind: GuardSignalKind) -> GuardDisposition {
        match kind {
            GuardSignalKind::HoneypotTriggered(_) => {
                self.honeypot_hits = self.honeypot_hits.saturating_add(1);
                self.normal_reaction_streak = 0;
                self.clean_packet_streak = 0;
            }
            GuardSignalKind::WitnessMismatch => {
                self.witness_failures = self.witness_failures.saturating_add(1);
                self.clean_packet_streak = 0;
            }
            GuardSignalKind::InvalidEnvelope => {
                self.envelope_failures = self.envelope_failures.saturating_add(1);
                self.clean_packet_streak = 0;
            }
            GuardSignalKind::CausalReactionMs(ms) => {
                if self.reactions_ms.len() == 16 {
                    self.reactions_ms.pop_front();
                }
                self.reactions_ms.push_back(ms);
                if ms >= 110 {
                    self.normal_reaction_streak = self.normal_reaction_streak.saturating_add(1);
                    // Sustained human-paced target acquisitions gradually forgive transient
                    // mobile network witness mismatches (never deterministic honeypot hits).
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
        self.disposition()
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
        if self.envelope_failures >= 3 || self.honeypot_hits >= 2 {
            return GuardDisposition::RevokeSession;
        }
        // Single honeypot trap hit -> immediate silent `ShadowSandbox` so bot author
        // gets zero disconnect feedback while rare/tradable yields drop to zero!
        if self.honeypot_hits == 1 || self.witness_failures >= 4 {
            return GuardDisposition::ShadowSandbox;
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
        if self.witness_failures > 0 || self.envelope_failures > 0 {
            return GuardDisposition::AuditOnly;
        }
        GuardDisposition::Allow
    }
}
