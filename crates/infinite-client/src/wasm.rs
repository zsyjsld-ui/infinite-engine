//! Small memory boundary for browser IO. The JS host never executes movement.
use std::cell::RefCell;
use infinite_core::{EntityId, GridPosition};
use infinite_protocol::{
    asset::MapAsset,
    battle::{
        ChargeAction, ExtendedBattleInput, CMD_KIND_CAST_DIRECTION, CMD_KIND_CAST_ENTITY,
        CMD_KIND_CAST_POINT, CMD_KIND_CHARGE_CANCEL, CMD_KIND_CHARGE_FIRE, CMD_KIND_CHARGE_START,
    },
    wire::{self, ClientFrame},
};
use infinite_runtime::Input;
use crate::replica::{Client, Receipt};

const SINGLE_CAPACITY: usize = if infinite_core::MAX_COMPONENT_PACKET_BYTES > infinite_core::MAX_COMBAT_SYNC_PACKET_BYTES {
    infinite_core::MAX_COMPONENT_PACKET_BYTES
} else {
    infinite_core::MAX_COMBAT_SYNC_PACKET_BYTES
};
const ENVELOPE_CAPACITY: usize = infinite_protocol::security::MAX_ENVELOPE_PAYLOAD_BYTES + infinite_protocol::security::ENVELOPE_HEADER_BYTES;
const CAPACITY: usize = if SINGLE_CAPACITY > ENVELOPE_CAPACITY { SINGLE_CAPACITY } else { ENVELOPE_CAPACITY };

enum Replica {
    Movement(Client),
    Battle(crate::battle::BattleClient),
}
impl Replica {
    fn movement(&self) -> &Client {
        match self {
            Self::Movement(c) => c,
            Self::Battle(c) => c.movement(),
        }
    }
    fn movement_mut(&mut self) -> &mut Client {
        match self {
            Self::Movement(c) => c,
            Self::Battle(c) => c.movement_mut(),
        }
    }
}
impl std::ops::Deref for Replica {
    type Target = Client;
    fn deref(&self) -> &Client {
        self.movement()
    }
}
impl std::ops::DerefMut for Replica {
    fn deref_mut(&mut self) -> &mut Client {
        self.movement_mut()
    }
}

struct Boundary {
    client: Option<Replica>,
    input: Vec<u8>,
    output: Vec<u8>,
    error: String,
    combat_ack: Option<[u8; 20]>,
    private_ack: Option<[u8; 20]>,
    events: Vec<infinite_core::CombatFeedback>,
    security: infinite_protocol::security::WireSecurityEndpoint,
}

thread_local! {
    static STATE: RefCell<Boundary> = RefCell::new(Boundary {
        client: None,
        input: vec![0; ENVELOPE_CAPACITY],
        output: Vec::with_capacity(1024),
        error: String::new(),
        combat_ack: None,
        private_ack: None,
        events: Vec::new(),
        security: infinite_protocol::security::WireSecurityEndpoint::Plaintext,
    });
}

fn failure(s: &mut Boundary, error: impl std::fmt::Debug) -> i32 {
    s.error = format!("{error:?}");
    -1
}
fn receipt_code(r: Receipt) -> i32 {
    match r {
        Receipt::Welcome => 1,
        Receipt::Applied => 2,
        Receipt::PreservedPending => 3,
        Receipt::Ignored => 4,
        Receipt::Clock => 5,
        Receipt::VisibilityWelcome => 6,
        Receipt::Visibility => 7,
        Receipt::Relocated => 8,
    }
}
fn put32(b: &mut [u8], at: usize, n: u32) {
    b[at..at + 4].copy_from_slice(&n.to_le_bytes());
}
fn put64(b: &mut [u8], at: usize, n: u64) {
    b[at..at + 8].copy_from_slice(&n.to_le_bytes());
}
fn put_entity(b: &mut [u8], at: usize, e: EntityId) {
    put32(b, at, e.index);
    put32(b, at + 4, e.generation);
}

#[unsafe(no_mangle)]
pub extern "C" fn make_combat_ack() -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(ack) = s.combat_ack else {
            return failure(&mut s, "combat ACK missing");
        };
        s.output.clear();
        s.output.extend_from_slice(&ack);
        20
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn make_private_ack() -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(ack) = s.private_ack else {
            return failure(&mut s, "private ACK missing");
        };
        s.output.clear();
        s.output.extend_from_slice(&ack);
        20
    })
}

/// A bounded presentation copy. Health/events still originate only in IC v8.
#[unsafe(no_mangle)]
pub extern "C" fn battle_state() -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Boundary { client, output, .. } = &mut *s;
        let Some(Replica::Battle(c)) = client.as_ref() else {
            return failure(&mut s, "battle missing");
        };
        let (Some(owner), Some(meta)) = (c.owner(), c.metadata()) else {
            return failure(&mut s, "battle welcome missing");
        };
        let targets = c.targets();
        let states = c.vitals();
        let at = 48 + targets.len() * 8;
        let total = at + 4 + states.len() * 48;
        output.clear();
        output.resize(total, 0);
        put_entity(output, 0, owner);
        put32(output, 8, targets.len() as u32);
        put32(output, 12, meta.phase as u32);
        if let Some(target) = meta.target {
            put32(output, 16, 1);
            put_entity(output, 20, target);
        }
        put64(output, 32, meta.received);
        put64(output, 40, meta.retired);
        for (i, &t) in targets.iter().enumerate() {
            put_entity(output, 48 + i * 8, t);
        }
        put32(output, at, states.len() as u32);
        for (i, v) in states.iter().enumerate() {
            let start = at + 4 + i * 48;
            put_entity(output, start, v.entity);
            if let Some(h) = v.health {
                put32(output, start + 8, 1);
                put32(output, start + 12, h.current);
                put32(output, start + 16, h.maximum.get());
            }
            if let Some(w) = v.windup {
                put32(output, start + 20, 1);
                put_entity(output, start + 24, w.target);
                put64(output, start + 32, w.started_at.0);
                put64(output, start + 40, w.hit_at.0);
            }
        }
        total as i32
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn drain_battle_events() -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Boundary { events, output, .. } = &mut *s;
        crate::battle_events::encode(events, output);
        events.clear();
        output.len() as i32
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn input_ptr() -> *mut u8 {
    STATE.with(|s| s.borrow_mut().input.as_mut_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn reserve_input(length: u32) -> *mut u8 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let need = (length as usize).min(CAPACITY);
        if need > s.input.len() {
            s.input.resize(need, 0);
        }
        s.input.as_mut_ptr()
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn input_capacity() -> u32 {
    CAPACITY as u32
}

#[unsafe(no_mangle)]
pub extern "C" fn output_ptr() -> *const u8 {
    STATE.with(|s| s.borrow().output.as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn output_len() -> u32 {
    STATE.with(|s| s.borrow().output.len() as u32)
}

#[unsafe(no_mangle)]
pub extern "C" fn last_error() -> u32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Boundary { output, error, .. } = &mut *s;
        output.clear();
        output.extend_from_slice(error.as_bytes());
        output.len() as u32
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn init_map(length: u32) -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        if length as usize > s.input.len() {
            return failure(&mut s, "input capacity");
        }
        match MapAsset::decode(&s.input[..length as usize]) {
            Ok(map) => {
                s.client = Some(Replica::Movement(Client::new(map)));
                s.events.clear();
                s.combat_ack = None;
                s.private_ack = None;
                s.error.clear();
                s.security = infinite_protocol::security::WireSecurityEndpoint::Plaintext;
                0
            }
            Err(e) => failure(&mut s, e),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn init_battle_map(length: u32) -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        if length as usize > s.input.len() {
            return failure(&mut s, "input capacity");
        }
        match MapAsset::decode(&s.input[..length as usize]) {
            Ok(map) => {
                s.client = Some(Replica::Battle(crate::battle::BattleClient::new(map)));
                s.events.clear();
                s.combat_ack = None;
                s.private_ack = None;
                s.error.clear();
                s.security = infinite_protocol::security::WireSecurityEndpoint::Plaintext;
                0
            }
            Err(e) => failure(&mut s, e),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn make_edge_packed_records_ack() -> i32 {
    STATE.with(|state| {
        let mut s = state.borrow_mut();
        let Some(Replica::Battle(client)) = s.client.as_ref() else {
            return failure(&mut s, "battle session required");
        };
        let Some(ack) = client.edge_packed_records_ack() else {
            return failure(&mut s, "edge welcome required");
        };
        s.output.clear();
        s.output.extend_from_slice(&ack);
        ack.len() as i32
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn make_hello() -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let token = s.input[..32].try_into().unwrap();
        s.output = if matches!(s.client, Some(Replica::Battle(_))) {
            infinite_protocol::battle::hello(token)
        } else {
            wire::hello(token)
        };
        s.output.len() as i32
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn make_application_input(seq: u64, kind: u32, argument: u32) -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        if kind > u16::MAX as u32 {
            return failure(&mut s, "application kind");
        }
        let Some(Replica::Battle(c)) = s.client.as_ref() else {
            return failure(&mut s, "battle session required");
        };
        match c.application_command(seq, kind as u16, argument) {
            Ok(bytes) => {
                s.output = bytes;
                s.output.len() as i32
            }
            Err(e) => failure(&mut s, e),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn make_extended_application_input(
    seq: u64,
    kind: u32,
    argument: u32,
    extra: u32,
) -> i32 {
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        let (Ok(kind), Ok(extra)) = (u16::try_from(kind), u16::try_from(extra)) else {
            return failure(&mut state, "application word");
        };
        let Some(Replica::Battle(client)) = state.client.as_ref() else {
            return failure(&mut state, "battle session required");
        };
        match client.application_request(seq, kind, argument, Some(extra)) {
            Ok(bytes) => {
                state.output = bytes;
                state.output.len() as i32
            }
            Err(e) => failure(&mut state, e),
        }
    })
}

/// Build a variable-length `NA01 (kind = 3)` `PayloadRequest` from `input[..payload_len]`.
#[unsafe(no_mangle)]
pub extern "C" fn make_variable_application_input(
    seq: u64,
    kind: u32,
    flags: u32,
    has_target: u32,
    target_index: u32,
    target_gen: u32,
    payload_len: u32,
) -> i32 {
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        let (Ok(kind), Ok(flags)) = (u16::try_from(kind), u8::try_from(flags)) else {
            return failure(&mut state, "variable application header");
        };
        let n = payload_len as usize;
        if n > state.input.len() {
            return failure(&mut state, "input capacity");
        }
        let target = (has_target != 0).then_some(EntityId {
            index: target_index,
            generation: target_gen,
        });
        let Boundary { client, input, output, .. } = &mut *state;
        let Some(Replica::Battle(c)) = client.as_ref() else {
            return failure(&mut state, "battle session required");
        };
        match c.variable_application_request(seq, kind, flags, target, &input[..n]) {
            Ok(bytes) => {
                *output = bytes;
                output.len() as i32
            }
            Err(e) => failure(&mut state, e),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn commit_application_input(length: u32) -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        if length as usize > s.input.len() {
            return failure(&mut s, "input capacity");
        }
        let Boundary { client, input, .. } = &mut *s;
        let Some(Replica::Battle(c)) = client else {
            return failure(&mut s, "battle session required");
        };
        match c.commit_application(&input[..length as usize]) {
            Ok(()) => 0,
            Err(e) => failure(&mut s, e),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn retry_application_input() -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(Replica::Battle(c)) = s.client.as_ref() else {
            return failure(&mut s, "battle session required");
        };
        match c.retry_application() {
            Ok(bytes) => {
                s.output = bytes.unwrap_or_default();
                s.output.len() as i32
            }
            Err(e) => failure(&mut s, e),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn set_catchup_mode(enabled: u32) -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(c) = s.client.as_mut() else {
            return failure(&mut s, "map missing");
        };
        c.set_catchup_mode(enabled != 0);
        0
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn catchup_backlog_us() -> u32 {
    STATE.with(|s| {
        s.borrow()
            .client
            .as_ref()
            .map_or(0, |c| c.catchup_backlog_us())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn make_input(seq: u64, kind: u32, x: i32, y: i32) -> i32 {
    let fallback_now = STATE.with(|s| {
        s.borrow()
            .client
            .as_ref()
            .map_or(0, |c| c.last_now_us())
    });
    make_input_at(seq, kind, x, y, fallback_now)
}

#[unsafe(no_mangle)]
pub extern "C" fn make_input_at(seq: u64, kind: u32, x: i32, y: i32, now_us: u64) -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(c) = s.client.as_ref() else {
            return failure(&mut s, "map missing");
        };
        if !c.can_send() {
            return failure(&mut s, "not ready/input backpressure");
        }
        if let Replica::Battle(b) = c {
            if (5..=8).contains(&kind) {
                let input = if kind == 7 && x >= 0 && x <= u16::MAX as i32 && y == 0 {
                    infinite_runtime::BattleInput::Skill(x as u16)
                } else if kind == 8 {
                    infinite_runtime::BattleInput::CancelBuff(infinite_core::EffectId(
                        infinite_core::TickTaskId {
                            index: x as u32,
                            generation: y as u32,
                        },
                    ))
                } else if kind == 5 {
                    infinite_runtime::BattleInput::Attack(EntityId {
                        index: x as u32,
                        generation: y as u32,
                    })
                } else if x == 0 && y == 0 {
                    infinite_runtime::BattleInput::CancelAttack
                } else {
                    return failure(&mut s, "cancel payload");
                };
                return match b.command_at(seq, input, now_us) {
                    Ok(bytes) => {
                        s.output = bytes;
                        s.output.len() as i32
                    }
                    Err(e) => failure(&mut s, e),
                };
            }
        }
        let input = match kind {
            0 if x == 0 && y == 0 => Input::Stop,
            1 => {
                let (Ok(x), Ok(y)) = (i16::try_from(x), i16::try_from(y)) else {
                    return failure(&mut s, "direction range");
                };
                Input::Direction { x, y }
            }
            2 => Input::Goal(GridPosition { x, y }),
            4 => Input::RouteGoal(GridPosition { x, y }),
            3 if x == 0 && y == 0 => Input::KeepAlive,
            _ => return failure(&mut s, "input kind"),
        };
        let result = match c {
            Replica::Battle(b) => b
                .command_at(seq, infinite_runtime::BattleInput::Move(input), now_us)
                .map_err(|e| format!("{e:?}")),
            Replica::Movement(c) => {
                wire::command_at_revision(c.epoch(), c.motion_revision(), seq, input)
                    .map_err(str::to_string)
            }
        };
        match result {
            Ok(b) => {
                s.output = b;
                s.output.len() as i32
            }
            Err(e) => failure(&mut s, e),
        }
    })
}

/// Build an extended 40-byte `NB01` cast/charge command (`subkind` `9..=14`).
#[unsafe(no_mangle)]
pub extern "C" fn make_cast_input(
    seq: u64,
    subkind: u32,
    skill_id: u32,
    flags: u32,
    a: i32,
    b: i32,
) -> i32 {
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        let (Ok(subkind), Ok(skill_id), Ok(flags)) = (
            u8::try_from(subkind),
            u16::try_from(skill_id),
            u8::try_from(flags),
        ) else {
            return failure(&mut state, "extended cast header");
        };
        let Some(Replica::Battle(client)) = state.client.as_ref() else {
            return failure(&mut state, "battle session required");
        };
        let ext = match subkind {
            CMD_KIND_CAST_POINT => ExtendedBattleInput::CastPoint {
                skill_id,
                flags,
                aim_x: a,
                aim_y: b,
            },
            CMD_KIND_CAST_DIRECTION => {
                let (Ok(dx), Ok(dy)) = (i16::try_from(a), i16::try_from(b)) else {
                    return failure(&mut state, "cast direction range");
                };
                ExtendedBattleInput::CastDirection {
                    skill_id,
                    flags,
                    dx,
                    dy,
                }
            }
            CMD_KIND_CAST_ENTITY => ExtendedBattleInput::CastEntity {
                skill_id,
                flags,
                target: EntityId {
                    index: a as u32,
                    generation: b as u32,
                },
            },
            CMD_KIND_CHARGE_START | CMD_KIND_CHARGE_CANCEL | CMD_KIND_CHARGE_FIRE => {
                let action = match subkind {
                    CMD_KIND_CHARGE_START => ChargeAction::Start,
                    CMD_KIND_CHARGE_CANCEL => ChargeAction::Cancel,
                    _ => ChargeAction::Fire,
                };
                ExtendedBattleInput::Charge {
                    skill_id,
                    flags,
                    action,
                    aim_x: a,
                    aim_y: b,
                }
            }
            _ => return failure(&mut state, "extended cast subkind"),
        };
        match client.extended_command(seq, ext) {
            Ok(bytes) => {
                state.output = bytes;
                state.output.len() as i32
            }
            Err(e) => failure(&mut state, e),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn commit_input(length: u32, now_us: u64) -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        if length as usize > s.input.len() {
            return failure(&mut s, "input capacity");
        }
        if matches!(s.client, Some(Replica::Battle(_))) {
            let Boundary { client, input, .. } = &mut *s;
            let Some(Replica::Battle(c)) = client else {
                unreachable!()
            };
            return match c.commit(&input[..length as usize], now_us) {
                Ok(()) => 0,
                Err(e) => failure(&mut s, e),
            };
        }
        let frame = match wire::decode(&s.input[..length as usize]) {
            Ok(v) => v,
            Err(e) => return failure(&mut s, e),
        };
        let Some(c) = s.client.as_mut() else {
            return failure(&mut s, "map missing");
        };
        match frame {
            ClientFrame::Input {
                epoch,
                seq,
                input,
                motion_revision,
            } if epoch == c.epoch() && motion_revision == c.motion_revision() => {
                match c.commit_sent(seq, input, now_us) {
                    Ok(()) => 0,
                    Err(e) => failure(&mut s, e),
                }
            }
            _ => failure(&mut s, "commit identity"),
        }
    })
}

/// Ordered batch ABI: ACK length and bytes, then (result, length, payload) records.
#[unsafe(no_mangle)]
pub extern "C" fn receive_battle_bundle(length: u32, now_us: u64) -> i32 {
    use crate::battle::Update;
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        let Boundary {
            input,
            client,
            output,
            ..
        } = &mut *state;
        let Some(bytes) = input.get(..length as usize) else {
            return failure(&mut state, "input capacity");
        };
        let Some(Replica::Battle(client)) = client else {
            return failure(&mut state, "battle session required");
        };
        let (updates, ack) = match client.receive_coalesced(bytes, now_us) {
            Ok(result) => result,
            Err(error) => return failure(&mut state, error),
        };
        output.clear();
        let ack = ack.unwrap_or_default();
        output.extend_from_slice(&(ack.len() as u32).to_le_bytes());
        output.extend_from_slice(&ack);
        for update in updates {
            let (code, data) = match update {
                Update::Movement(r) => (receipt_code(r), Vec::new()),
                Update::Combat(u) => {
                    let mut data = Vec::new();
                    crate::battle_events::encode(&u.events, &mut data);
                    (9, data)
                }
                Update::Components(_) => (11, Vec::new()),
                Update::Rejected { sequence, reason } => {
                    let mut data = sequence.to_le_bytes().to_vec();
                    data.push(reason);
                    (10, data)
                }
                Update::Application { duplicate: true, .. } => (13, Vec::new()),
                Update::Application { reply, .. } => (
                    12,
                    infinite_protocol::application::reply(&reply).expect("validated reply"),
                ),
                Update::Redirect(r) => (14, r.encode_raw()),
                Update::MapDelta(d) => {
                    let mut data = d.geometry_epoch.to_le_bytes().to_vec();
                    data.extend_from_slice(&(d.changes.len() as u32).to_le_bytes());
                    for cell in d.changes {
                        for word in [cell.cell_x, cell.cell_y, u32::from(cell.blocked)] {
                            data.extend_from_slice(&word.to_le_bytes());
                        }
                    }
                    (15, data)
                }
                Update::PrivateDelta {
                    duplicate: true, ..
                } => (17, Vec::new()),
                Update::PrivateDelta {
                    frame,
                    duplicate: false,
                } => (16, frame.encode().expect("validated IB01")),
            };
            output.push(code as u8);
            output.extend_from_slice(&(data.len() as u32).to_le_bytes());
            output.extend_from_slice(&data);
        }
        output.len() as i32
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn receive_frame(length: u32, now_us: u64) -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        if length as usize > s.input.len() {
            return failure(&mut s, "input capacity");
        }
        if matches!(s.client, Some(Replica::Battle(_))) {
            if !s.events.is_empty() {
                return failure(&mut s, "drain battle events before receiving");
            }
            let Boundary {
                client,
                input,
                output,
                events,
                combat_ack,
                private_ack,
                ..
            } = &mut *s;
            let Some(Replica::Battle(c)) = client else {
                unreachable!()
            };
            return match c.receive(&input[..length as usize], now_us) {
                Ok(crate::battle::Update::Application { reply, duplicate }) => {
                    if duplicate {
                        output.clear();
                        13
                    } else {
                        *output = infinite_protocol::application::reply(&reply)
                            .expect("validated application reply");
                        12
                    }
                }
                Ok(crate::battle::Update::Components(u)) => {
                    output.clear();
                    output.extend_from_slice(&u.acknowledgement());
                    11
                }
                Ok(crate::battle::Update::Movement(r)) => {
                    output.clear();
                    receipt_code(r)
                }
                Ok(crate::battle::Update::Combat(u)) => {
                    output.clear();
                    *combat_ack = Some(u.acknowledgement);
                    *events = u.events;
                    9
                }
                Ok(crate::battle::Update::Rejected { sequence, reason }) => {
                    output.clear();
                    output.extend_from_slice(&sequence.to_le_bytes());
                    output.push(reason);
                    10
                }
                Ok(crate::battle::Update::Redirect(r)) => {
                    *output = r.encode_raw();
                    14
                }
                Ok(crate::battle::Update::MapDelta(d)) => {
                    output.clear();
                    output.extend_from_slice(&d.geometry_epoch.to_le_bytes());
                    output.extend_from_slice(&(d.changes.len() as u32).to_le_bytes());
                    for c in &d.changes {
                        output.extend_from_slice(&c.cell_x.to_le_bytes());
                        output.extend_from_slice(&c.cell_y.to_le_bytes());
                        output.extend_from_slice(&u32::from(c.blocked).to_le_bytes());
                    }
                    15
                }
                Ok(crate::battle::Update::PrivateDelta { frame, duplicate }) => {
                    *private_ack = c.private_acknowledgement();
                    if duplicate {
                        output.clear();
                        17
                    } else {
                        *output = frame.encode().expect("validated IB01");
                        16
                    }
                }
                Err(e) => failure(&mut s, e),
            };
        }
        let Boundary {
            client,
            input,
            output,
            ..
        } = &mut *s;
        let Some(c) = client else {
            return failure(&mut s, "map missing");
        };
        output.clear();
        match c.receive(&input[..length as usize], now_us) {
            Ok(r) => match r {
                Receipt::Welcome => 1,
                Receipt::Applied => 2,
                Receipt::PreservedPending => 3,
                Receipt::Ignored => 4,
                Receipt::Clock => 5,
                Receipt::VisibilityWelcome => 6,
                Receipt::Visibility => 7,
                Receipt::Relocated => 8,
            },
            Err(e) => failure(&mut s, e),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn prepare_seamless_handover() -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(Replica::Battle(c)) = s.client.as_mut() else {
            return failure(&mut s, "battle session required");
        };
        match c.prepare_seamless_handover() {
            Ok(Some(r)) => {
                s.events.clear();
                s.combat_ack = None;
                s.private_ack = None;
                s.output = r.encode_raw();
                s.output.len() as i32
            }
            Ok(None) => {
                s.output.clear();
                0
            }
            Err(e) => failure(&mut s, e),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn make_ack() -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Boundary { client, output, .. } = &mut *s;
        if let Some(Replica::Battle(c)) = client.as_ref() {
            let Some(ack) = c.acknowledgement() else {
                return failure(&mut s, "battle ACK missing");
            };
            output.clear();
            output.extend_from_slice(ack);
            return output.len() as i32;
        }
        let Some(a) = client.as_ref().and_then(|c| c.authority()) else {
            return failure(&mut s, "authority missing");
        };
        *output = wire::ack(a.epoch, a.tick, a.intent_seq);
        output.len() as i32
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn make_visibility_ack() -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(ack) = s.client.as_ref().and_then(|c| c.visibility_ack()) else {
            return failure(&mut s, "visibility ACK missing");
        };
        s.output.clear();
        s.output.extend_from_slice(&ack);
        20
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn sample_remotes(now_us: u64) -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Boundary { client, output, .. } = &mut *s;
        let Some(c) = client.as_mut() else {
            return failure(&mut s, "map missing");
        };
        let samples = match c.sample_remotes(now_us) {
            Ok(v) => v,
            Err(e) => return failure(&mut s, e),
        };
        output.clear();
        output.reserve(4 + samples.len() * 40);
        output.extend_from_slice(&(samples.len() as u32).to_le_bytes());
        for sample in samples {
            for n in [
                sample.entity.index,
                sample.entity.generation,
                sample.position.x as u32,
                sample.position.y as u32,
                sample.movement as u32,
                sample.failures,
                sample.motion_from.x as u32,
                sample.motion_from.y as u32,
                sample.motion_to.x as u32,
                sample.motion_to.y as u32,
            ] {
                output.extend_from_slice(&n.to_le_bytes());
            }
        }
        output.len() as i32
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn make_ping(now_us: u64) -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(c) = s.client.as_mut() else {
            return failure(&mut s, "map missing");
        };
        match c.ping(now_us) {
            Ok(b) => {
                s.output = b;
                s.output.len() as i32
            }
            Err(e) => failure(&mut s, e),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn disconnect() -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.events.clear();
        s.combat_ack = None;
        s.private_ack = None;
        let Some(c) = s.client.as_mut() else {
            return 0;
        };
        let result = match c {
            Replica::Movement(c) => c.disconnect(),
            Replica::Battle(c) => c.disconnect(),
        };
        match result {
            Ok(()) => 0,
            Err(e) => failure(&mut s, e),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn sample(now_us: u64) -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Boundary { client, output, .. } = &mut *s;
        let Some(c) = client.as_mut() else {
            return failure(&mut s, "map missing");
        };
        let sample = match c.sample(now_us) {
            Ok(v) => v,
            Err(e) => return failure(&mut s, e),
        };
        let epoch = c.epoch();
        output.clear();
        output.resize(140, 0);
        let b = output.as_mut_slice();
        for (at, p) in [
            (0, sample.authoritative),
            (8, sample.logical),
            (16, sample.presentation),
            (100, sample.predicted_presentation),
            (120, sample.motion_from),
            (128, sample.motion_to),
        ] {
            b[at..at + 4].copy_from_slice(&p.x.to_le_bytes());
            b[at + 4..at + 8].copy_from_slice(&p.y.to_le_bytes());
        }
        b[24..32].copy_from_slice(&sample.tick.to_le_bytes());
        b[32..40].copy_from_slice(&sample.intent_seq.to_le_bytes());
        for (at, n) in [
            (40, u32::from(wire::phase_code(sample.phase))),
            (44, sample.pending as u32),
            (48, u32::from(sample.frozen)),
            (52, sample.navigation_work),
        ] {
            b[at..at + 4].copy_from_slice(&n.to_le_bytes());
        }
        b[56..72].copy_from_slice(&sample.raw_error_squared.to_le_bytes());
        b[72..88].copy_from_slice(&sample.replay_error_squared.to_le_bytes());
        b[88..96].copy_from_slice(&epoch.to_le_bytes());
        b[96..100].copy_from_slice(&u32::from(wire::phase_code(sample.authority_phase)).to_le_bytes());
        b[108..112].copy_from_slice(&sample.display_work.to_le_bytes());
        b[112..116].copy_from_slice(&u32::from(sample.display_waiting).to_le_bytes());
        b[116..120].copy_from_slice(&sample.display_failures.to_le_bytes());
        b[136..140].copy_from_slice(&u32::from(sample.moving).to_le_bytes());
        140
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn display_segment_clear(ax: i32, ay: i32, bx: i32, by: i32) -> u32 {
    STATE.with(|s| {
        s.borrow()
            .client
            .as_ref()
            .is_some_and(|c| c.display_segment_is_clear(GridPosition { x: ax, y: ay }, GridPosition { x: bx, y: by }))
            as u32
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn select_goal(x: i32, y: i32, radius: u32) -> i32 {
    resolve_goal(x, y, radius, false)
}

#[unsafe(no_mangle)]
pub extern "C" fn select_route_goal(x: i32, y: i32, radius: u32) -> i32 {
    resolve_goal(x, y, radius, true)
}

fn resolve_goal(x: i32, y: i32, radius: u32, shoreline: bool) -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        if radius > 32 {
            return failure(&mut s, "target radius");
        }
        let Some(p) = s.client.as_ref().and_then(|c| c.select_route_goal(GridPosition { x, y }, radius as u8, shoreline)) else {
            return 0;
        };
        s.output.clear();
        s.output.extend_from_slice(&p.x.to_le_bytes());
        s.output.extend_from_slice(&p.y.to_le_bytes());
        8
    })
}

/// Typed presentation copy of the validated IP replica. No JS wire decoder.
#[unsafe(no_mangle)]
pub extern "C" fn battle_components() -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Boundary { client, output, .. } = &mut *s;
        let Some(Replica::Battle(c)) = client.as_ref() else {
            return failure(&mut s, "battle missing");
        };
        let rows = c.components();
        let total = 12 + rows.len() * 88;
        output.clear();
        output.resize(total, 0);
        put32(output, 0, rows.len() as u32);
        put64(output, 4, c.component_sample_ms());
        for (i, v) in rows.iter().enumerate() {
            let at = 12 + i * 88;
            put_entity(output, at, v.entity);
            put32(output, at + 8, v.record.key.kind as u32);
            put32(output, at + 12, v.record.key.instance);
            put32(output, at + 16, v.record.scope as u32);
            put32(output, at + 20, u32::from(v.record.fields.mask()));
            for field in 0..16 {
                put32(output, at + 24 + field * 4, v.record.fields.get(field).unwrap_or(0));
            }
        }
        total as i32
    })
}

/// Canonical Actor presentation from the same decoder used for native targets.
#[unsafe(no_mangle)]
pub extern "C" fn battle_actors() -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let mut out = std::mem::take(&mut s.output);
        let Some(Replica::Battle(c)) = &s.client else {
            return failure(&mut s, "battle missing");
        };
        crate::actor_view::encode(c.actors(), &mut out);
        s.output = out;
        s.output.len() as i32
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn simulation_witness() -> u32 {
    STATE.with(|s| s.borrow().client.as_ref().map_or(0, |c| c.simulation_witness()))
}

#[unsafe(no_mangle)]
pub extern "C" fn received_sequence() -> u64 {
    STATE.with(|s| match s.borrow().client.as_ref() {
        Some(Replica::Battle(client)) => client.metadata().map_or(0, |owner| owner.received),
        Some(Replica::Movement(client)) => client.received_sequence(),
        None => 0,
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn configure_wire_security(enabled: u32, length: u32) -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        if enabled == 0 {
            s.security = infinite_protocol::security::WireSecurityEndpoint::Plaintext;
            return 0;
        }
        if length as usize > s.input.len() {
            return failure(&mut s, "input capacity");
        }
        match infinite_protocol::security::SessionKeyMaterial::from_bootstrap_bytes(&s.input[..length as usize]) {
            Ok(keys) => {
                s.security = infinite_protocol::security::WireSecurityEndpoint::Sealed(
                    infinite_protocol::security::WireCipher::new_client(keys),
                );
                0
            }
            Err(e) => failure(&mut s, e),
        }
    })
}

/// Accept a signed cluster hello followed by optional trusted account bootstrap bytes.
#[unsafe(no_mangle)]
pub extern "C" fn prepare_edge_hello(hello_len: u32, key_len: u32) -> i32 {
    use infinite_protocol::{
        cluster::{decode_cluster_frame, ClusterWireFrame},
        federation::RealmPassportWire,
        security::*,
    };
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        let n = hello_len as usize;
        let Some(hello) = state.input.get(..n) else {
            return failure(&mut state, "edge hello length");
        };
        let fields = match decode_cluster_frame(hello) {
            Ok(ClusterWireFrame::ClientTicketHello(w)) => {
                Some((w.account_id, None, w.lease_id, w.signature))
            }
            Ok(ClusterWireFrame::ClientRedirectResume(w)) => {
                Some((w.account_id, None, w.lease_id, w.resume_ticket_mac))
            }
            Ok(ClusterWireFrame::GuestRedirectResume {
                resume: w,
                home_realm,
            }) => Some((w.account_id, Some(home_realm), w.lease_id, w.resume_ticket_mac)),
            _ => RealmPassportWire::decode(hello).ok().map(|w| {
                (
                    w.player.local_account_id,
                    Some(w.player.home_realm.0),
                    w.target_lease_id,
                    w.home_to_host_mac,
                )
            }),
        };
        let Some((account, realm, lease, mac)) = fields else {
            return failure(&mut state, "edge hello");
        };
        state.security = if key_len == 0 {
            WireSecurityEndpoint::Plaintext
        } else {
            let Some(bytes) = state.input.get(n..n.saturating_add(key_len as usize)) else {
                return failure(&mut state, "bootstrap length");
            };
            let keys = match SessionKeyMaterial::from_bootstrap_bytes(bytes) {
                Ok(keys) => keys.derive_subsession(mac[..16].try_into().unwrap()),
                Err(e) => return failure(&mut state, e),
            };
            WireSecurityEndpoint::Sealed(WireCipher::new_client(keys))
        };
        state.output.clear();
        state.output.extend_from_slice(&account.to_le_bytes());
        state.output.extend_from_slice(&lease.to_le_bytes());
        if let Some(realm) = realm {
            state.output.extend_from_slice(&realm.to_le_bytes());
        }
        state.output.len() as i32
    })
}

fn take_redirect(
    state: &mut Boundary,
    account: u64,
    lease: u64,
    home_realm: Option<u32>,
) -> i32 {
    let Some(Replica::Battle(client)) = state.client.as_mut() else {
        return failure(state, "battle session required");
    };
    let notice = match client.prepare_seamless_handover() {
        Ok(Some(n)) => n,
        Ok(None) => {
            state.output.clear();
            return 0;
        }
        Err(e) => return failure(state, e),
    };
    state.events.clear();
    state.combat_ack = None;
    state.private_ack = None;
    let resume = notice.build_resume_hello(account, lease);
    let hello = resume.encode_for_realm(home_realm);
    state.output.clear();
    state
        .output
        .extend_from_slice(&(hello.len() as u32).to_le_bytes());
    state.output.extend_from_slice(&hello);
    state
        .output
        .extend_from_slice(notice.ws_endpoint().as_bytes());
    state.output.len() as i32
}

#[unsafe(no_mangle)]
pub extern "C" fn take_edge_redirect(account: u64, lease: u64) -> i32 {
    STATE.with(|state| take_redirect(&mut state.borrow_mut(), account, lease, None))
}

#[unsafe(no_mangle)]
pub extern "C" fn take_guest_redirect(account: u64, lease: u64, realm: u32) -> i32 {
    STATE.with(|state| take_redirect(&mut state.borrow_mut(), account, lease, Some(realm)))
}

#[unsafe(no_mangle)]
pub extern "C" fn seal_wire_packet(length: u32) -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        if length as usize > s.input.len() {
            return failure(&mut s, "input capacity");
        }
        let witness = s.client.as_ref().map_or(0, |c| c.simulation_witness());
        let Boundary {
            input,
            output,
            security,
            ..
        } = &mut *s;
        match security.seal(&input[..length as usize], witness) {
            Ok(v) => {
                *output = v;
                output.len() as i32
            }
            Err(e) => failure(&mut s, e),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn open_wire_packet(length: u32) -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        if length as usize > s.input.len() {
            return failure(&mut s, "input capacity");
        }
        let Boundary {
            input,
            output,
            security,
            ..
        } = &mut *s;
        match security.open(&input[..length as usize]) {
            Ok(opened) => {
                *output = opened.payload;
                output.len() as i32
            }
            Err(e) => failure(&mut s, e),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn seal_wire_datagram(length: u32) -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        if length as usize > s.input.len() {
            return failure(&mut s, "input capacity");
        }
        let witness = s.client.as_ref().map_or(0, |c| c.simulation_witness());
        let Boundary {
            input,
            output,
            security,
            ..
        } = &mut *s;
        match security.seal_datagram(&input[..length as usize], witness) {
            Ok(v) => {
                *output = v;
                output.len() as i32
            }
            Err(e) => failure(&mut s, e),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn open_wire_datagram(length: u32) -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        if length as usize > s.input.len() {
            return failure(&mut s, "input capacity");
        }
        let Boundary {
            input,
            output,
            security,
            ..
        } = &mut *s;
        match security.open_datagram(&input[..length as usize]) {
            Ok(opened) => {
                *output = opened.payload;
                output.len() as i32
            }
            Err(e) => failure(&mut s, e),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn set_datagram_mode(enabled: u32) -> i32 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(c) = s.client.as_mut() else {
            return failure(&mut s, "map missing");
        };
        match c {
            Replica::Movement(mc) => mc.set_datagram_mode(enabled != 0),
            Replica::Battle(bc) => bc.set_datagram_mode(enabled != 0),
        }
        0
    })
}
