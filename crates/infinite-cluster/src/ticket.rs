//! Stateless HMAC-SHA256 placement tickets and idempotent RPG match settlement ledger.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use infinite_protocol::cluster::{ClientRedirectResumeWire, ClientTicketHelloWire};
use sha2::{Digest, Sha256};

use crate::telemetry::NodeId;
use crate::workload::GameArchetype;

const HMAC_BLOCK_BYTES: usize = 64;
static NEXT_TICKET_NONCE: AtomicU64 = AtomicU64::new(1);

fn ct_eq_24(a: &[u8], b: &[u8]) -> bool {
    if a.len() < 24 || b.len() < 24 {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..24 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

fn hmac_sha256(key: &[u8; 32], message: &[u8]) -> [u8; 32] {
    let mut ipad = [0x36u8; HMAC_BLOCK_BYTES];
    let mut opad = [0x5cu8; HMAC_BLOCK_BYTES];
    for i in 0..32 {
        ipad[i] ^= key[i];
        opad[i] ^= key[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(message);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    let final_digest = outer.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&final_digest);
    out
}

fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TicketVerifyError {
    WrongNode,
    Expired,
    InvalidSignature,
}

/// Cryptographically signed placement ticket allowing an edge sub-server to admit a player
/// into a specific RPG room or MMORPG gateway lease without round-tripping to central DB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClusterPlacementTicket {
    pub lease_id: u64,
    pub node_id: NodeId,
    pub account_id: u64,
    pub archetype: GameArchetype,
    pub lease_epoch: u64,
    pub issued_ms: u64,
    pub expires_ms: u64,
    pub signature: [u8; 32],
}

impl ClusterPlacementTicket {
    fn canonical_payload(
        lease_id: u64,
        node_id: NodeId,
        account_id: u64,
        archetype: GameArchetype,
        lease_epoch: u64,
        issued_ms: u64,
        expires_ms: u64,
    ) -> [u8; 54] {
        let mut buf = [0u8; 54];
        buf[0..8].copy_from_slice(b"ICLTKT01");
        buf[8..16].copy_from_slice(&lease_id.to_le_bytes());
        buf[16..20].copy_from_slice(&node_id.0.to_le_bytes());
        buf[20..28].copy_from_slice(&account_id.to_le_bytes());
        buf[28..30].copy_from_slice(&archetype.to_code().to_le_bytes());
        buf[30..38].copy_from_slice(&lease_epoch.to_le_bytes());
        buf[38..46].copy_from_slice(&issued_ms.to_le_bytes());
        buf[46..54].copy_from_slice(&expires_ms.to_le_bytes());
        buf
    }

    fn salted_payload(
        lease_id: u64,
        node_id: NodeId,
        account_id: u64,
        archetype: GameArchetype,
        lease_epoch: u64,
        issued_ms: u64,
        expires_ms: u64,
        issue_nonce: [u8; 8],
    ) -> [u8; 62] {
        let mut buf = [0u8; 62];
        buf[0..54].copy_from_slice(&Self::canonical_payload(
            lease_id,
            node_id,
            account_id,
            archetype,
            lease_epoch,
            issued_ms,
            expires_ms,
        ));
        buf[0..8].copy_from_slice(b"ICLTKT02");
        buf[54..62].copy_from_slice(&issue_nonce);
        buf
    }

    pub fn issue(
        cluster_secret: &[u8; 32],
        lease_id: u64,
        node_id: NodeId,
        account_id: u64,
        archetype: GameArchetype,
        lease_epoch: u64,
        issued_ms: u64,
        ttl_ms: u64,
    ) -> Self {
        let expires_ms = issued_ms.saturating_add(ttl_ms);
        let seq = NEXT_TICKET_NONCE.fetch_add(1, Ordering::Relaxed);
        let sys_nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0u64, |d| d.as_nanos() as u64);
        let salt = seq
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ sys_nanos.rotate_left(17)
            ^ (u64::from(std::process::id()) << 32);
        let nonce_bytes = salt.to_le_bytes();
        let payload = Self::salted_payload(
            lease_id,
            node_id,
            account_id,
            archetype,
            lease_epoch,
            issued_ms,
            expires_ms,
            nonce_bytes,
        );
        let mut signature = hmac_sha256(cluster_secret, &payload);
        signature[24..32].copy_from_slice(&nonce_bytes);
        Self {
            lease_id,
            node_id,
            account_id,
            archetype,
            lease_epoch,
            issued_ms,
            expires_ms,
            signature,
        }
    }

    pub fn verify(
        &self,
        cluster_secret: &[u8; 32],
        expected_node: NodeId,
        now_ms: u64,
    ) -> Result<(), TicketVerifyError> {
        if self.node_id != expected_node {
            return Err(TicketVerifyError::WrongNode);
        }
        if now_ms > self.expires_ms {
            return Err(TicketVerifyError::Expired);
        }
        let nonce_bytes: [u8; 8] = self.signature[24..32].try_into().unwrap();
        let v2_payload = Self::salted_payload(
            self.lease_id,
            self.node_id,
            self.account_id,
            self.archetype,
            self.lease_epoch,
            self.issued_ms,
            self.expires_ms,
            nonce_bytes,
        );
        let expected_v2 = hmac_sha256(cluster_secret, &v2_payload);
        if ct_eq_24(&self.signature[0..24], &expected_v2[0..24]) {
            return Ok(());
        }
        let v1_payload = Self::canonical_payload(
            self.lease_id,
            self.node_id,
            self.account_id,
            self.archetype,
            self.lease_epoch,
            self.issued_ms,
            self.expires_ms,
        );
        let expected_v1 = hmac_sha256(cluster_secret, &v1_payload);
        if !ct_eq_32(&self.signature, &expected_v1) {
            return Err(TicketVerifyError::InvalidSignature);
        }
        Ok(())
    }

    pub fn to_wire(&self) -> ClientTicketHelloWire {
        ClientTicketHelloWire {
            lease_id: self.lease_id,
            node_id: self.node_id.0,
            account_id: self.account_id,
            archetype_code: self.archetype.to_code(),
            lease_epoch: self.lease_epoch,
            issued_ms: self.issued_ms,
            expires_ms: self.expires_ms,
            signature: self.signature,
        }
    }

    pub fn from_wire(w: ClientTicketHelloWire) -> Self {
        Self {
            lease_id: w.lease_id,
            node_id: NodeId(w.node_id),
            account_id: w.account_id,
            archetype: GameArchetype::from_code(w.archetype_code),
            lease_epoch: w.lease_epoch,
            issued_ms: w.issued_ms,
            expires_ms: w.expires_ms,
            signature: w.signature,
        }
    }

    fn redirect_transcript(
        is_map_cutover: bool,
        channel_id: u16,
        account_id: u64,
        lease_id: u64,
        epoch: u64,
        target_node_id: u32,
        authority_node_id: u32,
        aux_u32: u32,
    ) -> [u8; 47] {
        let mut buf = [0u8; 47];
        buf[0..8].copy_from_slice(b"ICLRDR01");
        buf[8] = u8::from(is_map_cutover);
        buf[9..11].copy_from_slice(&channel_id.to_le_bytes());
        buf[11..19].copy_from_slice(&account_id.to_le_bytes());
        buf[19..27].copy_from_slice(&lease_id.to_le_bytes());
        buf[27..35].copy_from_slice(&epoch.to_le_bytes());
        buf[35..39].copy_from_slice(&target_node_id.to_le_bytes());
        buf[39..43].copy_from_slice(&authority_node_id.to_le_bytes());
        buf[43..47].copy_from_slice(&aux_u32.to_le_bytes());
        buf
    }

    /// Legacy ICLRDR01 signature for interoperability tooling.
    pub fn sign_redirect_resume(
        cluster_secret: &[u8; 32],
        is_map_cutover: bool,
        channel_id: u16,
        account_id: u64,
        lease_id: u64,
        epoch: u64,
        target_node_id: u32,
        authority_node_id: u32,
        aux_u32: u32,
    ) -> [u8; 32] {
        let msg = Self::redirect_transcript(
            is_map_cutover,
            channel_id,
            account_id,
            lease_id,
            epoch,
            target_node_id,
            authority_node_id,
            aux_u32,
        );
        hmac_sha256(cluster_secret, &msg)
    }

    /// A map ticket remains an opaque 32-byte value on the wire. The first
    /// 24 bytes authenticate both the route and the UTC expiry in the last 8.
    pub fn sign_map_resume(
        secret: &[u8; 32], channel: u16, account: u64, lease: u64, epoch: u64,
        target: u32, authority: u32, map: u32, expires_ms: u64,
    ) -> [u8; 32] {
        Self::sign_timed_redirect(secret, true, channel, account, lease, epoch, target, authority, map, expires_ms)
    }

    pub fn sign_timed_redirect(
        secret: &[u8; 32], is_map_cutover: bool, channel: u16, account: u64, lease: u64,
        epoch: u64, target: u32, authority: u32, aux: u32, expires_ms: u64,
    ) -> [u8; 32] {
        let mut message = [0u8; 55];
        message[..47].copy_from_slice(&Self::redirect_transcript(is_map_cutover, channel, account, lease, epoch, target, authority, aux));
        message[..8].copy_from_slice(b"ICLRDR02");
        message[47..].copy_from_slice(&expires_ms.to_le_bytes());
        let mut token = hmac_sha256(secret, &message);
        token[24..].copy_from_slice(&expires_ms.to_le_bytes());
        token
    }

    /// Domain separation binds the full guest identity without changing local tickets or their size.
    pub fn sign_scoped_redirect(
        secret: &[u8; 32], realm: Option<u32>, is_map_cutover: bool, channel: u16, account: u64,
        lease: u64, epoch: u64, target: u32, authority: u32, aux: u32, expires_ms: u64,
    ) -> [u8; 32] {
        let guest_key;
        let signing_key = if let Some(realm) = realm {
            let mut domain = *b"ICLRDR03____";
            domain[8..].copy_from_slice(&realm.to_le_bytes());
            guest_key = hmac_sha256(secret, &domain);
            &guest_key
        } else { secret };
        Self::sign_timed_redirect(signing_key, is_map_cutover, channel, account, lease, epoch,
            target, authority, aux, expires_ms)
    }

    /// Bind the approved numbers to the same realm, account, destination and expiry as the route.
    pub fn sign_profiled_redirect(
        secret: &[u8; 32], realm: Option<u32>, stats: Option<crate::NormalizedGuestStats>,
        is_map_cutover: bool, channel: u16, account: u64, lease: u64, epoch: u64,
        target: u32, authority: u32, aux: u32, expires_ms: u64,
    ) -> [u8; 32] {
        let profile_key;
        let key = if let Some(stats) = stats {
            let mut context = *b"ICLRDR04________________";
            context[8..].copy_from_slice(&stats.encode());
            profile_key = hmac_sha256(secret, &context);
            &profile_key
        } else { secret };
        Self::sign_scoped_redirect(key, realm, is_map_cutover, channel, account, lease,
            epoch, target, authority, aux, expires_ms)
    }

    pub fn verify_redirect_resume(
        cluster_secret: &[u8; 32],
        expected_node: NodeId,
        wire: &ClientRedirectResumeWire,
    ) -> Result<(), TicketVerifyError> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| TicketVerifyError::Expired)?.as_millis() as u64;
        Self::verify_redirect_resume_at(cluster_secret, expected_node, wire, now)
    }

    pub fn verify_redirect_resume_at(
        cluster_secret: &[u8; 32], expected_node: NodeId,
        wire: &ClientRedirectResumeWire, now_ms: u64,
    ) -> Result<(), TicketVerifyError> {
        Self::verify_scoped_redirect_at(cluster_secret, expected_node, wire, None, now_ms)
    }

    pub fn verify_scoped_redirect_at(
        cluster_secret: &[u8; 32], expected_node: NodeId, wire: &ClientRedirectResumeWire,
        realm: Option<u32>, now_ms: u64,
    ) -> Result<(), TicketVerifyError> {
        if wire.target_node_id != expected_node.0 {
            return Err(TicketVerifyError::WrongNode);
        }
        let expires = u64::from_le_bytes(wire.resume_ticket_mac[24..].try_into().unwrap());
        if realm.is_some() != wire.guest_stats.is_some() {
            return Err(TicketVerifyError::InvalidSignature);
        }
        let expected = Self::sign_profiled_redirect(cluster_secret, realm, wire.guest_stats, wire.is_map_cutover, wire.channel_id,
            wire.account_id, wire.lease_id, wire.epoch, wire.target_node_id, wire.authority_node_id,
            wire.aux_u32, expires);
        if !ct_eq_32(&wire.resume_ticket_mac, &expected) { return Err(TicketVerifyError::InvalidSignature); }
        if now_ms >= expires { return Err(TicketVerifyError::Expired); }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlayerSettlementReward {
    pub account_id: u64,
    pub currency_delta: u64,
    pub experience_delta: u64,
    pub rating_delta: i32,
}

/// Signed end-of-match settlement receipt emitted by an edge RPG room (e.g. *Athena* wave 30 clear
/// or *DotA* throne victory) for idempotent commit into the central world store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchSettlementReceipt {
    pub lease_id: u64,
    pub lease_epoch: u64,
    pub node_id: NodeId,
    pub archetype: GameArchetype,
    pub duration_ms: u64,
    pub rewards: Vec<PlayerSettlementReward>,
    pub signature: [u8; 32],
}

impl MatchSettlementReceipt {
    fn digest_body(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(b"ICLRCPT1");
        hasher.update(self.lease_id.to_le_bytes());
        hasher.update(self.lease_epoch.to_le_bytes());
        hasher.update(self.node_id.0.to_le_bytes());
        hasher.update(self.archetype.to_code().to_le_bytes());
        hasher.update(self.duration_ms.to_le_bytes());
        hasher.update((self.rewards.len() as u32).to_le_bytes());
        for r in &self.rewards {
            hasher.update(r.account_id.to_le_bytes());
            hasher.update(r.currency_delta.to_le_bytes());
            hasher.update(r.experience_delta.to_le_bytes());
            hasher.update(r.rating_delta.to_le_bytes());
        }
        let digest = hasher.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    }

    pub fn sign(
        cluster_secret: &[u8; 32],
        lease_id: u64,
        lease_epoch: u64,
        node_id: NodeId,
        archetype: GameArchetype,
        duration_ms: u64,
        rewards: Vec<PlayerSettlementReward>,
    ) -> Self {
        let mut receipt = Self {
            lease_id,
            lease_epoch,
            node_id,
            archetype,
            duration_ms,
            rewards,
            signature: [0u8; 32],
        };
        let body = receipt.digest_body();
        receipt.signature = hmac_sha256(cluster_secret, &body);
        receipt
    }

    pub fn verify_signature(&self, cluster_secret: &[u8; 32]) -> bool {
        let body = self.digest_body();
        let expected = hmac_sha256(cluster_secret, &body);
        ct_eq_32(&self.signature, &expected)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettlementDisposition {
    CommittedNew,
    DuplicateIgnored,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettlementError {
    InvalidSignature,
    StaleOrConflictingEpoch,
}

/// Central idempotent settlement ledger preventing double-crediting under VPC retries.
#[derive(Default)]
pub struct SettlementLedger {
    committed_epochs: HashMap<u64, (u64, [u8; 32])>,
}

impl SettlementLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn commit(
        &mut self,
        cluster_secret: &[u8; 32],
        receipt: &MatchSettlementReceipt,
    ) -> Result<SettlementDisposition, SettlementError> {
        if !receipt.verify_signature(cluster_secret) {
            return Err(SettlementError::InvalidSignature);
        }
        if let Some(&(prev_epoch, prev_sig)) = self.committed_epochs.get(&receipt.lease_id) {
            if prev_epoch == receipt.lease_epoch && ct_eq_32(&prev_sig, &receipt.signature) {
                return Ok(SettlementDisposition::DuplicateIgnored);
            }
            return Err(SettlementError::StaleOrConflictingEpoch);
        }
        self.committed_epochs
            .insert(receipt.lease_id, (receipt.lease_epoch, receipt.signature));
        Ok(SettlementDisposition::CommittedNew)
    }
}

#[cfg(test)]
mod redirect_deadlines {
    use super::*;
    #[test]
    fn gateway_tickets_bind_purpose_and_expire_at_the_exact_deadline() {
        let secret = [7; 32];
        let mut resume = ClientRedirectResumeWire { guest_stats: None, is_map_cutover: false, channel_id: 0, account_id: 2,
            lease_id: 3, epoch: 4, target_node_id: 5, authority_node_id: 5, aux_u32: 7,
            resume_ticket_mac: ClusterPlacementTicket::sign_timed_redirect(&secret, false, 0, 2, 3, 4, 5, 5, 7, 1000) };
        let verify = |wire: &ClientRedirectResumeWire, now| ClusterPlacementTicket::verify_redirect_resume_at(&secret, NodeId(5), wire, now);
        assert!(verify(&resume, 999).is_ok());
        assert_eq!(verify(&resume, 1000), Err(TicketVerifyError::Expired));
        resume.is_map_cutover = true;
        assert_eq!(verify(&resume, 999), Err(TicketVerifyError::InvalidSignature));
        resume.is_map_cutover = false;
        resume.resume_ticket_mac = ClusterPlacementTicket::sign_redirect_resume(&secret, false, 0, 2, 3, 4, 5, 5, 7);
        assert_eq!(verify(&resume, 999), Err(TicketVerifyError::InvalidSignature));
    }

    #[test]
    fn guest_handover_authenticates_the_approved_profile_and_realm() {
        use crate::NormalizedGuestStats;
        let secret = [15; 32];
        let stats = NormalizedGuestStats {
            profession_code: 2, effective_max_hp: 808, effective_attack: 58,
            effective_defense: 23, effective_move_speed_bps: 9000,
        };
        let mut wire = ClientRedirectResumeWire {
            guest_stats: Some(stats), is_map_cutover: true, channel_id: 1, account_id: 42,
            lease_id: 3, epoch: 4, target_node_id: 5, authority_node_id: 6, aux_u32: 7,
            resume_ticket_mac: ClusterPlacementTicket::sign_profiled_redirect(
                &secret, Some(0), Some(stats), true, 1, 42, 3, 4, 5, 6, 7, 1000),
        };
        let verify = |wire: &ClientRedirectResumeWire, realm, now|
            ClusterPlacementTicket::verify_scoped_redirect_at(&secret, NodeId(5), wire, realm, now);
        assert_eq!(verify(&wire, Some(0), 999), Ok(()));
        assert_eq!(verify(&wire, Some(0), 1000), Err(TicketVerifyError::Expired));
        for realm in [None, Some(9)] {
            assert_eq!(verify(&wire, realm, 999), Err(TicketVerifyError::InvalidSignature));
        }
        for altered in [
            Some(NormalizedGuestStats { profession_code: 3, ..stats }),
            Some(NormalizedGuestStats { effective_max_hp: 809, ..stats }),
            Some(NormalizedGuestStats { effective_attack: 59, ..stats }),
            Some(NormalizedGuestStats { effective_defense: 24, ..stats }),
            Some(NormalizedGuestStats { effective_move_speed_bps: 9001, ..stats }),
            None,
        ] {
            wire.guest_stats = altered;
            assert_eq!(verify(&wire, Some(0), 999), Err(TicketVerifyError::InvalidSignature));
        }
        wire.guest_stats = None;
        wire.resume_ticket_mac = ClusterPlacementTicket::sign_scoped_redirect(
            &secret, Some(0), true, 1, 42, 3, 4, 5, 6, 7, 1000);
        assert_eq!(verify(&wire, Some(0), 999), Err(TicketVerifyError::InvalidSignature));
    }

    #[test]
    fn map_ticket_authenticates_deadline_and_expires_at_boundary() {
        let secret = [7; 32];
        let mut resume = ClientRedirectResumeWire { guest_stats: None, is_map_cutover: true, channel_id: 1, account_id: 2,
            lease_id: 3, epoch: 4, target_node_id: 5, authority_node_id: 6, aux_u32: 7,
            resume_ticket_mac: ClusterPlacementTicket::sign_map_resume(&secret, 1, 2, 3, 4, 5, 6, 7, 10_000) };
        let verify = |r: &ClientRedirectResumeWire, t| ClusterPlacementTicket::verify_redirect_resume_at(&secret, NodeId(5), r, t);
        assert!(verify(&resume, 9999).is_ok());
        assert_eq!(verify(&resume, 10_000), Err(TicketVerifyError::Expired));
        resume.resume_ticket_mac[24] ^= 1;
        assert_eq!(verify(&resume, 9999), Err(TicketVerifyError::InvalidSignature));
    }
}
