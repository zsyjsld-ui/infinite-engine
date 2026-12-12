//! Kerckhoffs-compliant protocol security envelope:
//! - Server-owner `master_key` KDF & HMAC-SHA256 session tickets (`master_key` never leaves server);
//! - Build-salt bijective 256-entry `OpcodeTable` shuffling (`O(1)`);
//! - Zero-dependency RFC-style `ChaCha8` stream cipher + `SipHash-2-4` 64-bit frame MAC
//!   with monotonic anti-replay and piggybacked 32-bit `SimulationWitness` (`ISG1`, 28B header);
//! - Optional `Plaintext` pass-through mode for zero-friction local debugging.

use sha2::{Digest, Sha256};

pub const ENVELOPE_MAGIC: [u8; 4] = *b"ISG1";
pub const DATAGRAM_MAGIC: [u8; 4] = *b"ISD1";
pub const ENVELOPE_HEADER_BYTES: usize = 28;
pub const MAX_ENVELOPE_PAYLOAD_BYTES: usize = 256 * 1024;
pub const CLIENT_BOOTSTRAP_BYTES: usize = 112;
const STREAM_NONCE_DOMAIN: u8 = 0;
const DATAGRAM_NONCE_DOMAIN: u8 = 1;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketDirection {
    ClientToServer = 1,
    ServerToClient = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecurityError {
    PacketTooShort,
    PacketTooLarge,
    InvalidMagic,
    WrongDirection,
    ReplayOrOutOfOrder,
    AuthenticationFailed,
    TicketExpired,
    TicketInvalid,
    BootstrapLength,
}

// ============================================================================
// Pure-Rust ChaCha8 Stream Cipher (zero heap allocations, `#![forbid(unsafe_code)]`)
// ============================================================================

#[inline]
fn quarter_round(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    state[a] = state[a].wrapping_add(state[b]);
    state[d] ^= state[a];
    state[d] = state[d].rotate_left(16);

    state[c] = state[c].wrapping_add(state[d]);
    state[b] ^= state[c];
    state[b] = state[b].rotate_left(12);

    state[a] = state[a].wrapping_add(state[b]);
    state[d] ^= state[a];
    state[d] = state[d].rotate_left(8);

    state[c] = state[c].wrapping_add(state[d]);
    state[b] ^= state[c];
    state[b] = state[b].rotate_left(7);
}

fn chacha8_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    const CONSTANTS: [u32; 4] = [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574];
    let mut state = [0u32; 16];
    state[0..4].copy_from_slice(&CONSTANTS);
    for i in 0..8 {
        state[4 + i] = u32::from_le_bytes(key[i * 4..i * 4 + 4].try_into().unwrap());
    }
    state[12] = counter;
    for i in 0..3 {
        state[13 + i] = u32::from_le_bytes(nonce[i * 4..i * 4 + 4].try_into().unwrap());
    }
    let initial = state;

    // 8 rounds = 4 double-rounds.
    for _ in 0..4 {
        quarter_round(&mut state, 0, 4, 8, 12);
        quarter_round(&mut state, 1, 5, 9, 13);
        quarter_round(&mut state, 2, 6, 10, 14);
        quarter_round(&mut state, 3, 7, 11, 15);

        quarter_round(&mut state, 0, 5, 10, 15);
        quarter_round(&mut state, 1, 6, 11, 12);
        quarter_round(&mut state, 2, 7, 8, 13);
        quarter_round(&mut state, 3, 4, 9, 14);
    }

    let mut out = [0u8; 64];
    for i in 0..16 {
        let word = state[i].wrapping_add(initial[i]);
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    out
}

pub fn chacha8_xor_in_place(key: &[u8; 32], direction: PacketDirection, seq: u64, data: &mut [u8]) {
    chacha8_xor_domain_in_place(key, direction, STREAM_NONCE_DOMAIN, seq, data);
}

pub fn chacha8_xor_domain_in_place(
    key: &[u8; 32],
    direction: PacketDirection,
    domain: u8,
    seq: u64,
    data: &mut [u8],
) {
    let mut nonce = [0u8; 12];
    nonce[0] = direction as u8;
    nonce[1] = domain;
    nonce[4..12].copy_from_slice(&seq.to_le_bytes());
    let mut block_counter = 0u32;
    for chunk in data.chunks_mut(64) {
        let keystream = chacha8_block(key, block_counter, &nonce);
        block_counter = block_counter.wrapping_add(1);
        for (b, k) in chunk.iter_mut().zip(keystream.iter()) {
            *b ^= *k;
        }
    }
}

// ============================================================================
// Pure-Rust SipHash-2-4 (64-bit fast packet authentication tag)
// ============================================================================

#[inline]
fn sip_round(v0: &mut u64, v1: &mut u64, v2: &mut u64, v3: &mut u64) {
    *v0 = v0.wrapping_add(*v1);
    *v1 = v1.rotate_left(13);
    *v1 ^= *v0;
    *v0 = v0.rotate_left(32);

    *v2 = v2.wrapping_add(*v3);
    *v3 = v3.rotate_left(16);
    *v3 ^= *v2;

    *v0 = v0.wrapping_add(*v3);
    *v3 = v3.rotate_left(21);
    *v3 ^= *v0;

    *v2 = v2.wrapping_add(*v1);
    *v1 = v1.rotate_left(17);
    *v1 ^= *v2;
    *v2 = v2.rotate_left(32);
}

pub fn siphash24(key: &[u8; 16], header: &[u8], body: &[u8]) -> u64 {
    let k0 = u64::from_le_bytes(key[0..8].try_into().unwrap());
    let k1 = u64::from_le_bytes(key[8..16].try_into().unwrap());
    let mut v0 = k0 ^ 0x736f_6d65_7073_6575;
    let mut v1 = k1 ^ 0x646f_7261_6e64_6f6d;
    let mut v2 = k0 ^ 0x6c79_6765_6e65_7261;
    let mut v3 = k1 ^ 0x7465_6462_7974_6573;

    let total_len = header.len() + body.len();
    let mut tail = 0u64;
    let mut tail_len = 0usize;

    for &byte in header.iter().chain(body.iter()) {
        tail |= u64::from(byte) << (tail_len * 8);
        tail_len += 1;
        if tail_len == 8 {
            v3 ^= tail;
            sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
            sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
            v0 ^= tail;
            tail = 0;
            tail_len = 0;
        }
    }

    let final_word = tail | (((total_len & 0xff) as u64) << 56);
    v3 ^= final_word;
    sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
    sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
    v0 ^= final_word;

    v2 ^= 0xff;
    for _ in 0..4 {
        sip_round(&mut v0, &mut v1, &mut v2, &mut v3);
    }
    v0 ^ v1 ^ v2 ^ v3
}

// ============================================================================
// Build-Salt Bijective Opcode Shuffling (`OpcodeTable`)
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpcodeTable {
    enc: [u8; 256],
    dec: [u8; 256],
}

impl OpcodeTable {
    pub fn identity() -> Self {
        let mut t = [0u8; 256];
        let mut i = 0usize;
        while i < 256 {
            t[i] = i as u8;
            i += 1;
        }
        Self { enc: t, dec: t }
    }

    pub fn from_build_salt(build_salt: &[u8; 16]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(b"INFINITE-OPCODE-SALT-V1");
        hasher.update(build_salt);
        let seed: [u8; 32] = hasher.finalize().into();

        let mut perm = [0u8; 256];
        for (idx, slot) in perm.iter_mut().enumerate() {
            *slot = idx as u8;
        }

        // Deterministic unbiased-modulo-16bit Fisher-Yates using ChaCha8 stream blocks.
        let mut stream = [0u8; 64];
        let mut block_idx = 0u32;
        let mut cursor = 64usize;
        let nonce = [0xA5u8; 12];

        for i in (1..256).rev() {
            if cursor + 2 > 64 {
                stream = chacha8_block(&seed, block_idx, &nonce);
                block_idx += 1;
                cursor = 0;
            }
            let r = u16::from_le_bytes([stream[cursor], stream[cursor + 1]]) as usize;
            cursor += 2;
            let j = r % (i + 1);
            perm.swap(i, j);
        }

        let mut inv = [0u8; 256];
        for (plain, &shuffled) in perm.iter().enumerate() {
            inv[shuffled as usize] = plain as u8;
        }
        Self { enc: perm, dec: inv }
    }

    #[inline]
    pub fn encode(&self, raw: u8) -> u8 {
        self.enc[raw as usize]
    }

    #[inline]
    pub fn decode(&self, wire: u8) -> u8 {
        self.dec[wire as usize]
    }
}

// ============================================================================
// Server-Owner Master Key KDF & Handshake Ticket (`master_key` stays server-only)
// ============================================================================

fn hmac_sha256(key: &[u8; 32], message: &[u8]) -> [u8; 32] {
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..32 {
        ipad[i] ^= key[i];
        opad[i] ^= key[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(message);
    let inner_digest: [u8; 32] = inner.finalize().into();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    outer.finalize().into()
}

fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

fn constant_time_eq_u64(a: u64, b: u64) -> bool {
    (a ^ b) == 0
}

/// Signed login / map-transfer / reconnect ticket (`68 bytes`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HandshakeTicket {
    pub account: u64,
    pub map_id: u32,
    pub epoch: u64,
    pub expires_at_ms: u64,
    pub server_nonce: [u8; 16],
    pub mac: [u8; 32],
}

impl HandshakeTicket {
    pub fn issue(
        master_key: &[u8; 32],
        account: u64,
        map_id: u32,
        epoch: u64,
        expires_at_ms: u64,
        server_nonce: [u8; 16],
    ) -> Self {
        let mut msg = [0u8; 44];
        msg[0..8].copy_from_slice(&account.to_le_bytes());
        msg[8..12].copy_from_slice(&map_id.to_le_bytes());
        msg[12..20].copy_from_slice(&epoch.to_le_bytes());
        msg[20..28].copy_from_slice(&expires_at_ms.to_le_bytes());
        msg[28..44].copy_from_slice(&server_nonce);
        let mac = hmac_sha256(master_key, &msg);
        Self {
            account,
            map_id,
            epoch,
            expires_at_ms,
            server_nonce,
            mac,
        }
    }

    pub fn verify(&self, master_key: &[u8; 32], now_ms: u64) -> Result<(), SecurityError> {
        let expected = Self::issue(
            master_key,
            self.account,
            self.map_id,
            self.epoch,
            self.expires_at_ms,
            self.server_nonce,
        );
        if !constant_time_eq_32(&self.mac, &expected.mac) {
            return Err(SecurityError::TicketInvalid);
        }
        if now_ms >= self.expires_at_ms {
            return Err(SecurityError::TicketExpired);
        }
        Ok(())
    }
}

/// Ephemeral per-connection keys (`112 bytes` serializable bootstrap for WASM client;
/// never contains `master_key`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionKeyMaterial {
    pub build_salt: [u8; 16],
    pub c2s_cipher_key: [u8; 32],
    pub c2s_mac_key: [u8; 16],
    pub s2c_cipher_key: [u8; 32],
    pub s2c_mac_key: [u8; 16],
}

impl SessionKeyMaterial {
    pub fn derive(
        master_key: &[u8; 32],
        build_salt: [u8; 16],
        account: u64,
        epoch: u64,
        server_nonce: &[u8; 16],
    ) -> Self {
        let derive_block = |label: &[u8]| -> [u8; 32] {
            let mut msg = Vec::with_capacity(64);
            msg.extend_from_slice(b"INFINITE-SESSION-KDF-V1:");
            msg.extend_from_slice(label);
            msg.extend_from_slice(&build_salt);
            msg.extend_from_slice(&account.to_le_bytes());
            msg.extend_from_slice(&epoch.to_le_bytes());
            msg.extend_from_slice(server_nonce);
            hmac_sha256(master_key, &msg)
        };
        let c2s_cipher_key = derive_block(b"c2s-enc");
        let s2c_cipher_key = derive_block(b"s2c-enc");
        let mac_material = derive_block(b"mac-pair");
        let mut c2s_mac_key = [0u8; 16];
        let mut s2c_mac_key = [0u8; 16];
        c2s_mac_key.copy_from_slice(&mac_material[0..16]);
        s2c_mac_key.copy_from_slice(&mac_material[16..32]);

        Self {
            build_salt,
            c2s_cipher_key,
            c2s_mac_key,
            s2c_cipher_key,
            s2c_mac_key,
        }
    }

    /// Derive connection-unique ephemeral keys from an account's 112B bootstrap material and a
    /// 16-byte handshake nonce (e.g., `&ticket.mac[0..16]` or `&resume_ticket_mac[0..16]`).
    /// Never requires `master_key`, enabling zero-RTT seamless cross-node handover & VPC relay!
    pub fn derive_subsession(&self, connection_nonce: &[u8; 16]) -> Self {
        let mut root_key = [0u8; 32];
        for i in 0..32 {
            root_key[i] = self.c2s_cipher_key[i] ^ self.s2c_cipher_key[i].rotate_left(7);
        }
        let derive_sub = |label: &[u8]| -> [u8; 32] {
            let mut msg = Vec::with_capacity(80);
            msg.extend_from_slice(b"INFINITE-SUBSESSION-KDF-V1:");
            msg.extend_from_slice(label);
            msg.extend_from_slice(&self.build_salt);
            msg.extend_from_slice(&self.c2s_mac_key);
            msg.extend_from_slice(&self.s2c_mac_key);
            msg.extend_from_slice(connection_nonce);
            hmac_sha256(&root_key, &msg)
        };
        let c2s_cipher_key = derive_sub(b"sub-c2s-enc");
        let s2c_cipher_key = derive_sub(b"sub-s2c-enc");
        let mac_pair = derive_sub(b"sub-mac-pair");
        let mut c2s_mac_key = [0u8; 16];
        let mut s2c_mac_key = [0u8; 16];
        c2s_mac_key.copy_from_slice(&mac_pair[0..16]);
        s2c_mac_key.copy_from_slice(&mac_pair[16..32]);
        Self {
            build_salt: self.build_salt,
            c2s_cipher_key,
            c2s_mac_key,
            s2c_cipher_key,
            s2c_mac_key,
        }
    }

    pub fn to_bootstrap_bytes(&self) -> [u8; CLIENT_BOOTSTRAP_BYTES] {
        let mut out = [0u8; CLIENT_BOOTSTRAP_BYTES];
        out[0..16].copy_from_slice(&self.build_salt);
        out[16..48].copy_from_slice(&self.c2s_cipher_key);
        out[48..64].copy_from_slice(&self.c2s_mac_key);
        out[64..96].copy_from_slice(&self.s2c_cipher_key);
        out[96..112].copy_from_slice(&self.s2c_mac_key);
        out
    }

    pub fn from_bootstrap_bytes(bytes: &[u8]) -> Result<Self, SecurityError> {
        if bytes.len() != CLIENT_BOOTSTRAP_BYTES {
            return Err(SecurityError::BootstrapLength);
        }
        Ok(Self {
            build_salt: bytes[0..16].try_into().unwrap(),
            c2s_cipher_key: bytes[16..48].try_into().unwrap(),
            c2s_mac_key: bytes[48..64].try_into().unwrap(),
            s2c_cipher_key: bytes[64..96].try_into().unwrap(),
            s2c_mac_key: bytes[96..112].try_into().unwrap(),
        })
    }
}

// ============================================================================
// `WireCipher` & `WireSecurityEndpoint` (`Plaintext` or `Sealed` duplex endpoint)
// ============================================================================

#[derive(Clone, Debug)]
pub struct OpenedPacket {
    pub sequence: u64,
    pub witness: u32,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct WireCipher {
    opcodes: OpcodeTable,
    send_direction: PacketDirection,
    recv_direction: PacketDirection,
    send_cipher_key: [u8; 32],
    send_mac_key: [u8; 16],
    recv_cipher_key: [u8; 32],
    recv_mac_key: [u8; 16],
    next_send_seq: u64,
    last_recv_seq: u64,
    next_dgram_send_seq: u64,
    highest_dgram_recv_seq: u64,
    dgram_replay_window: u64,
}

impl WireCipher {
    pub fn new_client(keys: SessionKeyMaterial) -> Self {
        Self {
            opcodes: OpcodeTable::from_build_salt(&keys.build_salt),
            send_direction: PacketDirection::ClientToServer,
            recv_direction: PacketDirection::ServerToClient,
            send_cipher_key: keys.c2s_cipher_key,
            send_mac_key: keys.c2s_mac_key,
            recv_cipher_key: keys.s2c_cipher_key,
            recv_mac_key: keys.s2c_mac_key,
            next_send_seq: 1,
            last_recv_seq: 0,
            next_dgram_send_seq: 1,
            highest_dgram_recv_seq: 0,
            dgram_replay_window: 0,
        }
    }

    pub fn new_server(keys: SessionKeyMaterial) -> Self {
        Self {
            opcodes: OpcodeTable::from_build_salt(&keys.build_salt),
            send_direction: PacketDirection::ServerToClient,
            recv_direction: PacketDirection::ClientToServer,
            send_cipher_key: keys.s2c_cipher_key,
            send_mac_key: keys.s2c_mac_key,
            recv_cipher_key: keys.c2s_cipher_key,
            recv_mac_key: keys.c2s_mac_key,
            next_send_seq: 1,
            last_recv_seq: 0,
            next_dgram_send_seq: 1,
            highest_dgram_recv_seq: 0,
            dgram_replay_window: 0,
        }
    }

    pub fn seal(&mut self, plaintext: &[u8], witness: u32) -> Result<Vec<u8>, SecurityError> {
        if plaintext.is_empty() {
            return Err(SecurityError::PacketTooShort);
        }
        if plaintext.len() > MAX_ENVELOPE_PAYLOAD_BYTES {
            return Err(SecurityError::PacketTooLarge);
        }
        let seq = self.next_send_seq;
        self.next_send_seq = self
            .next_send_seq
            .checked_add(1)
            .ok_or(SecurityError::ReplayOrOutOfOrder)?;

        let mut out = vec![0u8; ENVELOPE_HEADER_BYTES + plaintext.len()];
        let shuffled_op = self.opcodes.encode(plaintext[0]);
        out[0..4].copy_from_slice(&ENVELOPE_MAGIC);
        out[4] = self.send_direction as u8;
        out[5] = shuffled_op;
        out[6..8].copy_from_slice(&0u16.to_le_bytes());
        out[8..16].copy_from_slice(&seq.to_le_bytes());
        out[16..20].copy_from_slice(&witness.to_le_bytes());

        // Copy payload, replace byte 0 with shuffled opcode before stream XOR so
        // static header fingerprints ("NA01", "IB01", etc.) vanish completely!
        let body = &mut out[ENVELOPE_HEADER_BYTES..];
        body.copy_from_slice(plaintext);
        body[0] = shuffled_op;
        chacha8_xor_in_place(&self.send_cipher_key, self.send_direction, seq, body);

        let tag = siphash24(
            &self.send_mac_key,
            &out[0..20],
            &out[ENVELOPE_HEADER_BYTES..],
        );
        out[20..28].copy_from_slice(&tag.to_le_bytes());
        Ok(out)
    }

    pub fn open(&mut self, frame: &[u8]) -> Result<OpenedPacket, SecurityError> {
        if frame.len() <= ENVELOPE_HEADER_BYTES {
            return Err(SecurityError::PacketTooShort);
        }
        let payload_len = frame.len() - ENVELOPE_HEADER_BYTES;
        if payload_len > MAX_ENVELOPE_PAYLOAD_BYTES {
            return Err(SecurityError::PacketTooLarge);
        }
        if frame[0..4] != ENVELOPE_MAGIC {
            return Err(SecurityError::InvalidMagic);
        }
        if frame[4] != self.recv_direction as u8 {
            return Err(SecurityError::WrongDirection);
        }
        let seq = u64::from_le_bytes(frame[8..16].try_into().unwrap());
        if seq <= self.last_recv_seq {
            return Err(SecurityError::ReplayOrOutOfOrder);
        }
        let witness = u32::from_le_bytes(frame[16..20].try_into().unwrap());
        let supplied_tag = u64::from_le_bytes(frame[20..28].try_into().unwrap());
        let expected_tag = siphash24(
            &self.recv_mac_key,
            &frame[0..20],
            &frame[ENVELOPE_HEADER_BYTES..],
        );
        if !constant_time_eq_u64(supplied_tag, expected_tag) {
            return Err(SecurityError::AuthenticationFailed);
        }

        let mut payload = frame[ENVELOPE_HEADER_BYTES..].to_vec();
        chacha8_xor_in_place(&self.recv_cipher_key, self.recv_direction, seq, &mut payload);
        if payload[0] != frame[5] {
            return Err(SecurityError::AuthenticationFailed);
        }
        payload[0] = self.opcodes.decode(payload[0]);
        self.last_recv_seq = seq;

        Ok(OpenedPacket {
            sequence: seq,
            witness,
            payload,
        })
    }

    /// Seal an unreliable QUIC/UDP datagram (`ISD1`) using an independent datagram nonce counter
    /// and domain-separated ChaCha8 keystream so dropped or reordered UDP datagrams never
    /// desynchronize reliable `ISG1` stream nonces.
    pub fn seal_datagram(&mut self, plaintext: &[u8], witness: u32) -> Result<Vec<u8>, SecurityError> {
        if plaintext.is_empty() {
            return Err(SecurityError::PacketTooShort);
        }
        if plaintext.len() > MAX_ENVELOPE_PAYLOAD_BYTES {
            return Err(SecurityError::PacketTooLarge);
        }
        let seq = self.next_dgram_send_seq;
        self.next_dgram_send_seq = self
            .next_dgram_send_seq
            .checked_add(1)
            .ok_or(SecurityError::ReplayOrOutOfOrder)?;

        let mut out = vec![0u8; ENVELOPE_HEADER_BYTES + plaintext.len()];
        let shuffled_op = self.opcodes.encode(plaintext[0]);
        out[0..4].copy_from_slice(&DATAGRAM_MAGIC);
        out[4] = self.send_direction as u8;
        out[5] = shuffled_op;
        out[6..8].copy_from_slice(&0u16.to_le_bytes());
        out[8..16].copy_from_slice(&seq.to_le_bytes());
        out[16..20].copy_from_slice(&witness.to_le_bytes());

        let body = &mut out[ENVELOPE_HEADER_BYTES..];
        body.copy_from_slice(plaintext);
        body[0] = shuffled_op;
        chacha8_xor_domain_in_place(
            &self.send_cipher_key,
            self.send_direction,
            DATAGRAM_NONCE_DOMAIN,
            seq,
            body,
        );

        let tag = siphash24(
            &self.send_mac_key,
            &out[0..20],
            &out[ENVELOPE_HEADER_BYTES..],
        );
        out[20..28].copy_from_slice(&tag.to_le_bytes());
        Ok(out)
    }

    /// Authenticate and decrypt an unreliable QUIC/UDP datagram (`ISD1`) with an RFC 6479
    /// 64-packet sliding anti-replay window (MAC verified before mutating window state).
    pub fn open_datagram(&mut self, frame: &[u8]) -> Result<OpenedPacket, SecurityError> {
        if frame.len() <= ENVELOPE_HEADER_BYTES {
            return Err(SecurityError::PacketTooShort);
        }
        let payload_len = frame.len() - ENVELOPE_HEADER_BYTES;
        if payload_len > MAX_ENVELOPE_PAYLOAD_BYTES {
            return Err(SecurityError::PacketTooLarge);
        }
        if frame[0..4] != DATAGRAM_MAGIC {
            return Err(SecurityError::InvalidMagic);
        }
        if frame[4] != self.recv_direction as u8 {
            return Err(SecurityError::WrongDirection);
        }
        let seq = u64::from_le_bytes(frame[8..16].try_into().unwrap());
        if seq == 0 {
            return Err(SecurityError::ReplayOrOutOfOrder);
        }
        if self.highest_dgram_recv_seq > 0 && seq <= self.highest_dgram_recv_seq {
            let diff = self.highest_dgram_recv_seq - seq;
            if diff >= 64 || (self.dgram_replay_window & (1u64 << diff)) != 0 {
                return Err(SecurityError::ReplayOrOutOfOrder);
            }
        }
        let witness = u32::from_le_bytes(frame[16..20].try_into().unwrap());
        let supplied_tag = u64::from_le_bytes(frame[20..28].try_into().unwrap());
        let expected_tag = siphash24(
            &self.recv_mac_key,
            &frame[0..20],
            &frame[ENVELOPE_HEADER_BYTES..],
        );
        if !constant_time_eq_u64(supplied_tag, expected_tag) {
            return Err(SecurityError::AuthenticationFailed);
        }

        let mut payload = frame[ENVELOPE_HEADER_BYTES..].to_vec();
        chacha8_xor_domain_in_place(
            &self.recv_cipher_key,
            self.recv_direction,
            DATAGRAM_NONCE_DOMAIN,
            seq,
            &mut payload,
        );
        if payload[0] != frame[5] {
            return Err(SecurityError::AuthenticationFailed);
        }
        payload[0] = self.opcodes.decode(payload[0]);

        if seq > self.highest_dgram_recv_seq {
            let shift = seq - self.highest_dgram_recv_seq;
            self.dgram_replay_window = if self.highest_dgram_recv_seq == 0 || shift >= 64 {
                1
            } else {
                (self.dgram_replay_window << shift) | 1
            };
            self.highest_dgram_recv_seq = seq;
        } else {
            let diff = self.highest_dgram_recv_seq - seq;
            self.dgram_replay_window |= 1u64 << diff;
        }

        Ok(OpenedPacket {
            sequence: seq,
            witness,
            payload,
        })
    }
}

#[derive(Clone, Debug, Default)]
pub enum WireSecurityEndpoint {
    #[default]
    Plaintext,
    Sealed(WireCipher),
}

impl WireSecurityEndpoint {
    pub fn is_sealed(&self) -> bool {
        matches!(self, Self::Sealed(_))
    }

    pub fn seal(&mut self, plaintext: &[u8], witness: u32) -> Result<Vec<u8>, SecurityError> {
        match self {
            Self::Plaintext => Ok(plaintext.to_vec()),
            Self::Sealed(cipher) => cipher.seal(plaintext, witness),
        }
    }

    pub fn seal_datagram(&mut self, plaintext: &[u8], witness: u32) -> Result<Vec<u8>, SecurityError> {
        match self {
            Self::Plaintext => Ok(plaintext.to_vec()),
            Self::Sealed(cipher) => cipher.seal_datagram(plaintext, witness),
        }
    }

    pub fn open(&mut self, wire_bytes: &[u8]) -> Result<OpenedPacket, SecurityError> {
        match self {
            Self::Plaintext => Ok(OpenedPacket {
                sequence: 0,
                witness: 0,
                payload: wire_bytes.to_vec(),
            }),
            Self::Sealed(cipher) => cipher.open(wire_bytes),
        }
    }

    pub fn open_datagram(&mut self, wire_bytes: &[u8]) -> Result<OpenedPacket, SecurityError> {
        match self {
            Self::Plaintext => Ok(OpenedPacket {
                sequence: 0,
                witness: 0,
                payload: wire_bytes.to_vec(),
            }),
            Self::Sealed(cipher) => cipher.open_datagram(wire_bytes),
        }
    }
}

/// Zero-cost deterministic 32-bit simulation trajectory witness shared by
/// `infinite-client` (WASM/native) and `infinite-guard` (authority verifier).
/// Folds the confirmed collision-map hash prefix and authoritative motion cursor
/// so headless packet-only bots cannot forge valid witnesses without maintaining
/// the synchronized replica state.
#[inline]
pub fn compute_authority_witness(
    map_hash: &[u8; 32],
    epoch: u64,
    tick: u64,
    position: infinite_core::GridPosition,
    intent_seq: u64,
    motion_revision: u32,
) -> u32 {
    let map_prefix = u64::from_le_bytes(map_hash[0..8].try_into().unwrap());
    let pos_packed = ((position.x as u32 as u64) << 32) | (position.y as u32 as u64);
    let mut h = map_prefix ^ 0x9E37_79B9_7F4A_7C15;
    for word in [
        epoch,
        tick,
        pos_packed,
        intent_seq,
        u64::from(motion_revision),
    ] {
        h ^= word;
        h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        h ^= h >> 30;
    }
    h = h.wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= h >> 31;
    let folded = (h as u32) ^ ((h >> 32) as u32);
    if folded == 0 { 1 } else { folded }
}
