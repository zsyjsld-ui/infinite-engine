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
        observe_outbound_sightings, scramble_outbound_cow_with_state,
        scramble_outbound_packet_with_state, scramble_owner_in_place,
        scramble_welcome_with_decoys, unscramble_application_request, unscramble_command,
        OrderPreservingScrambler,
    },
    DEFAULT_WITNESS_WINDOW_CAPACITY, DecoyKind, GuardSignal, GuardSignalKind, HoneypotDecoyBook,
    SessionKeyMaterial, WireCipher, WitnessWindow,
};
use infinite_protocol::{
    battle,
    bundle::{
        BundleError, CombinedAck, is_coalesced_bundle, rewrite_bundle_into,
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

    fn emit_scoped(&self, identity: ShardAccount, at_ms: u64, kind: GuardSignalKind) {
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

pub enum SessionGuardContext {
    Plaintext,
    Secured {
        identity: ShardAccount,
        config: Arc<ServerGuardConfig>,
        cipher: WireCipher,
        scrambler: OrderPreservingScrambler,
        decoys: HoneypotDecoyBook,
        decoy_entities: Vec<EntityId>,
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
            decoy_entities: Vec::new(),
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
                    decoy_entities: Vec::new(),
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
                decoy_entities,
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
                ip_scramble_state.clear();

                decoy_entities.clear();
                for idx in 0..config.decoy_count {
                    let d = decoys.spawn_decoy(
                        DecoyKind::InvisibleMonster,
                        GridPosition {
                            x: owner_pos.x.saturating_add(4096 + i32::from(idx) * 512),
                            y: owner_pos.y.saturating_sub(4096),
                        },
                        now_ms,
                    );
                    decoy_entities.push(d.entity);
                }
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
                scrambler, witness, ..
            } => {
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
                scrambler,
                decoy_entities,
                owner_entity,
                target_sightings,
                ip_scramble_state,
                ..
            } => {
                observe_outbound_sightings(
                    &raw_packet,
                    owner_entity,
                    decoy_entities,
                    now_ms,
                    target_sightings,
                );
                scramble_outbound_packet_with_state(
                    scrambler,
                    raw_packet,
                    decoy_entities,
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
        match self {
            Self::Plaintext => Ok(wire_pkt),
            Self::Secured {
                cipher,
                scrambler,
                decoy_entities,
                witness,
                bundle_scratch,
                owner_history,
                owner_entity,
                target_sightings,
                ip_scramble_state,
                ..
            } => {
                if wire_pkt.starts_with(b"NC01") {
                    return cipher.seal(&wire_pkt, 0).map_err(|_| "redirect seal");
                }

                let mut observe = |sub: &[u8]| {
                    observe_outbound_sightings(
                        sub,
                        owner_entity,
                        decoy_entities,
                        now_ms,
                        target_sightings,
                    );
                    if sub.starts_with(b"NB01") && matches!(sub.get(4), Some(&129 | &131)) {
                        if let Ok(battle::ServerFrame::Owner(_meta, inner)) =
                            battle::decode_server(sub)
                        {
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
                                    let tick =
                                        u64::from_le_bytes(full[16..24].try_into().unwrap());
                                    let intent_seq =
                                        u64::from_le_bytes(full[40..48].try_into().unwrap());
                                    let pos = GridPosition {
                                        x: u32::from_le_bytes(full[48..52].try_into().unwrap())
                                            as i32,
                                        y: u32::from_le_bytes(full[52..56].try_into().unwrap())
                                            as i32,
                                    };
                                    let motion_rev =
                                        u32::from_le_bytes(full[64..68].try_into().unwrap());
                                    if let Some(win) = witness {
                                        win.record_sent_boundary(tick, pos, intent_seq, motion_rev);
                                    }
                                }
                            }
                        }
                    }
                };
                if is_coalesced_bundle(&wire_pkt) {
                    rewrite_bundle_into::<BundleError, _>(&wire_pkt, bundle_scratch, |sub| {
                        observe(sub);
                        scramble_outbound_cow_with_state(
                            scrambler,
                            std::borrow::Cow::Borrowed(sub),
                            decoy_entities,
                            ip_scramble_state,
                        )
                        .map_err(|_| BundleError::Malformed)
                    })
                    .map_err(|_| "edge bundle scramble")?;
                    cipher.seal(bundle_scratch, 0).map_err(|_| "edge outbound seal")
                } else {
                    observe(&wire_pkt);
                    let plain = scramble_outbound_packet_with_state(
                        scrambler,
                        wire_pkt,
                        decoy_entities,
                        ip_scramble_state,
                    )
                    .map_err(|_| "edge subframe scramble")?;
                    cipher.seal(&plain, 0).map_err(|_| "edge outbound seal")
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
                let opened = cipher.open(raw_bytes).map_err(|_| {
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
                            config.emit_scoped(*identity, now_ms, GuardSignalKind::InvalidEnvelope);
                            "guard target domain"
                        })?;
                    if let Some(real_target) = attack_target {
                        if let Some(decoy) = decoys.inspect_target(real_target) {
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
                            config.emit_scoped(*identity, now_ms, GuardSignalKind::InvalidEnvelope);
                            "guard application target domain"
                        })?;
                    if let Some(real_target) = app_target {
                        if let Some(decoy) = decoys.inspect_target(real_target) {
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
}
