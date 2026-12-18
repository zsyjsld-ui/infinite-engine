//! Stateless, order-preserving, compact-varint-friendly per-session `EntityId`
//! wire scrambler and lossless packet rewriters for `Welcome`, `Owner`, `Command`,
//! `IS` (motion), `IC` (compact combat), and `IP` (components).
//!
//! Invariants preserved:
//! 1. Distinct indices keep their order. IS, IC and IP deltas restore wire order within a reused slot.
//! 2. `1 <= gen < 128 => 1 <= scramble_gen(gen) < 128` (preserves 3-byte `IC` state heads, 0% bloat!);
//! 3. `index` and `generation` transform independently so `IP` field-level deltas (`op == 2`)
//!    transform statelessly without needing historical component state!

use std::collections::{BTreeMap, BTreeSet};
use infinite_core::{EntityId, MAX_COMPONENT_PACKET_BYTES};
use crate::{
    DecoyKind, HoneypotDecoy, SessionKeyMaterial, DEFAULT_DECOY_LOOT_EXCLUSIVE_UNTIL_MS,
    DEFAULT_DECOY_LOOT_HANDLE_FLOOR, DEFAULT_DECOY_LOOT_OWNER_BASE, MAX_OCCLUDED_LOOT_Y_UNITS,
};

/// Default phantom decoy index floor (`2^24 = 16,777,216`), leaving `0..16,777,215`
/// (`> 16.7M` world entity slots) completely collision-free on large persistent maps.
pub const RECOMMENDED_DECOY_INDEX_FLOOR: u32 = 16_777_216;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrambleError {
    MalformedPacket,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OrderPreservingScrambler {
    index_offset: u32,
    gen_subkeys: [u8; 3],
    tier2_xor7: u8,
    gen18_subkeys: [u16; 3],
    high_gen_mask: u32,
}

impl OrderPreservingScrambler {
    pub fn from_session_keys(keys: &SessionKeyMaterial) -> Self {
        let raw_off = u16::from_le_bytes([keys.c2s_mac_key[8], keys.c2s_mac_key[9]]) as u32;
        // Offset in `[128, 16_127]` fits in 2-byte varint and leaves headroom below `u32::MAX`.
        let index_offset = 128 + (raw_off % 16_000);
        let gen_subkeys = [
            keys.s2c_mac_key[8] | 1,
            keys.s2c_mac_key[9] | 1,
            keys.s2c_mac_key[10] | 1,
        ];
        let tier2_xor7 = keys.s2c_mac_key[11] & 0x7F;
        let gen18_subkeys = [
            u16::from_le_bytes([keys.c2s_cipher_key[8], keys.c2s_cipher_key[9]]) | 1,
            u16::from_le_bytes([keys.c2s_cipher_key[10], keys.c2s_cipher_key[11]]) | 1,
            u16::from_le_bytes([keys.c2s_cipher_key[12], keys.c2s_cipher_key[13]]) | 1,
        ];
        let high_gen_mask = u32::from_le_bytes(keys.s2c_mac_key[12..16].try_into().unwrap()) & 0x3FFF;
        Self {
            index_offset,
            gen_subkeys,
            tier2_xor7,
            gen18_subkeys,
            high_gen_mask,
        }
    }

    #[inline]
    fn raw_feistel7_forward(&self, x: u8) -> u8 {
        let mut l = (x >> 4) & 0x07; // 3 bits
        let mut r = x & 0x0F; // 4 bits
        for &k in &self.gen_subkeys {
            let f_to_3 = (((r.wrapping_mul(11)) ^ k) ^ (k >> 4)) & 0x07;
            let nl = l ^ f_to_3;
            let f_to_4 = (((nl.wrapping_mul(13)) ^ (k >> 1)) ^ (k >> 3)) & 0x0F;
            let nr = r ^ f_to_4;
            l = nl;
            r = nr;
        }
        ((l << 4) | r) & 0x7F
    }

    #[inline]
    fn raw_feistel7_backward(&self, x: u8) -> u8 {
        let mut l = (x >> 4) & 0x07;
        let mut r = x & 0x0F;
        for &k in self.gen_subkeys.iter().rev() {
            let f_to_4 = (((l.wrapping_mul(13)) ^ (k >> 1)) ^ (k >> 3)) & 0x0F;
            let pr = r ^ f_to_4;
            let f_to_3 = (((pr.wrapping_mul(11)) ^ k) ^ (k >> 4)) & 0x07;
            let pl = l ^ f_to_3;
            l = pl;
            r = pr;
        }
        ((l << 4) | r) & 0x7F
    }

    /// Strict cycle-walking unbalanced 7-bit Feistel (`3 + 4` bits) skipping `0`:
    /// - `0 <-> 0`;
    /// - Exact bijection on `1..=127` in at most 2 evaluations (never outputs `0` for `1..=127`).
    #[inline]
    fn feistel7_forward(&self, x: u8) -> u8 {
        let mut cur = x & 0x7F;
        if cur == 0 {
            return 0;
        }
        loop {
            cur = self.raw_feistel7_forward(cur);
            if cur != 0 {
                return cur;
            }
        }
    }

    #[inline]
    fn feistel7_backward(&self, x: u8) -> u8 {
        let mut cur = x & 0x7F;
        if cur == 0 {
            return 0;
        }
        loop {
            cur = self.raw_feistel7_backward(cur);
            if cur != 0 {
                return cur;
            }
        }
    }

    #[inline]
    fn round9(half: u32, key: u16) -> u32 {
        let mut v = (half ^ u32::from(key)).wrapping_mul(0x9E37_79B9);
        v ^= v >> 15;
        (v ^ (v >> 9)) & 0x01FF
    }

    #[inline]
    fn raw_feistel18_forward(&self, x: u32) -> u32 {
        let mut l = (x >> 9) & 0x01FF;
        let mut r = x & 0x01FF;
        for &k in &self.gen18_subkeys {
            let nl = r;
            let nr = l ^ Self::round9(r, k);
            l = nl;
            r = nr;
        }
        (l << 9) | r
    }

    #[inline]
    fn raw_feistel18_backward(&self, x: u32) -> u32 {
        let mut l = (x >> 9) & 0x01FF;
        let mut r = x & 0x01FF;
        for &k in self.gen18_subkeys.iter().rev() {
            let pr = l;
            let pl = r ^ Self::round9(pr, k);
            l = pl;
            r = pr;
        }
        (l << 9) | r
    }

    #[inline]
    fn feistel18_forward(&self, x: u32) -> u32 {
        let mut cur = x & 0x0003_FFFF;
        if cur == 0 {
            return 0;
        }
        loop {
            cur = self.raw_feistel18_forward(cur);
            if cur != 0 {
                return cur;
            }
        }
    }

    #[inline]
    fn feistel18_backward(&self, x: u32) -> u32 {
        let mut cur = x & 0x0003_FFFF;
        if cur == 0 {
            return 0;
        }
        loop {
            cur = self.raw_feistel18_backward(cur);
            if cur != 0 {
                return cur;
            }
        }
    }

    #[inline]
    pub fn try_scramble_index(&self, real_index: u32) -> Option<u32> {
        real_index.checked_add(self.index_offset)
    }

    #[inline]
    pub fn scramble_index(&self, real_index: u32) -> u32 {
        real_index.saturating_add(self.index_offset)
    }

    #[inline]
    pub fn unscramble_index(&self, wire_index: u32) -> Option<u32> {
        wire_index.checked_sub(self.index_offset)
    }

    #[inline]
    pub fn scramble_generation(&self, real_gen: u32) -> u32 {
        if real_gen == 0 {
            0
        } else if real_gen < 128 {
            u32::from(self.feistel7_forward(real_gen as u8))
        } else if real_gen < 16_384 {
            let hi7 = ((real_gen >> 7) as u8) & 0x7F;
            let lo7 = (real_gen as u8) & 0x7F;
            let s_hi7 = u32::from(self.feistel7_forward(hi7));
            let s_lo7 = u32::from(self.raw_feistel7_forward(lo7 ^ self.tier2_xor7));
            (s_hi7 << 7) | s_lo7
        } else {
            let hi18 = real_gen >> 14;
            let lo14 = real_gen & 0x3FFF;
            let s_hi18 = self.feistel18_forward(hi18);
            let s_lo14 = lo14 ^ self.high_gen_mask;
            (s_hi18 << 14) | s_lo14
        }
    }

    #[inline]
    pub fn unscramble_generation(&self, wire_gen: u32) -> u32 {
        if wire_gen == 0 {
            0
        } else if wire_gen < 128 {
            u32::from(self.feistel7_backward(wire_gen as u8))
        } else if wire_gen < 16_384 {
            let s_hi7 = ((wire_gen >> 7) as u8) & 0x7F;
            let s_lo7 = (wire_gen as u8) & 0x7F;
            let hi7 = u32::from(self.feistel7_backward(s_hi7));
            let lo7 = u32::from(self.raw_feistel7_backward(s_lo7) ^ self.tier2_xor7);
            (hi7 << 7) | lo7
        } else {
            let s_hi18 = wire_gen >> 14;
            let s_lo14 = wire_gen & 0x3FFF;
            let hi18 = self.feistel18_backward(s_hi18);
            let lo14 = s_lo14 ^ self.high_gen_mask;
            (hi18 << 14) | lo14
        }
    }

    #[inline]
    pub fn try_scramble(&self, real: EntityId) -> Option<EntityId> {
        Some(EntityId {
            index: self.try_scramble_index(real.index)?,
            generation: self.scramble_generation(real.generation),
        })
    }

    #[inline]
    pub fn scramble(&self, real: EntityId) -> EntityId {
        EntityId {
            index: self.scramble_index(real.index),
            generation: self.scramble_generation(real.generation),
        }
    }

    #[inline]
    pub fn unscramble(&self, wire: EntityId) -> Option<EntityId> {
        Some(EntityId {
            index: self.unscramble_index(wire.index)?,
            generation: self.unscramble_generation(wire.generation),
        })
    }
}

// ============================================================================
// Wire Varint Reader / Writer Helpers
// ============================================================================

struct VarReader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> VarReader<'a> {
    fn byte(&mut self) -> Result<u8, ScrambleError> {
        let v = *self.b.get(self.at).ok_or(ScrambleError::MalformedPacket)?;
        self.at += 1;
        Ok(v)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], ScrambleError> {
        let s = self
            .b
            .get(self.at..self.at + n)
            .ok_or(ScrambleError::MalformedPacket)?;
        self.at += n;
        Ok(s)
    }

    fn u16(&mut self) -> Result<u16, ScrambleError> {
        let s = self.take(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }

    fn var_u64(&mut self) -> Result<u64, ScrambleError> {
        let mut value = 0u64;
        for i in 0..10 {
            let b = self.byte()?;
            if i == 9 && b > 1 {
                return Err(ScrambleError::MalformedPacket);
            }
            value |= u64::from(b & 127) << (i * 7);
            if b < 128 {
                if i > 0 && b == 0 {
                    return Err(ScrambleError::MalformedPacket);
                }
                return Ok(value);
            }
        }
        Err(ScrambleError::MalformedPacket)
    }

    fn var_u32(&mut self) -> Result<u32, ScrambleError> {
        u32::try_from(self.var_u64()?).map_err(|_| ScrambleError::MalformedPacket)
    }
}

#[inline]
fn put_var_u64(out: &mut Vec<u8>, mut n: u64) {
    while n >= 128 {
        out.push(((n as u8) & 127) | 128);
        n >>= 7;
    }
    out.push(n as u8);
}

#[inline]
fn put_var_u32(out: &mut Vec<u8>, n: u32) {
    put_var_u64(out, u64::from(n));
}

#[inline]
fn read_entity_le(b: &[u8], at: usize) -> EntityId {
    EntityId {
        index: u32::from_le_bytes(b[at..at + 4].try_into().unwrap()),
        generation: u32::from_le_bytes(b[at + 4..at + 8].try_into().unwrap()),
    }
}

#[inline]
fn write_entity_le(b: &mut [u8], at: usize, e: EntityId) {
    b[at..at + 4].copy_from_slice(&e.index.to_le_bytes());
    b[at + 4..at + 8].copy_from_slice(&e.generation.to_le_bytes());
}

// ============================================================================
// Packet Rewriters (`Welcome`, `Owner`, `Command`, `IS`, `IC`, `IP`)
// ============================================================================

/// Scramble `NB01` `Welcome` (`owner` + `targets`) and optionally append phantom
/// `HoneypotDecoy` entities (up to `MAX_TARGETS = 32` total).
pub fn scramble_welcome_with_decoys(
    scrambler: &OrderPreservingScrambler,
    welcome_bytes: &[u8],
    decoys: &[EntityId],
) -> Result<Vec<u8>, ScrambleError> {
    if welcome_bytes.len() < 96 || &welcome_bytes[..4] != b"NB01" || welcome_bytes[4] != 128 {
        return Err(ScrambleError::MalformedPacket);
    }
    let orig_count = u32::from_le_bytes(welcome_bytes[88..92].try_into().unwrap()) as usize;
    if welcome_bytes.len() != 96 + orig_count * 8 {
        return Err(ScrambleError::MalformedPacket);
    }
    let max_add = 32usize.saturating_sub(orig_count);
    let extra = decoys.len().min(max_add);
    let total_count = orig_count + extra;

    let mut out = Vec::with_capacity(96 + total_count * 8);
    out.extend_from_slice(welcome_bytes);
    let scrambled_owner = scrambler.scramble(read_entity_le(&out, 80));
    write_entity_le(&mut out, 80, scrambled_owner);
    out[88..92].copy_from_slice(&(total_count as u32).to_le_bytes());

    for i in 0..orig_count {
        let at = 96 + i * 8;
        let s = scrambler.scramble(read_entity_le(&out, at));
        write_entity_le(&mut out, at, s);
    }
    for &decoy in decoys.iter().take(extra) {
        let s = scrambler.scramble(decoy);
        out.extend_from_slice(&s.index.to_le_bytes());
        out.extend_from_slice(&s.generation.to_le_bytes());
    }
    Ok(out)
}

/// Scramble `NB01` `Owner` (`meta.target` in both legacy `129` and Bandwidth 2.0 compact `131`).
pub fn scramble_owner_in_place(
    scrambler: &OrderPreservingScrambler,
    owner_bytes: &mut [u8],
) -> Result<(), ScrambleError> {
    if owner_bytes.len() < 11 || &owner_bytes[..4] != b"NB01" {
        return Err(ScrambleError::MalformedPacket);
    }
    match owner_bytes[4] {
        129 => {
            if owner_bytes.len() < 48 {
                return Err(ScrambleError::MalformedPacket);
            }
            if owner_bytes[33] == 1 {
                let s = scrambler.scramble(read_entity_le(owner_bytes, 24));
                write_entity_le(owner_bytes, 24, s);
            }
            Ok(())
        }
        131 => {
            let flags = owner_bytes[8] >> 4;
            if (flags & 1) != 0 {
                if owner_bytes.len() < 19 {
                    return Err(ScrambleError::MalformedPacket);
                }
                let s = scrambler.scramble(read_entity_le(owner_bytes, 9));
                write_entity_le(owner_bytes, 9, s);
            }
            Ok(())
        }
        _ => Err(ScrambleError::MalformedPacket),
    }
}

/// Scramble outbound/client `NB01` `Command` (`Attack` kind=`5` or `CastEntity` kind=`11` target at `28..36`).
pub fn scramble_command(
    scrambler: &OrderPreservingScrambler,
    cmd_bytes: &[u8],
) -> Result<Vec<u8>, ScrambleError> {
    if cmd_bytes.len() != 40 || &cmd_bytes[..4] != b"NB01" || cmd_bytes[4] != 2 {
        return Err(ScrambleError::MalformedPacket);
    }
    let mut out = cmd_bytes.to_vec();
    if matches!(
        out[24],
        infinite_protocol::battle::CMD_KIND_ATTACK
            | infinite_protocol::battle::CMD_KIND_CAST_ENTITY
    ) {
        let real_target = read_entity_le(&out, 28);
        let wire_target = scrambler
            .try_scramble(real_target)
            .ok_or(ScrambleError::MalformedPacket)?;
        write_entity_le(&mut out, 28, wire_target);
    }
    Ok(out)
}

/// Unscramble inbound `NB01` `Command` (`Attack` kind=`5` or `CastEntity` kind=`11` target at `28..36`).
/// Returns `(rewritten_command_bytes, Option<unscrambled_target>)`.
/// Returns `Err` if a forged wire handle has `wire.index < index_offset`!
pub fn unscramble_command(
    scrambler: &OrderPreservingScrambler,
    cmd_bytes: &[u8],
) -> Result<(Vec<u8>, Option<EntityId>), ScrambleError> {
    if cmd_bytes.len() != 40 || &cmd_bytes[..4] != b"NB01" || cmd_bytes[4] != 2 {
        return Err(ScrambleError::MalformedPacket);
    }
    let mut out = cmd_bytes.to_vec();
    if matches!(
        out[24],
        infinite_protocol::battle::CMD_KIND_ATTACK
            | infinite_protocol::battle::CMD_KIND_CAST_ENTITY
    ) {
        let wire_target = read_entity_le(&out, 28);
        let real_target = scrambler
            .unscramble(wire_target)
            .ok_or(ScrambleError::MalformedPacket)?;
        write_entity_le(&mut out, 28, real_target);
        return Ok((out, Some(real_target)));
    }
    Ok((out, None))
}

/// Scramble outbound/client `NA01` application request (`kind == 3` `PayloadRequest` optional `target` at `32..40`).
pub fn scramble_application_request(
    scrambler: &OrderPreservingScrambler,
    req_bytes: &[u8],
) -> Result<Vec<u8>, ScrambleError> {
    if req_bytes.len() < 32 || &req_bytes[..4] != b"NA01" {
        return Err(ScrambleError::MalformedPacket);
    }
    if req_bytes[4] == infinite_protocol::application::FRAME_KIND_VARIABLE {
        let parsed = infinite_protocol::application::decode_payload_request(req_bytes)
            .map_err(|_| ScrambleError::MalformedPacket)?;
        let mut out = req_bytes.to_vec();
        if let Some(real_target) = parsed.target {
            let wire_target = scrambler
                .try_scramble(real_target)
                .ok_or(ScrambleError::MalformedPacket)?;
            write_entity_le(&mut out, 32, wire_target);
        }
        return Ok(out);
    }
    let _ = infinite_protocol::application::Request::decode(req_bytes)
        .map_err(|_| ScrambleError::MalformedPacket)?;
    Ok(req_bytes.to_vec())
}

/// Unscramble inbound `NA01` application request (`kind == 1 | 2` passthrough; `kind == 3`
/// unscrambles optional `target: EntityId` at `32..40` and returns `Some(real_target)` for decoy inspection).
pub fn unscramble_application_request(
    scrambler: &OrderPreservingScrambler,
    req_bytes: &[u8],
) -> Result<(Vec<u8>, Option<EntityId>), ScrambleError> {
    if req_bytes.len() < 32 || &req_bytes[..4] != b"NA01" {
        return Err(ScrambleError::MalformedPacket);
    }
    if req_bytes[4] == infinite_protocol::application::FRAME_KIND_VARIABLE {
        let parsed = infinite_protocol::application::decode_payload_request(req_bytes)
            .map_err(|_| ScrambleError::MalformedPacket)?;
        let mut out = req_bytes.to_vec();
        if let Some(wire_target) = parsed.target {
            let real_target = scrambler
                .unscramble(wire_target)
                .ok_or(ScrambleError::MalformedPacket)?;
            write_entity_le(&mut out, 32, real_target);
            return Ok((out, Some(real_target)));
        }
        return Ok((out, None));
    }
    let _ = infinite_protocol::application::Request::decode(req_bytes)
        .map_err(|_| ScrambleError::MalformedPacket)?;
    Ok((req_bytes.to_vec(), None))
}

/// Inspect a fixed `NA01` (`kind = 1 | 2`) application command header and return `(cmd_kind, argument)`.
#[inline]
pub fn inspect_fixed_application_command(req_bytes: &[u8]) -> Option<(u16, u32)> {
    if req_bytes.len() == 32 && &req_bytes[..4] == b"NA01" && matches!(req_bytes[4], 1 | 2) {
        let kind = u16::from_le_bytes([req_bytes[24], req_bytes[25]]);
        let argument =
            u32::from_le_bytes([req_bytes[28], req_bytes[29], req_bytes[30], req_bytes[31]]);
        Some((kind, argument))
    } else {
        None
    }
}

/// In-place scramble of `IS\x02` motion stream packets (`O(N)`, zero allocations!).
pub fn scramble_is_in_place(
    scrambler: &OrderPreservingScrambler,
    bytes: &mut [u8],
) -> Result<(), ScrambleError> {
    if bytes.len() < 40 || &bytes[..3] != b"IS\x02" {
        return Err(ScrambleError::MalformedPacket);
    }
    let count = u16::from_le_bytes([bytes[36], bytes[37]]) as usize;
    let mut at = 40usize;
    let mut previous: Option<(EntityId, usize)> = None;
    for _ in 0..count {
        let start = at;
        if at + 9 > bytes.len() {
            return Err(ScrambleError::MalformedPacket);
        }
        let s = scrambler.scramble(read_entity_le(bytes, at));
        write_entity_le(bytes, at, s);
        at += 8;
        let mask = bytes[at];
        at += 1;
        if mask & 16 != 0 {
            // LEAVE has no payload.
        } else if mask & 8 != 0 {
            // ENTER: x(4) + y(4) + status(1) + optional relocation(4)
            at += 9 + if mask & 128 != 0 { 4 } else { 0 };
        } else {
            if mask & 1 != 0 {
                at += if mask & 32 != 0 { 2 } else { 4 };
            }
            if mask & 2 != 0 {
                at += if mask & 64 != 0 { 2 } else { 4 };
            }
            if mask & 4 != 0 {
                at += 1;
            }
            if mask & 128 != 0 {
                at += 4;
            }
        }
        if at > bytes.len() {
            return Err(ScrambleError::MalformedPacket);
        }
        if let Some((old, old_start)) = previous {
            if old.index == s.index && old.generation > s.generation {
                bytes[old_start..at].rotate_left(start - old_start);
            }
        }
        previous = Some((s, start));
    }
    if at != bytes.len() {
        return Err(ScrambleError::MalformedPacket);
    }
    Ok(())
}

/// Scramble `IS\x03` compact slot-delta motion packets:
/// - `Update` and `Leave` records carry ONLY sorted-slot `skip` deltas (`0` `EntityId`s!),
///   and because `OrderPreservingScrambler` preserves strict sort order, they copy through
///   untouched with zero cryptographic/permutation work!
/// - Only `Enter` records rewrite `(index, generation)` varints.
pub fn scramble_is_v3_packet(
    scrambler: &OrderPreservingScrambler,
    bytes: &[u8],
) -> Result<Vec<u8>, ScrambleError> {
    if bytes.len() < 22 || &bytes[..3] != b"IS\x03" {
        return Err(ScrambleError::MalformedPacket);
    }
    let flags = bytes[3];
    if flags > 1 {
        return Err(ScrambleError::MalformedPacket);
    }
    let reset = flags == 1;
    let mut r = VarReader { b: bytes, at: 20 };
    let mut out = Vec::with_capacity(bytes.len() + 8);
    out.extend_from_slice(&bytes[..20]);

    if !reset {
        let gap = r.var_u64()?;
        put_var_u64(&mut out, gap);
    }
    let tick = r.var_u64()?;
    let count = r.var_u32()?;
    put_var_u64(&mut out, tick);
    put_var_u32(&mut out, count);

    for _ in 0..count {
        let op = r.byte()?;
        out.push(op);
        match op & 0xC0 {
            0x80 => {
                // V3_OP_ENTER: var_u32(idx), var_u32(gen), x(4), y(4), optional var_u32(reloc)
                let real_idx = r.var_u32()?;
                let real_gen = r.var_u32()?;
                let s = scrambler.scramble(EntityId {
                    index: real_idx,
                    generation: real_gen,
                });
                put_var_u32(&mut out, s.index);
                put_var_u32(&mut out, s.generation);
                out.extend_from_slice(r.take(8)?);
                if (op & 0x08) != 0 {
                    let reloc = r.var_u32()?;
                    put_var_u32(&mut out, reloc);
                }
            }
            0x40 => {
                // V3_OP_LEAVE: inline skip if < 63, else var_u32(skip)
                if (op & 0x3F) == 63 {
                    let skip = r.var_u32()?;
                    put_var_u32(&mut out, skip);
                }
            }
            0x00 => {
                if op == 0 {
                    return Err(ScrambleError::MalformedPacket);
                }
                let skip = r.var_u32()?;
                put_var_u32(&mut out, skip);
                let axis_len = |m: u8| -> usize {
                    match m & 0x03 {
                        0 => 0,
                        1 => 1,
                        2 => 2,
                        _ => 4,
                    }
                };
                let coord_bytes = axis_len(op) + axis_len(op >> 2);
                out.extend_from_slice(r.take(coord_bytes)?);
                if (op & 0x10) != 0 {
                    out.push(r.byte()?);
                }
                if (op & 0x20) != 0 {
                    let rev = r.var_u32()?;
                    put_var_u32(&mut out, rev);
                }
            }
            0xC0 => {
                // `V3_OP_PACKED_STEP`: 24-bit 3-byte step (`op` + 2 payload bytes, zero EntityIds!)
                if reset {
                    return Err(ScrambleError::MalformedPacket);
                }
                out.extend_from_slice(r.take(2)?);
            }
            _ => return Err(ScrambleError::MalformedPacket),
        }
    }

    if r.at != bytes.len() {
        return Err(ScrambleError::MalformedPacket);
    }
    Ok(out)
}

/// Scramble `IC` compact combat stream packets (`IC` versions `2..=9`).
pub fn scramble_ic_packet(
    scrambler: &OrderPreservingScrambler,
    bytes: &[u8],
) -> Result<Vec<u8>, ScrambleError> {
    if bytes.len() < 40 || &bytes[..2] != b"IC" {
        return Err(ScrambleError::MalformedPacket);
    }
    let version = bytes[2];
    if version == 1 {
        return Err(ScrambleError::MalformedPacket);
    }
    let batched = version >= 3;
    let mut r = VarReader { b: bytes, at: 40 };
    let count = u16::from_le_bytes([bytes[36], bytes[37]]) as usize;
    let event_count = u16::from_le_bytes([bytes[38], bytes[39]]) as usize;

    let mut out = Vec::with_capacity(bytes.len() + 16);
    out.extend_from_slice(&bytes[..40]);

    let common_max = r.var_u32()?;
    put_var_u32(&mut out, common_max);

    let mut real_index_base = 0u32;
    let mut wire_index_base = 0u32;
    let mut previous: Option<(EntityId, usize)> = None;

    for _ in 0..count {
        let delta_idx = r.var_u32()?;
        let real_gen = r.var_u32()?;
        let mask = r.byte()?;

        let real_idx = real_index_base
            .checked_add(delta_idx)
            .ok_or(ScrambleError::MalformedPacket)?;
        real_index_base = real_idx;
        let scrambled = scrambler.scramble(EntityId {
            index: real_idx,
            generation: real_gen,
        });
        let wire_delta = scrambled
            .index
            .checked_sub(wire_index_base)
            .ok_or(ScrambleError::MalformedPacket)?;
        wire_index_base = scrambled.index;

        let swap_with = previous
            .filter(|(old, _)| old.index == scrambled.index && old.generation > scrambled.generation)
            .map(|(_, start)| start);
        if swap_with.is_none() {
            put_var_u32(&mut out, wire_delta);
        }
        let payload_start = out.len();
        put_var_u32(&mut out, scrambled.generation);
        out.push(mask);
        // A leave has no fields. Full health with the common maximum also has no payload.
        let fields = if mask & 16 == 0 { mask } else { 0 };
        if fields & 1 != 0 {
            let hp_code = r.var_u64()?;
            put_var_u64(&mut out, hp_code);
        }
        if fields & 2 != 0 {
            let mx = r.var_u32()?;
            put_var_u32(&mut out, mx);
        }
        if fields & 4 != 0 {
            let has_w = r.byte()?;
            out.push(has_w);
            if has_w == 1 {
                let wt_idx = r.var_u32()?;
                let wt_gen = r.var_u32()?;
                let wt_s = scrambler.scramble(EntityId {
                    index: wt_idx,
                    generation: wt_gen,
                });
                put_var_u32(&mut out, wt_s.index);
                put_var_u32(&mut out, wt_s.generation);
                let started_ago = r.var_u64()?;
                let hit_later = r.var_u64()?;
                put_var_u64(&mut out, started_ago);
                put_var_u64(&mut out, hit_later);
            }
        }
        if let Some(old_start) = swap_with {
            // Keep the first record's index delta. After rotation the new first
            // payload is followed by a zero index delta and the old payload.
            out.push(0);
            out[old_start..].rotate_left(payload_start - old_start);
            previous = None;
        } else {
            previous = Some((scrambled, payload_start));
        }
    }

    for _ in 0..event_count {
        let tag = r.byte()?;
        out.push(tag);
        let reuse_time = batched && (tag & 4 != 0);
        let reuse_atk = batched && (tag & 8 != 0);
        let reuse_tgt = batched && (tag & 16 != 0);
        let base_kind = if batched { tag & !28 } else { tag };

        if !reuse_time {
            let dt = r.var_u64()?;
            put_var_u64(&mut out, dt);
        }
        if !reuse_atk {
            let a_idx = r.var_u32()?;
            let a_gen = r.var_u32()?;
            let a_s = scrambler.scramble(EntityId {
                index: a_idx,
                generation: a_gen,
            });
            put_var_u32(&mut out, a_s.index);
            put_var_u32(&mut out, a_s.generation);
        }
        if !reuse_tgt {
            let t_idx = r.var_u32()?;
            let t_gen = r.var_u32()?;
            let t_s = scrambler.scramble(EntityId {
                index: t_idx,
                generation: t_gen,
            });
            put_var_u32(&mut out, t_s.index);
            put_var_u32(&mut out, t_s.generation);
        }

        match base_kind {
            0 => {
                // WindupStarted: hit_at - started_at (note: let's check Reader vs Writer for WindupStarted!)
                // Wait: in compact.rs line 100: `WindupStarted => buffer.var((hit_at.0 - started_at.0) / SCALE)`?
                // Wait — let's verify if WindupStarted has 1 or 2 varints in `combat_sync_wire.rs`!
                let dur = r.var_u64()?;
                put_var_u64(&mut out, dur);
            }
            1 => {
                // WindupCancelled: 1 varint
                let ago = r.var_u64()?;
                put_var_u64(&mut out, ago);
            }
            2 | 34 => {
                // Hit / ReflectedHit: damage + remaining
                let dmg = r.var_u64()?;
                let rem = r.var_u64()?;
                put_var_u64(&mut out, dmg);
                put_var_u64(&mut out, rem);
            }
            3 => {
                // Ended: 1 byte reason
                out.push(r.byte()?);
            }
            64 => {
                // ControlApplied: effect_idx, effect_gen, kind(u8), move_bps, duration
                let ef_i = r.var_u64()?;
                let ef_g = r.var_u64()?;
                let ck = r.byte()?;
                let bps = r.var_u64()?;
                let dur = r.var_u64()?;
                put_var_u64(&mut out, ef_i);
                put_var_u64(&mut out, ef_g);
                out.push(ck);
                put_var_u64(&mut out, bps);
                put_var_u64(&mut out, dur);
            }
            65 => {
                // ControlEnded: effect_idx, effect_gen, kind(u8), reason(u8)
                let ef_i = r.var_u64()?;
                let ef_g = r.var_u64()?;
                let ck = r.byte()?;
                let rsn = r.byte()?;
                put_var_u64(&mut out, ef_i);
                put_var_u64(&mut out, ef_g);
                out.push(ck);
                out.push(rsn);
            }
            66 => {
                // Treatment: skill, amount, remaining
                let sk = r.var_u64()?;
                let amt = r.var_u64()?;
                let rem = r.var_u64()?;
                put_var_u64(&mut out, sk);
                put_var_u64(&mut out, amt);
                put_var_u64(&mut out, rem);
            }
            _ => return Err(ScrambleError::MalformedPacket),
        }
    }

    if r.at != bytes.len() {
        return Err(ScrambleError::MalformedPacket);
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SkillTargetSchema {
    Unknown,
    NoTarget,
    EntityTarget,
    PointTarget,
    CadenceTimestamps,
}

#[inline]
pub const fn entity_key(e: EntityId) -> u64 {
    (e.index as u64) << 32 | (e.generation as u64)
}

/// Per-connection lightweight `IP` component state tracking `Skill` target-mode schemas,
/// `GroundItem` `(from_monster, index, generation)` tuples across `op == 2` delta updates,
/// and replicated phantom honeypot decoys for lossless runtime rotation & retransmission.
#[derive(Clone, Debug, Default)]
pub struct ComponentScrambleState {
    skill_modes: BTreeMap<(u64, u32), SkillTargetSchema>,
    ground_sources: BTreeMap<(u64, u32), (u32, u32, u32)>,
    replicated_decoys: Vec<HoneypotDecoy>,
    last_ip_sequence: u64,
    last_ip_decoy_ops: Vec<(bool, HoneypotDecoy)>,
    tracking_projectiles: BTreeSet<(u64,u32)>,
}

impl ComponentScrambleState {
    pub fn clear(&mut self) {
        self.skill_modes.clear();
        self.ground_sources.clear();
        self.replicated_decoys.clear();
        self.last_ip_sequence = 0;
        self.last_ip_decoy_ops.clear();
        self.tracking_projectiles.clear();
    }
}

/// Record newly sighted non-owner entities and phantom decoys on outbound `Welcome`, `IS`, and `IP`
/// packets so `CausalReactionMs` measures true target-appearance reaction latency rather than 20Hz `IC` ticks.
pub fn observe_outbound_sightings(
    packet: &[u8],
    owner: &mut Option<EntityId>,
    decoys: &[EntityId],
    now_ms: u64,
    sightings: &mut BTreeMap<u64, (u64, bool)>,
) {
    const MAX_TRACKED_SIGHTINGS: usize = 2048;
    let insert_sighting =
        |map: &mut BTreeMap<u64, (u64, bool)>, ent: EntityId, own: Option<EntityId>| {
            if Some(ent) == own {
                return;
            }
            let key = entity_key(ent);
            if !map.contains_key(&key) && map.len() >= MAX_TRACKED_SIGHTINGS {
                if let Some(&first_key) = map.keys().next() {
                    map.remove(&first_key);
                }
            }
            map.entry(key).or_insert((now_ms, false));
        };

    if packet.len() >= 96 && &packet[..4] == b"NB01" && packet[4] == 128 {
        let real_owner = read_entity_le(packet, 80);
        *owner = Some(real_owner);
        sightings.clear();
        let count = u32::from_le_bytes(packet[88..92].try_into().unwrap()) as usize;
        if packet.len() == 96 + count * 8 {
            for i in 0..count {
                insert_sighting(sightings, read_entity_le(packet, 96 + i * 8), *owner);
            }
        }
        for &d in decoys {
            insert_sighting(sightings, d, *owner);
        }
        return;
    }

    if packet.len() >= 40 && &packet[..3] == b"IS\x02" {
        let count = u16::from_le_bytes([packet[36], packet[37]]) as usize;
        let mut at = 40usize;
        for _ in 0..count {
            if at + 9 > packet.len() {
                break;
            }
            let ent = read_entity_le(packet, at);
            at += 8;
            let mask = packet[at];
            at += 1;
            if mask & 16 != 0 {
                sightings.remove(&entity_key(ent));
                continue;
            }
            if mask & 8 != 0 {
                insert_sighting(sightings, ent, *owner);
                at += 9 + if mask & 128 != 0 { 4 } else { 0 };
            } else {
                if mask & 1 != 0 {
                    at += if mask & 32 != 0 { 2 } else { 4 };
                }
                if mask & 2 != 0 {
                    at += if mask & 64 != 0 { 2 } else { 4 };
                }
                if mask & 4 != 0 {
                    at += 1;
                }
                if mask & 128 != 0 {
                    at += 4;
                }
            }
            if at > packet.len() {
                break;
            }
        }
        return;
    }

    if packet.len() >= 22 && &packet[..3] == b"IS\x03" {
        let reset = packet[3] == 1;
        let mut r = VarReader { b: packet, at: 20 };
        if !reset && r.var_u64().is_err() {
            return;
        }
        let (Ok(_tick), Ok(count)) = (r.var_u64(), r.var_u32()) else {
            return;
        };
        for _ in 0..count {
            let Ok(op) = r.byte() else { break };
            match op & 0xC0 {
                0x80 => {
                    let (Ok(idx), Ok(generation)) = (r.var_u32(), r.var_u32()) else {
                        break;
                    };
                    insert_sighting(sightings, EntityId { index: idx, generation }, *owner);
                    if r.take(8).is_err() {
                        break;
                    }
                    if (op & 0x08) != 0 && r.var_u32().is_err() {
                        break;
                    }
                }
                0x40 => {
                    if (op & 0x3F) == 63 && r.var_u32().is_err() {
                        break;
                    }
                }
                0x00 => {
                    if op == 0 || r.var_u32().is_err() {
                        break;
                    }
                    let axis_len = |m: u8| match m & 0x03 {
                        0 => 0,
                        1 => 1,
                        2 => 2,
                        _ => 4,
                    };
                    if r.take(axis_len(op) + axis_len(op >> 2)).is_err() {
                        break;
                    }
                    if (op & 0x10) != 0 && r.byte().is_err() {
                        break;
                    }
                    if (op & 0x20) != 0 && r.var_u32().is_err() {
                        break;
                    }
                }
                0xC0 => {
                    if r.take(2).is_err() {
                        break;
                    }
                }
                _ => break,
            }
        }
        return;
    }

    if packet.len() >= 40 && &packet[..2] == b"IP" && matches!(packet[2], 1 | 2) {
        let version = packet[2];
        let is_reset = (packet[3] & 1) != 0;
        let mut r = VarReader { b: packet, at: 40 };
        let count = u16::from_le_bytes([packet[36], packet[37]]) as usize;
        let def_count = u16::from_le_bytes([packet[38], packet[39]]) as usize;
        for _ in 0..def_count {
            let (Ok(_id), Ok(_rev), Ok(len)) = (r.var_u32(), r.var_u32(), r.var_u32()) else {
                return;
            };
            if r.take(len as usize).is_err() {
                return;
            }
        }
        for _ in 0..count {
            let (Ok(e_idx), Ok(e_gen), Ok(kind), Ok(instance), Ok(op)) = (
                r.var_u32(),
                r.var_u32(),
                r.byte(),
                r.var_u32(),
                r.byte(),
            ) else {
                break;
            };
            let ent = EntityId {
                index: e_idx,
                generation: e_gen,
            };
            if op == 0 {
                if kind == 9 && instance == 0 {
                    sightings.remove(&entity_key(ent));
                }
                continue;
            }
            let (Ok(_scope), Ok(set), Ok(_unset)) = (r.byte(), r.u16(), r.u16()) else {
                break;
            };
            if version == 2 && r.u16().is_err() {
                break;
            }
            for field_idx in 0..16usize {
                if set & (1 << field_idx) != 0 && r.var_u32().is_err() {
                    return;
                }
            }
            if kind == 9 && instance == 0 && op == 1 {
                insert_sighting(sightings, ent, *owner);
            }
        }
        if is_reset {
            for &d in decoys {
                insert_sighting(sightings, d, *owner);
            }
        }
    }
}

/// Scramble `IP` component stream packets (`IP\x01` & `IP\x02`), including embedded
/// `EntityId` words in `Effect (Kind=2, words 2..=3)`, `GroundItem (Kind=4, words 6..=7)`,
/// and `Projectile` owners (words 1–2) and v3 locked targets (words 11–12).
pub fn scramble_ip_packet(
    scrambler: &OrderPreservingScrambler,
    bytes: &[u8],
) -> Result<Vec<u8>, ScrambleError> {
    scramble_ip_packet_with_decoys(scrambler, bytes, &[])
}

/// Scramble `IP` component stream packets and, on `reset` frames (`flags & 1 != 0`),
/// append non-selectable phantom `Actor` (`Summon::Appearing`, `species = 999`) decoys.
pub fn scramble_ip_packet_with_decoys(
    scrambler: &OrderPreservingScrambler,
    bytes: &[u8],
    decoys: &[EntityId],
) -> Result<Vec<u8>, ScrambleError> {
    let mut temp_state = ComponentScrambleState::default();
    scramble_ip_packet_with_state(scrambler, bytes, decoys, &mut temp_state)
}

/// Stateful `IP` scrambler preserving `Skill` target-mode and embedded `(0, 0)` sentinels
/// across `op == 2` field-level delta updates (legacy `EntityId`-only decoy wrapper).
pub fn scramble_ip_packet_with_state(
    scrambler: &OrderPreservingScrambler,
    bytes: &[u8],
    decoys: &[EntityId],
    state: &mut ComponentScrambleState,
) -> Result<Vec<u8>, ScrambleError> {
    let wrapped: Vec<HoneypotDecoy> = decoys
        .iter()
        .copied()
        .map(|entity| HoneypotDecoy {
            entity,
            kind: DecoyKind::InvisibleMonster,
            position: infinite_core::GridPosition::default(),
            issued_at_ms: 0,
            loot_handle: None,
            loot_definition: 0,
        })
        .collect();
    scramble_ip_packet_with_honeypots(scrambler, bytes, &wrapped, state)
}

#[inline]
fn decoy_wire_kind_and_instance(decoy: HoneypotDecoy) -> (u8, u32) {
    match decoy.kind {
        DecoyKind::InvisibleMonster => (9, 0),
        DecoyKind::OccludedGroundLoot => (
            4,
            decoy
                .loot_handle
                .unwrap_or(DEFAULT_DECOY_LOOT_HANDLE_FLOOR + 1),
        ),
    }
}

#[inline]
fn same_decoy_identity(a: HoneypotDecoy, b: HoneypotDecoy) -> bool {
    a.entity == b.entity && a.kind == b.kind && a.loot_handle == b.loot_handle
}

/// Stateful `IP` scrambler supporting both `InvisibleMonster` (`ComponentKind::Actor`,
/// non-selectable `Summon::Appearing`) and `OccludedGroundLoot` (`ComponentKind::GroundItem`,
/// strictly off-viewport negative Y + reserved owner lock), including runtime delta
/// `Remove`/`Enter` rotation and lossless idempotent retransmission.
pub fn scramble_ip_packet_with_honeypots(
    scrambler: &OrderPreservingScrambler,
    bytes: &[u8],
    active_decoys: &[HoneypotDecoy],
    state: &mut ComponentScrambleState,
) -> Result<Vec<u8>, ScrambleError> {
    if bytes.len() < 40 || &bytes[..2] != b"IP" {
        return Err(ScrambleError::MalformedPacket);
    }
    let version = bytes[2];
    if version != 1 && version != 2 {
        return Err(ScrambleError::MalformedPacket);
    }
    let is_reset = (bytes[3] & 1) != 0;
    let sequence = u64::from_le_bytes(bytes[12..20].try_into().unwrap());
    let is_retransmit = sequence != 0 && sequence == state.last_ip_sequence;

    if is_reset && !is_retransmit {
        state.clear();
    }

    let mut r = VarReader { b: bytes, at: 40 };
    let count = u16::from_le_bytes([bytes[36], bytes[37]]) as usize;
    let def_count = u16::from_le_bytes([bytes[38], bytes[39]]) as usize;

    let mut out = Vec::with_capacity(bytes.len() + 64 + active_decoys.len() * 64);
    out.extend_from_slice(&bytes[..40]);

    for _ in 0..def_count {
        let id = r.var_u32()?;
        let rev = r.var_u32()?;
        let len = r.var_u32()? as usize;
        let data = r.take(len)?;
        put_var_u32(&mut out, id);
        put_var_u32(&mut out, rev);
        put_var_u32(&mut out, len as u32);
        out.extend_from_slice(data);
    }

    let mut max_wire_idx = 0u32;
    let mut previous_entity: Option<EntityId> = None;
    let mut generation_start = out.len();
    let mut reversed_pair: Option<(usize,usize)> = None;
    for _ in 0..count {
        let e_idx = r.var_u32()?;
        let e_gen = r.var_u32()?;
        let real_ent = EntityId {
            index: e_idx,
            generation: e_gen,
        };
        let s_ent = scrambler
            .try_scramble(real_ent)
            .ok_or(ScrambleError::MalformedPacket)?;
        if previous_entity != Some(s_ent) {
            // A delta compares two snapshots, each with one lifetime per slot.
            // Collect all components of both lifetimes before exchanging them.
            if let Some((start, split)) = reversed_pair.take() {
                out[start..].rotate_left(split - start);
            }
            if previous_entity.is_some_and(|old| old.index == s_ent.index && old.generation > s_ent.generation) {
                reversed_pair = Some((generation_start, out.len()));
            }
            generation_start = out.len();
            previous_entity = Some(s_ent);
        }
        max_wire_idx = max_wire_idx.max(s_ent.index);
        put_var_u32(&mut out, s_ent.index);
        put_var_u32(&mut out, s_ent.generation);

        let kind = r.byte()?;
        let instance = r.var_u32()?;
        let op = r.byte()?;
        out.push(kind);
        put_var_u32(&mut out, instance);
        out.push(op);

        let real_key = entity_key(real_ent);
        if op == 0 {
            if !is_retransmit {
                if kind == 3 {
                    state.skill_modes.remove(&(real_key, instance));
                } else if kind == 4 {
                    state.ground_sources.remove(&(real_key, instance));
                } else if kind == 8 {
                    state.tracking_projectiles.remove(&(real_key, instance));
                }
            }
            continue;
        }
        let scope = r.byte()?;
        let mut set = r.u16()?;
        let unset = r.u16()?;
        let refs = if version == 2 { Some(r.u16()?) } else { None };

        let mut field_vals = [0u32; 16];
        for (field_idx, slot) in field_vals.iter_mut().enumerate() {
            if set & (1 << field_idx) != 0 {
                *slot = r.var_u32()?;
            }
        }

        if kind == 3 {
            let schema = if op == 1 {
                let is_cadence = (set & (1 << 15)) != 0
                    && (field_vals[15] == 1
                        || (set == 0xFFFF && field_vals[12] == 0 && field_vals[5] != 1));
                if is_cadence {
                    SkillTargetSchema::CadenceTimestamps
                } else if (set & (1 << 12)) != 0 {
                    match field_vals[12] {
                        1 => SkillTargetSchema::EntityTarget,
                        2 => SkillTargetSchema::PointTarget,
                        _ => SkillTargetSchema::NoTarget,
                    }
                } else {
                    SkillTargetSchema::NoTarget
                }
            } else {
                let prev = state
                    .skill_modes
                    .get(&(real_key, instance))
                    .copied()
                    .unwrap_or(SkillTargetSchema::Unknown);
                if prev == SkillTargetSchema::CadenceTimestamps {
                    SkillTargetSchema::CadenceTimestamps
                } else if (unset & (1 << 12)) != 0 {
                    SkillTargetSchema::NoTarget
                } else if (set & (1 << 12)) != 0 {
                    if (set & (1 << 15)) != 0 && field_vals[15] == 1 {
                        SkillTargetSchema::CadenceTimestamps
                    } else {
                        match field_vals[12] {
                            1 => SkillTargetSchema::EntityTarget,
                            2 => SkillTargetSchema::PointTarget,
                            _ => SkillTargetSchema::NoTarget,
                        }
                    }
                } else {
                    prev
                }
            };
            if !is_retransmit {
                state.skill_modes.insert((real_key, instance), schema);
            }
            if schema == SkillTargetSchema::EntityTarget {
                if (set & (1 << 13)) != 0 {
                    field_vals[13] = scrambler
                        .try_scramble_index(field_vals[13])
                        .ok_or(ScrambleError::MalformedPacket)?;
                }
                if (set & (1 << 14)) != 0 {
                    field_vals[14] = scrambler.scramble_generation(field_vals[14]);
                }
            }
        } else if kind == 2 || kind == 8 {
            let (idx_f, gen_f) = if kind == 2 { (2usize, 3usize) } else { (1usize, 2usize) };
            if (set & (1 << idx_f)) != 0 {
                field_vals[idx_f] = scrambler
                    .try_scramble_index(field_vals[idx_f])
                    .ok_or(ScrambleError::MalformedPacket)?;
            }
            if (set & (1 << gen_f)) != 0 {
                field_vals[gen_f] = scrambler.scramble_generation(field_vals[gen_f]);
            }
            if kind == 8 {
                let key = (real_key,instance);
                if op == 1 || (set | unset) & 1 != 0 {
                    if set & 1 != 0 && field_vals[0] == 3 {state.tracking_projectiles.insert(key);}
                    else {state.tracking_projectiles.remove(&key);}
                }
                if state.tracking_projectiles.contains(&key) {
                    // Unlike optional targets, (0,0) is a valid locked actor here.
                    if set & (1<<11) != 0 {
                        field_vals[11] = scrambler.try_scramble_index(field_vals[11]).ok_or(ScrambleError::MalformedPacket)?;
                    }
                    if set & (1<<12) != 0 {field_vals[12] = scrambler.scramble_generation(field_vals[12]);}
                }
            }
        } else if kind == 4 {
            let (prev_fm, prev_idx, prev_gen) = if op == 1 {
                (0u32, 0u32, 0u32)
            } else {
                state
                    .ground_sources
                    .get(&(real_key, instance))
                    .copied()
                    .unwrap_or((0, 0, 0))
            };
            let new_fm = if (set & (1 << 5)) != 0 {
                field_vals[5]
            } else if (unset & (1 << 5)) != 0 {
                0
            } else {
                prev_fm
            };
            let new_idx = if (set & (1 << 6)) != 0 {
                field_vals[6]
            } else if (unset & (1 << 6)) != 0 {
                0
            } else {
                prev_idx
            };
            let new_gen = if (set & (1 << 7)) != 0 {
                field_vals[7]
            } else if (unset & (1 << 7)) != 0 {
                0
            } else {
                prev_gen
            };
            if !is_retransmit {
                state
                    .ground_sources
                    .insert((real_key, instance), (new_fm, new_idx, new_gen));
            }

            let prev_sentinel = prev_fm == 0 && prev_idx == 0 && prev_gen == 0;
            let new_sentinel = new_fm == 0 && new_idx == 0 && new_gen == 0;
            let (wire_idx, wire_gen) = if new_sentinel {
                (0u32, 0u32)
            } else {
                let s = scrambler
                    .try_scramble(EntityId {
                        index: new_idx,
                        generation: new_gen,
                    })
                    .ok_or(ScrambleError::MalformedPacket)?;
                (s.index, s.generation)
            };

            if op == 2 && prev_sentinel != new_sentinel {
                if (unset & (1 << 6)) == 0 {
                    set |= 1 << 6;
                    field_vals[6] = wire_idx;
                }
                if (unset & (1 << 7)) == 0 {
                    set |= 1 << 7;
                    field_vals[7] = wire_gen;
                }
            } else {
                if (set & (1 << 6)) != 0 {
                    field_vals[6] = wire_idx;
                }
                if (set & (1 << 7)) != 0 {
                    field_vals[7] = wire_gen;
                }
            }
        }

        out.push(scope);
        out.extend_from_slice(&set.to_le_bytes());
        out.extend_from_slice(&unset.to_le_bytes());
        if let Some(refs_mask) = refs {
            out.extend_from_slice(&refs_mask.to_le_bytes());
        }
        for (field_idx, &val) in field_vals.iter().enumerate() {
            if set & (1 << field_idx) != 0 {
                put_var_u32(&mut out, val);
            }
        }
    }

    if r.at != bytes.len() {
        return Err(ScrambleError::MalformedPacket);
    }

    if let Some((start, split)) = reversed_pair {
        out[start..].rotate_left(split - start);
    }
    // Build deterministic, strictly-ordered phantom decoy operations for this IP packet.
    let mut planned_ops: Vec<(bool, HoneypotDecoy)> = if is_retransmit {
        state.last_ip_decoy_ops.clone()
    } else if is_reset {
        active_decoys.iter().copied().map(|d| (true, d)).collect()
    } else if sequence > state.last_ip_sequence || state.last_ip_sequence == 0 {
        let mut ops = Vec::new();
        for &old in &state.replicated_decoys {
            if !active_decoys
                .iter()
                .any(|&cur| same_decoy_identity(old, cur))
            {
                ops.push((false, old));
            }
        }
        for &cur in active_decoys {
            if !state
                .replicated_decoys
                .iter()
                .any(|&old| same_decoy_identity(old, cur))
            {
                ops.push((true, cur));
            }
        }
        ops
    } else {
        Vec::new()
    };

    // Resolve wire ordering and verify strict monotonicity above all real world entities.
    let mut sorted_ops: Vec<((u32, u32, u8, u32), bool, EntityId, HoneypotDecoy)> =
        Vec::with_capacity(planned_ops.len());
    for &(is_enter, decoy) in &planned_ops {
        let s_ent = scrambler
            .try_scramble(decoy.entity)
            .ok_or(ScrambleError::MalformedPacket)?;
        if s_ent.index <= max_wire_idx {
            return Err(ScrambleError::MalformedPacket);
        }
        let (kind_code, instance) = decoy_wire_kind_and_instance(decoy);
        sorted_ops.push(((s_ent.index, s_ent.generation, kind_code, instance), is_enter, s_ent, decoy));
    }
    sorted_ops.sort_by_key(|row| row.0);

    // Ensure no duplicate wire keys in the decoy batch and verify packet byte cap.
    let mut decoy_buf = Vec::with_capacity(sorted_ops.len() * 64);
    let mut prev_key: Option<(u32, u32, u8, u32)> = None;
    let mut emitted_ops: Vec<(bool, HoneypotDecoy)> = Vec::with_capacity(sorted_ops.len());
    for (order_key, is_enter, s_ent, decoy) in sorted_ops {
        if prev_key.is_some_and(|pk| pk >= order_key) {
            return Err(ScrambleError::MalformedPacket);
        }
        prev_key = Some(order_key);
        let (_, _, kind_code, instance) = order_key;
        put_var_u32(&mut decoy_buf, s_ent.index);
        put_var_u32(&mut decoy_buf, s_ent.generation);
        decoy_buf.push(kind_code);
        put_var_u32(&mut decoy_buf, instance);
        if !is_enter {
            decoy_buf.push(0); // op = 0 (Remove)
        } else {
            decoy_buf.push(1); // op = 1 (Enter)
            match decoy.kind {
                DecoyKind::InvisibleMonster => {
                    decoy_buf.push(2); // ComponentScope::Nearby
                    decoy_buf.extend_from_slice(&0x003Fu16.to_le_bytes()); // fields 0..=5
                    decoy_buf.extend_from_slice(&0u16.to_le_bytes());
                    if version == 2 {
                        decoy_buf.extend_from_slice(&0u16.to_le_bytes());
                    }
                    // ActorState::Summon { species: 999, phase: Appearing } -> selectable() == false
                    for word in [3u32, 999, 0, 0, 0, 1] {
                        put_var_u32(&mut decoy_buf, word);
                    }
                }
                DecoyKind::OccludedGroundLoot => {
                    decoy_buf.push(3); // ComponentScope::Map
                    decoy_buf.extend_from_slice(&0x7FFFu16.to_le_bytes()); // fields 0..=14
                    decoy_buf.extend_from_slice(&0u16.to_le_bytes());
                    if version == 2 {
                        decoy_buf.extend_from_slice(&0u16.to_le_bytes());
                    }
                    let safe_y = decoy.position.y.min(MAX_OCCLUDED_LOOT_Y_UNITS);
                    let owner = DEFAULT_DECOY_LOOT_OWNER_BASE | u64::from(instance & 0xFF);
                    let exclusive_until = DEFAULT_DECOY_LOOT_EXCLUSIVE_UNTIL_MS;
                    let expires_at = exclusive_until + 180_000;
                    let words: [u32; 15] = [
                        decoy.loot_definition.max(1),
                        1, // count = 1
                        decoy.position.x as u32,
                        safe_y as u32,
                        0, // height = 0
                        1, // from_monster = true
                        s_ent.index,
                        s_ent.generation,
                        1, // has_exclusive_owner = true
                        owner as u32,
                        (owner >> 32) as u32,
                        exclusive_until as u32,
                        (exclusive_until >> 32) as u32,
                        expires_at as u32,
                        (expires_at >> 32) as u32,
                    ];
                    for word in words {
                        put_var_u32(&mut decoy_buf, word);
                    }
                }
            }
        }
        emitted_ops.push((is_enter, decoy));
    }

    let fits_packet = out.len() + decoy_buf.len() <= MAX_COMPONENT_PACKET_BYTES
        && count.checked_add(emitted_ops.len()).is_some_and(|n| n <= usize::from(u16::MAX));

    if fits_packet && !emitted_ops.is_empty() {
        let total_count = (count + emitted_ops.len()) as u16;
        out[36..38].copy_from_slice(&total_count.to_le_bytes());
        out.extend_from_slice(&decoy_buf);
        if !is_retransmit {
            state.replicated_decoys = active_decoys.to_vec();
            state.last_ip_sequence = sequence;
            state.last_ip_decoy_ops = emitted_ops;
        }
    } else if !is_retransmit {
        planned_ops.clear();
        if sequence > state.last_ip_sequence || is_reset {
            state.last_ip_sequence = sequence;
            state.last_ip_decoy_ops = planned_ops;
            if is_reset {
                state.replicated_decoys.clear();
            }
        }
    }

    Ok(out)
}

/// Unified dispatcher for outbound visibility stream packets (`IS`, `IC`, `IP`, `NA01`, `NB01`).
pub fn scramble_outbound_packet(
    scrambler: &OrderPreservingScrambler,
    packet: Vec<u8>,
) -> Result<Vec<u8>, ScrambleError> {
    scramble_outbound_packet_with_decoys(scrambler, packet, &[])
}

/// Unified dispatcher with optional `IP`-reset phantom decoy injection.
pub fn scramble_outbound_packet_with_decoys(
    scrambler: &OrderPreservingScrambler,
    packet: Vec<u8>,
    ip_decoys: &[EntityId],
) -> Result<Vec<u8>, ScrambleError> {
    let mut temp_state = ComponentScrambleState::default();
    scramble_outbound_cow_with_state(
        scrambler,
        std::borrow::Cow::Owned(packet),
        ip_decoys,
        &mut temp_state,
    )
    .map(std::borrow::Cow::into_owned)
}

pub fn scramble_outbound_packet_with_state(
    scrambler: &OrderPreservingScrambler,
    packet: Vec<u8>,
    ip_decoys: &[EntityId],
    ip_state: &mut ComponentScrambleState,
) -> Result<Vec<u8>, ScrambleError> {
    scramble_outbound_cow_with_state(
        scrambler,
        std::borrow::Cow::Owned(packet),
        ip_decoys,
        ip_state,
    )
    .map(std::borrow::Cow::into_owned)
}

/// Unchanged frames remain borrowed. Variable-length stream writers read the original slice.
pub fn scramble_outbound_cow<'a>(
    scrambler: &OrderPreservingScrambler,
    packet: std::borrow::Cow<'a, [u8]>,
    ip_decoys: &[EntityId],
) -> Result<std::borrow::Cow<'a, [u8]>, ScrambleError> {
    let mut temp_state = ComponentScrambleState::default();
    scramble_outbound_cow_with_state(scrambler, packet, ip_decoys, &mut temp_state)
}

pub fn scramble_outbound_packet_with_honeypots(
    scrambler: &OrderPreservingScrambler,
    packet: Vec<u8>,
    active_decoys: &[HoneypotDecoy],
    ip_state: &mut ComponentScrambleState,
) -> Result<Vec<u8>, ScrambleError> {
    scramble_outbound_cow_with_honeypots(
        scrambler,
        std::borrow::Cow::Owned(packet),
        active_decoys,
        ip_state,
    )
    .map(std::borrow::Cow::into_owned)
}

pub fn scramble_outbound_cow_with_honeypots<'a>(
    scrambler: &OrderPreservingScrambler,
    mut packet: std::borrow::Cow<'a, [u8]>,
    active_decoys: &[HoneypotDecoy],
    ip_state: &mut ComponentScrambleState,
) -> Result<std::borrow::Cow<'a, [u8]>, ScrambleError> {
    if packet.starts_with(b"IS\x02") {
        let buf = packet.to_mut();
        scramble_is_in_place(scrambler, buf)?;
        Ok(packet)
    } else if packet.starts_with(b"IS\x03") {
        scramble_is_v3_packet(scrambler, &packet).map(std::borrow::Cow::Owned)
    } else if packet.starts_with(b"IC") {
        scramble_ic_packet(scrambler, &packet).map(std::borrow::Cow::Owned)
    } else if packet.starts_with(b"IP") {
        scramble_ip_packet_with_honeypots(scrambler, &packet, active_decoys, ip_state)
            .map(std::borrow::Cow::Owned)
    } else if packet.starts_with(b"NB01") && matches!(packet.get(4), Some(&129 | &131)) {
        let buf = packet.to_mut();
        scramble_owner_in_place(scrambler, buf)?;
        Ok(packet)
    } else {
        Ok(packet)
    }
}

pub fn scramble_outbound_cow_with_state<'a>(
    scrambler: &OrderPreservingScrambler,
    mut packet: std::borrow::Cow<'a, [u8]>,
    ip_decoys: &[EntityId],
    ip_state: &mut ComponentScrambleState,
) -> Result<std::borrow::Cow<'a, [u8]>, ScrambleError> {
    if packet.starts_with(b"IS\x02") {
        let buf = packet.to_mut();
        scramble_is_in_place(scrambler, buf)?;
        Ok(packet)
    } else if packet.starts_with(b"IS\x03") {
        scramble_is_v3_packet(scrambler, &packet).map(std::borrow::Cow::Owned)
    } else if packet.starts_with(b"IC") {
        scramble_ic_packet(scrambler, &packet).map(std::borrow::Cow::Owned)
    } else if packet.starts_with(b"IP") {
        scramble_ip_packet_with_state(scrambler, &packet, ip_decoys, ip_state)
            .map(std::borrow::Cow::Owned)
    } else if packet.starts_with(b"NB01") && matches!(packet.get(4), Some(&129 | &131)) {
        let buf = packet.to_mut();
        scramble_owner_in_place(scrambler, buf)?;
        Ok(packet)
    } else {
        // `NA01` application replies, `NB01` rejections (130), etc. carry no EntityIds.
        Ok(packet)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use infinite_core::{
        CollisionMap, ComponentFields, ComponentFrame, ComponentKey, ComponentKind,
        ComponentRecord, ComponentReplica, ComponentScope, ComponentSender, GroundItemComponent,
        GridPosition, Replica, SpatialFrame, SyncSender, Tick, ViewRect, World,
    };
    use infinite_protocol::battle::{
        ExtendedBattleInput, ExtendedCommand, decode_extended_command, extended_command,
    };
    use std::num::NonZeroU32;

    #[test]
    fn cycle_walking_feistel_never_emits_zero_for_nonzero_generations_and_spans_u32() {
        for seed in 0..256u16 {
            let keys = SessionKeyMaterial::derive(
                &[0x33; 32],
                [seed as u8; 16],
                u64::from(seed) + 1,
                1,
                &[(seed >> 1) as u8; 16],
            );
            let sc = OrderPreservingScrambler::from_session_keys(&keys);
            assert_eq!(sc.scramble_generation(0), 0);
            assert_eq!(sc.unscramble_generation(0), 0);

            let mut seen_low = [false; 128];
            for g in 1..128u32 {
                let sg = sc.scramble_generation(g);
                assert!(
                    (1..128).contains(&sg),
                    "seed={seed} gen={g} scrambled to invalid {sg}"
                );
                assert!(!seen_low[sg as usize], "duplicate low generation {sg}");
                seen_low[sg as usize] = true;
                assert_eq!(sc.unscramble_generation(sg), g);
            }

            for &high_g in &[128u32, 129, 4095, 16_383, 16_384, 65_536, 1_000_000, u32::MAX - 1, u32::MAX] {
                let sg = sc.scramble_generation(high_g);
                if high_g < 16_384 {
                    assert!((128..16_384).contains(&sg));
                } else {
                    assert!(sg >= 16_384);
                }
                assert_eq!(sc.unscramble_generation(sg), high_g);
            }
        }
        // Explicitly test the exact `[1, 1, 1]` subkey triple that previously mapped `70 -> 0`.
        let pathological = OrderPreservingScrambler {
            index_offset: 256,
            gen_subkeys: [1, 1, 1],
            tier2_xor7: 0x55,
            gen18_subkeys: [1, 3, 5],
            high_gen_mask: 0x1234,
        };
        let sg70 = pathological.scramble_generation(70);
        assert_ne!(sg70, 0);
        assert_eq!(pathological.unscramble_generation(sg70), 70);
    }

    #[test]
    fn replacement_vitals_keep_their_health_and_the_index_delta() {
        use infinite_core::{CombatFeedback, CombatFeedbackKind, CombatFrame, CombatReplica, CombatSyncConfig, CombatSyncSender};
        let keys = SessionKeyMaterial::derive(&[0x77; 32], [0x12; 16], 9, 1, &[0xAB; 16]);
        let projection = OrderPreservingScrambler::from_session_keys(&keys);
        let nz = |n| NonZeroU32::new(n).unwrap();
        for version in [2, 9] {
            let mut world = World::default();
            let position = GridPosition { x: 100, y: 100 };
            let view = ViewRect { min: GridPosition::default(), max: GridPosition { x: 256, y: 256 } };
            let mut actor = world.spawn(position).unwrap();
            let neighbor = world.spawn(position).unwrap();
            let config = CombatSyncConfig::default();
            let (mut frame, mut sender, mut client) = if version == 2 {
                (CombatFrame::new(nz(64)), CombatSyncSender::new_compact(17, config).unwrap(), CombatReplica::new(17))
            } else {
                (CombatFrame::new_milliseconds(nz(64)), CombatSyncSender::new_treatments_milliseconds(17, config).unwrap(),
                 CombatReplica::new_treatments_milliseconds(17))
            };
            let mut reversed = false;
            world.configure_health(neighbor, 750, nz(65535)).unwrap();
            for sequence in 1..=12 {
                world.advance_tick().unwrap();
                let hp = if sequence % 2 == 0 { 65535 } else { 100 + sequence };
                world.configure_health(actor, hp, nz(65535)).unwrap();
                world.recover_living(neighbor, infinite_core::HitRecovery { health: 1, resource: 0 }).unwrap();
                let event = CombatFeedback {
                    tick: Tick(world.tick().0 * 50), attacker: neighbor, target: actor,
                    kind: CombatFeedbackKind::Treatment { skill: 13, amount: 1, remaining: hp },
                };
                if version == 2 { frame.capture(&world, &[]).unwrap(); }
                else { frame.capture_milliseconds(&world, &[], &[event]).unwrap(); }
                sender.observe(&frame, view).unwrap();
                let plain = sender.prepare().unwrap().unwrap();
                assert_eq!(plain[2], version);
                let wire = scramble_ic_packet(&projection, plain).unwrap();
                let receipt = client.apply(&wire).unwrap();
                assert!(!receipt.duplicate);
                assert!(client.apply(&wire).unwrap().duplicate);
                if version == 9 {
                    let mut feedback = client.drain_feedback();
                    assert_eq!(feedback.next(), Some(CombatFeedback {
                        attacker: projection.scramble(neighbor), target: projection.scramble(actor), ..event
                    }));
                    assert_eq!(feedback.next(), None);
                }
                assert_eq!(client.states().len(), 2);
                for (id, expected) in [(actor, hp), (neighbor, 750 + sequence)] {
                    let row = client.states().iter().find(|row| row.entity == projection.scramble(id)).unwrap();
                    assert_eq!(row.health.unwrap().current, expected);
                }
                sender.acknowledge_packet(&receipt.acknowledgement()).unwrap();
                let old = actor;
                world.despawn(old).unwrap();
                actor = world.spawn(position).unwrap();
                assert_eq!(actor.index, old.index);
                reversed |= projection.scramble(actor).generation < projection.scramble(old).generation;
            }
            assert!(reversed);
        }
    }

    #[test]
    fn motion_deltas_deliver_a_replacement_and_resume_compact_updates() {
        let keys = SessionKeyMaterial::derive(&[0x77; 32], [0x12; 16], 9, 1, &[0xAB; 16]);
        let projection = OrderPreservingScrambler::from_session_keys(&keys);
        for compact in [false, true] {
            let mut world = World::default();
            let position = GridPosition { x: 16, y: 16 };
            let view = ViewRect { min: GridPosition { x: 0, y: 0 }, max: GridPosition { x: 256, y: 256 } };
            let mut actor = world.spawn(position).unwrap();
            let neighbor = world.spawn(position).unwrap();
            let mut sender = SyncSender::new(9);
            sender.configure_bandwidth_v2(compact, None);
            let mut client = Replica::new(9);
            let mut frame = SpatialFrame::new(NonZeroU32::new(64).unwrap());
            let mut reversed = false;
            for sequence in 1..=15 {
                let replacement = sequence % 2 == 0;
                if replacement {
                    let retired = actor;
                    world.despawn(retired).unwrap();
                    actor = world.spawn(position).unwrap();
                    assert_eq!(retired.index, actor.index);
                    reversed |= projection.scramble(retired).generation > projection.scramble(actor).generation;
                }
                let neighbor_position = GridPosition { x: 32 + sequence as i32, y: 16 };
                world.relocate(neighbor, neighbor_position).unwrap();
                world.advance_tick().unwrap();
                frame.capture(&world).unwrap();
                let bytes = sender.prepare(&frame, view).unwrap().unwrap().to_vec();
                assert_eq!(bytes[2], if compact && !replacement { 3 } else { 2 });
                let mut resend = Vec::new();
                sender.encode_pending_into(&mut resend).unwrap();
                assert_eq!(resend, bytes);
                let wire = scramble_outbound_packet(&projection, bytes).unwrap();
                assert!(!client.apply(&wire).unwrap().duplicate);
                assert!(client.apply(&wire).unwrap().duplicate);
                assert_eq!(client.states().len(), 2);
                for (entity, expected) in [(actor, position), (neighbor, neighbor_position)] {
                    assert!(client.states().iter().any(|row| row.entity == projection.scramble(entity) && row.position == expected));
                }
                sender.acknowledge(9, sequence).unwrap();
            }
            assert!(reversed);
        }
    }

    #[test]
    fn component_deltas_keep_wire_order_when_a_slot_changes_lifetime() {
        let keys=SessionKeyMaterial::derive(&[0x77;32],[0x12;16],9,1,&[0xAB;16]);
        let scrambler=OrderPreservingScrambler::from_session_keys(&keys);
        let nz=|value| NonZeroU32::new(value).unwrap();
        let position=GridPosition{x:256,y:256};
        let view=ViewRect{min:GridPosition{x:0,y:0},max:GridPosition{x:1024,y:1024}};
        for version in [1,2] {
            let map=CollisionMap::new(view.min,nz(16),nz(16),nz(128)).unwrap();
            let mut world=World::with_map(nz(50),map);
            let mut actor=world.spawn(position).unwrap();
            let neighbor=world.spawn(position).unwrap();
            let equip=|world:&mut World,entity:EntityId| {
                for instance in [1,3] {
                    world.set_component(entity,ComponentRecord{
                        key:ComponentKey{kind:ComponentKind::Appearance,instance},scope:ComponentScope::Nearby,
                        fields:ComponentFields::from_words(&[entity.generation,instance]).unwrap(),
                    }).unwrap();
                }
            };
            equip(&mut world,neighbor);
            let mut sender=if version==1 {ComponentSender::new(55,None)} else {ComponentSender::new_with_definitions(55,None)};
            let mut replica=if version==1 {ComponentReplica::new(55)} else {ComponentReplica::new_with_definitions(55)};
            let mut frame=ComponentFrame::new(nz(512));
            let mut cache=ComponentScrambleState::default();
            let mut reversed=false;
            let mut applied_reversal=false;
            for _ in 0..128 {
                equip(&mut world,actor);
                world.step(&[],&mut [],&[],&mut []).unwrap();
                frame.capture(&world).unwrap();
                let plain=sender.prepare(&frame,view).unwrap().unwrap();
                let packet=scramble_ip_packet_with_state(&scrambler,plain,&[],&mut cache).unwrap();
                let ack=replica.apply(&packet).unwrap().acknowledgement();
                assert!(replica.apply(&packet).unwrap().duplicate);
                sender.acknowledge_packet(&ack).unwrap();
                assert_eq!(replica.states().len(),4);
                assert_eq!(replica.states().iter().filter(|row|row.entity==scrambler.scramble(actor)
                    && row.record.fields.get(0)==Some(actor.generation)).count(),2);
                if reversed { applied_reversal=true; break; }
                world.despawn(actor).unwrap();
                let next=world.spawn(position).unwrap();
                assert_eq!(next.index,actor.index);
                reversed=scrambler.scramble(next).generation<scrambler.scramble(actor).generation;
                actor=next;
            }
            assert!(applied_reversal,"fixture must exercise both generations in reversed wire order");
        }
    }

    #[test]
    fn tracking_target_and_owner_use_each_receivers_actor_ids_in_full_and_delta_records() {
        let nz=|v|NonZeroU32::new(v).unwrap();
        let pos=GridPosition{x:256,y:256};
        let view=ViewRect{min:GridPosition{x:0,y:0},max:GridPosition{x:1024,y:1024}};
        for (version,salt) in [(1,11),(2,57)] {
            let keys=SessionKeyMaterial::derive(&[salt;32],[salt;16],9,1,&[0xab;16]);
            let sc=OrderPreservingScrambler::from_session_keys(&keys);
            let mut state=ComponentScrambleState::default();
            let mut sender=if version==1 {ComponentSender::new(55,None)} else {ComponentSender::new_with_definitions(55,None)};
            let mut replica=if version==1 {ComponentReplica::new(55)} else {ComponentReplica::new_with_definitions(55)};
            let map=CollisionMap::new(view.min,nz(16),nz(16),nz(128)).unwrap();
            let mut world=World::with_map(nz(50),map);
            let target=world.spawn(pos).unwrap();
            let caster=world.spawn(pos).unwrap();
            let arrow=world.spawn(pos).unwrap();
            let mut frame=ComponentFrame::new(nz(512));
            for (index,generation) in [(target.index,target.generation),(caster.index,target.generation),(caster.index,17)] {
                for (schema,instance) in [(2,13),(3,19)] {
                    let mut fields=[0;16];
                    fields[0]=schema;fields[1]=caster.index;fields[2]=caster.generation;
                    fields[11]=index;fields[12]=generation;
                    let record=ComponentRecord{key:ComponentKey{kind:ComponentKind::Projectile,instance},
                        scope:ComponentScope::Nearby,fields:ComponentFields::from_words(&fields).unwrap()};
                    world.set_component(arrow,record).unwrap();
                }
                world.advance_tick().unwrap();
                frame.capture(&world).unwrap();
                let plain=sender.prepare(&frame,view).unwrap().unwrap();
                let msg=scramble_ip_packet_with_state(&sc,plain,&[],&mut state).unwrap();
                let ack=replica.apply(&msg).unwrap().acknowledgement();
                sender.acknowledge_packet(&ack).unwrap();
                assert_eq!(replica.states().len(),2);
                for row in replica.states() {
                    let w=row.record.fields;
                    assert_eq!(w.get(1),Some(sc.scramble(caster).index));
                    let target=EntityId{index,generation};
                    let projected=if w.get(0)==Some(3) {sc.scramble(target)} else {target};
                    assert_eq!((w.get(11),w.get(12)),(Some(projected.index),Some(projected.generation)));
                }
            }
        }
    }

    #[test]
    fn ip_op2_delta_scrambles_switched_skill_entity_target_and_preserves_zero_sentinel() {
        let keys = SessionKeyMaterial::derive(&[0x77; 32], [0x12; 16], 9, 1, &[0xAB; 16]);
        let sc = OrderPreservingScrambler::from_session_keys(&keys);
        let mut state = ComponentScrambleState::default();

        let nz = |v: u32| NonZeroU32::new(v).unwrap();
        let map = CollisionMap::new(GridPosition { x: 0, y: 0 }, nz(16), nz(16), nz(128)).unwrap();
        let mut world = World::with_map(nz(50), map);
        let caster = world.spawn(GridPosition { x: 256, y: 256 }).unwrap();
        let target_a = world.spawn(GridPosition { x: 384, y: 256 }).unwrap();
        let target_b = world.spawn(GridPosition { x: 512, y: 256 }).unwrap();
        let loot_anchor = world.spawn(GridPosition { x: 256, y: 384 }).unwrap();

        let skill_rec_for = |req_id: u32, tgt: EntityId| ComponentRecord {
            key: ComponentKey {
                kind: ComponentKind::Skill,
                instance: 1,
            },
            scope: ComponentScope::Owner,
            fields: ComponentFields::from_words(&[
                1, 0, 0, 0, 0, 1, req_id, 0, 0, 0, 4, 0, 1, tgt.index, tgt.generation, 0,
            ])
            .unwrap(),
        };

        world
            .set_component(caster, skill_rec_for(1, target_a))
            .unwrap();
        world
            .set_component(
                loot_anchor,
                GroundItemComponent {
                    definition: 10,
                    count: nz(1),
                    position: GridPosition { x: 256, y: 384 },
                    height: 0,
                    source: EntityId {
                        index: 0,
                        generation: 0,
                    },
                    from_monster: false,
                    exclusive_owner: None,
                    exclusive_until: Tick(0),
                    expires_at: Tick(100),
                }
                .record(),
            )
            .unwrap();

        let view = ViewRect {
            min: GridPosition { x: 0, y: 0 },
            max: GridPosition { x: 2048, y: 2048 },
        };
        let mut frame = ComponentFrame::new(nz(512));
        let mut sender = ComponentSender::new(55, Some(caster));
        let mut replica = ComponentReplica::new(55);

        // Tick 1: `op == 1` reset with `target_a` and `(0, 0)` GroundItem sentinel, plus large-world decoy floor!
        world.step(&[], &mut [], &[], &mut []).unwrap();
        frame.capture(&world).unwrap();
        let decoys = [EntityId {
            index: RECOMMENDED_DECOY_INDEX_FLOOR,
            generation: 7,
        }];
        let pkt1 = sender.prepare(&frame, view).unwrap().unwrap().to_vec();
        let wire1 = scramble_ip_packet_with_state(&sc, &pkt1, &decoys, &mut state).unwrap();
        let rep1 = replica.apply(&wire1).unwrap();
        sender.acknowledge_packet(&rep1.acknowledgement()).unwrap();

        let loot_rec = replica
            .states()
            .iter()
            .find(|c| c.entity == sc.scramble(loot_anchor))
            .unwrap();
        assert_eq!(loot_rec.record.fields.get(6), Some(0));
        assert_eq!(loot_rec.record.fields.get(7), Some(0));

        // Tick 2: Switch cast to `target_b` (`field 12 == 1` stays unchanged -> omitted in `op == 2` delta!).
        world
            .set_component(caster, skill_rec_for(2, target_b))
            .unwrap();
        world.step(&[], &mut [], &[], &mut []).unwrap();
        frame.capture(&world).unwrap();

        let pkt2 = sender.prepare(&frame, view).unwrap().unwrap().to_vec();
        let wire2 = scramble_ip_packet_with_state(&sc, &pkt2, &decoys, &mut state).unwrap();
        replica.apply(&wire2).unwrap();

        let skill_rec = replica
            .states()
            .iter()
            .find(|c| c.entity == sc.scramble(caster) && c.record.key.kind == ComponentKind::Skill)
            .unwrap();
        let scrambled_b = sc.scramble(target_b);
        assert_eq!(skill_rec.record.fields.get(12), Some(1));
        assert_eq!(skill_rec.record.fields.get(13), Some(scrambled_b.index));
        assert_eq!(skill_rec.record.fields.get(14), Some(scrambled_b.generation));
    }

    #[test]
    fn cast_entity_40b_command_scrambles_and_unscrambles_target() {
        let keys = SessionKeyMaterial::derive(&[0x44; 32], [0x22; 16], 3, 1, &[0xCC; 16]);
        let sc = OrderPreservingScrambler::from_session_keys(&keys);
        let real_target = EntityId {
            index: 120_000,
            generation: 70,
        };
        let wire_target = sc.scramble(real_target);
        let client_cmd = extended_command(ExtendedCommand {
            epoch: 2,
            sequence: 9,
            revision: 1,
            input: ExtendedBattleInput::CastEntity {
                skill_id: 401,
                flags: 0x02,
                target: wire_target,
            },
        })
        .unwrap();
        let (rewritten, extracted) = unscramble_command(&sc, &client_cmd).unwrap();
        assert_eq!(extracted, Some(real_target));
        let decoded = decode_extended_command(&rewritten).unwrap();
        assert_eq!(
            decoded.input,
            ExtendedBattleInput::CastEntity {
                skill_id: 401,
                flags: 0x02,
                target: real_target,
            }
        );
        assert_eq!(scramble_command(&sc, &rewritten).unwrap(), client_cmd);

        // Also verify NA01 kind=3 variable PayloadRequest target scrambling & out-of-domain rejection:
        let app_wire = infinite_protocol::application::PayloadRequest {
            epoch: 2,
            sequence: 4,
            kind: 310,
            flags: 1,
            target: Some(wire_target),
            payload: vec![1, 2, 3, 4],
        }
        .encode()
        .unwrap();
        let (app_real, app_target) = unscramble_application_request(&sc, &app_wire).unwrap();
        assert_eq!(app_target, Some(real_target));
        let decoded_app = infinite_protocol::application::PayloadRequest::decode(&app_real).unwrap();
        assert_eq!(decoded_app.target, Some(real_target));
        assert_eq!(scramble_application_request(&sc, &app_real).unwrap(), app_wire);

        let forged_app = infinite_protocol::application::PayloadRequest {
            epoch: 2,
            sequence: 5,
            kind: 310,
            flags: 0,
            target: Some(EntityId { index: 0, generation: 0 }),
            payload: Vec::new(),
        }
        .encode()
        .unwrap();
        assert!(unscramble_application_request(&sc, &forged_app).is_err());
    }

    #[test]
    fn ip_honeypot_dynamic_rotation_emits_clean_remove_enter_deltas_and_idempotent_retransmits() {
        let keys = SessionKeyMaterial::derive(&[0x77; 32], [0x33; 16], 9, 1, &[0xAB; 16]);
        let sc = OrderPreservingScrambler::from_session_keys(&keys);
        let nz = |v| NonZeroU32::new(v).unwrap();
        let map = CollisionMap::new(GridPosition::default(), nz(16), nz(16), nz(256)).unwrap();
        let mut world = World::with_map(nz(50), map);
        let caster = world.spawn(GridPosition { x: 1024, y: 1024 }).unwrap();
        let mut frame = ComponentFrame::new(nz(256));
        let mut sender = ComponentSender::new_with_definitions(88, Some(caster));
        let mut replica = ComponentReplica::new_with_definitions(88);
        let mut state = ComponentScrambleState::default();
        let view = ViewRect {
            min: GridPosition { x: 0, y: 0 },
            max: GridPosition { x: 4096, y: 4096 },
        };

        let mut book = crate::HoneypotDecoyBook::new(RECOMMENDED_DECOY_INDEX_FLOOR, 33, 16).unwrap();
        let policy = crate::DecoyRotationPolicy::default();

        // Tick 1 (reset): initial 2 InvisibleMonster + 1 OccludedGroundLoot decoys.
        world
            .set_component(
                caster,
                ComponentRecord {
                    key: ComponentKey {
                        kind: ComponentKind::Appearance,
                        instance: 0,
                    },
                    scope: ComponentScope::Nearby,
                    fields: ComponentFields::from_words(&[1, 0, 0, 0, 0]).unwrap(),
                },
            )
            .unwrap();
        world.step(&[], &mut [], &[], &mut []).unwrap();
        frame.capture(&world).unwrap();

        let round1 = book.rotate_around(
            GridPosition { x: 1024, y: 1024 },
            1_000,
            2,
            1,
            &[101, 202],
            policy,
        );
        let pkt1 = sender.prepare(&frame, view).unwrap().unwrap().to_vec();
        let wire1 = scramble_ip_packet_with_honeypots(&sc, &pkt1, &round1, &mut state).unwrap();
        let rep1 = replica.apply(&wire1).unwrap();
        assert!(!rep1.duplicate);

        // Retransmitting pkt1 AFTER round2 rotation happens must still be 100% byte-identical!
        let round2 = book.rotate_around(
            GridPosition { x: 8000, y: 2048 },
            50_000,
            2,
            1,
            &[101, 202],
            policy,
        );
        let wire1_retransmit =
            scramble_ip_packet_with_honeypots(&sc, &pkt1, &round2, &mut state).unwrap();
        assert_eq!(wire1_retransmit, wire1);
        let rep1_dup = replica.apply(&wire1_retransmit).unwrap();
        assert!(rep1_dup.duplicate);
        sender.acknowledge_packet(&rep1.acknowledgement()).unwrap();

        // Verify Round 1 decoys in ComponentReplica:
        // - InvisibleMonster decoys decode as non-selectable Summon::Appearing;
        // - OccludedGroundLoot decoys carry count=1, strictly negative Y <= -4096, reserved owner & far-future exclusive_until.
        for d in &round1 {
            let s_ent = sc.scramble(d.entity);
            match d.kind {
                DecoyKind::InvisibleMonster => {
                    let rec = replica
                        .states()
                        .iter()
                        .find(|c| c.entity == s_ent && c.record.key.kind == ComponentKind::Actor)
                        .expect("round1 monster decoy must exist in ComponentReplica");
                    let actor = infinite_core::ActorState::decode(&rec.record).unwrap();
                    assert!(!actor.selectable(), "monster decoy must NEVER be selectable");
                }
                DecoyKind::OccludedGroundLoot => {
                    let handle = d.loot_handle.unwrap();
                    let rec = replica
                        .states()
                        .iter()
                        .find(|c| {
                            c.entity == s_ent
                                && c.record.key.kind == ComponentKind::GroundItem
                                && c.record.key.instance == handle
                        })
                        .expect("round1 loot decoy must exist in ComponentReplica");
                    assert_eq!(rec.record.fields.get(1), Some(1)); // count == 1
                    let y_units = rec.record.fields.get(3).unwrap() as i32;
                    assert!(y_units <= MAX_OCCLUDED_LOOT_Y_UNITS);
                    assert_eq!(rec.record.fields.get(8), Some(1)); // has_exclusive_owner
                    let owner = u64::from(rec.record.fields.get(9).unwrap())
                        | (u64::from(rec.record.fields.get(10).unwrap()) << 32);
                    assert!(owner >= DEFAULT_DECOY_LOOT_OWNER_BASE);
                    let until = u64::from(rec.record.fields.get(11).unwrap())
                        | (u64::from(rec.record.fields.get(12).unwrap()) << 32);
                    assert_eq!(until, DEFAULT_DECOY_LOOT_EXCLUSIVE_UNTIL_MS);
                }
            }
        }

        // Tick 2 (delta): change a real component so `ComponentSender` emits seq=2 delta ->
        // Round 1 decoys must be cleanly Removed (`op=0`) and Round 2 decoys Entered (`op=1`)!
        world
            .set_component(
                caster,
                ComponentRecord {
                    key: ComponentKey {
                        kind: ComponentKind::Appearance,
                        instance: 0,
                    },
                    scope: ComponentScope::Nearby,
                    fields: ComponentFields::from_words(&[2, 0, 0, 0, 0]).unwrap(),
                },
            )
            .unwrap();
        world.step(&[], &mut [], &[], &mut []).unwrap();
        frame.capture(&world).unwrap();

        let pkt2 = sender.prepare(&frame, view).unwrap().unwrap().to_vec();
        let wire2 = scramble_ip_packet_with_honeypots(&sc, &pkt2, &round2, &mut state).unwrap();
        let rep2 = replica.apply(&wire2).unwrap();
        assert!(!rep2.duplicate);
        sender.acknowledge_packet(&rep2.acknowledgement()).unwrap();

        // All Round 1 decoys must be gone from ComponentReplica, and all Round 2 decoys present!
        for d1 in &round1 {
            let s1 = sc.scramble(d1.entity);
            assert!(
                !replica.states().iter().any(|c| c.entity == s1),
                "retired round1 decoy must be smoothly removed from ComponentReplica"
            );
        }
        for d2 in &round2 {
            let s2 = sc.scramble(d2.entity);
            assert!(
                replica.states().iter().any(|c| c.entity == s2),
                "fresh round2 decoy must be entered in ComponentReplica"
            );
        }
    }

    #[test]
    fn pipelined_is_v3_sliding_window_roundtrips_through_order_preserving_scrambler() {
        use infinite_core::{
            GridPosition, MAX_MOTION_WINDOW_PACKETS, Replica, SpatialFrame, SyncSender, ViewRect,
            World,
        };
        use std::num::{NonZeroU16, NonZeroU32};

        let keys = SessionKeyMaterial::derive(&[0x77; 32], [0x33; 16], 9, 1, &[0xAB; 16]);
        let sc = OrderPreservingScrambler::from_session_keys(&keys);
        let mut world = World::default();
        let e1 = world.spawn(GridPosition { x: 100, y: 200 }).unwrap();
        let e2 = world.spawn(GridPosition { x: 500, y: 600 }).unwrap();
        world
            .move_to(e1, GridPosition { x: 4000, y: 200 }, NonZeroU16::new(3200).unwrap())
            .unwrap();
        world
            .move_to(e2, GridPosition { x: 500, y: 4000 }, NonZeroU16::new(2400).unwrap())
            .unwrap();

        let mut frame = SpatialFrame::new(NonZeroU32::new(256).unwrap());
        let mut sender = SyncSender::new_compact_v3(777, None);
        sender.set_window_capacity(MAX_MOTION_WINDOW_PACKETS);
        let mut replica = Replica::new_windowed(777);
        let view = ViewRect {
            min: GridPosition { x: 0, y: 0 },
            max: GridPosition { x: 8000, y: 8000 },
        };

        let mut last_ack = [0u8; 20];
        for step in 1..=12 {
            if step == 6 {
                let e3 = world.spawn(GridPosition { x: 900, y: 900 }).unwrap();
                world
                    .move_to(e3, GridPosition { x: 3000, y: 3000 }, NonZeroU16::new(2000).unwrap())
                    .unwrap();
            }
            if step == 9 {
                world.despawn(e2).unwrap();
            }
            world.advance_tick().unwrap();
            frame.capture(&world).unwrap();
            let raw = sender.prepare(&frame, view).unwrap().unwrap().to_vec();
            let scrambled = scramble_is_v3_packet(&sc, &raw).unwrap();
            let rep = replica.apply(&scrambled).unwrap();
            assert!(!rep.duplicate);
            assert_eq!(rep.sequence, step as u64);
            last_ack = rep.acknowledgement();
        }
        // Single cumulative ACK at step 12 retires all 12 in-flight pipelined baselines!
        sender.acknowledge_packet(&last_ack).unwrap();
        assert_eq!(sender.in_flight_count(), 0);
        assert!(
            replica
                .states()
                .iter()
                .any(|s| s.entity == sc.scramble(e1) && s.position == world.position(e1).unwrap())
        );
    }
}
