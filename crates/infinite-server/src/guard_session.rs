//! Connection-task native anti-cheat & security gateway (`ISG1` envelope,
//! build-salt opcode shuffling, per-session order-preserving `EntityId` scrambling,
//! phantom honeypot decoy injection/trap, sliding-window `SimulationWitness`
//! verification, and non-blocking sidecar telemetry).
//! Runs entirely on per-connection async tasks; zero cryptographic work on the
//! world simulation thread.

use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};
use infinite_core::{EntityId, GridPosition};
use infinite_guard::{
    packet_scrambler::{
        ComponentScrambleState, RECOMMENDED_DECOY_INDEX_FLOOR, entity_key,
        inspect_fixed_application_command, observe_outbound_sightings,
        scramble_outbound_cow_with_honeypots, scramble_outbound_packet_with_honeypots,
        scramble_owner_in_place, scramble_welcome_with_decoys, unscramble_application_request,
        unscramble_command, OrderPreservingScrambler,
    },
    DEFAULT_WITNESS_WINDOW_CAPACITY, DecoyKind, DecoyRotationPolicy, GuardProbeKind, GuardSignal,
    GuardSignalKind, HoneypotDecoy, HoneypotDecoyBook, SessionKeyMaterial, WireCipher,
    WitnessWindow,
};
use infinite_protocol::{
    battle,
    bundle::{
        BundleError, CombinedAck, is_coalesced_bundle, pack_single_into, rewrite_bundle_with_plan_into, PackingPlan, RecordPacking,
    },
    state_delta::StateHistory,
};
use tokio::sync::mpsc;
use crate::{service::Account, world_worker_pool::ShardAccount};
use infinite_protocol::federation::FederatedPlayerId;

#[derive(Clone, Copy, Debug)]
pub struct FederatedGuardSignal {
    pub player: FederatedPlayerId,
    pub at_ms: u64,
    pub kind: GuardSignalKind,
}

pub const DEFAULT_DECOY_INDEX_FLOOR: u32 = RECOMMENDED_DECOY_INDEX_FLOOR;
const MAX_CACHED_ACCOUNT_KEYS: usize = 4_096;

type CachedAccountKeys = ([u8; 32], [u8; 16], [u8; 16], SessionKeyMaterial);

#[derive(Clone)]
pub struct ServerGuardConfig {
    pub master_key: [u8; 32],
    pub build_salt: [u8; 16],
    pub decoy_count: u8,
    /// Number of runtime-rotated off-viewport `OccludedGroundLoot` decoys per session.
    /// Defaults to `0` (opt-in for hosts that also configure `pickup_app_kind`).
    pub occluded_loot_decoy_count: u8,
    /// Dynamic rotation cadence & retired-decoy grace window policy.
    pub decoy_rotation_policy: DecoyRotationPolicy,
    /// Generic item definition IDs rotated on `OccludedGroundLoot` wire projections.
    pub decoy_loot_definitions: Vec<u32>,
    /// Optional fixed `NA01` (`kind = 1 | 2`) application command opcode representing ground pickup.
    /// When set, pickup attempts targeting a decoy loot handle emit `HoneypotTriggered(OccludedGroundLoot)`.
    pub pickup_app_kind: Option<u16>,
    pub enforce_witness: bool,
    pub signal_tx: Option<mpsc::Sender<GuardSignal>>,
    pub federated_signal_tx: Option<mpsc::Sender<FederatedGuardSignal>>,
    pub is_federated_revoked: Option<Arc<dyn Fn(FederatedPlayerId) -> bool + Send + Sync>>,
    pub is_revoked: Option<Arc<dyn Fn(u64) -> bool + Send + Sync>>,
    key_cache: Arc<RwLock<BTreeMap<u64, CachedAccountKeys>>>,
}

impl ServerGuardConfig {
    pub fn new(master_key: [u8; 32], build_salt: [u8; 16]) -> Self {
        Self {
            master_key,
            build_salt,
            decoy_count: 2,
            occluded_loot_decoy_count: 0,
            decoy_rotation_policy: DecoyRotationPolicy::default(),
            decoy_loot_definitions: vec![1, 2, 3],
            pickup_app_kind: None,
            enforce_witness: true,
            signal_tx: None,
            federated_signal_tx: None,
            is_federated_revoked: None,
            is_revoked: None,
            key_cache: Arc::new(RwLock::new(BTreeMap::new())),
        }
    }

    pub fn derive_account_session_keys(&self, account: &Account) -> SessionKeyMaterial {
        let nonce: [u8; 16] = account.secret[0..16].try_into().unwrap();
        if let Ok(cache) = self.key_cache.read() {
            if let Some((mk, salt, cached_nonce, keys)) = cache.get(&account.id) {
                if *mk == self.master_key && *salt == self.build_salt && *cached_nonce == nonce {
                    return *keys;
                }
            }
        }
        let derived =
            SessionKeyMaterial::derive(&self.master_key, self.build_salt, account.id, 1, &nonce);
        if let Ok(mut cache) = self.key_cache.write() {
            if cache.len() < MAX_CACHED_ACCOUNT_KEYS || cache.contains_key(&account.id) {
                cache.insert(account.id, (self.master_key, self.build_salt, nonce, derived));
            }
        }
        derived
    }

    /// Derive (and cache in `O(1)`) an account's 112B cluster base bootstrap keys (`master_key` stays server-only).
    pub fn derive_cluster_base_keys(&self, account_id: u64) -> SessionKeyMaterial {
        let zero_nonce = [0xC1u8; 16];
        if let Ok(cache) = self.key_cache.read() {
            if let Some((mk, salt, cached_nonce, keys)) = cache.get(&account_id) {
                if *mk == self.master_key && *salt == self.build_salt && *cached_nonce == zero_nonce {
                    return *keys;
                }
            }
        }
        let derived = SessionKeyMaterial::derive(
            &self.master_key,
            self.build_salt,
            account_id,
            1,
            &zero_nonce,
        );
        if let Ok(mut cache) = self.key_cache.write() {
            if cache.len() < MAX_CACHED_ACCOUNT_KEYS || cache.contains_key(&account_id) {
                cache.insert(account_id, (self.master_key, self.build_salt, zero_nonce, derived));
            }
        }
        derived
    }

    /// Separate the full federated identity from local account key material.
    pub fn derive_federated_base_keys(&self, player: infinite_protocol::federation::FederatedPlayerId) -> SessionKeyMaterial {
        let mut domain = *b"IFED-account0000";
        domain[12..].copy_from_slice(&player.home_realm.0.to_le_bytes());
        SessionKeyMaterial::derive(&self.master_key, self.build_salt, player.local_account_id, 1, &domain)
    }

    /// Derive connection keys for edge admission or a redirect resume.
    pub fn derive_edge_connection_keys(
        &self,
        account_id: u64,
        handshake_nonce: &[u8; 16],
    ) -> SessionKeyMaterial {
        self.derive_cluster_base_keys(account_id)
            .derive_subsession(handshake_nonce)
    }

    pub fn emit_signal(&self, account: u64, at_ms: u64, kind: GuardSignalKind) {
        self.emit(account, at_ms, kind);
    }

    fn revoked(&self, identity: ShardAccount) -> bool {
        match identity {
            ShardAccount::Local(id) => self.is_revoked.as_ref().is_some_and(|f| f(id)),
            ShardAccount::Guest(id) => self.is_federated_revoked.as_ref().is_some_and(|f| f(id)),
        }
    }

    pub(crate) fn emit_scoped(&self, identity: ShardAccount, at_ms: u64, kind: GuardSignalKind) {
        match identity {
            ShardAccount::Local(id) => self.emit(id, at_ms, kind),
            ShardAccount::Guest(player) => if let Some(tx) = &self.federated_signal_tx {
                let _ = tx.try_send(FederatedGuardSignal { player, at_ms, kind });
            }
        }
    }

    fn emit(&self, account: u64, at_ms: u64, kind: GuardSignalKind) {
        if let Some(tx) = &self.signal_tx {
            let _ = tx.try_send(GuardSignal {
                account,
                at_ms,
                kind,
            });
        }
    }
}

pub enum InboundFrameOutcome {
    Forward(Vec<u8>),
    DroppedDecoyTrap,
}

#[inline]
fn refresh_session_decoys(
    config: &ServerGuardConfig,
    decoys: &mut HoneypotDecoyBook,
    active_decoys: &mut Vec<HoneypotDecoy>,
    decoy_entities: &mut Vec<EntityId>,
    owner_pos: GridPosition,
    now_ms: u64,
    force: bool,
) {
    let total_wanted = usize::from(config.decoy_count) + usize::from(config.occluded_loot_decoy_count);
    if total_wanted == 0 {
        active_decoys.clear();
        decoy_entities.clear();
        decoys.prune_retired(now_ms, config.decoy_rotation_policy.retired_grace_ms);
        return;
    }
    if force || decoys.should_rotate(owner_pos, now_ms, config.decoy_rotation_policy) {
        *active_decoys = decoys.rotate_around(
            owner_pos,
            now_ms,
            config.decoy_count,
            config.occluded_loot_decoy_count,
            &config.decoy_loot_definitions,
            config.decoy_rotation_policy,
        );
        decoy_entities.clear();
        decoy_entities.extend(
            active_decoys
                .iter()
                .filter(|d| d.kind == DecoyKind::InvisibleMonster)
                .map(|d| d.entity),
        );
    } else {
        decoys.prune_retired(now_ms, config.decoy_rotation_policy.retired_grace_ms);
    }
}

#[allow(clippy::too_many_arguments)]
fn observe_edge_subframe(
    sub: &[u8],
    config: &ServerGuardConfig,
    decoys: &mut HoneypotDecoyBook,
    active_decoys: &mut Vec<HoneypotDecoy>,
    decoy_entities: &mut Vec<EntityId>,
    last_owner_pos: &mut GridPosition,
    owner_history: &mut StateHistory,
    witness: &mut Option<WitnessWindow>,
    owner_entity: &mut Option<EntityId>,
    target_sightings: &mut BTreeMap<u64, (u64, bool)>,
    now_ms: u64,
) {
    if sub.starts_with(b"IP") {
        refresh_session_decoys(
            config,
            decoys,
            active_decoys,
            decoy_entities,
            *last_owner_pos,
            now_ms,
            false,
        );
    }
    observe_outbound_sightings(sub, owner_entity, decoy_entities, now_ms, target_sightings);
    if sub.starts_with(b"NB01") && matches!(sub.get(4), Some(&129 | &131)) {
        if let Ok(battle::ServerFrame::Owner(_meta, inner)) = battle::decode_server(sub) {
            let full_opt: Option<Arc<[u8]>> = if inner.starts_with(b"NM04\x81") {
                let arc: Arc<[u8]> = inner.into();
                let _ = owner_history.commit(arc.clone());
                Some(arc)
            } else {
                owner_history.expand(inner).ok().inspect(|f| {
                    let _ = owner_history.commit(f.clone());
                })
            };
            if let Some(full) = full_opt {
                if full.len() >= 72 {
                    let tick = u64::from_le_bytes(full[16..24].try_into().unwrap());
                    let intent_seq = u64::from_le_bytes(full[40..48].try_into().unwrap());
                    let pos = GridPosition {
                        x: u32::from_le_bytes(full[48..52].try_into().unwrap()) as i32,
                        y: u32::from_le_bytes(full[52..56].try_into().unwrap()) as i32,
                    };
                    let motion_rev = u32::from_le_bytes(full[64..68].try_into().unwrap());
                    *last_owner_pos = pos;
                    if let Some(win) = witness {
                        win.record_sent_boundary(tick, pos, intent_seq, motion_rev);
                    }
                }
            }
        }
    }
}

pub enum SessionGuardContext {
    Plaintext,
    Secured {
        identity: ShardAccount,
        config: Arc<ServerGuardConfig>,
        cipher: WireCipher,
        scrambler: OrderPreservingScrambler,
        decoys: HoneypotDecoyBook,
        active_decoys: Vec<HoneypotDecoy>,
        decoy_entities: Vec<EntityId>,
        last_owner_pos: GridPosition,
        witness: Option<WitnessWindow>,
        owner_history: StateHistory,
        bundle_scratch: Vec<u8>,
        client_acked_owner: bool,
        owner_entity: Option<EntityId>,
        target_sightings: BTreeMap<u64, (u64, bool)>,
        ip_scramble_state: ComponentScrambleState,
    },
}

impl SessionGuardContext {
    /// Construct an edge `SessionGuardContext` directly from a verified `NC01` / `NF01` admission frame!
    /// Runs on either the Authority Node OR a sibling VPC Relay Node (Edge Crypto & Anti-Cheat Offload).
    pub fn from_edge_handshake(
        guard: Option<&Arc<ServerGuardConfig>>,
        account_id: u64,
        handshake_nonce: &[u8; 16],
    ) -> Result<Self, &'static str> {
        Self::from_shard_handshake(guard, crate::world_worker_pool::ShardAccount::Local(account_id), handshake_nonce)
    }

    pub fn from_shard_handshake(
        guard: Option<&Arc<ServerGuardConfig>>, identity: crate::world_worker_pool::ShardAccount,
        handshake_nonce: &[u8; 16],
    ) -> Result<Self, &'static str> {
        use crate::world_worker_pool::ShardAccount;
        let Some(cfg) = guard else {
            return Ok(Self::Plaintext);
        };
        if cfg.revoked(identity) {
            return Err("guard revoked");
        }
        let keys = match identity {
            ShardAccount::Local(id) => cfg.derive_edge_connection_keys(id, handshake_nonce),
            ShardAccount::Guest(player) => cfg.derive_federated_base_keys(player).derive_subsession(handshake_nonce),
        };
        let cipher = WireCipher::new_server(keys);
        let scrambler = OrderPreservingScrambler::from_session_keys(&keys);
        let gen_seed = (u32::from_le_bytes(keys.s2c_cipher_key[0..4].try_into().unwrap()) % 90) + 10;
        let decoys =
            HoneypotDecoyBook::new(DEFAULT_DECOY_INDEX_FLOOR, gen_seed, 16).ok_or("decoy book")?;
        Ok(Self::Secured {
            identity,
            config: Arc::clone(cfg),
            cipher,
            scrambler,
            decoys,
            active_decoys: Vec::new(),
            decoy_entities: Vec::new(),
            last_owner_pos: GridPosition::default(),
            witness: None,
            owner_history: StateHistory::default(),
            bundle_scratch: Vec::new(),
            client_acked_owner: false,
            owner_entity: None,
            target_sightings: BTreeMap::new(),
            ip_scramble_state: ComponentScrambleState::default(),
        })
    }
    pub fn authenticate_hello(
        guard: Option<&Arc<ServerGuardConfig>>,
        accounts: &[Account],
        raw_bytes: &[u8],
        now_ms: u64,
    ) -> Result<(Account, Self), &'static str> {
        let Some(cfg) = guard else {
            let secret = battle::decode_hello(raw_bytes)?;
            let account = accounts
                .iter()
                .find(|a| a.secret.iter().zip(secret).fold(0u8, |v, (x, y)| v | (x ^ y)) == 0)
                .cloned()
                .ok_or("authentication")?;
            return Ok((account, Self::Plaintext));
        };

        if !raw_bytes.starts_with(b"ISG1") {
            cfg.emit(0, now_ms, GuardSignalKind::InvalidEnvelope);
            return Err("guard envelope required");
        }

        for acc in accounts {
            let keys = cfg.derive_account_session_keys(acc);
            let mut candidate = WireCipher::new_server(keys);
            let Ok(opened) = candidate.open(raw_bytes) else {
                continue;
            };
            let Ok(secret) = battle::decode_hello(&opened.payload) else {
                cfg.emit(acc.id, now_ms, GuardSignalKind::InvalidEnvelope);
                return Err("battle hello");
            };
            if acc.secret.iter().zip(secret).fold(0u8, |v, (x, y)| v | (x ^ y)) != 0 {
                cfg.emit(acc.id, now_ms, GuardSignalKind::InvalidEnvelope);
                return Err("authentication");
            }
            if cfg.is_revoked.as_ref().is_some_and(|f| f(acc.id)) {
                return Err("guard revoked");
            }
            let scrambler = OrderPreservingScrambler::from_session_keys(&keys);
            let gen_seed = (u32::from_le_bytes(keys.s2c_cipher_key[0..4].try_into().unwrap()) % 90) + 10;
            let decoys = HoneypotDecoyBook::new(DEFAULT_DECOY_INDEX_FLOOR, gen_seed, 16)
                .ok_or("decoy book")?;
            return Ok((
                acc.clone(),
                Self::Secured {
                    identity: ShardAccount::Local(acc.id),
                    config: Arc::clone(cfg),
                    cipher: candidate,
                    scrambler,
                    decoys,
                    active_decoys: Vec::new(),
                    decoy_entities: Vec::new(),
                    last_owner_pos: GridPosition::default(),
                    witness: None,
                    owner_history: StateHistory::default(),
                    bundle_scratch: Vec::new(),
                    client_acked_owner: false,
                    owner_entity: None,
                    target_sightings: BTreeMap::new(),
                    ip_scramble_state: ComponentScrambleState::default(),
                },
            ));
        }

        cfg.emit(0, now_ms, GuardSignalKind::InvalidEnvelope);
        Err("authentication")
    }

    pub fn prepare_welcome(
        &mut self,
        epoch: u64,
        map_hash: [u8; 32],
        owner_pos: GridPosition,
        raw_welcome: Vec<u8>,
        now_ms: u64,
    ) -> Result<Vec<u8>, &'static str> {
        match self {
            Self::Plaintext => Ok(raw_welcome),
            Self::Secured {
                config,
                cipher,
                scrambler,
                decoys,
                active_decoys,
                decoy_entities,
                last_owner_pos,
                witness,
                owner_entity,
                target_sightings,
                ip_scramble_state,
                ..
            } => {
                let mut win =
                    WitnessWindow::new(map_hash, epoch, DEFAULT_WITNESS_WINDOW_CAPACITY);
                win.record_sent_boundary(0, owner_pos, 0, 0);
                *witness = Some(win);
                *last_owner_pos = owner_pos;
                ip_scramble_state.clear();

                refresh_session_decoys(
                    config,
                    decoys,
                    active_decoys,
                    decoy_entities,
                    owner_pos,
                    now_ms,
                    true,
                );
                let orig_targets = if raw_welcome.len() >= 92 {
                    u32::from_le_bytes(raw_welcome[88..92].try_into().unwrap())
                } else {
                    0
                };
                let welcome_decoys: &[EntityId] = if orig_targets > 0 {
                    decoy_entities.as_slice()
                } else {
                    &[]
                };
                observe_outbound_sightings(
                    &raw_welcome,
                    owner_entity,
                    welcome_decoys,
                    now_ms,
                    target_sightings,
                );
                let scrambled =
                    scramble_welcome_with_decoys(scrambler, &raw_welcome, welcome_decoys)
                        .map_err(|_| "welcome scramble")?;
                cipher.seal(&scrambled, 0).map_err(|_| "welcome seal")
            }
        }
    }

    pub fn prepare_owner(
        &mut self,
        tick: u64,
        position: GridPosition,
        received_seq: u64,
        motion_revision: u32,
        raw_owner: Vec<u8>,
    ) -> Result<Vec<u8>, &'static str> {
        let plain =
            self.scramble_owner_unsealed(tick, position, received_seq, motion_revision, raw_owner)?;
        self.seal_outbound(plain)
    }

    pub fn scramble_owner_unsealed(
        &mut self,
        tick: u64,
        position: GridPosition,
        received_seq: u64,
        motion_revision: u32,
        mut raw_owner: Vec<u8>,
    ) -> Result<Vec<u8>, &'static str> {
        match self {
            Self::Plaintext => Ok(raw_owner),
            Self::Secured {
                scrambler,
                last_owner_pos,
                witness,
                ..
            } => {
                *last_owner_pos = position;
                if let Some(win) = witness {
                    win.record_sent_boundary(tick, position, received_seq, motion_revision);
                }
                scramble_owner_in_place(scrambler, &mut raw_owner).map_err(|_| "owner scramble")?;
                Ok(raw_owner)
            }
        }
    }

    pub fn prepare_stream(
        &mut self,
        raw_packet: Vec<u8>,
        now_ms: u64,
    ) -> Result<Vec<u8>, &'static str> {
        let plain = self.scramble_stream_unsealed(raw_packet, now_ms)?;
        self.seal_outbound(plain)
    }

    pub fn scramble_stream_unsealed(
        &mut self,
        raw_packet: Vec<u8>,
        now_ms: u64,
    ) -> Result<Vec<u8>, &'static str> {
        match self {
            Self::Plaintext => Ok(raw_packet),
            Self::Secured {
                config,
                scrambler,
                decoys,
                active_decoys,
                decoy_entities,
                last_owner_pos,
                owner_entity,
                target_sightings,
                ip_scramble_state,
                ..
            } => {
                if raw_packet.starts_with(b"IP") {
                    refresh_session_decoys(
                        config,
                        decoys,
                        active_decoys,
                        decoy_entities,
                        *last_owner_pos,
                        now_ms,
                        false,
                    );
                }
                observe_outbound_sightings(
                    &raw_packet,
                    owner_entity,
                    decoy_entities,
                    now_ms,
                    target_sightings,
                );
                scramble_outbound_packet_with_honeypots(
                    scrambler,
                    raw_packet,
                    active_decoys,
                    ip_scramble_state,
                )
                .map_err(|_| "stream scramble")
            }
        }
    }

    /// Seal an outbound payload (such as a single frame or an `ITB1` coalesced tick bundle)
    /// once with `ISG1` ChaCha8 + SipHash-2-4 (`0` overhead in `Plaintext` mode).
    pub fn seal_outbound(&mut self, payload: Vec<u8>) -> Result<Vec<u8>, &'static str> {
        match self {
            Self::Plaintext => Ok(payload),
            Self::Secured { cipher, .. } => cipher.seal(&payload, 0).map_err(|_| "outbound seal"),
        }
    }

    pub fn prepare_pong(&mut self, raw_pong: Vec<u8>) -> Result<Vec<u8>, &'static str> {
        match self {
            Self::Plaintext => Ok(raw_pong),
            Self::Secured { cipher, .. } => cipher.seal(&raw_pong, 0).map_err(|_| "pong seal"),
        }
    }

    /// Transform and seal ANY outbound edge frame (`ITB2` bundle, `NB01\x83`, `IS\x03`, `IC`, `IP`,
    /// `IM\x01`, `NA01`, `NM04`, or `NC01` cluster redirect) completely without touching `World`!
    /// Enables 100% stateless-of-world Edge Crypto & Anti-Cheat Offload on sibling VPC Relay Nodes.
    pub fn prepare_edge_outbound(
        &mut self,
        wire_pkt: Vec<u8>,
        now_ms: u64,
    ) -> Result<Vec<u8>, &'static str> {
        self.prepare_edge_outbound_mode(wire_pkt, now_ms, false, false).map(|p| p.0)
    }

    pub fn prepare_edge_outbound_datagram(
        &mut self,
        wire_pkt: Vec<u8>,
        now_ms: u64,
    ) -> Result<Vec<u8>, &'static str> {
        self.prepare_edge_outbound_mode(wire_pkt, now_ms, true, false).map(|p| p.0)
    }

    pub(crate) fn prepare_edge_outbound_mode(
        &mut self,
        wire_pkt: Vec<u8>,
        now_ms: u64,
        as_datagram: bool,
        pack: impl Into<PackingPlan>,
    ) -> Result<(Vec<u8>, usize), &'static str> {
        let pack = pack.into();
        match self {
            Self::Plaintext if pack.version != RecordPacking::Off && is_coalesced_bundle(&wire_pkt) => {
                let mut out = Vec::with_capacity(wire_pkt.len());
                let saved = rewrite_bundle_with_plan_into::<BundleError, _>(
                    &wire_pkt, &mut out, pack, |sub| Ok(std::borrow::Cow::Borrowed(sub)),
                ).map_err(|_| "edge bundle packing")?;
                if out.len() < wire_pkt.len() { Ok((out, saved)) } else { Ok((wire_pkt, 0)) }
            }
            Self::Plaintext if pack.version != RecordPacking::Off => {
                let mut out = Vec::with_capacity(wire_pkt.len());
                match pack_single_into(&wire_pkt, &mut out, pack) {
                    Some(saved) => Ok((out, saved)),
                    None => Ok((wire_pkt, 0)),
                }
            }
            Self::Plaintext => Ok((wire_pkt, 0)),
            Self::Secured {
                config,
                cipher,
                scrambler,
                decoys,
                active_decoys,
                decoy_entities,
                last_owner_pos,
                witness,
                bundle_scratch,
                owner_history,
                owner_entity,
                target_sightings,
                ip_scramble_state,
                ..
            } => {
                let seal_fn = |c: &mut WireCipher, plain: &[u8]| -> Result<Vec<u8>, &'static str> {
                    if as_datagram {
                        c.seal_datagram(plain, 0).map_err(|_| "edge datagram seal")
                    } else {
                        c.seal(plain, 0).map_err(|_| "edge outbound seal")
                    }
                };
                if wire_pkt.starts_with(b"NC01") {
                    return seal_fn(cipher, &wire_pkt).map(|p| (p, 0));
                }

                if is_coalesced_bundle(&wire_pkt) {
                    let saved = rewrite_bundle_with_plan_into::<BundleError, _>(&wire_pkt, bundle_scratch, pack, |sub| {
                        observe_edge_subframe(
                            sub,
                            config,
                            decoys,
                            active_decoys,
                            decoy_entities,
                            last_owner_pos,
                            owner_history,
                            witness,
                            owner_entity,
                            target_sightings,
                            now_ms,
                        );
                        scramble_outbound_cow_with_honeypots(
                            scrambler,
                            std::borrow::Cow::Borrowed(sub),
                            active_decoys,
                            ip_scramble_state,
                        )
                        .map_err(|_| BundleError::Malformed)
                    })
                    .map_err(|_| "edge bundle scramble")?;
                    seal_fn(cipher, bundle_scratch).map(|p| (p, saved))
                } else {
                    observe_edge_subframe(
                        &wire_pkt,
                        config,
                        decoys,
                        active_decoys,
                        decoy_entities,
                        last_owner_pos,
                        owner_history,
                        witness,
                        owner_entity,
                        target_sightings,
                        now_ms,
                    );
                    let plain = scramble_outbound_packet_with_honeypots(
                        scrambler,
                        wire_pkt,
                        active_decoys,
                        ip_scramble_state,
                    )
                    .map_err(|_| "edge subframe scramble")?;
                    if let Some(saved) = pack_single_into(&plain, bundle_scratch, pack) {
                        return seal_fn(cipher, bundle_scratch).map(|p| (p, saved));
                    }
                    seal_fn(cipher, &plain).map(|p| (p, 0))
                }
            }
        }
    }

    pub fn requires_owner_ack(&self) -> bool {
        match self {
            Self::Plaintext => false,
            Self::Secured {
                config,
                client_acked_owner,
                ..
            } => config.enforce_witness && !*client_acked_owner,
        }
    }

    pub fn emit_owner_ack_timeout(&self, now_ms: u64) {
        if let Self::Secured {
            identity, config, ..
        } = self
        {
            config.emit_scoped(*identity, now_ms, GuardSignalKind::WitnessMismatch);
        }
    }

    pub fn emit_probe(&self, probe: GuardProbeKind, now_ms: u64) {
        if let Self::Secured {
            identity, config, ..
        } = self
        {
            config.emit_scoped(*identity, now_ms, GuardSignalKind::CheatProbe(probe));
        }
    }

    pub fn mark_owner_acknowledged(&mut self) {
        if let Self::Secured {
            client_acked_owner, ..
        } = self
        {
            *client_acked_owner = true;
        }
    }

    pub fn open_inbound(
        &mut self,
        raw_bytes: &[u8],
        now_ms: u64,
    ) -> Result<InboundFrameOutcome, &'static str> {
        self.open_inbound_mode(raw_bytes, now_ms, false)
    }

    pub fn open_inbound_datagram(
        &mut self,
        raw_bytes: &[u8],
        now_ms: u64,
    ) -> Result<InboundFrameOutcome, &'static str> {
        self.open_inbound_mode(raw_bytes, now_ms, true)
    }

    fn open_inbound_mode(
        &mut self,
        raw_bytes: &[u8],
        now_ms: u64,
        datagram: bool,
    ) -> Result<InboundFrameOutcome, &'static str> {
        match self {
            Self::Plaintext => Ok(InboundFrameOutcome::Forward(raw_bytes.to_vec())),
            Self::Secured {
                identity,
                config,
                cipher,
                scrambler,
                decoys,
                witness,
                client_acked_owner,
                target_sightings,
                ..
            } => {
                if config.revoked(*identity) {
                    return Err("guard revoked");
                }
                // The transport selects the sequence domain, never the incoming header.
                let opened = if datagram {
                    cipher.open_datagram(raw_bytes)
                } else {
                    cipher.open(raw_bytes)
                }
                .map_err(|_| {
                    config.emit_scoped(*identity, now_ms, GuardSignalKind::InvalidEnvelope);
                    "guard authentication"
                })?;

                if config.enforce_witness && *client_acked_owner {
                    let valid = witness
                        .as_ref()
                        .is_some_and(|w| w.verify(opened.witness, false));
                    if !valid {
                        config.emit_scoped(*identity, now_ms, GuardSignalKind::WitnessMismatch);
                    }
                }
                if opened.payload.starts_with(b"NB01\x03")
                    || (opened.payload.starts_with(b"IACK")
                        && CombinedAck::decode(&opened.payload)
                            .is_ok_and(|c| c.owner_ack.is_some()))
                {
                    *client_acked_owner = true;
                }

                if opened.payload.starts_with(b"NB01") && opened.payload.get(4) == Some(&2) {
                    let (rewritten, attack_target) = unscramble_command(scrambler, &opened.payload)
                        .map_err(|_| {
                            // Packet passed 64-bit session MAC yet carried an illegal NB01 subkind or out-of-domain EntityId:
                            // deterministic active packet-injection / protocol probe!
                            config.emit_scoped(
                                *identity,
                                now_ms,
                                GuardSignalKind::CheatProbe(GuardProbeKind::OpcodeOrTargetDomainProbe),
                            );
                            "guard target domain"
                        })?;
                    if let Some(real_target) = attack_target {
                        if let Some(decoy) = decoys.inspect_target_at(
                            real_target,
                            now_ms,
                            config.decoy_rotation_policy.retired_grace_ms,
                        ) {
                            config.emit_scoped(
                                *identity,
                                now_ms,
                                GuardSignalKind::HoneypotTriggered(decoy.kind),
                            );
                            return Ok(InboundFrameOutcome::DroppedDecoyTrap);
                        }
                        if let Some((first_seen_ms, already_attacked)) =
                            target_sightings.get_mut(&entity_key(real_target))
                        {
                            if !*already_attacked {
                                *already_attacked = true;
                                let reaction = now_ms.saturating_sub(*first_seen_ms) as u32;
                                config.emit_scoped(
                                    *identity,
                                    now_ms,
                                    GuardSignalKind::CausalReactionMs(reaction),
                                );
                            }
                        }
                    }
                    return Ok(InboundFrameOutcome::Forward(rewritten));
                }

                if opened.payload.starts_with(b"NA01")
                    && opened.payload.get(4) == Some(&infinite_protocol::application::FRAME_KIND_VARIABLE)
                {
                    let (rewritten, app_target) =
                        unscramble_application_request(scrambler, &opened.payload).map_err(|_| {
                            config.emit_scoped(
                                *identity,
                                now_ms,
                                GuardSignalKind::CheatProbe(GuardProbeKind::OpcodeOrTargetDomainProbe),
                            );
                            "guard application target domain"
                        })?;
                    if let Some(real_target) = app_target {
                        if let Some(decoy) = decoys.inspect_target_at(
                            real_target,
                            now_ms,
                            config.decoy_rotation_policy.retired_grace_ms,
                        ) {
                            config.emit_scoped(
                                *identity,
                                now_ms,
                                GuardSignalKind::HoneypotTriggered(decoy.kind),
                            );
                            return Ok(InboundFrameOutcome::DroppedDecoyTrap);
                        }
                    }
                    return Ok(InboundFrameOutcome::Forward(rewritten));
                }

                if let Some(pickup_kind) = config.pickup_app_kind {
                    if let Some((cmd_kind, arg)) =
                        inspect_fixed_application_command(&opened.payload)
                    {
                        if cmd_kind == pickup_kind {
                            if let Some(decoy) = decoys.inspect_loot_handle_at(
                                arg,
                                now_ms,
                                config.decoy_rotation_policy.retired_grace_ms,
                            ) {
                                config.emit_scoped(
                                    *identity,
                                    now_ms,
                                    GuardSignalKind::HoneypotTriggered(decoy.kind),
                                );
                                return Ok(InboundFrameOutcome::DroppedDecoyTrap);
                            }
                        }
                    }
                }

                // Post-MAC unknown/fabricated inner wire magic detection:
                // Every legitimate C2S packet starts with a known protocol magic (`NB01`, `NA01`, `NM04`, `IACK`, `BA\x01\x00`, `IA`, `CA`, `IQ`, `TD01`, `PK01`).
                // Any authenticated packet outside this set is a deliberate raw-wire fuzzing / protocol probe!
                let p = opened.payload.as_slice();
                let known_c2s_magic = p.starts_with(b"NB01")
                    || p.starts_with(b"NA01")
                    || p.starts_with(b"NM04")
                    || p.starts_with(b"IACK")
                    || p.starts_with(b"BA\x01\x00")
                    || (p.len() == 20 && (p.starts_with(b"IA") || p.starts_with(b"CA") || p.starts_with(b"IQ")))
                    || p.starts_with(b"TD01")
                    || p.starts_with(b"PK01");
                if !known_c2s_magic {
                    config.emit_scoped(
                        *identity,
                        now_ms,
                        GuardSignalKind::CheatProbe(GuardProbeKind::OpcodeOrTargetDomainProbe),
                    );
                    return Err("guard unknown c2s wire magic");
                }

                Ok(InboundFrameOutcome::Forward(opened.payload))
            }
        }
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;
    use infinite_protocol::federation::RealmId;

    #[test]
    fn local_and_full_width_guest_guard_identities_are_isolated() {
        let guest = FederatedPlayerId { home_realm: RealmId(1), local_account_id: 42 };
        let other = FederatedPlayerId { home_realm: RealmId(1 + (1 << 24)), ..guest };
        let high = FederatedPlayerId { local_account_id: 42 + (1 << 40), ..guest };
        let mut config = ServerGuardConfig::new([1; 32], [2; 16]);
        let (local_tx, mut local_rx) = mpsc::channel(4);
        let (guest_tx, mut guest_rx) = mpsc::channel(4);
        config.signal_tx = Some(local_tx);
        config.federated_signal_tx = Some(guest_tx);
        config.is_federated_revoked = Some(Arc::new(move |p| p == other));
        let mut keys = std::collections::BTreeSet::new();
        keys.insert(config.derive_cluster_base_keys(42).to_bootstrap_bytes());
        for p in [guest, other, high] {
            assert!(keys.insert(config.derive_federated_base_keys(p).to_bootstrap_bytes()));
            assert_eq!(config.revoked(ShardAccount::Guest(p)), p == other);
            config.emit_scoped(ShardAccount::Guest(p), 1, GuardSignalKind::InvalidEnvelope);
            assert_eq!(guest_rx.try_recv().unwrap().player, p);
        }
        assert!(local_rx.try_recv().is_err());
        assert!(!config.revoked(ShardAccount::Local(42)));
        config.emit_scoped(ShardAccount::Local(42), 1, GuardSignalKind::InvalidEnvelope);
        assert_eq!(local_rx.try_recv().unwrap().account, 42);
        assert!(guest_rx.try_recv().is_err());
    }

    #[test]
    fn envelope_domain_matches_transport_and_wrong_channel_does_not_consume_sequence() {
        let cfg = Arc::new(ServerGuardConfig::new([3; 32], [4; 16]));
        let nonce = [7; 16];
        let mut guard = SessionGuardContext::from_edge_handshake(Some(&cfg), 71, &nonce).unwrap();
        let mut client = WireCipher::new_client(cfg.derive_edge_connection_keys(71, &nonce));
        let ping = infinite_protocol::wire::ping(12);
        let stream = client.seal(&ping, 0).unwrap();
        let datagram = client.seal_datagram(&ping, 0).unwrap();
        assert!(guard.open_inbound(&datagram, 1).is_err());
        assert!(guard.open_inbound_datagram(&stream, 1).is_err());
        assert!(matches!(guard.open_inbound(&stream, 2), Ok(InboundFrameOutcome::Forward(p)) if p == ping));
        assert!(matches!(guard.open_inbound_datagram(&datagram, 2), Ok(InboundFrameOutcome::Forward(p)) if p == ping));
    }

    #[test]
    fn guard_session_rotates_decoys_traps_occluded_loot_and_preserves_zero_human_false_positives() {
        use std::num::NonZeroU32;
        use infinite_core::{
            ActorState, CollisionMap, ComponentFields, ComponentFrame, ComponentKey, ComponentKind,
            ComponentRecord, ComponentReplica, ComponentScope, ComponentSender, ViewRect, World,
        };
        use infinite_guard::{
            DEFAULT_DECOY_LOOT_EXCLUSIVE_UNTIL_MS, DEFAULT_DECOY_LOOT_HANDLE_FLOOR,
            DEFAULT_DECOY_LOOT_OWNER_BASE, MAX_OCCLUDED_LOOT_Y_UNITS,
        };
        use infinite_protocol::{
            application::{command as encode_app_cmd, Command as AppCmd},
            battle::{
                extended_command, welcome, ExtendedBattleInput, ExtendedCommand, Welcome,
            },
        };

        const TEST_PICKUP_OPCODE: u16 = 7;
        let (sig_tx, mut sig_rx) = mpsc::channel(16);
        let mut cfg = ServerGuardConfig::new([0x33; 32], [0x44; 16]);
        cfg.enforce_witness = false;
        cfg.decoy_count = 2;
        cfg.occluded_loot_decoy_count = 1;
        cfg.decoy_loot_definitions = vec![101, 202];
        cfg.pickup_app_kind = Some(TEST_PICKUP_OPCODE);
        cfg.decoy_rotation_policy = DecoyRotationPolicy {
            min_interval_ms: 20_000,
            move_distance_units: 4_096,
            min_move_cooldown_ms: 500,
            retired_grace_ms: 5_000,
        };
        cfg.signal_tx = Some(sig_tx);
        let cfg = Arc::new(cfg);

        let nonce = [0x91u8; 16];
        let mut guard =
            SessionGuardContext::from_edge_handshake(Some(&cfg), 777, &nonce).unwrap();
        let client_keys = cfg.derive_edge_connection_keys(777, &nonce);
        let mut client_cipher = WireCipher::new_client(client_keys);

        let nz = |v| NonZeroU32::new(v).unwrap();
        let map = CollisionMap::new(GridPosition::default(), nz(16), nz(16), nz(256)).unwrap();
        let mut world = World::with_map(nz(50), map);
        let player = world.spawn(GridPosition { x: 1024, y: 1024 }).unwrap();
        let real_mob = world.spawn(GridPosition { x: 1280, y: 1024 }).unwrap();

        let raw_welcome = welcome(&Welcome {
            epoch: 1,
            actor: 777,
            instance: 1,
            map: [0x55; 32],
            stream: 10,
            owner: player,
            targets: vec![real_mob],
        })
        .unwrap();
        let sealed_welcome = guard
            .prepare_welcome(1, [0x55; 32], GridPosition { x: 1024, y: 1024 }, raw_welcome, 1_000)
            .unwrap();
        let _ = client_cipher.open(&sealed_welcome).unwrap();

        // Tick 1: Send IP reset frame carrying Round 1 InvisibleMonster + OccludedGroundLoot decoys.
        let mut frame = ComponentFrame::new(nz(256));
        let mut sender = ComponentSender::new_with_definitions(10, Some(player));
        let mut replica = ComponentReplica::new_with_definitions(10);
        let view = ViewRect {
            min: GridPosition { x: 0, y: 0 },
            max: GridPosition { x: 4096, y: 4096 },
        };

        world
            .set_component(
                player,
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

        let ip1 = sender.prepare(&frame, view).unwrap().unwrap().to_vec();
        let wire1_sealed = guard.prepare_edge_outbound(ip1, 1_050).unwrap();
        let wire1 = client_cipher.open(&wire1_sealed).unwrap().payload;
        let rep1 = replica.apply(&wire1).unwrap();
        sender.acknowledge_packet(&rep1.acknowledgement()).unwrap();

        // Confirm Round 1 OccludedGroundLoot invariants (0% human visibility/click/auto-pickup!).
        let loot_comp1 = replica
            .states()
            .iter()
            .find(|c| {
                c.record.key.kind == ComponentKind::GroundItem
                    && c.record.key.instance >= DEFAULT_DECOY_LOOT_HANDLE_FLOOR
            })
            .copied()
            .expect("round1 OccludedGroundLoot must be projected on IP reset");
        let loot_handle1 = loot_comp1.record.key.instance;
        assert_eq!(loot_comp1.record.fields.get(1), Some(1));
        assert!((loot_comp1.record.fields.get(3).unwrap() as i32) <= MAX_OCCLUDED_LOOT_Y_UNITS);
        let owner_val = u64::from(loot_comp1.record.fields.get(9).unwrap())
            | (u64::from(loot_comp1.record.fields.get(10).unwrap()) << 32);
        assert!(owner_val >= DEFAULT_DECOY_LOOT_OWNER_BASE);
        let until_val = u64::from(loot_comp1.record.fields.get(11).unwrap())
            | (u64::from(loot_comp1.record.fields.get(12).unwrap()) << 32);
        assert_eq!(until_val, DEFAULT_DECOY_LOOT_EXCLUSIVE_UNTIL_MS);

        // Confirm Round 1 InvisibleMonster decoys are non-selectable Summon::Appearing!
        let monster_decoys1: Vec<EntityId> = replica
            .states()
            .iter()
            .filter(|c| c.record.key.kind == ComponentKind::Actor)
            .map(|c| {
                let st = ActorState::decode(&c.record).unwrap();
                assert!(!st.selectable(), "phantom monster decoy must not be selectable");
                c.entity
            })
            .collect();
        assert_eq!(monster_decoys1.len(), 2);

        // 0% false positive check #1: legitimate real ground drop pickup (< floor) forwards cleanly.
        let real_pickup = encode_app_cmd(AppCmd {
            epoch: 1,
            sequence: 1,
            kind: TEST_PICKUP_OPCODE,
            argument: 42,
        })
        .unwrap();
        let real_pickup_sealed = client_cipher.seal(&real_pickup, 0).unwrap();
        assert!(matches!(
            guard.open_inbound(&real_pickup_sealed, 1_200).unwrap(),
            InboundFrameOutcome::Forward(_)
        ));
        assert!(sig_rx.try_recv().is_err());

        // 0% false positive check #2: ground AoE CastPoint forwards cleanly without triggering decoys.
        let aoe_cmd = extended_command(ExtendedCommand {
            epoch: 1,
            sequence: 1,
            revision: 1,
            input: ExtendedBattleInput::CastPoint {
                skill_id: 101,
                flags: 0,
                aim_x: 1024,
                aim_y: -8192,
            },
        })
        .unwrap();
        let aoe_sealed = client_cipher.seal(&aoe_cmd, 0).unwrap();
        assert!(matches!(
            guard.open_inbound(&aoe_sealed, 1_300).unwrap(),
            InboundFrameOutcome::Forward(_)
        ));
        assert!(sig_rx.try_recv().is_err());

        // Tick 2: Advance time past `min_interval_ms` (20s) -> runtime dynamic rotation on IP delta!
        world
            .set_component(
                player,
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

        let ip2 = sender.prepare(&frame, view).unwrap().unwrap().to_vec();
        let wire2_sealed = guard.prepare_edge_outbound(ip2, 25_000).unwrap();
        let wire2 = client_cipher.open(&wire2_sealed).unwrap().payload;
        let rep2 = replica.apply(&wire2).unwrap();
        sender.acknowledge_packet(&rep2.acknowledgement()).unwrap();

        // Round 1 loot decoy was removed from ComponentReplica, and Round 2 loot decoy replaced it!
        assert!(
            !replica.states().iter().any(|c| {
                c.record.key.kind == ComponentKind::GroundItem
                    && c.record.key.instance == loot_handle1
            }),
            "retired round1 loot decoy must be removed on dynamic rotation"
        );
        let loot_comp2 = replica
            .states()
            .iter()
            .find(|c| {
                c.record.key.kind == ComponentKind::GroundItem
                    && c.record.key.instance >= DEFAULT_DECOY_LOOT_HANDLE_FLOOR
            })
            .copied()
            .expect("round2 OccludedGroundLoot must be projected on IP delta");
        let loot_handle2 = loot_comp2.record.key.instance;
        assert_ne!(loot_handle2, loot_handle1);

        // Bot pickup attempt on active Round 2 OccludedGroundLoot -> DroppedDecoyTrap + signal!
        let bot_pickup2 = encode_app_cmd(AppCmd {
            epoch: 1,
            sequence: 2,
            kind: TEST_PICKUP_OPCODE,
            argument: loot_handle2,
        })
        .unwrap();
        let bot_pickup2_sealed = client_cipher.seal(&bot_pickup2, 0).unwrap();
        assert!(matches!(
            guard.open_inbound(&bot_pickup2_sealed, 25_500).unwrap(),
            InboundFrameOutcome::DroppedDecoyTrap
        ));
        let sig1 = sig_rx.try_recv().unwrap();
        assert_eq!(sig1.account, 777);
        assert_eq!(sig1.kind, GuardSignalKind::HoneypotTriggered(DecoyKind::OccludedGroundLoot));

        // Delayed bot pickup attempt on recently retired Round 1 loot within 5s grace window -> STILL trapped!
        let bot_pickup1_grace = encode_app_cmd(AppCmd {
            epoch: 1,
            sequence: 3,
            kind: TEST_PICKUP_OPCODE,
            argument: loot_handle1,
        })
        .unwrap();
        let bot_pickup1_sealed = client_cipher.seal(&bot_pickup1_grace, 0).unwrap();
        assert!(matches!(
            guard.open_inbound(&bot_pickup1_sealed, 28_000).unwrap(),
            InboundFrameOutcome::DroppedDecoyTrap
        ));
        let sig2 = sig_rx.try_recv().unwrap();
        assert_eq!(sig2.kind, GuardSignalKind::HoneypotTriggered(DecoyKind::OccludedGroundLoot));

        // Past grace window (> 30_000ms), retired Round 1 handle no longer fires a trap.
        let expired_pickup = encode_app_cmd(AppCmd {
            epoch: 1,
            sequence: 4,
            kind: TEST_PICKUP_OPCODE,
            argument: loot_handle1,
        })
        .unwrap();
        let expired_sealed = client_cipher.seal(&expired_pickup, 0).unwrap();
        assert!(matches!(
            guard.open_inbound(&expired_sealed, 40_000).unwrap(),
            InboundFrameOutcome::Forward(_)
        ));
        assert!(sig_rx.try_recv().is_err());
    }
}
