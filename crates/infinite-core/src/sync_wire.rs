use std::collections::VecDeque;
use crate::{
    AxisChange, EntityId, GridPosition, MAX_DATAGRAM_BASELINES, MAX_MOTION_WINDOW_PACKETS,
    MAX_VISIBLE_ENTITIES, MotionState, MovementStatus, SyncChange, SyncError, SyncHeader, Tick,
};
use crate::sync::key;

pub const SYNC_HEADER_BYTES: usize = 40;
/// Minimum legal `IS\x03` compact packet size (`20B` fixed prefix + `1B` tick + `1B` count).
pub const MIN_SYNC_V3_PACKET_BYTES: usize = 22;
// A full visibility replacement can contain one 9B leave plus one 22B enter
// per visible slot (including a nonzero relocation revision).
pub const MAX_SYNC_PACKET_BYTES: usize = SYNC_HEADER_BYTES + MAX_VISIBLE_ENTITIES * 31;

const X: u8 = 1;
const Y: u8 = 2;
const STATUS: u8 = 4;
const ENTER: u8 = 8;
const LEAVE: u8 = 16;
const DX: u8 = 32;
const DY: u8 = 64;
const RELOCATION: u8 = 128;

// `IS\x03` top-2-bit record opcode classes:
const V3_OP_MASK: u8 = 0xC0;
const V3_OP_UPDATE: u8 = 0x00; // 0x01..=0x3F (0x00 is invalid)
const V3_OP_LEAVE: u8 = 0x40; // 0x40..=0x7F (low 6 bits = inline skip if < 63, else 63 + var_u32)
const V3_OP_ENTER: u8 = 0x80; // 0x80..=0xBF (bits 0..=2 = status, bit 3 = has_relocation)
const V3_OP_PACKED_STEP: u8 = 0xC0; // 0xC0..=0xFF: 24-bit 3-byte step (4b skip 0..15 + 9b dx -256..255 + 9b dy -256..255)

#[inline]
pub(crate) fn status_code(status: MovementStatus) -> u8 {
    match status {
        MovementStatus::Idle => 0,
        MovementStatus::Moving => 1,
        MovementStatus::Arrived => 2,
        MovementStatus::Stopped => 3,
        MovementStatus::Blocked => 4,
    }
}

#[inline]
fn decode_status_code(code: u8) -> Result<MovementStatus, SyncError> {
    match code {
        0 => Ok(MovementStatus::Idle),
        1 => Ok(MovementStatus::Moving),
        2 => Ok(MovementStatus::Arrived),
        3 => Ok(MovementStatus::Stopped),
        4 => Ok(MovementStatus::Blocked),
        _ => Err(SyncError::Malformed),
    }
}

#[inline]
fn put_var_u32(out: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
fn put_var_u64(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

pub(crate) fn encode(h: SyncHeader, changes: &[SyncChange], out: &mut Vec<u8>) {
    out.clear();
    out.extend_from_slice(b"IS");
    out.push(2);
    out.push(u8::from(h.reset));
    for n in [h.stream, h.sequence, h.base, h.tick.0] {
        out.extend_from_slice(&n.to_le_bytes());
    }
    out.extend_from_slice(&(changes.len() as u16).to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    for &change in changes {
        let id = change.entity();
        out.extend_from_slice(&id.index.to_le_bytes());
        out.extend_from_slice(&id.generation.to_le_bytes());
        match change {
            SyncChange::Enter(s) => {
                out.push(
                    ENTER
                        | X
                        | Y
                        | STATUS
                        | if s.motion_revision != 0 { RELOCATION } else { 0 },
                );
                out.extend_from_slice(&s.position.x.to_le_bytes());
                out.extend_from_slice(&s.position.y.to_le_bytes());
                out.push(status_code(s.movement));
                if s.motion_revision != 0 {
                    out.extend_from_slice(&s.motion_revision.to_le_bytes());
                }
            }
            SyncChange::Leave(_) => out.push(LEAVE),
            SyncChange::Update {
                x,
                y,
                movement,
                motion_revision,
                ..
            } => {
                let mut mask = 0;
                if x.is_some() {
                    mask |= X;
                }
                if y.is_some() {
                    mask |= Y;
                }
                if movement.is_some() {
                    mask |= STATUS;
                }
                if x.is_some_and(|c| c.delta.is_some()) {
                    mask |= DX;
                }
                if y.is_some_and(|c| c.delta.is_some()) {
                    mask |= DY;
                }
                if motion_revision.is_some() {
                    mask |= RELOCATION;
                }
                out.push(mask);
                for axis in [x, y].into_iter().flatten() {
                    if let Some(delta) = axis.delta {
                        out.extend_from_slice(&delta.to_le_bytes());
                    } else {
                        out.extend_from_slice(&axis.value.to_le_bytes());
                    }
                }
                if let Some(status) = movement {
                    out.push(status_code(status));
                }
                if let Some(revision) = motion_revision {
                    out.extend_from_slice(&revision.to_le_bytes());
                }
            }
        }
    }
}

#[inline]
fn axis_v3_mode(axis: Option<AxisChange>) -> u8 {
    match axis {
        None => 0,
        Some(AxisChange { delta: Some(d), .. }) if i8::try_from(d).is_ok() => 1,
        Some(AxisChange { delta: Some(_), .. }) => 2,
        Some(AxisChange { delta: None, .. }) => 3,
    }
}

#[inline]
fn write_axis_v3(out: &mut Vec<u8>, axis: Option<AxisChange>) {
    match axis {
        None => {}
        Some(AxisChange { delta: Some(d), .. }) => {
            if let Ok(d8) = i8::try_from(d) {
                out.push(d8 as u8);
            } else {
                out.extend_from_slice(&d.to_le_bytes());
            }
        }
        Some(AxisChange { value, delta: None }) => {
            out.extend_from_slice(&value.to_le_bytes());
        }
    }
}

/// Compact `IS\x03` slot-delta & `i8` micro-step encoder:
/// - Eliminates the `8-Byte EntityId` on every `Update` and `Leave` by referencing the sorted
///   `baseline` slot index via `skip` (`4 Bytes` per walking entity vs `13 Bytes` in `IS\x02`!).
/// - Preserves bytes `[4..12] = stream` and `[12..20] = sequence` for transport compatibility.
pub(crate) fn encode_v3(
    h: SyncHeader,
    baseline: &[MotionState],
    changes: &[SyncChange],
    out: &mut Vec<u8>,
) {
    out.clear();
    out.extend_from_slice(b"IS");
    out.push(3);
    out.push(u8::from(h.reset));
    out.extend_from_slice(&h.stream.to_le_bytes());
    out.extend_from_slice(&h.sequence.to_le_bytes());
    if !h.reset {
        put_var_u64(out, h.sequence.saturating_sub(h.base));
    }
    put_var_u64(out, h.tick.0);
    put_var_u32(out, changes.len() as u32);

    let old: &[MotionState] = if h.reset { &[] } else { baseline };
    let mut cursor = 0usize;

    for &change in changes {
        match change {
            SyncChange::Enter(s) => {
                let k = key(s.entity);
                while cursor < old.len() && key(old[cursor].entity) < k {
                    cursor += 1;
                }
                let op = V3_OP_ENTER
                    | (status_code(s.movement) & 0x07)
                    | if s.motion_revision != 0 { 0x08 } else { 0 };
                out.push(op);
                put_var_u32(out, s.entity.index);
                put_var_u32(out, s.entity.generation);
                out.extend_from_slice(&s.position.x.to_le_bytes());
                out.extend_from_slice(&s.position.y.to_le_bytes());
                if s.motion_revision != 0 {
                    put_var_u32(out, s.motion_revision);
                }
            }
            SyncChange::Leave(entity) => {
                let pos = old[cursor..]
                    .iter()
                    .position(|s| s.entity == entity)
                    .expect("leaving entity exists in baseline");
                cursor += pos + 1;
                if pos < 63 {
                    out.push(V3_OP_LEAVE | (pos as u8));
                } else {
                    out.push(V3_OP_LEAVE | 63);
                    put_var_u32(out, pos as u32);
                }
            }
            SyncChange::Update {
                entity,
                x,
                y,
                movement,
                motion_revision,
            } => {
                let pos = old[cursor..]
                    .iter()
                    .position(|s| s.entity == entity)
                    .expect("updated entity exists in baseline");
                cursor += pos + 1;
                let maybe_dx = match x {
                    None => Some(0i32),
                    Some(AxisChange { delta: Some(d), .. }) => Some(i32::from(d)),
                    Some(AxisChange { delta: None, .. }) => None,
                };
                let maybe_dy = match y {
                    None => Some(0i32),
                    Some(AxisChange { delta: Some(d), .. }) => Some(i32::from(d)),
                    Some(AxisChange { delta: None, .. }) => None,
                };
                if movement.is_none() && motion_revision.is_none() && pos < 16 {
                    if let (Some(dx), Some(dy)) = (maybe_dx, maybe_dy) {
                        if (-256..=255).contains(&dx)
                            && (-256..=255).contains(&dy)
                            && (dx != 0 || dy != 0)
                        {
                            let ux = (dx + 256) as u32;
                            let uy = (dy + 256) as u32;
                            out.push(
                                V3_OP_PACKED_STEP
                                    | ((pos as u8 & 0x0F) << 2)
                                    | ((ux >> 7) as u8 & 0x03),
                            );
                            out.push((((ux & 0x7F) as u8) << 1) | ((uy >> 8) as u8 & 0x01));
                            out.push((uy & 0xFF) as u8);
                            continue;
                        }
                    }
                }
                let op = V3_OP_UPDATE
                    | axis_v3_mode(x)
                    | (axis_v3_mode(y) << 2)
                    | if movement.is_some() { 0x10 } else { 0 }
                    | if motion_revision.is_some() { 0x20 } else { 0 };
                debug_assert!((0x01..=0x3F).contains(&op));
                out.push(op);
                put_var_u32(out, pos as u32);
                write_axis_v3(out, x);
                write_axis_v3(out, y);
                if let Some(st) = movement {
                    out.push(status_code(st));
                }
                if let Some(rev) = motion_revision {
                    put_var_u32(out, rev);
                }
            }
        }
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}
impl<'a> Reader<'a> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], SyncError> {
        let s = self
            .bytes
            .get(self.at..self.at + N)
            .ok_or(SyncError::Malformed)?;
        self.at += N;
        Ok(s.try_into().unwrap())
    }
    fn byte(&mut self) -> Result<u8, SyncError> {
        Ok(self.take::<1>()?[0])
    }
    fn u64(&mut self) -> Result<u64, SyncError> {
        Ok(u64::from_le_bytes(self.take()?))
    }
    fn var_u32(&mut self) -> Result<u32, SyncError> {
        let mut out = 0u32;
        let mut shift = 0u32;
        for _ in 0..5 {
            let b = self.byte()?;
            if shift == 28 && (b & 0xF0) != 0 {
                return Err(SyncError::Malformed);
            }
            out |= u32::from(b & 0x7F) << shift;
            if b & 0x80 == 0 {
                return Ok(out);
            }
            shift += 7;
        }
        Err(SyncError::Malformed)
    }
    fn var_u64(&mut self) -> Result<u64, SyncError> {
        let mut out = 0u64;
        let mut shift = 0u32;
        for _ in 0..10 {
            let b = self.byte()?;
            if shift == 63 && b > 1 {
                return Err(SyncError::Malformed);
            }
            out |= u64::from(b & 0x7F) << shift;
            if b & 0x80 == 0 {
                return Ok(out);
            }
            shift += 7;
        }
        Err(SyncError::Malformed)
    }
    fn status(&mut self) -> Result<MovementStatus, SyncError> {
        decode_status_code(self.byte()?)
    }
    fn coordinate(&mut self, old: i32, delta: bool) -> Result<i32, SyncError> {
        if delta {
            old.checked_add(i32::from(i16::from_le_bytes(self.take()?)))
                .ok_or(SyncError::Malformed)
        } else {
            Ok(i32::from_le_bytes(self.take()?))
        }
    }
    fn coordinate_v3(&mut self, old: i32, mode: u8) -> Result<i32, SyncError> {
        match mode & 0x03 {
            0 => Ok(old),
            1 => old
                .checked_add(i32::from(self.byte()? as i8))
                .ok_or(SyncError::Malformed),
            2 => old
                .checked_add(i32::from(i16::from_le_bytes(self.take()?)))
                .ok_or(SyncError::Malformed),
            3 => Ok(i32::from_le_bytes(self.take()?)),
            _ => unreachable!(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApplyReport {
    pub stream: u64,
    pub sequence: u64,
    pub tick: Tick,
    pub duplicate: bool,
}
impl ApplyReport {
    /// Fixed 20-byte application acknowledgement; transport framing is separate.
    pub fn acknowledgement(self) -> [u8; 20] {
        let mut out = [0u8; 20];
        out[..4].copy_from_slice(b"IA\x01\x00");
        out[4..12].copy_from_slice(&self.stream.to_le_bytes());
        out[12..20].copy_from_slice(&self.sequence.to_le_bytes());
        out
    }
}
pub(crate) fn decode_ack(bytes: &[u8]) -> Result<(u64, u64), SyncError> {
    if bytes.len() != 20 || &bytes[..4] != b"IA\x01\x00" {
        return Err(SyncError::Malformed);
    }
    Ok((
        u64::from_le_bytes(bytes[4..12].try_into().unwrap()),
        u64::from_le_bytes(bytes[12..20].try_into().unwrap()),
    ))
}

/// Motion replica bound to one authenticated subscription (`IS\x02` & `IS\x03` dual-version).
pub struct Replica {
    stream: u64,
    sequence: u64,
    tick: Tick,
    windowed: bool,
    datagram_mode: bool,
    recent: VecDeque<(u64, Vec<u8>)>,
    baselines: VecDeque<(u64, Vec<MotionState>)>,
    states: Vec<MotionState>,
    scratch: Vec<MotionState>,
    last_packet: Vec<u8>,
}

impl Replica {
    /// Retained element capacity; excludes allocator metadata and process RSS.
    pub fn retained_payload_capacity_bytes(&self) -> usize {
        (self.states.capacity() + self.scratch.capacity()) * std::mem::size_of::<MotionState>()
            + self.last_packet.capacity()
            + self.recent.capacity() * std::mem::size_of::<(u64, Vec<u8>)>()
            + self.recent.iter().map(|(_, p)| p.capacity()).sum::<usize>()
            + self.baselines.capacity() * std::mem::size_of::<(u64, Vec<MotionState>)>()
            + self
                .baselines
                .iter()
                .map(|(_, s)| s.capacity() * std::mem::size_of::<MotionState>())
                .sum::<usize>()
    }
    pub fn new(stream: u64) -> Self {
        Self {
            stream,
            sequence: 0,
            tick: Tick(0),
            windowed: false,
            datagram_mode: false,
            recent: VecDeque::new(),
            baselines: VecDeque::new(),
            states: Vec::new(),
            scratch: Vec::new(),
            last_packet: Vec::new(),
        }
    }
    /// Windowed/pipelined receiver with bounded exact-packet replay history and cumulative ACKs.
    pub fn new_windowed(stream: u64) -> Self {
        let mut r = Self::new(stream);
        r.windowed = true;
        r
    }
    pub fn set_windowed(&mut self, windowed: bool) {
        self.windowed = windowed;
        if !windowed {
            self.recent.clear();
            if !self.datagram_mode {
                self.baselines.clear();
            }
        }
    }
    /// Enable loss-tolerant Quake-3 confirmed-baseline snapshot delta decoding & out-of-order
    /// UDP datagram suppression (`MAX_DATAGRAM_BASELINES = 32` retained historical baselines).
    pub fn set_datagram_mode(&mut self, enabled: bool) {
        self.datagram_mode = enabled;
        if enabled {
            self.windowed = true;
            if self.sequence > 0
                && !self.baselines.iter().any(|(seq, _)| *seq == self.sequence)
            {
                self.baselines
                    .push_back((self.sequence, self.states.clone()));
            }
        } else {
            self.baselines.clear();
        }
    }
    pub fn is_datagram_mode(&self) -> bool {
        self.datagram_mode
    }
    // A reliable reset retry can trail more datagrams than fit in recent.
    // Never roll back or disconnect a receiver that already advanced past it.
    // A conflicting reset for the current sequence is still an error.
    fn is_stale_datagram(&self, sequence: u64, reset: bool) -> bool {
        self.datagram_mode && match reset {
            true => sequence != 0 && sequence < self.sequence,
            false => sequence <= self.sequence,
        }
    }
    fn record_recent(&mut self, reset: bool, sequence: u64, bytes: &[u8]) {
        if !self.windowed && !self.datagram_mode {
            return;
        }
        if reset {
            self.recent.clear();
            self.baselines.clear();
        }
        if self.windowed {
            if self.recent.len() >= MAX_MOTION_WINDOW_PACKETS {
                self.recent.pop_front();
            }
            self.recent.push_back((sequence, bytes.to_vec()));
        }
        if self.datagram_mode {
            if self.baselines.len() >= MAX_DATAGRAM_BASELINES {
                self.baselines.pop_front();
            }
            self.baselines.push_back((sequence, self.states.clone()));
        }
    }
    pub fn states(&self) -> &[MotionState] {
        &self.states
    }
    pub fn sequence(&self) -> u64 {
        self.sequence
    }
    pub fn apply(&mut self, bytes: &[u8]) -> Result<ApplyReport, SyncError> {
        if bytes.len() > MAX_SYNC_PACKET_BYTES || bytes.len() < 4 || &bytes[..2] != b"IS" {
            return Err(SyncError::Malformed);
        }
        if self.windowed
            && !self.last_packet.is_empty()
            && (bytes == self.last_packet.as_slice()
                || self.recent.iter().any(|(_, pkt)| pkt.as_slice() == bytes))
        {
            return Ok(ApplyReport {
                stream: self.stream,
                sequence: self.sequence,
                tick: self.tick,
                duplicate: true,
            });
        }
        match bytes[2] {
            2 => self.apply_v2(bytes),
            3 => self.apply_v3(bytes),
            _ => Err(SyncError::Malformed),
        }
    }

    fn apply_v2(&mut self, bytes: &[u8]) -> Result<ApplyReport, SyncError> {
        if bytes.len() < SYNC_HEADER_BYTES {
            return Err(SyncError::Malformed);
        }
        let mut r = Reader { bytes, at: 3 };
        let flags = r.byte()?;
        if flags > 1 {
            return Err(SyncError::Malformed);
        }
        let reset = flags == 1;
        let stream = r.u64()?;
        let sequence = r.u64()?;
        let base = r.u64()?;
        let tick = Tick(r.u64()?);
        let count = u16::from_le_bytes(r.take()?) as usize;
        if r.take::<2>()? != [0, 0] || count > MAX_VISIBLE_ENTITIES * 2 {
            return Err(SyncError::Malformed);
        }
        if stream != self.stream {
            return Err(SyncError::WrongStream);
        }
        if sequence == self.sequence && self.last_packet == bytes {
            return Ok(ApplyReport {
                stream,
                sequence,
                tick,
                duplicate: true,
            });
        }
        if reset && base != 0 {
            return Err(SyncError::Malformed);
        }
        if self.is_stale_datagram(sequence, reset) {
            return Ok(ApplyReport {
                stream,
                sequence: self.sequence,
                tick: self.tick,
                duplicate: true,
            });
        }
        let baseline_idx = if reset {
            None
        } else if base == self.sequence && self.sequence > 0 {
            None
        } else if self.datagram_mode && sequence > self.sequence {
            match self.baselines.iter().rposition(|(s, _)| *s == base) {
                Some(idx) => Some(idx),
                None => {
                    return Ok(ApplyReport {
                        stream,
                        sequence: self.sequence,
                        tick: self.tick,
                        duplicate: true,
                    });
                }
            }
        } else {
            return Err(SyncError::OutOfOrder);
        };
        if sequence <= self.sequence {
            return Err(SyncError::OutOfOrder);
        }
        if tick.0 < self.tick.0 {
            return Err(SyncError::StaleTick);
        }
        let old: &[MotionState] = if reset {
            &[]
        } else if let Some(idx) = baseline_idx {
            self.baselines[idx].1.as_slice()
        } else {
            &self.states
        };
        let mut cursor = 0;
        let mut previous = None;
        self.scratch.clear();
        for _ in 0..count {
            let entity = EntityId {
                index: u32::from_le_bytes(r.take()?),
                generation: u32::from_le_bytes(r.take()?),
            };
            let k = key(entity);
            if previous.is_some_and(|p| p >= k) {
                return Err(SyncError::DuplicateEntity);
            }
            previous = Some(k);
            let mask = r.byte()?;
            if mask == 0 || (mask & DX != 0 && mask & X == 0) || (mask & DY != 0 && mask & Y == 0) {
                return Err(SyncError::Malformed);
            }
            while cursor < old.len() && key(old[cursor].entity) < k {
                self.scratch.push(old[cursor]);
                cursor += 1;
            }
            let existing = old.get(cursor).filter(|s| s.entity == entity).copied();
            if reset && mask & !RELOCATION != (ENTER | X | Y | STATUS) {
                return Err(SyncError::Malformed);
            }
            if mask & LEAVE != 0 {
                if mask != LEAVE {
                    return Err(SyncError::Malformed);
                }
                existing.ok_or(SyncError::MissingEntity)?;
                cursor += 1;
            } else if mask & ENTER != 0 {
                if mask & !RELOCATION != (ENTER | X | Y | STATUS) {
                    return Err(SyncError::Malformed);
                }
                if existing.is_some() {
                    return Err(SyncError::DuplicateEntity);
                }
                let position = GridPosition {
                    x: r.coordinate(0, false)?,
                    y: r.coordinate(0, false)?,
                };
                let movement = r.status()?;
                let motion_revision = if mask & RELOCATION != 0 {
                    let v = u32::from_le_bytes(r.take()?);
                    if v == 0 {
                        return Err(SyncError::Malformed);
                    }
                    v
                } else {
                    0
                };
                if reset {
                    if let Ok(i) = self.states.binary_search_by_key(&k, |s| key(s.entity)) {
                        if motion_revision < self.states[i].motion_revision {
                            return Err(SyncError::Malformed);
                        }
                    }
                }
                self.scratch.push(MotionState {
                    entity,
                    position,
                    movement,
                    motion_revision,
                });
            } else {
                let mut state = existing.ok_or(SyncError::MissingEntity)?;
                cursor += 1;
                if mask & X != 0 {
                    state.position.x = r.coordinate(state.position.x, mask & DX != 0)?;
                }
                if mask & Y != 0 {
                    state.position.y = r.coordinate(state.position.y, mask & DY != 0)?;
                }
                if mask & STATUS != 0 {
                    state.movement = r.status()?;
                }
                if mask & RELOCATION != 0 {
                    let revision = u32::from_le_bytes(r.take()?);
                    if revision <= state.motion_revision {
                        return Err(SyncError::Malformed);
                    }
                    state.motion_revision = revision;
                }
                self.scratch.push(state);
            }
            if self.scratch.len() > MAX_VISIBLE_ENTITIES {
                return Err(SyncError::LimitExceeded);
            }
        }
        self.scratch.extend_from_slice(&old[cursor..]);
        if r.at != bytes.len() {
            return Err(SyncError::Malformed);
        }
        if self.scratch.len() > MAX_VISIBLE_ENTITIES {
            return Err(SyncError::LimitExceeded);
        }
        if self
            .scratch
            .windows(2)
            .any(|s| s[0].entity.index == s[1].entity.index)
        {
            return Err(SyncError::DuplicateEntity);
        }
        std::mem::swap(&mut self.states, &mut self.scratch);
        self.sequence = sequence;
        self.tick = tick;
        self.last_packet.clear();
        self.last_packet.extend_from_slice(bytes);
        self.record_recent(reset, sequence, bytes);
        Ok(ApplyReport {
            stream,
            sequence,
            tick,
            duplicate: false,
        })
    }

    fn apply_v3(&mut self, bytes: &[u8]) -> Result<ApplyReport, SyncError> {
        if bytes.len() < MIN_SYNC_V3_PACKET_BYTES {
            return Err(SyncError::Malformed);
        }
        let mut r = Reader { bytes, at: 3 };
        let flags = r.byte()?;
        if flags > 1 {
            return Err(SyncError::Malformed);
        }
        let reset = flags == 1;
        let stream = r.u64()?;
        let sequence = r.u64()?;
        let base = if reset {
            0
        } else {
            let gap = r.var_u64()?;
            if gap == 0 {
                return Err(SyncError::Malformed);
            }
            sequence.checked_sub(gap).ok_or(SyncError::Malformed)?
        };
        let tick = Tick(r.var_u64()?);
        let count = r.var_u32()? as usize;
        if count > MAX_VISIBLE_ENTITIES * 2 {
            return Err(SyncError::Malformed);
        }
        if stream != self.stream {
            return Err(SyncError::WrongStream);
        }
        if sequence == self.sequence && self.last_packet == bytes {
            return Ok(ApplyReport {
                stream,
                sequence,
                tick,
                duplicate: true,
            });
        }
        if self.is_stale_datagram(sequence, reset) {
            return Ok(ApplyReport {
                stream,
                sequence: self.sequence,
                tick: self.tick,
                duplicate: true,
            });
        }
        let baseline_idx = if reset {
            None
        } else if base == self.sequence && self.sequence > 0 {
            None
        } else if self.datagram_mode && sequence > self.sequence {
            match self.baselines.iter().rposition(|(s, _)| *s == base) {
                Some(idx) => Some(idx),
                None => {
                    return Ok(ApplyReport {
                        stream,
                        sequence: self.sequence,
                        tick: self.tick,
                        duplicate: true,
                    });
                }
            }
        } else {
            return Err(SyncError::OutOfOrder);
        };
        if sequence <= self.sequence {
            return Err(SyncError::OutOfOrder);
        }
        if tick.0 < self.tick.0 {
            return Err(SyncError::StaleTick);
        }

        let old: &[MotionState] = if reset {
            &[]
        } else if let Some(idx) = baseline_idx {
            self.baselines[idx].1.as_slice()
        } else {
            &self.states
        };
        let mut cursor = 0usize;
        let mut previous_change_key: Option<(u32, u32)> = None;
        self.scratch.clear();

        for _ in 0..count {
            let op = r.byte()?;
            match op & V3_OP_MASK {
                V3_OP_ENTER => {
                    if op & 0x30 != 0 {
                        return Err(SyncError::Malformed);
                    }
                    let movement = decode_status_code(op & 0x07)?;
                    let has_reloc = (op & 0x08) != 0;
                    let entity = EntityId {
                        index: r.var_u32()?,
                        generation: r.var_u32()?,
                    };
                    let k = key(entity);
                    if previous_change_key.is_some_and(|p| p >= k) {
                        return Err(SyncError::DuplicateEntity);
                    }
                    previous_change_key = Some(k);

                    while cursor < old.len() && key(old[cursor].entity) < k {
                        self.scratch.push(old[cursor]);
                        cursor += 1;
                    }
                    if old.get(cursor).is_some_and(|s| s.entity == entity) {
                        return Err(SyncError::DuplicateEntity);
                    }
                    let position = GridPosition {
                        x: i32::from_le_bytes(r.take()?),
                        y: i32::from_le_bytes(r.take()?),
                    };
                    let motion_revision = if has_reloc {
                        let v = r.var_u32()?;
                        if v == 0 {
                            return Err(SyncError::Malformed);
                        }
                        v
                    } else {
                        0
                    };
                    if reset {
                        if let Ok(i) = self.states.binary_search_by_key(&k, |s| key(s.entity)) {
                            if motion_revision < self.states[i].motion_revision {
                                return Err(SyncError::Malformed);
                            }
                        }
                    }
                    self.scratch.push(MotionState {
                        entity,
                        position,
                        movement,
                        motion_revision,
                    });
                }
                V3_OP_LEAVE => {
                    if reset {
                        return Err(SyncError::Malformed);
                    }
                    let inline = op & 0x3F;
                    let skip = if inline < 63 {
                        inline as usize
                    } else {
                        r.var_u32()? as usize
                    };
                    let target = cursor.checked_add(skip).ok_or(SyncError::Malformed)?;
                    if target >= old.len() {
                        return Err(SyncError::MissingEntity);
                    }
                    let k = key(old[target].entity);
                    if previous_change_key.is_some_and(|p| p >= k) {
                        return Err(SyncError::DuplicateEntity);
                    }
                    previous_change_key = Some(k);
                    self.scratch.extend_from_slice(&old[cursor..target]);
                    cursor = target + 1;
                }
                V3_OP_UPDATE => {
                    if reset || op == 0 {
                        return Err(SyncError::Malformed);
                    }
                    let skip = r.var_u32()? as usize;
                    let target = cursor.checked_add(skip).ok_or(SyncError::Malformed)?;
                    if target >= old.len() {
                        return Err(SyncError::MissingEntity);
                    }
                    let mut state = old[target];
                    let k = key(state.entity);
                    if previous_change_key.is_some_and(|p| p >= k) {
                        return Err(SyncError::DuplicateEntity);
                    }
                    previous_change_key = Some(k);
                    self.scratch.extend_from_slice(&old[cursor..target]);
                    cursor = target + 1;

                    state.position.x = r.coordinate_v3(state.position.x, op & 0x03)?;
                    state.position.y = r.coordinate_v3(state.position.y, (op >> 2) & 0x03)?;
                    if op & 0x10 != 0 {
                        state.movement = r.status()?;
                    }
                    if op & 0x20 != 0 {
                        let rev = r.var_u32()?;
                        if rev <= state.motion_revision {
                            return Err(SyncError::Malformed);
                        }
                        state.motion_revision = rev;
                    }
                    self.scratch.push(state);
                }
                V3_OP_PACKED_STEP => {
                    if reset {
                        return Err(SyncError::Malformed);
                    }
                    let skip = ((op >> 2) & 0x0F) as usize;
                    let target = cursor.checked_add(skip).ok_or(SyncError::Malformed)?;
                    if target >= old.len() {
                        return Err(SyncError::MissingEntity);
                    }
                    let [b1, b2] = r.take::<2>()?;
                    let ux = (i32::from(op & 0x03) << 7) | i32::from(b1 >> 1);
                    let uy = (i32::from(b1 & 0x01) << 8) | i32::from(b2);
                    let dx = ux - 256;
                    let dy = uy - 256;
                    if dx == 0 && dy == 0 {
                        return Err(SyncError::Malformed);
                    }
                    let mut state = old[target];
                    let k = key(state.entity);
                    if previous_change_key.is_some_and(|p| p >= k) {
                        return Err(SyncError::DuplicateEntity);
                    }
                    previous_change_key = Some(k);
                    self.scratch.extend_from_slice(&old[cursor..target]);
                    cursor = target + 1;
                    state.position.x = state.position.x.checked_add(dx).ok_or(SyncError::Malformed)?;
                    state.position.y = state.position.y.checked_add(dy).ok_or(SyncError::Malformed)?;
                    self.scratch.push(state);
                }
                _ => return Err(SyncError::Malformed),
            }
            if self.scratch.len() > MAX_VISIBLE_ENTITIES {
                return Err(SyncError::LimitExceeded);
            }
        }

        self.scratch.extend_from_slice(&old[cursor..]);
        if r.at != bytes.len() {
            return Err(SyncError::Malformed);
        }
        if self.scratch.len() > MAX_VISIBLE_ENTITIES {
            return Err(SyncError::LimitExceeded);
        }
        if self
            .scratch
            .windows(2)
            .any(|s| s[0].entity.index >= s[1].entity.index)
        {
            return Err(SyncError::DuplicateEntity);
        }
        std::mem::swap(&mut self.states, &mut self.scratch);
        self.sequence = sequence;
        self.tick = tick;
        self.last_packet.clear();
        self.last_packet.extend_from_slice(bytes);
        self.record_recent(reset, sequence, bytes);
        Ok(ApplyReport {
            stream,
            sequence,
            tick,
            duplicate: false,
        })
    }
}

#[cfg(test)]
mod v3_wire_tests {
    use super::*;
    use crate::{SpatialFrame, ViewRect, World};
    use std::num::NonZeroU32;

    #[test]
    fn is_v3_matches_is_v2_state_exactly_and_shrinks_64_moving_entities_over_60_pct() {
        let mut world = World::default();
        let mut ids = Vec::new();
        for i in 0..64i32 {
            ids.push(world.spawn(GridPosition { x: i * 32, y: i * 16 }).unwrap());
        }
        let view = ViewRect {
            min: GridPosition { x: -500, y: -500 },
            max: GridPosition { x: 4000, y: 4000 },
        };
        let mut frame = SpatialFrame::new(NonZeroU32::new(1024).unwrap());
        let mut sender_v2 = crate::SyncSender::new(99);
        let mut sender_v3 = crate::SyncSender::new_compact_v3(99, None);
        let mut rep_v2 = Replica::new(99);
        let mut rep_v3 = Replica::new(99);

        // Initial reset frame:
        frame.capture(&world).unwrap();
        let p2_init = sender_v2.prepare(&frame, view).unwrap().unwrap().to_vec();
        let p3_init = sender_v3.prepare(&frame, view).unwrap().unwrap().to_vec();
        let ack2 = rep_v2.apply(&p2_init).unwrap().acknowledgement();
        let ack3 = rep_v3.apply(&p3_init).unwrap().acknowledgement();
        sender_v2.acknowledge_packet(&ack2).unwrap();
        sender_v3.acknowledge_packet(&ack3).unwrap();
        assert_eq!(rep_v2.states(), rep_v3.states());

        // Steady walking step: all 64 entities step (+80, -48) 1/16px units!
        world.advance_tick().unwrap();
        for &id in &ids {
            let p = world.position(id).unwrap();
            world
                .set_position(id, GridPosition { x: p.x + 80, y: p.y - 48 })
                .unwrap();
        }
        frame.capture(&world).unwrap();
        let p2_step = sender_v2.prepare(&frame, view).unwrap().unwrap().to_vec();
        let p3_step = sender_v3.prepare(&frame, view).unwrap().unwrap().to_vec();

        // IS v2 = 40 + 64 * 13 = 872 B; IS v3 = 24 + 64 * 4 = 280 B (> 67% smaller!!).
        assert!(p3_step.len() * 100 <= p2_step.len() * 40);

        let ack2 = rep_v2.apply(&p2_step).unwrap().acknowledgement();
        let ack3 = rep_v3.apply(&p3_step).unwrap().acknowledgement();
        sender_v2.acknowledge_packet(&ack2).unwrap();
        sender_v3.acknowledge_packet(&ack3).unwrap();
        assert_eq!(rep_v2.states(), rep_v3.states());

        // Same-tick slot reuse: despawn entity 0 and spawn a new generation in slot 0, plus leave & large teleport!
        world.advance_tick().unwrap();
        world.despawn(ids[0]).unwrap();
        let reused = world.spawn(GridPosition { x: 12, y: 34 }).unwrap();
        assert_eq!(reused.index, ids[0].index);
        world.despawn(ids[30]).unwrap();
        world
            .set_position(ids[10], GridPosition { x: 3500, y: 3500 })
            .unwrap();
        frame.capture(&world).unwrap();
        let p2_churn = sender_v2.prepare(&frame, view).unwrap().unwrap().to_vec();
        let p3_churn = sender_v3.prepare(&frame, view).unwrap().unwrap().to_vec();
        rep_v2.apply(&p2_churn).unwrap();
        rep_v3.apply(&p3_churn).unwrap();
        assert_eq!(rep_v2.states(), rep_v3.states());
    }

    #[test]
    fn motion_lod_skips_outer_ring_micro_steps_with_zero_drift_on_stride() {
        let mut world = World::default();
        let inner_e = world.spawn(GridPosition { x: 100, y: 100 }).unwrap();
        let outer_e = world.spawn(GridPosition { x: 12_000, y: 0 }).unwrap();

        let view = ViewRect {
            min: GridPosition { x: -16_000, y: -12_000 },
            max: GridPosition { x: 16_000, y: 12_000 },
        };
        let lod = crate::MotionLodPolicy {
            inner_half_width: 4_000,
            inner_half_height: 3_000,
            outer_stride_ticks: 4,
        };
        let mut frame = SpatialFrame::new(NonZeroU32::new(4096).unwrap());
        let mut sender = crate::SyncSender::new_compact_v3(7, Some(lod));
        let mut replica = Replica::new(7);

        // Tick 0: initial reset sends both inner & outer entities.
        frame.capture(&world).unwrap();
        let p0 = sender.prepare(&frame, view).unwrap().unwrap().to_vec();
        let ack0 = replica.apply(&p0).unwrap().acknowledgement();
        sender.acknowledge_packet(&ack0).unwrap();
        assert_eq!(replica.states().len(), 2);

        // Ticks 1, 2, 3 (non-stride ticks): ONLY outer_e moves -> outer-ring micro-step is deferred (`None` packet!!).
        for _ in 1..=3 {
            world.advance_tick().unwrap();
            let op = world.position(outer_e).unwrap();
            world
                .set_position(outer_e, GridPosition { x: op.x + 40, y: op.y + 16 })
                .unwrap();
            frame.capture(&world).unwrap();
            assert!(sender.prepare(&frame, view).unwrap().is_none());
        }

        // Tick 4 (stride tick `4 % 4 == 0`): outer_e moves one more step -> exact 4-tick accumulated delta is sent
        // and converges to exact World coordinates with ZERO drift!
        world.advance_tick().unwrap();
        let op = world.position(outer_e).unwrap();
        world
            .set_position(outer_e, GridPosition { x: op.x + 40, y: op.y + 16 })
            .unwrap();
        let ip = world.position(inner_e).unwrap();
        world
            .set_position(inner_e, GridPosition { x: ip.x + 32, y: ip.y })
            .unwrap();
        frame.capture(&world).unwrap();
        let p4 = sender.prepare(&frame, view).unwrap().unwrap().to_vec();
        let ack4 = replica.apply(&p4).unwrap().acknowledgement();
        sender.acknowledge_packet(&ack4).unwrap();

        let expected: Vec<_> = world.motion_states().collect();
        assert_eq!(replica.states(), expected.as_slice());
    }
}
