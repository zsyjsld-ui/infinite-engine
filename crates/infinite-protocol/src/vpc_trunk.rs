//! `IVPC\x01` Internal Gigabit VPC Multiplexed TCP Relay Trunk Codec (`G18`).
//!
//! Multiplexes hundreds of overflow single-world players (e.g., a 450-player Shabak Siege whose
//! public egress exceeds one `2C + 5M` CVM's `5 Mbps` NIC) over **ONE persistent internal Gigabit VPC
//! `TCP_NODELAY` connection** between a sibling **Relay Edge Node** and the **Authority World Node**:
//! - Fixed `10-byte` binary frame header (`magic: b"IVPC" (4B) + ver: 1 (1B) + kind: u8 (1B) + body_len: u32 LE (4B)`);
//! - Mutual HMAC-SHA256 authentication over `cluster_secret` (`TrunkHello` / `TrunkAccept`) so only
//!   authorized cluster nodes can open internal VPC trunks;
//! - Pure safe Rust (`#![forbid(unsafe_code)]`), zero I/O or clock dependencies, 100% WASM-clean.

use crate::cluster::{ClientRedirectResumeWire, ClusterWireFrame, decode_cluster_frame};
use infinite_core::GridPosition;
use sha2::{Digest, Sha256};

pub const VPC_TRUNK_MAGIC: [u8; 4] = *b"IVPC";
pub const VPC_TRUNK_VERSION: u8 = 1;
pub const VPC_TRUNK_HEADER_BYTES: usize = 10;
pub const MAX_VPC_TRUNK_BODY_BYTES: usize = 262_144;

const KIND_TRUNK_HELLO: u8 = 1;
const KIND_TRUNK_ACCEPT: u8 = 2;
const KIND_OPEN_TUNNEL: u8 = 3;
const KIND_TUNNEL_READY: u8 = 4;
const KIND_TUNNEL_REJECTED: u8 = 5;
const KIND_CLIENT_TO_AUTH: u8 = 6;
const KIND_AUTH_TO_CLIENT: u8 = 7;
const KIND_CLOSE_TUNNEL: u8 = 8;
const KIND_OPEN_GUEST_TUNNEL: u8 = 9;
const KIND_OPEN_PROFILED_GUEST: u8 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VpcTrunkError {
    Truncated,
    InvalidMagic,
    UnsupportedVersion,
    UnknownKind,
    PayloadTooLarge,
    Malformed,
    AuthenticationFailed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VpcTrunkFrame {
    TrunkHello {
        relay_node_id: u32,
        authority_node_id: u32,
        nonce: [u8; 16],
        mac: [u8; 32],
    },
    TrunkAccept {
        authority_node_id: u32,
        mac: [u8; 32],
    },
    OpenPlayerTunnel {
        tunnel_id: u64,
        account_id: u64,
        map_id: u32,
        channel_id: u16,
        map_epoch: u64,
    },
    OpenGuestTunnel {
        tunnel_id: u64, account_id: u64, home_realm: u32,
        map_id: u32, channel_id: u16, map_epoch: u64,
    },
    OpenProfiledGuest { tunnel_id: u64, home_realm: u32, resume: ClientRedirectResumeWire },
    PlayerTunnelReady {
        tunnel_id: u64,
        session_epoch: u64,
        map_hash: [u8; 32],
        owner_pos: GridPosition,
        welcome: Vec<u8>,
    },
    PlayerTunnelRejected {
        tunnel_id: u64,
        reason: u8,
    },
    ClientToAuthority {
        tunnel_id: u64,
        payload: Vec<u8>,
    },
    AuthorityToClient {
        tunnel_id: u64,
        payload: Vec<u8>,
    },
    ClosePlayerTunnel {
        tunnel_id: u64,
        account_id: u64,
    },
}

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

#[inline]
fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut d = 0u8;
    for i in 0..32 {
        d |= a[i] ^ b[i];
    }
    d == 0
}

pub fn sign_trunk_hello(
    cluster_secret: &[u8; 32],
    relay_node_id: u32,
    authority_node_id: u32,
    nonce: &[u8; 16],
) -> [u8; 32] {
    let mut msg = [0u8; 40];
    msg[0..16].copy_from_slice(b"IVPC-HELLO-V0001");
    msg[16..20].copy_from_slice(&relay_node_id.to_le_bytes());
    msg[20..24].copy_from_slice(&authority_node_id.to_le_bytes());
    msg[24..40].copy_from_slice(nonce);
    hmac_sha256(cluster_secret, &msg)
}

pub fn verify_trunk_hello(
    cluster_secret: &[u8; 32],
    expected_authority_node_id: u32,
    relay_node_id: u32,
    authority_node_id: u32,
    nonce: &[u8; 16],
    mac: &[u8; 32],
) -> Result<(), VpcTrunkError> {
    if authority_node_id != expected_authority_node_id || relay_node_id == 0 {
        return Err(VpcTrunkError::AuthenticationFailed);
    }
    let expected = sign_trunk_hello(cluster_secret, relay_node_id, authority_node_id, nonce);
    if !ct_eq_32(&expected, mac) {
        return Err(VpcTrunkError::AuthenticationFailed);
    }
    Ok(())
}

pub fn sign_trunk_accept(
    cluster_secret: &[u8; 32],
    relay_node_id: u32,
    authority_node_id: u32,
    nonce: &[u8; 16],
) -> [u8; 32] {
    sign_accept_with_domain(cluster_secret, relay_node_id, authority_node_id, nonce, b"IVPC-ACCPT-V0001")
}

fn sign_accept_with_domain(cluster_secret: &[u8; 32], relay_node_id: u32, authority_node_id: u32,
    nonce: &[u8; 16], domain: &[u8; 16]) -> [u8; 32] {
    let mut msg = [0u8; 40];
    msg[0..16].copy_from_slice(domain);
    msg[16..20].copy_from_slice(&relay_node_id.to_le_bytes());
    msg[20..24].copy_from_slice(&authority_node_id.to_le_bytes());
    msg[24..40].copy_from_slice(nonce);
    hmac_sha256(cluster_secret, &msg)
}

/// Legacy relays put their own node ID in the first nonce word. Mark the offer
/// in the redundant routing prefix, preserving the full per-connection suffix.
pub fn offer_guest_tunnels(nonce: &mut [u8; 16], relay: u32) {
    nonce[..4].copy_from_slice(&(!relay).to_le_bytes());
    nonce[4..8].copy_from_slice(b"IG02");
}

pub fn offered_guest_tunnels(nonce: &[u8; 16], relay: u32) -> bool {
    nonce[..4] == (!relay).to_le_bytes() && &nonce[4..8] == b"IG02"
}

pub fn sign_negotiated_accept(secret: &[u8; 32], relay: u32, authority: u32, nonce: &[u8; 16]) -> [u8; 32] {
    let domain = if offered_guest_tunnels(nonce, relay) { b"IVPC-ACCPT-G0002" } else { b"IVPC-ACCPT-V0001" };
    sign_accept_with_domain(secret, relay, authority, nonce, domain)
}

pub fn verify_negotiated_accept(secret: &[u8; 32], relay: u32, authority: u32,
    ack_authority: u32, nonce: &[u8; 16], mac: &[u8; 32]) -> Result<bool, VpcTrunkError> {
    if authority != ack_authority { return Err(VpcTrunkError::AuthenticationFailed); }
    if offered_guest_tunnels(nonce, relay) && ct_eq_32(&sign_negotiated_accept(secret, relay, authority, nonce), mac) {
        return Ok(true);
    }
    verify_trunk_accept(secret, relay, authority, ack_authority, nonce, mac)?;
    Ok(false)
}

pub fn verify_trunk_accept(
    cluster_secret: &[u8; 32],
    relay_node_id: u32,
    expected_authority_node_id: u32,
    authority_node_id: u32,
    nonce: &[u8; 16],
    mac: &[u8; 32],
) -> Result<(), VpcTrunkError> {
    if authority_node_id != expected_authority_node_id {
        return Err(VpcTrunkError::AuthenticationFailed);
    }
    let expected = sign_trunk_accept(cluster_secret, relay_node_id, authority_node_id, nonce);
    if !ct_eq_32(&expected, mac) {
        return Err(VpcTrunkError::AuthenticationFailed);
    }
    Ok(())
}

/// Inspect a `10-byte` `IVPC\x01` frame header and return `(kind, body_len)`.
pub fn decode_header(hdr: &[u8; VPC_TRUNK_HEADER_BYTES]) -> Result<(u8, usize), VpcTrunkError> {
    if hdr[0..4] != VPC_TRUNK_MAGIC {
        return Err(VpcTrunkError::InvalidMagic);
    }
    if hdr[4] != VPC_TRUNK_VERSION {
        return Err(VpcTrunkError::UnsupportedVersion);
    }
    let kind = hdr[5];
    let body_len = u32::from_le_bytes(hdr[6..10].try_into().unwrap()) as usize;
    if body_len > MAX_VPC_TRUNK_BODY_BYTES {
        return Err(VpcTrunkError::PayloadTooLarge);
    }
    Ok((kind, body_len))
}

impl VpcTrunkFrame {
    pub fn encode(&self) -> Result<Vec<u8>, VpcTrunkError> {
        let mut out = Vec::new();
        self.encode_into(&mut out)?;
        Ok(out)
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), VpcTrunkError> {
        out.clear();
        let write_hdr = |buf: &mut Vec<u8>, kind: u8, body_len: usize| -> Result<(), VpcTrunkError> {
            if body_len > MAX_VPC_TRUNK_BODY_BYTES {
                return Err(VpcTrunkError::PayloadTooLarge);
            }
            buf.reserve(VPC_TRUNK_HEADER_BYTES + body_len);
            buf.extend_from_slice(&VPC_TRUNK_MAGIC);
            buf.push(VPC_TRUNK_VERSION);
            buf.push(kind);
            buf.extend_from_slice(&(body_len as u32).to_le_bytes());
            Ok(())
        };

        match self {
            Self::TrunkHello {
                relay_node_id,
                authority_node_id,
                nonce,
                mac,
            } => {
                write_hdr(out, KIND_TRUNK_HELLO, 56)?;
                out.extend_from_slice(&relay_node_id.to_le_bytes());
                out.extend_from_slice(&authority_node_id.to_le_bytes());
                out.extend_from_slice(nonce);
                out.extend_from_slice(mac);
            }
            Self::TrunkAccept {
                authority_node_id,
                mac,
            } => {
                write_hdr(out, KIND_TRUNK_ACCEPT, 36)?;
                out.extend_from_slice(&authority_node_id.to_le_bytes());
                out.extend_from_slice(mac);
            }
            Self::OpenPlayerTunnel {
                tunnel_id,
                account_id,
                map_id,
                channel_id,
                map_epoch,
            } => {
                write_hdr(out, KIND_OPEN_TUNNEL, 30)?;
                out.extend_from_slice(&tunnel_id.to_le_bytes());
                out.extend_from_slice(&account_id.to_le_bytes());
                out.extend_from_slice(&map_id.to_le_bytes());
                out.extend_from_slice(&channel_id.to_le_bytes());
                out.extend_from_slice(&map_epoch.to_le_bytes());
            }
            Self::OpenProfiledGuest { tunnel_id, home_realm, resume } => {
                if resume.guest_stats.is_none() {
                    return Err(VpcTrunkError::Malformed);
                }
                let hello = resume.encode_for_realm(Some(*home_realm));
                write_hdr(out, KIND_OPEN_PROFILED_GUEST, 8 + hello.len())?;
                out.extend_from_slice(&tunnel_id.to_le_bytes());
                out.extend_from_slice(&hello);
            }
            Self::OpenGuestTunnel { tunnel_id, account_id, home_realm, map_id, channel_id, map_epoch } => {
                write_hdr(out, KIND_OPEN_GUEST_TUNNEL, 34)?;
                out.extend_from_slice(&tunnel_id.to_le_bytes());
                out.extend_from_slice(&account_id.to_le_bytes());
                out.extend_from_slice(&map_id.to_le_bytes());
                out.extend_from_slice(&channel_id.to_le_bytes());
                out.extend_from_slice(&map_epoch.to_le_bytes());
                out.extend_from_slice(&home_realm.to_le_bytes());
            }
            Self::PlayerTunnelReady {
                tunnel_id,
                session_epoch,
                map_hash,
                owner_pos,
                welcome,
            } => {
                write_hdr(out, KIND_TUNNEL_READY, 56 + welcome.len())?;
                out.extend_from_slice(&tunnel_id.to_le_bytes());
                out.extend_from_slice(&session_epoch.to_le_bytes());
                out.extend_from_slice(map_hash);
                out.extend_from_slice(&owner_pos.x.to_le_bytes());
                out.extend_from_slice(&owner_pos.y.to_le_bytes());
                out.extend_from_slice(welcome);
            }
            Self::PlayerTunnelRejected { tunnel_id, reason } => {
                write_hdr(out, KIND_TUNNEL_REJECTED, 9)?;
                out.extend_from_slice(&tunnel_id.to_le_bytes());
                out.push(*reason);
            }
            Self::ClientToAuthority { tunnel_id, payload } => {
                write_hdr(out, KIND_CLIENT_TO_AUTH, 8 + payload.len())?;
                out.extend_from_slice(&tunnel_id.to_le_bytes());
                out.extend_from_slice(payload);
            }
            Self::AuthorityToClient { tunnel_id, payload } => {
                write_hdr(out, KIND_AUTH_TO_CLIENT, 8 + payload.len())?;
                out.extend_from_slice(&tunnel_id.to_le_bytes());
                out.extend_from_slice(payload);
            }
            Self::ClosePlayerTunnel {
                tunnel_id,
                account_id,
            } => {
                write_hdr(out, KIND_CLOSE_TUNNEL, 16)?;
                out.extend_from_slice(&tunnel_id.to_le_bytes());
                out.extend_from_slice(&account_id.to_le_bytes());
            }
        }
        Ok(())
    }

    pub fn decode_body(kind: u8, body: &[u8]) -> Result<Self, VpcTrunkError> {
        if body.len() > MAX_VPC_TRUNK_BODY_BYTES {
            return Err(VpcTrunkError::PayloadTooLarge);
        }
        let u32_at = |at: usize| u32::from_le_bytes(body[at..at + 4].try_into().unwrap());
        let u64_at = |at: usize| u64::from_le_bytes(body[at..at + 8].try_into().unwrap());

        match kind {
            KIND_TRUNK_HELLO => {
                if body.len() != 56 {
                    return Err(VpcTrunkError::Malformed);
                }
                Ok(Self::TrunkHello {
                    relay_node_id: u32_at(0),
                    authority_node_id: u32_at(4),
                    nonce: body[8..24].try_into().unwrap(),
                    mac: body[24..56].try_into().unwrap(),
                })
            }
            KIND_TRUNK_ACCEPT => {
                if body.len() != 36 {
                    return Err(VpcTrunkError::Malformed);
                }
                Ok(Self::TrunkAccept {
                    authority_node_id: u32_at(0),
                    mac: body[4..36].try_into().unwrap(),
                })
            }
            KIND_OPEN_TUNNEL => {
                if body.len() != 30 {
                    return Err(VpcTrunkError::Malformed);
                }
                Ok(Self::OpenPlayerTunnel {
                    tunnel_id: u64_at(0),
                    account_id: u64_at(8),
                    map_id: u32_at(16),
                    channel_id: u16::from_le_bytes(body[20..22].try_into().unwrap()),
                    map_epoch: u64_at(22),
                })
            }
            KIND_OPEN_PROFILED_GUEST => {
                let hello = body.get(8..).ok_or(VpcTrunkError::Truncated)?;
                match decode_cluster_frame(hello) {
                    Ok(ClusterWireFrame::GuestRedirectResume { resume, home_realm }) if resume.guest_stats.is_some() =>
                        Ok(Self::OpenProfiledGuest { tunnel_id: u64_at(0), home_realm, resume }),
                    _ => Err(VpcTrunkError::Malformed),
                }
            }
            KIND_OPEN_GUEST_TUNNEL => {
                if body.len() != 34 { return Err(VpcTrunkError::Malformed); }
                Ok(Self::OpenGuestTunnel { tunnel_id:u64_at(0), account_id:u64_at(8), map_id:u32_at(16),
                    channel_id:u16::from_le_bytes(body[20..22].try_into().unwrap()), map_epoch:u64_at(22), home_realm:u32_at(30) })
            }
            KIND_TUNNEL_READY => {
                if body.len() < 56 {
                    return Err(VpcTrunkError::Malformed);
                }
                Ok(Self::PlayerTunnelReady {
                    tunnel_id: u64_at(0),
                    session_epoch: u64_at(8),
                    map_hash: body[16..48].try_into().unwrap(),
                    owner_pos: GridPosition {
                        x: u32_at(48) as i32,
                        y: u32_at(52) as i32,
                    },
                    welcome: body[56..].to_vec(),
                })
            }
            KIND_TUNNEL_REJECTED => {
                if body.len() != 9 {
                    return Err(VpcTrunkError::Malformed);
                }
                Ok(Self::PlayerTunnelRejected {
                    tunnel_id: u64_at(0),
                    reason: body[8],
                })
            }
            KIND_CLIENT_TO_AUTH => {
                if body.len() < 8 {
                    return Err(VpcTrunkError::Malformed);
                }
                Ok(Self::ClientToAuthority {
                    tunnel_id: u64_at(0),
                    payload: body[8..].to_vec(),
                })
            }
            KIND_AUTH_TO_CLIENT => {
                if body.len() < 8 {
                    return Err(VpcTrunkError::Malformed);
                }
                Ok(Self::AuthorityToClient {
                    tunnel_id: u64_at(0),
                    payload: body[8..].to_vec(),
                })
            }
            KIND_CLOSE_TUNNEL => {
                if body.len() != 16 {
                    return Err(VpcTrunkError::Malformed);
                }
                Ok(Self::ClosePlayerTunnel {
                    tunnel_id: u64_at(0),
                    account_id: u64_at(8),
                })
            }
            _ => Err(VpcTrunkError::UnknownKind),
        }
    }

    pub fn decode_frame(bytes: &[u8]) -> Result<Self, VpcTrunkError> {
        if bytes.len() < VPC_TRUNK_HEADER_BYTES {
            return Err(VpcTrunkError::Truncated);
        }
        let hdr: [u8; VPC_TRUNK_HEADER_BYTES] = bytes[..VPC_TRUNK_HEADER_BYTES].try_into().unwrap();
        let (kind, body_len) = decode_header(&hdr)?;
        if bytes.len() != VPC_TRUNK_HEADER_BYTES + body_len {
            return Err(VpcTrunkError::Malformed);
        }
        Self::decode_body(kind, &bytes[VPC_TRUNK_HEADER_BYTES..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ivpc_trunk_frames_and_mutual_hmac_roundtrip_exact() {
        let secret = [0x5Au8; 32];
        let nonce = [0x11u8; 16];
        let hello_mac = sign_trunk_hello(&secret, 2, 1, &nonce);
        verify_trunk_hello(&secret, 1, 2, 1, &nonce, &hello_mac).unwrap();
        assert_eq!(
            verify_trunk_hello(&[0x99u8; 32], 1, 2, 1, &nonce, &hello_mac),
            Err(VpcTrunkError::AuthenticationFailed)
        );

        let accept_mac = sign_trunk_accept(&secret, 2, 1, &nonce);
        verify_trunk_accept(&secret, 2, 1, 1, &nonce, &accept_mac).unwrap();

        let frames = vec![
            VpcTrunkFrame::TrunkHello {
                relay_node_id: 2,
                authority_node_id: 1,
                nonce,
                mac: hello_mac,
            },
            VpcTrunkFrame::TrunkAccept {
                authority_node_id: 1,
                mac: accept_mac,
            },
            VpcTrunkFrame::OpenPlayerTunnel {
                tunnel_id: 42,
                account_id: 1001,
                map_id: 77,
                channel_id: 1,
                map_epoch: 3,
            },
            VpcTrunkFrame::PlayerTunnelReady {
                tunnel_id: 42,
                session_epoch: 9,
                map_hash: [0xAB; 32],
                owner_pos: GridPosition { x: 1024, y: -512 },
                welcome: vec![1, 2, 3, 4, 5],
            },
            VpcTrunkFrame::PlayerTunnelRejected {
                tunnel_id: 43,
                reason: 2,
            },
            VpcTrunkFrame::ClientToAuthority {
                tunnel_id: 42,
                payload: b"IACK\x09\x01\x02".to_vec(),
            },
            VpcTrunkFrame::AuthorityToClient {
                tunnel_id: 42,
                payload: b"ITB2\x82\x10\x01".to_vec(),
            },
            VpcTrunkFrame::ClosePlayerTunnel {
                tunnel_id: 42,
                account_id: 1001,
            },
        ];

        for f in frames {
            let wire = f.encode().unwrap();
            let decoded = VpcTrunkFrame::decode_frame(&wire).unwrap();
            assert_eq!(f, decoded);
        }
    }
}

#[cfg(test)]
mod guest_negotiation {
    use super::*;
    #[test]
    fn only_two_capable_endpoints_enable_the_new_open_frame() {
        let key = [3;32];
        let mut nonce = [0;16];
        nonce[..4].copy_from_slice(&2u32.to_le_bytes());
        let old = sign_trunk_accept(&key,2,1,&nonce);
        assert_eq!(old,sign_negotiated_accept(&key,2,1,&nonce));
        offer_guest_tunnels(&mut nonce,2);
        let mut identity_only = nonce;
        identity_only[4..8].copy_from_slice(b"IG01");
        let fallback = sign_negotiated_accept(&key,2,1,&identity_only);
        assert_eq!(fallback, sign_trunk_accept(&key,2,1,&identity_only));
        assert_eq!(verify_negotiated_accept(&key,2,1,1,&identity_only,&fallback), Ok(false));
        let old_peer = sign_trunk_accept(&key,2,1,&nonce);
        assert_eq!(verify_negotiated_accept(&key,2,1,1,&nonce,&old_peer),Ok(false));
        let new_peer = sign_negotiated_accept(&key,2,1,&nonce);
        assert_eq!(verify_negotiated_accept(&key,2,1,1,&nonce,&new_peer),Ok(true));
        assert!(verify_negotiated_accept(&key,2,1,1,&nonce,&old).is_err());
    }
}
