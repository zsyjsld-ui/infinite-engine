//! Cross-Operator Server Federation (`跨服主联邦互通大厅、经济防火墙与闲置算力互助调度`):
//! - **Pairwise Cryptographic Trust (`FederationPeerRegistry`)**: independent server owners never
//!   share their private `master_key`; passports (`Home -> Host`) and attestations (`Host -> Home`)
//!   use domain-separated bilateral HMAC-SHA256 keys so Realm B can never impersonate Realm A to Realm C.
//! - **Three-Tier Numerical Firewall (`StatClampEnvelope`)**: supports `FairTemplate` (100% fair War3 RPGs),
//!   `NormalizedBracket` (clamped/compressed stats for Cross-Server World Boss / Siege Mega Events),
//!   and `TrustedAllianceRaw` (whitelisted brother realms).
//! - **Home-Realm Sovereign Settlement (`HomeRealmSovereignVault`)**: single-use outbound visa matching
//!   + operator-local `HomeRewardPolicy` & daily honor caps so external hosts can never inflate a home server's economy.
//! - **Cross-Realm Matchmaker & Reciprocal Complementary Scheduler (`FederationHub`)**: pools scattered
//!   players across many indie servers into instant War3 RPG rooms & Mega Events while scheduling rooms
//!   onto operators' idle `(CPU, Bandwidth)` pockets with home-player reserve protection!

use std::collections::{BTreeMap, HashMap, VecDeque};
use sha2::{Digest, Sha256};

use infinite_protocol::federation::{
    CarriedCharacterSummary, CrossRealmMode, FederatedAttestationWire, FederatedPlayerId,
    FederationWireError, RealmId, RealmPassportWire,
};

use crate::scheduler::{ClusterDirector, ComplementaryScore};
use crate::telemetry::{NodeId, NodeLifecycle, NodeSnapshot};
use crate::workload::{GameArchetype, WorkloadDemand};

const HMAC_BLOCK_BYTES: usize = 64;

fn hmac_sha256(key: &[u8; 32], data: &[u8]) -> [u8; 32] {
    let mut ipad = [0x36u8; HMAC_BLOCK_BYTES];
    let mut opad = [0x5cu8; HMAC_BLOCK_BYTES];
    for i in 0..32 {
        ipad[i] ^= key[i];
        opad[i] ^= key[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let digest = outer.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut d = 0u8;
    for i in 0..32 {
        d |= a[i] ^ b[i];
    }
    d == 0
}

fn derive_directed_channel_key(
    bilateral_secret: &[u8; 32],
    purpose: &[u8],
    sender: RealmId,
    receiver: RealmId,
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"INF-FED-DIR-KEY1");
    hasher.update(bilateral_secret);
    hasher.update(purpose);
    hasher.update(sender.0.to_le_bytes());
    hasher.update(receiver.0.to_le_bytes());
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

// ============================================================================
// 1. Pairwise Operator Trust Registry & Numerical Firewall
// ============================================================================

/// Maximum numerical trust granted to a peer server operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RealmTrustTier {
    /// Only `CrossRealmMode::FairTemplate` allowed (100% stat-reset War3 RPGs & fair tournaments).
    FairRpgOnly = 1,
    /// Allows `FairTemplate` and `NormalizedBracket` (Cross-Server Siege / World Boss with stat caps).
    NormalizedMegaEvent = 2,
    /// Full brother-server alliance: also permits `TrustedAllianceRaw`.
    FullAlliance = 3,
}

impl RealmTrustTier {
    pub fn permits_mode(self, mode: CrossRealmMode) -> bool {
        match mode {
            CrossRealmMode::FairTemplate => true,
            CrossRealmMode::NormalizedBracket => {
                matches!(self, Self::NormalizedMegaEvent | Self::FullAlliance)
            }
            CrossRealmMode::TrustedAllianceRaw => matches!(self, Self::FullAlliance),
        }
    }
}

#[derive(Clone, Debug)]
pub struct PeerRealmEntry {
    pub peer_realm: RealmId,
    pub display_name: String,
    pub bilateral_secret: [u8; 32],
    pub trust_tier: RealmTrustTier,
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FederationAuthError {
    UnknownOrDisabledRealm(RealmId),
    WrongHostRealm,
    ModeNotPermittedByTrustTier,
    PassportExpired,
    InvalidSignature,
    Wire(FederationWireError),
}

/// Per-realm bilateral trust table owned by a single operator (`local_realm`).
pub struct FederationPeerRegistry {
    local_realm: RealmId,
    self_secret: [u8; 32],
    peers: BTreeMap<RealmId, PeerRealmEntry>,
}

impl FederationPeerRegistry {
    pub fn new(local_realm: RealmId, self_secret: [u8; 32]) -> Self {
        Self {
            local_realm,
            self_secret,
            peers: BTreeMap::new(),
        }
    }

    pub fn local_realm(&self) -> RealmId {
        self.local_realm
    }

    pub fn upsert_peer(
        &mut self,
        peer_realm: RealmId,
        display_name: impl Into<String>,
        bilateral_secret: [u8; 32],
        trust_tier: RealmTrustTier,
    ) {
        self.peers.insert(
            peer_realm,
            PeerRealmEntry {
                peer_realm,
                display_name: display_name.into(),
                bilateral_secret,
                trust_tier,
                enabled: true,
            },
        );
    }

    pub fn set_peer_enabled(&mut self, peer_realm: RealmId, enabled: bool) -> bool {
        if let Some(entry) = self.peers.get_mut(&peer_realm) {
            entry.enabled = enabled;
            true
        } else {
            false
        }
    }

    fn resolve_secret_and_tier(
        &self,
        counterparty: RealmId,
    ) -> Result<([u8; 32], RealmTrustTier), FederationAuthError> {
        if counterparty == self.local_realm {
            return Ok((self.self_secret, RealmTrustTier::FullAlliance));
        }
        let entry = self
            .peers
            .get(&counterparty)
            .filter(|e| e.enabled)
            .ok_or(FederationAuthError::UnknownOrDisabledRealm(counterparty))?;
        Ok((entry.bilateral_secret, entry.trust_tier))
    }

    /// Used on `local_realm` (acting as Home Server) to sign an outbound `RealmPassportWire` to `host_realm`.
    pub fn sign_outbound_passport(
        &self,
        passport: &mut RealmPassportWire,
    ) -> Result<(), FederationAuthError> {
        let (secret, tier) = self.resolve_secret_and_tier(passport.host_realm)?;
        if !tier.permits_mode(passport.mode) {
            return Err(FederationAuthError::ModeNotPermittedByTrustTier);
        }
        let key = derive_directed_channel_key(
            &secret,
            b"PASSPORT",
            self.local_realm,
            passport.host_realm,
        );
        let transcript = passport
            .signing_transcript()
            .map_err(FederationAuthError::Wire)?;
        passport.home_to_host_mac = hmac_sha256(&key, &transcript);
        Ok(())
    }

    /// Used on `local_realm` (acting as Host Server) to verify an incoming player's `RealmPassportWire`.
    pub fn verify_inbound_passport(
        &self,
        passport: &RealmPassportWire,
        now_ms: u64,
    ) -> Result<RealmTrustTier, FederationAuthError> {
        if passport.host_realm != self.local_realm {
            return Err(FederationAuthError::WrongHostRealm);
        }
        if now_ms > passport.expires_ms {
            return Err(FederationAuthError::PassportExpired);
        }
        let (secret, tier) = self.resolve_secret_and_tier(passport.player.home_realm)?;
        if !tier.permits_mode(passport.mode) {
            return Err(FederationAuthError::ModeNotPermittedByTrustTier);
        }
        let key = derive_directed_channel_key(
            &secret,
            b"PASSPORT",
            passport.player.home_realm,
            self.local_realm,
        );
        let transcript = passport
            .signing_transcript()
            .map_err(FederationAuthError::Wire)?;
        let expected = hmac_sha256(&key, &transcript);
        if !ct_eq_32(&passport.home_to_host_mac, &expected) {
            return Err(FederationAuthError::InvalidSignature);
        }
        Ok(tier)
    }

    /// Used on `local_realm` (acting as Host Server) to sign an objective post-match attestation back to `player.home_realm`.
    pub fn sign_outbound_attestation(
        &self,
        attestation: &mut FederatedAttestationWire,
    ) -> Result<(), FederationAuthError> {
        let (secret, _) = self.resolve_secret_and_tier(attestation.player.home_realm)?;
        let key = derive_directed_channel_key(
            &secret,
            b"ATTEST",
            self.local_realm,
            attestation.player.home_realm,
        );
        let transcript = attestation.signing_transcript();
        attestation.host_to_home_mac = hmac_sha256(&key, &transcript);
        Ok(())
    }

    /// Used on `local_realm` (acting as Home Server) to verify an attestation returned from `attestation.host_realm`.
    pub fn verify_inbound_attestation(
        &self,
        attestation: &FederatedAttestationWire,
    ) -> Result<(), FederationAuthError> {
        if attestation.player.home_realm != self.local_realm {
            return Err(FederationAuthError::WrongHostRealm);
        }
        let (secret, tier) = self.resolve_secret_and_tier(attestation.host_realm)?;
        if !tier.permits_mode(attestation.mode) {
            return Err(FederationAuthError::ModeNotPermittedByTrustTier);
        }
        let key = derive_directed_channel_key(
            &secret,
            b"ATTEST",
            attestation.host_realm,
            self.local_realm,
        );
        let transcript = attestation.signing_transcript();
        let expected = hmac_sha256(&key, &transcript);
        if !ct_eq_32(&attestation.host_to_home_mac, &expected) {
            return Err(FederationAuthError::InvalidSignature);
        }
        Ok(())
    }
}

/// Stat normalization bracket enforced by the Host Server so 100x private servers and 1x vanilla
/// servers can enjoy Cross-Server Mega Events together without one-shot stat inflation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatClampEnvelope {
    pub template_hp: u32,
    pub template_attack: u32,
    pub template_defense: u32,
    pub bracket_min_hp: u32,
    pub bracket_max_hp: u32,
    pub bracket_min_attack: u32,
    pub bracket_max_attack: u32,
    pub bracket_min_defense: u32,
    pub bracket_max_defense: u32,
    pub max_move_speed_bps: u16,
}

impl Default for StatClampEnvelope {
    fn default() -> Self {
        Self {
            template_hp: 1000,
            template_attack: 60,
            template_defense: 20,
            bracket_min_hp: 800,
            bracket_max_hp: 2500,
            bracket_min_attack: 50,
            bracket_max_attack: 220,
            bracket_min_defense: 15,
            bracket_max_defense: 120,
            max_move_speed_bps: 11_500,
        }
    }
}

pub use infinite_protocol::cluster::NormalizedGuestStats;

impl StatClampEnvelope {
    /// Sanitize incoming character summary according to `mode`.
    pub fn sanitize(
        &self,
        mode: CrossRealmMode,
        raw: CarriedCharacterSummary,
    ) -> NormalizedGuestStats {
        match mode {
            CrossRealmMode::FairTemplate => NormalizedGuestStats {
                profession_code: raw.profession_code,
                effective_max_hp: self.template_hp,
                effective_attack: self.template_attack,
                effective_defense: self.template_defense,
                effective_move_speed_bps: 10_000,
            },
            CrossRealmMode::NormalizedBracket => {
                // Soft square-root compression above bracket_min, strictly capped at bracket_max!
                let compress = |val: u32, lo: u32, hi: u32| -> u32 {
                    if val <= lo {
                        lo
                    } else {
                        let excess = u128::from(val - lo);
                        let span = u128::from(hi.saturating_sub(lo));
                        let boosted = lo.saturating_add((excess.isqrt() * 8).min(span) as u32);
                        boosted.clamp(lo, hi)
                    }
                };
                NormalizedGuestStats {
                    profession_code: raw.profession_code,
                    effective_max_hp: compress(
                        raw.raw_max_hp,
                        self.bracket_min_hp,
                        self.bracket_max_hp,
                    ),
                    effective_attack: compress(
                        raw.raw_attack,
                        self.bracket_min_attack,
                        self.bracket_max_attack,
                    ),
                    effective_defense: compress(
                        raw.raw_defense,
                        self.bracket_min_defense,
                        self.bracket_max_defense,
                    ),
                    effective_move_speed_bps: raw.move_speed_bps.clamp(8_500, self.max_move_speed_bps),
                }
            }
            CrossRealmMode::TrustedAllianceRaw => NormalizedGuestStats {
                profession_code: raw.profession_code,
                effective_max_hp: raw.raw_max_hp.max(1),
                effective_attack: raw.raw_attack,
                effective_defense: raw.raw_defense,
                effective_move_speed_bps: raw.move_speed_bps.clamp(5_000, 20_000),
            },
        }
    }
}

// ============================================================================
// 2. Home-Realm Sovereign Visa & Reward Firewall (`原服主权结算围栏`)
// ============================================================================

/// Operator-local reward conversion rules on a Home Server.
/// Ensures a 1x vanilla server and a 100x high-rate server each reward their own players
/// in proportion to their own economy, with hard per-match & daily anti-abuse caps!
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HomeRewardPolicy {
    pub max_honor_per_attestation: u32,
    pub daily_honor_cap_per_player: u32,
    pub local_currency_per_honor: u64,
    pub local_xp_per_honor: u64,
}

impl HomeRewardPolicy {
    /// Convert capped honor to (currency, XP) without silent truncation.
    pub fn checked_rewards(self, accepted_honor: u32) -> Option<(u64, u64)> {
        let honor = u64::from(accepted_honor);
        Some((
            honor.checked_mul(self.local_currency_per_honor)?,
            honor.checked_mul(self.local_xp_per_honor)?,
        ))
    }
}

impl Default for HomeRewardPolicy {
    fn default() -> Self {
        Self {
            max_honor_per_attestation: 300,
            daily_honor_cap_per_player: 1_200,
            local_currency_per_honor: 10,
            local_xp_per_honor: 50,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SovereignHomeCredit {
    pub local_account_id: u64,
    pub accepted_honor: u32,
    pub local_currency_granted: u64,
    pub local_xp_granted: u64,
    pub mmr_delta: i16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SovereignRedeemError {
    Auth(FederationAuthError),
    UnknownOrAlreadyRedeemedVisa,
    VisaIdentityMismatch,
    RewardOverflow,
}

struct OutboundVisaEntry {
    local_account_id: u64,
    host_realm: RealmId,
    target_lease_id: u64,
    archetype_code: u16,
    mode: CrossRealmMode,
}

/// Runs on each server owner's Home Server to issue outbound cross-realm passports and validate
/// returned attestations against authentic outbound visas + daily economic caps.
pub struct HomeRealmSovereignVault {
    home_realm: RealmId,
    policy: HomeRewardPolicy,
    next_grant_id: u64,
    open_visas: HashMap<u64, OutboundVisaEntry>,
    redeemed_grants: HashMap<u64, u64>,
    /// `(day_bucket, local_account_id) -> honor_claimed_today`
    daily_honor_ledger: HashMap<(u64, u64), u32>,
}

impl HomeRealmSovereignVault {
    pub fn new(home_realm: RealmId, policy: HomeRewardPolicy) -> Self {
        Self {
            home_realm,
            policy,
            next_grant_id: 1,
            open_visas: HashMap::new(),
            redeemed_grants: HashMap::new(),
            daily_honor_ledger: HashMap::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn issue_passport(
        &mut self,
        registry: &FederationPeerRegistry,
        local_account_id: u64,
        display_tag: String,
        host_realm: RealmId,
        target_lease_id: u64,
        archetype: GameArchetype,
        mode: CrossRealmMode,
        cosmetic_skin_id: u32,
        mmr_rating: u32,
        character: CarriedCharacterSummary,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Result<RealmPassportWire, FederationAuthError> {
        if registry.local_realm() != self.home_realm {
            return Err(FederationAuthError::WrongHostRealm);
        }
        let grant_id = self.next_grant_id;

        let mut passport = RealmPassportWire {
            outbound_grant_id: grant_id,
            player: FederatedPlayerId {
                home_realm: self.home_realm,
                local_account_id,
            },
            host_realm,
            target_lease_id,
            archetype_code: archetype.to_code(),
            mode,
            cosmetic_skin_id,
            mmr_rating,
            character,
            issued_ms: now_ms,
            expires_ms: now_ms.saturating_add(ttl_ms),
            home_to_host_mac: [0u8; 32],
            display_tag,
        };
        registry.sign_outbound_passport(&mut passport)?;
        self.next_grant_id += 1;

        self.open_visas.insert(
            grant_id,
            OutboundVisaEntry {
                local_account_id,
                host_realm,
                target_lease_id,
                archetype_code: archetype.to_code(),
                mode,
            },
        );
        Ok(passport)
    }

    pub fn redeem_attestation(
        &mut self,
        registry: &FederationPeerRegistry,
        attestation: &FederatedAttestationWire,
    ) -> Result<SovereignHomeCredit, SovereignRedeemError> {
        if registry.local_realm() != self.home_realm {
            return Err(SovereignRedeemError::Auth(FederationAuthError::WrongHostRealm));
        }
        registry
            .verify_inbound_attestation(attestation)
            .map_err(SovereignRedeemError::Auth)?;

        if self.redeemed_grants.contains_key(&attestation.outbound_grant_id) {
            return Err(SovereignRedeemError::UnknownOrAlreadyRedeemedVisa);
        }
        let visa = self
            .open_visas
            .get(&attestation.outbound_grant_id)
            .ok_or(SovereignRedeemError::UnknownOrAlreadyRedeemedVisa)?;

        if visa.local_account_id != attestation.player.local_account_id
            || visa.host_realm != attestation.host_realm
            || visa.target_lease_id != attestation.target_lease_id
            || visa.archetype_code != attestation.archetype_code
            || visa.mode != attestation.mode
        {
            return Err(SovereignRedeemError::VisaIdentityMismatch);
        }

        // Enforce per-match & per-day Honor firewalls!
        let day_bucket = attestation.completed_ms / 86_400_000;
        let used_today = self
            .daily_honor_ledger
            .get(&(day_bucket, visa.local_account_id))
            .copied()
            .unwrap_or(0);
        let remaining_daily = self
            .policy
            .daily_honor_cap_per_player
            .saturating_sub(used_today);
        let accepted_honor = attestation
            .raw_honor_points
            .min(self.policy.max_honor_per_attestation)
            .min(remaining_daily);

        let (local_currency_granted, local_xp_granted) = self.policy
            .checked_rewards(accepted_honor)
            .ok_or(SovereignRedeemError::RewardOverflow)?;
        let local_account_id = visa.local_account_id;
        self.open_visas.remove(&attestation.outbound_grant_id);
        self.redeemed_grants
            .insert(attestation.outbound_grant_id, attestation.attestation_id);
        self.daily_honor_ledger.insert(
            (day_bucket, local_account_id),
            used_today + accepted_honor,
        );

        Ok(SovereignHomeCredit {
            local_account_id,
            accepted_honor,
            local_currency_granted,
            local_xp_granted,
            mmr_delta: attestation.mmr_delta,
        })
    }
}

// ============================================================================
// 3. Cross-Operator Matchmaking & Complementary Idle-Server Pool (`FederationHub`)
// ============================================================================

/// Local home-player protection reserve declared by an operator when volunteering idle sub-server
/// resources to host cross-realm RPG matches or Mega Events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostContributionQuota {
    /// CPU millicores strictly reserved for the operator's own home-world traffic.
    pub home_reserved_cpu_mcpu: u32,
    /// Outbound `kbps` strictly reserved for the operator's own home-world traffic.
    pub home_reserved_egress_kbps: u32,
    /// Maximum concurrent cross-realm federated rooms this node is willing to host.
    pub max_federated_matches: u16,
}

impl Default for HostContributionQuota {
    fn default() -> Self {
        Self {
            home_reserved_cpu_mcpu: 400,
            home_reserved_egress_kbps: 1200,
            max_federated_matches: 4,
        }
    }
}

#[derive(Clone, Debug)]
pub struct FederatedNodeOffer {
    pub host_realm: RealmId,
    pub node_id: NodeId,
    pub public_ws_endpoint: String,
    pub snapshot: NodeSnapshot,
    pub quota: HostContributionQuota,
    pub current_federated_matches: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrossRealmQueueTicket {
    pub player: FederatedPlayerId,
    pub display_tag: String,
    pub archetype: GameArchetype,
    pub mode: CrossRealmMode,
    pub mmr_rating: u32,
    pub enqueued_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormedFederatedMatch {
    pub target_lease_id: u64,
    pub host_realm: RealmId,
    pub host_node: NodeId,
    pub host_ws_endpoint: String,
    pub archetype: GameArchetype,
    pub mode: CrossRealmMode,
    pub demand: WorkloadDemand,
    pub players: Vec<CrossRealmQueueTicket>,
    pub complementary_score: ComplementaryScore,
}

/// Cross-operator matchmaking lobby & idle sub-server resource exchange:
/// - Gathers scattered players across independent server owners into instant War3 RPG rooms & Mega Events;
/// - Assigns rooms onto volunteered sub-servers using **2D `(CPU, BW)` Complementary Cosine Alignment**
///   (e.g. placing CPU-heavy cross-server *Defense of Athena* onto an operator node whose 5M pipe is busy
///   with home players, while placing BW-heavy *20p Party Brawl / Mega Event* onto an operator node with
///   ample free 5M bandwidth!) plus **Reciprocity Credit** so hosting duties balance fairly across operators!
pub struct FederationHub {
    queues: BTreeMap<(u16, u8), VecDeque<CrossRealmQueueTicket>>,
    offers: BTreeMap<(RealmId, NodeId), FederatedNodeOffer>,
    /// Net reciprocity balance per operator: `(hosted_guest_player_slots - exported_player_slots)`.
    /// Operators with negative balance (their players consumed other operators' servers) receive a
    /// hosting priority bonus when their own servers have idle capacity!
    reciprocity_balance: BTreeMap<RealmId, i64>,
    next_federated_lease_id: u64,
}

impl Default for FederationHub {
    fn default() -> Self {
        Self::new()
    }
}

impl FederationHub {
    pub fn new() -> Self {
        Self {
            queues: BTreeMap::new(),
            offers: BTreeMap::new(),
            reciprocity_balance: BTreeMap::new(),
            next_federated_lease_id: 1_000_000,
        }
    }

    pub fn publish_node_offer(&mut self, offer: FederatedNodeOffer) {
        self.offers.insert((offer.host_realm, offer.node_id), offer);
    }

    pub fn enqueue_player(&mut self, ticket: CrossRealmQueueTicket) {
        let key = (ticket.archetype.to_code(), ticket.mode as u8);
        let q = self.queues.entry(key).or_default();
        if !q.iter().any(|t| t.player == ticket.player) {
            q.push_back(ticket);
        }
    }

    pub fn queued_count(&self, archetype: GameArchetype, mode: CrossRealmMode) -> usize {
        self.queues
            .get(&(archetype.to_code(), mode as u8))
            .map_or(0, VecDeque::len)
    }

    pub fn reciprocity_score(&self, realm: RealmId) -> i64 {
        self.reciprocity_balance.get(&realm).copied().unwrap_or(0)
    }

    /// Attempt to pop `[min_players..=max_players]` cross-realm players for `(archetype, mode)`
    /// and schedule the room onto the best complementary operator sub-server.
    pub fn try_form_match(
        &mut self,
        archetype: GameArchetype,
        mode: CrossRealmMode,
        min_players: u16,
        max_players: u16,
        demand_builder: impl FnOnce(u16) -> WorkloadDemand,
    ) -> Option<FormedFederatedMatch> {
        let key = (archetype.to_code(), mode as u8);
        let available = self.queues.get(&key).map_or(0, VecDeque::len);
        if available < min_players as usize {
            return None;
        }
        let match_size = available.min(max_players as usize) as u16;
        let demand = demand_builder(match_size);

        // Evaluate all volunteered operator nodes respecting their `HostContributionQuota`!
        let mut best_host: Option<((RealmId, NodeId), ComplementaryScore, i64)> = None;
        for (&offer_key, offer) in &self.offers {
            if offer.snapshot.lifecycle != NodeLifecycle::Active
                || offer.current_federated_matches >= offer.quota.max_federated_matches
            {
                continue;
            }
            // Inflate effective usage by the operator's `home_reserved` cushion so home players never starve!
            let mut guarded_snap = offer.snapshot;
            guarded_snap.reserved_cpu_millicores = guarded_snap
                .effective_cpu_mcpu()
                .saturating_add(offer.quota.home_reserved_cpu_mcpu);
            guarded_snap.reserved_egress_kbps = guarded_snap
                .effective_egress_kbps()
                .saturating_add(offer.quota.home_reserved_egress_kbps);

            let Some(comp_score) = ClusterDirector::score_candidate(&guarded_snap, &demand) else {
                continue;
            };

            // Operators who owe reciprocity (`balance < 0`) get up to `+1500` priority to pay back hosting!
            let bal = self.reciprocity_score(offer.host_realm);
            let reciprocity_bonus = (-bal * 150).clamp(-1500, 1500);
            let combined = comp_score.total_score + reciprocity_bonus;

            if best_host.is_none_or(|(inc_k, _, inc_total)| {
                (combined, std::cmp::Reverse(offer_key)) > (inc_total, std::cmp::Reverse(inc_k))
            }) {
                best_host = Some((offer_key, comp_score, combined));
            }
        }

        let (chosen_key, comp_score, _) = best_host?;
        let q = self.queues.get_mut(&key)?;
        let mut players = Vec::with_capacity(match_size as usize);
        for _ in 0..match_size {
            if let Some(p) = q.pop_front() {
                players.push(p);
            }
        }

        // Update node offer reservation & reciprocity ledger!
        let offer = self.offers.get_mut(&chosen_key)?;
        offer.current_federated_matches = offer.current_federated_matches.saturating_add(1);
        offer.snapshot.reserved_cpu_millicores = offer
            .snapshot
            .reserved_cpu_millicores
            .saturating_add(demand.cpu_millicores);
        offer.snapshot.reserved_egress_kbps = offer
            .snapshot
            .reserved_egress_kbps
            .saturating_add(demand.egress_kbps);
        offer.snapshot.reserved_memory_mib = offer
            .snapshot
            .reserved_memory_mib
            .saturating_add(demand.memory_mib);

        let host_realm = offer.host_realm;
        let host_node = offer.node_id;
        let host_ws_endpoint = offer.public_ws_endpoint.clone();

        for p in &players {
            if p.player.home_realm != host_realm {
                *self.reciprocity_balance.entry(host_realm).or_insert(0) += 1;
                *self
                    .reciprocity_balance
                    .entry(p.player.home_realm)
                    .or_insert(0) -= 1;
            }
        }

        let lease_id = self.next_federated_lease_id;
        self.next_federated_lease_id += 1;

        Some(FormedFederatedMatch {
            target_lease_id: lease_id,
            host_realm,
            host_node,
            host_ws_endpoint,
            archetype,
            mode,
            demand,
            players,
            complementary_score: comp_score,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::NodeCapacity;

    #[test]
    fn cross_operator_matchmaking_complementary_hosting_and_sovereign_settlement_work() {
        let cap = NodeCapacity::standard_2c_5m();
        let secret_a_b = [0x11u8; 32];
        let secret_b_c = [0x22u8; 32];
        let secret_a_c = [0x33u8; 32];

        let (realm_a, realm_b, realm_c) = (RealmId(10), RealmId(20), RealmId(30));

        // 1) Independent Server Owners A (1x hardcore), B (100x high-rate), C (weekend community) peer pairwise!
        let mut reg_a = FederationPeerRegistry::new(realm_a, [0xA0; 32]);
        reg_a.upsert_peer(realm_b, "百倍爽服B", secret_a_b, RealmTrustTier::NormalizedMegaEvent);
        reg_a.upsert_peer(realm_c, "周末公益服C", secret_a_c, RealmTrustTier::FairRpgOnly);

        let mut reg_b = FederationPeerRegistry::new(realm_b, [0xB0; 32]);
        reg_b.upsert_peer(realm_a, "一倍怀旧服A", secret_a_b, RealmTrustTier::NormalizedMegaEvent);
        reg_b.upsert_peer(realm_c, "周末公益服C", secret_b_c, RealmTrustTier::NormalizedMegaEvent);

        // 2) Owner B's 2C+5M server has 120 home MMORPG players (BW 3000 kbps busy, CPU only 140 mCPU used!).
        //    Owner A's 2C+5M server is running local Solo RPGs (CPU 1100 mCPU busy, BW only 400 kbps used!).
        let mut hub = FederationHub::new();
        hub.publish_node_offer(FederatedNodeOffer {
            host_realm: realm_a,
            node_id: NodeId(1),
            public_ws_endpoint: "ws://realm-a.example:8002".to_owned(),
            snapshot: NodeSnapshot {
                node_id: NodeId(1),
                lifecycle: NodeLifecycle::Active,
                capacity: cap,
                measured_cpu_millicores: 1100,
                measured_egress_kbps: 400,
                reserved_cpu_millicores: 1100,
                reserved_egress_kbps: 400,
                reserved_memory_mib: 512,
                migratable_cpu_millicores: 0,
                migratable_egress_kbps: 0,
                active_matches: 2,
                active_gateway_slices: 1,
                last_heartbeat_ms: 1000,
            },
            quota: HostContributionQuota {
                home_reserved_cpu_mcpu: 150,
                home_reserved_egress_kbps: 400,
                max_federated_matches: 3,
            },
            current_federated_matches: 0,
        });
        hub.publish_node_offer(FederatedNodeOffer {
            host_realm: realm_b,
            node_id: NodeId(1),
            public_ws_endpoint: "ws://realm-b.example:8002".to_owned(),
            snapshot: NodeSnapshot {
                node_id: NodeId(1),
                lifecycle: NodeLifecycle::Active,
                capacity: cap,
                measured_cpu_millicores: 140,
                measured_egress_kbps: 3000,
                reserved_cpu_millicores: 140,
                reserved_egress_kbps: 3000,
                reserved_memory_mib: 512,
                migratable_cpu_millicores: 140,
                migratable_egress_kbps: 3000,
                active_matches: 0,
                active_gateway_slices: 5,
                last_heartbeat_ms: 1000,
            },
            quota: HostContributionQuota {
                home_reserved_cpu_mcpu: 150,
                home_reserved_egress_kbps: 400,
                max_federated_matches: 3,
            },
            current_federated_matches: 0,
        });

        // 3) Scattered players from Realm A, B, and C queue together for 4-player *Defense of Athena* (CPU-heavy, low-BW)!
        for (realm, acc, tag) in [
            (realm_a, 1, "[怀旧服A]剑心"),
            (realm_b, 2, "[百倍服B]狂刀"),
            (realm_c, 3, "[公益服C]星辰"),
            (realm_a, 4, "[怀旧服A]灵儿"),
        ] {
            hub.enqueue_player(CrossRealmQueueTicket {
                player: FederatedPlayerId {
                    home_realm: realm,
                    local_account_id: acc,
                },
                display_tag: tag.to_owned(),
                archetype: GameArchetype::HeroDefense,
                mode: CrossRealmMode::FairTemplate,
                mmr_rating: 1500,
                enqueued_ms: 2000,
            });
        }

        // Hub automatically chooses Owner B's BW-busy / CPU-idle server to host the CPU-heavy *Athena* match!
        let formed = hub
            .try_form_match(
                GameArchetype::HeroDefense,
                CrossRealmMode::FairTemplate,
                4,
                4,
                |p| WorkloadDemand::hero_defense_athena(p, 600),
            )
            .expect("4 players across 3 realms form instant Athena room");
        assert_eq!(formed.host_realm, realm_b);

        // 4) Realm A issues a sovereign outbound visa for Account #1 -> verified on Realm B!
        let mut vault_a = HomeRealmSovereignVault::new(
            realm_a,
            HomeRewardPolicy {
                max_honor_per_attestation: 200,
                daily_honor_cap_per_player: 500,
                local_currency_per_honor: 5, // 1x hardcore server: 150 honor -> 750 silver!
                local_xp_per_honor: 20,
            },
        );
        let passport_a1 = vault_a
            .issue_passport(
                &reg_a,
                1,
                "[怀旧服A]剑心".to_owned(),
                realm_b,
                formed.target_lease_id,
                GameArchetype::HeroDefense,
                CrossRealmMode::FairTemplate,
                10,
                1500,
                CarriedCharacterSummary {
                    profession_code: 1,
                    level: 99,
                    raw_max_hp: 999_999,
                    raw_attack: 88_888,
                    raw_defense: 77_777,
                    move_speed_bps: 15_000,
                },
                2100,
                60_000,
            )
            .unwrap();

        reg_b.verify_inbound_passport(&passport_a1, 2200).unwrap();

        // StatClampEnvelope strips 999,999 HP down to fair 1000 HP template in FairTemplate mode!
        let sanitized = StatClampEnvelope::default().sanitize(passport_a1.mode, passport_a1.character);
        assert_eq!(sanitized.effective_max_hp, 1000);
        assert_eq!(sanitized.effective_attack, 60);

        // Pairwise isolation proof: Realm C CANNOT impersonate Realm A to Realm B!
        let mut forged = passport_a1.clone();
        forged.home_to_host_mac = [0xFF; 32];
        assert_eq!(
            reg_b.verify_inbound_passport(&forged, 2200).unwrap_err(),
            FederationAuthError::InvalidSignature
        );

        // 5) Match finishes on Realm B -> Realm B signs objective attestation -> Realm A converts to 1x economy & blocks replay!
        let mut att = FederatedAttestationWire {
            attestation_id: 501,
            outbound_grant_id: passport_a1.outbound_grant_id,
            host_realm: realm_b,
            player: passport_a1.player,
            target_lease_id: formed.target_lease_id,
            archetype_code: GameArchetype::HeroDefense.to_code(),
            mode: CrossRealmMode::FairTemplate,
            placement_rank: 1,
            waves_or_objectives_cleared: 30,
            raw_honor_points: 150,
            mmr_delta: 20,
            duration_ms: 900_000,
            completed_ms: 905_000,
            host_to_home_mac: [0u8; 32],
        };
        reg_b.sign_outbound_attestation(&mut att).unwrap();

        let mut mismatch = att.clone();
        mismatch.player.local_account_id += 1;
        reg_b.sign_outbound_attestation(&mut mismatch).unwrap();
        assert_eq!(vault_a.redeem_attestation(&reg_a, &mismatch),
            Err(SovereignRedeemError::VisaIdentityMismatch));
        let policy = vault_a.policy;
        vault_a.policy.local_xp_per_honor = u64::MAX;
        assert_eq!(vault_a.redeem_attestation(&reg_a, &att),
            Err(SovereignRedeemError::RewardOverflow));
        assert!(vault_a.daily_honor_ledger.is_empty());
        vault_a.policy = policy;
        let credit = vault_a.redeem_attestation(&reg_a, &att).unwrap();
        assert_eq!(credit.accepted_honor, 150);
        assert_eq!(credit.local_currency_granted, 750);
        assert_eq!(
            vault_a.redeem_attestation(&reg_a, &att).unwrap_err(),
            SovereignRedeemError::UnknownOrAlreadyRedeemedVisa
        );
    }
}
