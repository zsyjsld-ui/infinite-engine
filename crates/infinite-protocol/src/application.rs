//! Bounded application requests on an authenticated battle connection. This
//! sequence space is independent of movement/cast input.
//! - `kind = 1` (`Command`): 32-byte fixed scalar request (`kind: u16, argument: u32`);
//! - `kind = 2` (`Request` with `extra`): 32-byte fixed request with `extra: u16`;
//! - `kind = 3` (`PayloadRequest`): variable-length (`<= 512B`) request with optional wire
//!   `target: Option<EntityId>` (unscrambled & honeypot-checked at `infinite-guard`) + byte payload;
//! - `kind = 129` (`Reply`): bounded application reply (`<= 16` `u32` words).
use infinite_core::EntityId;

pub const MAX_REPLY_WORDS:usize=16;
pub const UNSUPPORTED:u16=u16::MAX;
pub const STALE:u16=u16::MAX-1;

pub const FRAME_KIND_COMMAND:u8=1;
pub const FRAME_KIND_EXTENDED:u8=2;
pub const FRAME_KIND_VARIABLE:u8=3;
pub const FRAME_KIND_REPLY:u8=129;

pub const VARIABLE_HEADER_BYTES:usize=32;
pub const VARIABLE_TARGET_BYTES:usize=8;
pub const MAX_VARIABLE_FRAME_BYTES:usize=512;
pub const MAX_VARIABLE_PAYLOAD_BYTES:usize=MAX_VARIABLE_FRAME_BYTES-VARIABLE_HEADER_BYTES;
pub const MAX_TARGETED_VARIABLE_PAYLOAD_BYTES:usize=MAX_VARIABLE_FRAME_BYTES-VARIABLE_HEADER_BYTES-VARIABLE_TARGET_BYTES;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Command{pub epoch:u64,pub sequence:u64,pub kind:u16,pub argument:u32}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Reply{pub epoch:u64,pub sequence:u64,pub status:u16,pub words:Vec<u32>}
impl Reply{
 pub fn new(command:Command,status:u16,words:&[u32])->Result<Self,&'static str>{
  Self::for_sequence(command.epoch,command.sequence,status,words)
 }
 pub fn for_sequence(epoch:u64,sequence:u64,status:u16,words:&[u32])->Result<Self,&'static str>{
  if epoch==0||sequence==0||words.len()>MAX_REPLY_WORDS{return Err("application reply bounds");}
  Ok(Self{epoch,sequence,status,words:words.to_vec()})
 }
}
fn header(bytes:&[u8],kind:u8)->Result<(),&'static str>{if bytes.len()<32||&bytes[..4]!=b"NA01"||bytes[4]!=kind||bytes[5..8]!=[0;3]{return Err("application header");}Ok(())}
fn q(bytes:&[u8],at:usize)->u64{u64::from_le_bytes(bytes[at..at+8].try_into().unwrap())}
fn s(bytes:&[u8],at:usize)->u16{u16::from_le_bytes(bytes[at..at+2].try_into().unwrap())}
fn d(bytes:&[u8],at:usize)->u32{u32::from_le_bytes(bytes[at..at+4].try_into().unwrap())}
fn base(kind:u8,epoch:u64,sequence:u64,len:usize)->Result<Vec<u8>,&'static str>{if epoch==0||sequence==0{return Err("application identity");}let mut b=vec![0;len];b[..4].copy_from_slice(b"NA01");b[4]=kind;b[8..16].copy_from_slice(&epoch.to_le_bytes());b[16..24].copy_from_slice(&sequence.to_le_bytes());Ok(b)}
pub fn command(c:Command)->Result<Vec<u8>,&'static str>{let mut b=base(1,c.epoch,c.sequence,32)?;b[24..26].copy_from_slice(&c.kind.to_le_bytes());b[28..32].copy_from_slice(&c.argument.to_le_bytes());Ok(b)}
pub fn decode_command(b:&[u8])->Result<Command,&'static str>{header(b,1)?;if b.len()!=32||s(b,26)!=0||q(b,8)==0||q(b,16)==0{return Err("application command");}Ok(Command{epoch:q(b,8),sequence:q(b,16),kind:s(b,24),argument:d(b,28)})}

/// An extended NA01 request adds one 16-bit application word in the reserved header space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub command: Command,
    pub extra: Option<u16>,
}

impl From<Command> for Request {
    fn from(command: Command) -> Self { Self { command, extra: None } }
}

impl Request {
    pub fn encode(self) -> Result<Vec<u8>, &'static str> {
        let mut bytes = command(self.command)?;
        if let Some(extra) = self.extra {
            bytes[4] = 2;
            bytes[26..28].copy_from_slice(&extra.to_le_bytes());
        }
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.get(4) != Some(&2) { return decode_command(bytes).map(Self::from); }
        header(bytes, 2)?;
        if bytes.len() != 32 || q(bytes, 8) == 0 || q(bytes, 16) == 0 { return Err("extended application command"); }
        Ok(Self { command: Command { epoch: q(bytes, 8), sequence: q(bytes, 16),
            kind: s(bytes, 24), argument: d(bytes, 28) }, extra: Some(s(bytes, 26)) })
    }
}

/// Variable-length `NA01` (`b[4] == 3`) request (`32..=512` bytes total) carrying an optional
/// session-scrambled `target: Option<EntityId>` (at fixed offset `b[32..40]` when `b[26] == 1`)
/// for social / stall-inspect / P2P-trade addressing plus a bounded opaque business payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PayloadRequest {
    pub epoch: u64,
    pub sequence: u64,
    pub kind: u16,
    pub flags: u8,
    pub target: Option<EntityId>,
    pub payload: Vec<u8>,
}

impl PayloadRequest {
    pub fn encode(&self) -> Result<Vec<u8>, &'static str> {
        encode_payload_request(self)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, &'static str> {
        decode_payload_request(bytes)
    }
}

pub fn encode_payload_request(req: &PayloadRequest) -> Result<Vec<u8>, &'static str> {
    let target_bytes = if req.target.is_some() { VARIABLE_TARGET_BYTES } else { 0 };
    let total = VARIABLE_HEADER_BYTES
        .checked_add(target_bytes)
        .and_then(|n| n.checked_add(req.payload.len()))
        .ok_or("application variable bounds")?;
    if total > MAX_VARIABLE_FRAME_BYTES {
        return Err("application variable bounds");
    }
    let mut b = base(FRAME_KIND_VARIABLE, req.epoch, req.sequence, total)?;
    b[24..26].copy_from_slice(&req.kind.to_le_bytes());
    b[26] = u8::from(req.target.is_some());
    b[27] = req.flags;
    b[28..30].copy_from_slice(&(req.payload.len() as u16).to_le_bytes());
    // b[30..32] == [0, 0] reserved
    let mut payload_at = VARIABLE_HEADER_BYTES;
    if let Some(t) = req.target {
        b[32..36].copy_from_slice(&t.index.to_le_bytes());
        b[36..40].copy_from_slice(&t.generation.to_le_bytes());
        payload_at += VARIABLE_TARGET_BYTES;
    }
    b[payload_at..].copy_from_slice(&req.payload);
    Ok(b)
}

pub fn decode_payload_request(b: &[u8]) -> Result<PayloadRequest, &'static str> {
    header(b, FRAME_KIND_VARIABLE)?;
    if b.len() > MAX_VARIABLE_FRAME_BYTES || q(b, 8) == 0 || q(b, 16) == 0 || s(b, 30) != 0 {
        return Err("application variable command");
    }
    let has_target = match b[26] {
        0 => false,
        1 => true,
        _ => return Err("application variable target flag"),
    };
    let flags = b[27];
    let payload_len = usize::from(s(b, 28));
    let target_bytes = if has_target { VARIABLE_TARGET_BYTES } else { 0 };
    if b.len() != VARIABLE_HEADER_BYTES + target_bytes + payload_len {
        return Err("application variable length");
    }
    let (target, payload_at) = if has_target {
        (
            Some(EntityId {
                index: d(b, 32),
                generation: d(b, 36),
            }),
            VARIABLE_HEADER_BYTES + VARIABLE_TARGET_BYTES,
        )
    } else {
        (None, VARIABLE_HEADER_BYTES)
    };
    Ok(PayloadRequest {
        epoch: q(b, 8),
        sequence: q(b, 16),
        kind: s(b, 24),
        flags,
        target,
        payload: b[payload_at..].to_vec(),
    })
}

/// Unified inbound `NA01` decoder accepting `kind = 1` (`Command`), `kind = 2` (`Request`),
/// and `kind = 3` (`PayloadRequest`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnyRequest {
    Fixed(Request),
    Variable(PayloadRequest),
}

impl AnyRequest {
    pub fn epoch(&self) -> u64 {
        match self {
            Self::Fixed(r) => r.command.epoch,
            Self::Variable(r) => r.epoch,
        }
    }

    pub fn sequence(&self) -> u64 {
        match self {
            Self::Fixed(r) => r.command.sequence,
            Self::Variable(r) => r.sequence,
        }
    }

    pub fn kind(&self) -> u16 {
        match self {
            Self::Fixed(r) => r.command.kind,
            Self::Variable(r) => r.kind,
        }
    }

    pub fn target(&self) -> Option<EntityId> {
        match self {
            Self::Fixed(_) => None,
            Self::Variable(r) => r.target,
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, &'static str> {
        match self {
            Self::Fixed(r) => (*r).encode(),
            Self::Variable(r) => r.encode(),
        }
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.get(4) == Some(&FRAME_KIND_VARIABLE) {
            decode_payload_request(bytes).map(Self::Variable)
        } else {
            Request::decode(bytes).map(Self::Fixed)
        }
    }
}

pub fn reply(r:&Reply)->Result<Vec<u8>,&'static str>{if r.words.len()>MAX_REPLY_WORDS{return Err("application reply bounds");}let mut b=base(129,r.epoch,r.sequence,32+r.words.len()*4)?;b[24..26].copy_from_slice(&r.status.to_le_bytes());b[26..28].copy_from_slice(&(r.words.len()as u16).to_le_bytes());for(i,word)in r.words.iter().enumerate(){b[32+i*4..36+i*4].copy_from_slice(&word.to_le_bytes());}Ok(b)}
pub fn decode_reply(b:&[u8])->Result<Reply,&'static str>{header(b,129)?;let count=usize::from(s(b,26));if count>MAX_REPLY_WORDS||b.len()!=32+count*4||d(b,28)!=0||q(b,8)==0||q(b,16)==0{return Err("application reply");}Ok(Reply{epoch:q(b,8),sequence:q(b,16),status:s(b,24),words:(0..count).map(|i|d(b,32+i*4)).collect()})}

#[cfg(test)]
mod variable_tests {
    use super::*;

    #[test]
    fn variable_na01_kind3_roundtrips_with_and_without_target_and_enforces_512b_cap() {
        let untargeted = PayloadRequest {
            epoch: 3,
            sequence: 11,
            kind: 201,
            flags: 0x05,
            target: None,
            payload: b"hello world chat".to_vec(),
        };
        let bytes_a = untargeted.encode().unwrap();
        assert_eq!(bytes_a.len(), 32 + 16);
        assert_eq!(PayloadRequest::decode(&bytes_a).unwrap(), untargeted);
        assert_eq!(AnyRequest::decode(&bytes_a).unwrap(), AnyRequest::Variable(untargeted));

        let targeted = PayloadRequest {
            epoch: 3,
            sequence: 12,
            kind: 202,
            flags: 0x80,
            target: Some(EntityId { index: 4096, generation: 7 }),
            payload: vec![0xAA; MAX_TARGETED_VARIABLE_PAYLOAD_BYTES],
        };
        let bytes_b = targeted.encode().unwrap();
        assert_eq!(bytes_b.len(), MAX_VARIABLE_FRAME_BYTES);
        assert_eq!(PayloadRequest::decode(&bytes_b).unwrap(), targeted);

        let too_big = PayloadRequest {
            epoch: 3,
            sequence: 13,
            kind: 202,
            flags: 0,
            target: Some(EntityId { index: 1, generation: 1 }),
            payload: vec![0u8; MAX_TARGETED_VARIABLE_PAYLOAD_BYTES + 1],
        };
        assert!(too_big.encode().is_err());
    }
}
