//! Durable Cross-Realm Sovereign Visa & Attestation Settlement Ledger (`DurableSovereignLedger`).
//!
//! Bridges `NF01` (`RealmPassportWire` & `FederatedAttestationWire`) and `infinite-cluster`
//! sovereign reward firewalls directly onto `infinite-store` (`JournalService` + `GroupCommitCoordinator`):
//! - Eliminates singleton counter hot-keys so N concurrent player visa grants or post-match
//!   attestations coalesce into **ONE `.txn` file + ONE `fsync`** via Group Commit;
//! - Enforces reservation-until-commit: player currency/XP/MMR balances and visa redemptions only
//!   become spendable/finalized once `JournalService` returns a durable `CommitReceipt`, surviving
//!   process crashes with zero lost visas and zero replay/double-spend vulnerabilities.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use infinite_cluster::{
    FederationAuthError, FederationPeerRegistry, GameArchetype, HomeRewardPolicy,
    SovereignHomeCredit, SovereignRedeemError,
};
use infinite_protocol::federation::{
    CarriedCharacterSummary, CrossRealmMode, FederatedAttestationWire, FederatedPlayerId, RealmId,
    RealmPassportWire,
};
use infinite_store::{
    AutoCheckpointPolicy, Change, CommitReceipt, GroupCommitCoordinator, Journal, JournalError,
    JournalMark, JournalOptions, JournalService, JournalTelemetrySnapshot, LogicalTxId, RecordKey,
    Records, ServiceError, ServiceOptions, SharedJournalHub, SharedStoreClient, StageError, SubmitError,
};

pub const TABLE_OPEN_VISA: u16 = 201;
pub const TABLE_REDEEMED_GRANT: u16 = 202;
pub const TABLE_SOVEREIGN_ACCOUNT: u16 = 203;
const TABLE_DAILY_HONOR: u16 = 204;
const MILLIS_PER_DAY: u64 = 86_400_000;

#[derive(Clone, Copy)]
struct DailyHonor {
    row_id: u64,
    account: u64,
    day: u64,
    used: u32,
}

impl DailyHonor {
    fn change(self) -> Change {
        let mut bytes = Vec::with_capacity(20);
        bytes.extend_from_slice(&self.account.to_le_bytes());
        bytes.extend_from_slice(&self.day.to_le_bytes());
        bytes.extend_from_slice(&self.used.to_le_bytes());
        Change { key: RecordKey { table: TABLE_DAILY_HONOR, id: self.row_id }, value: Some(bytes.into()) }
    }

    fn decode(row_id: u64, bytes: &[u8]) -> Result<Self, StoreLedgerError> {
        if bytes.len() != 20 { return Err(StoreLedgerError::CorruptRecord); }
        Ok(Self { row_id, account: u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            day: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
            used: u32::from_le_bytes(bytes[16..].try_into().unwrap()) })
    }
}

// Old, pruned receipts can leave some pre-upgrade honor without a date.
// Keep that uncertainty with the account rather than restoring an unearned allowance.
#[derive(Clone, Copy, Default)]
struct LegacyHonorGap { before_day: u64, amount: u32 }


#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DurableVisaEntry {
    pub grant_id: u64,
    pub local_account_id: u64,
    pub host_realm: RealmId,
    pub target_lease_id: u64,
    pub archetype_code: u16,
    pub issued_ms: u64,
    pub expires_ms: u64,
}

impl DurableVisaEntry {
    fn encode(self) -> Arc<[u8]> {
        let mut b = [0u8; 38];
        b[0..8].copy_from_slice(&self.local_account_id.to_le_bytes());
        b[8..12].copy_from_slice(&self.host_realm.0.to_le_bytes());
        b[12..20].copy_from_slice(&self.target_lease_id.to_le_bytes());
        b[20..22].copy_from_slice(&self.archetype_code.to_le_bytes());
        b[22..30].copy_from_slice(&self.issued_ms.to_le_bytes());
        b[30..38].copy_from_slice(&self.expires_ms.to_le_bytes());
        Arc::from(b)
    }

    fn decode(grant_id: u64, b: &[u8]) -> Result<Self, StoreLedgerError> {
        if b.len() != 38 {
            return Err(StoreLedgerError::CorruptRecord);
        }
        Ok(Self {
            grant_id,
            local_account_id: u64::from_le_bytes(b[0..8].try_into().unwrap()),
            host_realm: RealmId(u32::from_le_bytes(b[8..12].try_into().unwrap())),
            target_lease_id: u64::from_le_bytes(b[12..20].try_into().unwrap()),
            archetype_code: u16::from_le_bytes(b[20..22].try_into().unwrap()),
            issued_ms: u64::from_le_bytes(b[22..30].try_into().unwrap()),
            expires_ms: u64::from_le_bytes(b[30..38].try_into().unwrap()),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DurableRedeemedRecord {
    pub grant_id: u64,
    pub attestation_id: u64,
    pub local_account_id: u64,
    pub accepted_honor: u32,
    pub completed_ms: u64,
}

impl DurableRedeemedRecord {
    fn encode(self) -> Arc<[u8]> {
        let mut b = [0u8; 28];
        b[0..8].copy_from_slice(&self.attestation_id.to_le_bytes());
        b[8..16].copy_from_slice(&self.local_account_id.to_le_bytes());
        b[16..20].copy_from_slice(&self.accepted_honor.to_le_bytes());
        b[20..28].copy_from_slice(&self.completed_ms.to_le_bytes());
        Arc::from(b)
    }

    fn signed_record(self, mac: [u8; 32]) -> Arc<[u8]> {
        let mut bytes = self.encode().to_vec();
        bytes.extend(mac);
        bytes.into()
    }

    fn decode(grant_id: u64, b: &[u8]) -> Result<(Self, Option<[u8; 32]>), StoreLedgerError> {
        let mac = match b.len() {
            28 => None,
            60 => Some(b[28..].try_into().unwrap()),
            _ => return Err(StoreLedgerError::CorruptRecord),
        };
        Ok((Self {
            grant_id,
            attestation_id: u64::from_le_bytes(b[0..8].try_into().unwrap()),
            local_account_id: u64::from_le_bytes(b[8..16].try_into().unwrap()),
            accepted_honor: u32::from_le_bytes(b[16..20].try_into().unwrap()),
            completed_ms: u64::from_le_bytes(b[20..28].try_into().unwrap()),
        }, mac))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SovereignPlayerBalance {
    pub local_account_id: u64,
    pub total_currency: u64,
    pub total_xp: u64,
    pub total_honor: u64,
    pub mmr_rating: u32,
    pub active_day_bucket: u64,
    pub day_honor_used: u32,
}

impl SovereignPlayerBalance {
    pub fn fresh(local_account_id: u64) -> Self {
        Self {
            local_account_id,
            total_currency: 0,
            total_xp: 0,
            total_honor: 0,
            mmr_rating: 1_200,
            active_day_bucket: 0,
            day_honor_used: 0,
        }
    }

    fn encode(self, gap: LegacyHonorGap) -> Arc<[u8]> {
        let mut b = [0u8; 52];
        b[40..48].copy_from_slice(&gap.before_day.to_le_bytes());
        b[48..52].copy_from_slice(&gap.amount.to_le_bytes());
        b[0..8].copy_from_slice(&self.total_currency.to_le_bytes());
        b[8..16].copy_from_slice(&self.total_xp.to_le_bytes());
        b[16..24].copy_from_slice(&self.total_honor.to_le_bytes());
        b[24..28].copy_from_slice(&self.mmr_rating.to_le_bytes());
        b[28..36].copy_from_slice(&self.active_day_bucket.to_le_bytes());
        b[36..40].copy_from_slice(&self.day_honor_used.to_le_bytes());
        Arc::from(b)
    }

    fn decode(local_account_id: u64, b: &[u8]) -> Result<Self, StoreLedgerError> {
        if b.len() != 40 && b.len() != 52 {
            return Err(StoreLedgerError::CorruptRecord);
        }
        Ok(Self {
            local_account_id,
            total_currency: u64::from_le_bytes(b[0..8].try_into().unwrap()),
            total_xp: u64::from_le_bytes(b[8..16].try_into().unwrap()),
            total_honor: u64::from_le_bytes(b[16..24].try_into().unwrap()),
            mmr_rating: u32::from_le_bytes(b[24..28].try_into().unwrap()),
            active_day_bucket: u64::from_le_bytes(b[28..36].try_into().unwrap()),
            day_honor_used: u32::from_le_bytes(b[36..40].try_into().unwrap()),
        })
    }
}

#[derive(Debug)]
pub enum StoreLedgerError {
    Journal(JournalError),
    Service(ServiceError),
    Submit(SubmitError),
    Auth(FederationAuthError),
    Redeem(SovereignRedeemError),
    GrantAlreadyInFlight,
    GrantIdExhausted,
    AccountSettlementBusy,
    CorruptRecord,
    CommitFailures {
        committed: Vec<ConfirmedSovereignEvent>,
        failures: Vec<(LogicalTxId, JournalError)>,
    },
    ShutdownIncomplete {
        committed: Vec<ConfirmedSovereignEvent>,
        failures: Vec<(LogicalTxId, JournalError)>,
        pending: Vec<LogicalTxId>,
        cause: Option<Box<StoreLedgerError>>,
    },
}

enum PendingOp {
    VisaIssued {
        visa: DurableVisaEntry,
        passport: RealmPassportWire,
    },
    AttestationRedeemed {
        redeemed: DurableRedeemedRecord,
        mac: [u8; 32],
        credit: SovereignHomeCredit,
        updated_balance: SovereignPlayerBalance,
        daily: DailyHonor,
    },
    HistoryPruned {
        grant_ids: Vec<u64>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfirmedSovereignEvent {
    PassportCommitted {
        tx_id: LogicalTxId,
        grant_id: u64,
        passport: RealmPassportWire,
        mark: JournalMark,
    },
    SettlementCommitted {
        tx_id: LogicalTxId,
        grant_id: u64,
        credit: SovereignHomeCredit,
        balance: SovereignPlayerBalance,
        mark: JournalMark,
    },
    HistoryPruned {
        tx_id: LogicalTxId,
        pruned_count: usize,
        mark: JournalMark,
    },
}

enum LedgerStoreBackend {
    Exclusive {
        service: JournalService,
        batcher: GroupCommitCoordinator,
    },
    Shared {
        client: SharedStoreClient,
    },
}

impl LedgerStoreBackend {
    fn stage(&mut self, changes: Vec<Change>) -> Result<LogicalTxId, StoreLedgerError> {
        match self {
            Self::Exclusive { batcher, service } => batcher.stage_for_service(changes, service),
            Self::Shared { client } => client.stage(changes),
        }
        .map_err(|error| match error {
            StageError::QueueFull => StoreLedgerError::Submit(SubmitError::Full),
            StageError::Oversize => StoreLedgerError::Submit(SubmitError::Oversize),
            StageError::Closed => StoreLedgerError::Submit(SubmitError::Closed),
            StageError::EmptyChanges | StageError::DuplicateKeyWithinTransaction => StoreLedgerError::CorruptRecord,
        })
    }

    fn flush_batches(&mut self) -> Result<(usize, usize), SubmitError> {
        match self {
            Self::Exclusive { service, batcher } => batcher.flush_to_service(service),
            Self::Shared { client } => client.flush_batches(),
        }
    }

    fn poll_outcomes(&mut self) -> Result<Vec<infinite_store::LogicalCommitOutcome>, ServiceError> {
        match self {
            Self::Exclusive { service, batcher } => batcher.poll_service(service),
            Self::Shared { client } => client.poll_outcomes(),
        }
    }

    fn confirmed_mark(&self) -> JournalMark {
        match self {
            Self::Exclusive { service, .. } => service.confirmed_mark(),
            Self::Shared { client } => client.confirmed_mark(),
        }
    }

    fn telemetry(&self) -> JournalTelemetrySnapshot {
        match self {
            Self::Exclusive { service, .. } => service.telemetry(),
            Self::Shared { client } => client.telemetry(),
        }
    }

    fn request_checkpoint(&mut self) -> Result<u64, SubmitError> {
        match self {
            Self::Exclusive { service, .. } => service.try_checkpoint().map(|t| t.id()),
            Self::Shared { client } => client.request_checkpoint(),
        }
    }

    fn finish_worker_if_exclusive(&mut self) -> Result<(), ServiceError> {
        match self {
            Self::Exclusive { service, .. } => service.finish_worker(),
            Self::Shared { .. } => Ok(()),
        }
    }
}

pub struct DurableSovereignLedger {
    directory: PathBuf,
    home_realm: RealmId,
    policy: HomeRewardPolicy,
    backend: LedgerStoreBackend,
    next_grant_id: u64,
    confirmed_open_visas: HashMap<u64, DurableVisaEntry>,
    confirmed_redeemed: HashMap<u64, (DurableRedeemedRecord, Option<[u8; 32]>)>,
    confirmed_balances: HashMap<u64, SovereignPlayerBalance>,
    days: HashMap<(u64, u64), DailyHonor>,
    next_day_id: u64,
    legacy_gaps: HashMap<u64, LegacyHonorGap>,
    in_flight_visas: HashSet<u64>,
    in_flight_redemptions: HashSet<u64>,
    in_flight_accounts: HashSet<u64>,
    pending_ops: BTreeMap<LogicalTxId, PendingOp>,
}

impl DurableSovereignLedger {
    /// Open and replay an existing sovereign journal directory, or initialize a fresh journal if empty,
    /// enabling `AutoCheckpointPolicy::default_24x7()` (`512` files / `32 MiB`) automatically.
    pub fn open_or_create(
        directory: impl AsRef<Path>,
        history_id: [u8; 16],
        home_realm: RealmId,
        policy: HomeRewardPolicy,
    ) -> Result<Self, StoreLedgerError> {
        Self::open_with_options(
            directory,
            history_id,
            home_realm,
            policy,
            JournalOptions::default(),
            AutoCheckpointPolicy::default_24x7(),
        )
    }

    pub fn open_with_options(
        directory: impl AsRef<Path>,
        history_id: [u8; 16],
        home_realm: RealmId,
        policy: HomeRewardPolicy,
        j_opts: JournalOptions,
        auto_checkpoint: AutoCheckpointPolicy,
    ) -> Result<Self, StoreLedgerError> {
        let dir = directory.as_ref().to_path_buf();
        let has_checkpoint = dir.exists()
            && std::fs::read_dir(&dir)
                .map(|mut it| {
                    it.any(|e| {
                        e.ok()
                            .and_then(|f| f.file_name().into_string().ok())
                            .is_some_and(|n| n.ends_with(".checkpoint"))
                    })
                })
                .unwrap_or(false);

        let mut journal = if has_checkpoint {
            Journal::open_with_lease_recovery(&dir, j_opts, std::time::Duration::from_secs(15))
                .map_err(StoreLedgerError::Journal)?
        } else {
            if let Some(parent) = dir.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| StoreLedgerError::Journal(JournalError::Io(e)))?;
            }
            if dir.exists() {
                let is_empty = std::fs::read_dir(&dir)
                    .map_err(|e| StoreLedgerError::Journal(JournalError::Io(e)))?
                    .next()
                    .is_none();
                if is_empty {
                    std::fs::remove_dir(&dir)
                        .map_err(|e| StoreLedgerError::Journal(JournalError::Io(e)))?;
                }
            }
            Journal::create(&dir, history_id, j_opts).map_err(StoreLedgerError::Journal)?
        };

        let mut confirmed_open_visas = HashMap::new();
        let mut confirmed_redeemed = HashMap::new();
        let mut confirmed_balances = HashMap::new();
        let mut days = HashMap::new();
        let mut next_day_id = 0u64;
        let mut legacy = HashSet::new();
        let mut legacy_gaps = HashMap::new();
        let mut max_grant_id = 0u64;

        // Project from the same locked journal that will accept future commits.
        for (key, val) in journal.records() {
            match key.table {
                TABLE_OPEN_VISA => {
                    let v = DurableVisaEntry::decode(key.id, val)?;
                    max_grant_id = max_grant_id.max(v.grant_id);
                    confirmed_open_visas.insert(v.grant_id, v);
                }
                TABLE_REDEEMED_GRANT => {
                    let (r, mac) = DurableRedeemedRecord::decode(key.id, val)?;
                    max_grant_id = max_grant_id.max(r.grant_id);
                    confirmed_redeemed.insert(r.grant_id, (r, mac));
                }
                TABLE_SOVEREIGN_ACCOUNT => {
                    let b = SovereignPlayerBalance::decode(key.id, val)?;
                    if val.len() == 40 {
                        legacy.insert(key.id);
                    } else {
                        let gap = LegacyHonorGap { before_day: u64::from_le_bytes(val[40..48].try_into().unwrap()),
                            amount: u32::from_le_bytes(val[48..52].try_into().unwrap()) };
                        if gap.amount > 0 { legacy_gaps.insert(key.id, gap); }
                    }
                    confirmed_balances.insert(b.local_account_id, b);
                }
                TABLE_DAILY_HONOR => {
                    let row = DailyHonor::decode(key.id, val)?;
                    next_day_id = next_day_id.max(row.row_id);
                    if days.insert((row.account, row.day), row).is_some() { return Err(StoreLedgerError::CorruptRecord); }
                }
                _ => {}
            }
        }

        if !legacy.is_empty() {
            let mut totals = HashMap::<u64, BTreeMap<u64, u32>>::new();
            for receipt in confirmed_redeemed.values().map(|(r, _)| r).filter(|r| legacy.contains(&r.local_account_id)) {
                let used = totals.entry(receipt.local_account_id).or_default()
                    .entry(receipt.completed_ms / MILLIS_PER_DAY).or_default();
                *used = used.saturating_add(receipt.accepted_honor);
            }
            // Each row is restartable. Write the upgraded account marker last.
            let mut persist = |change: Change| -> Result<(), StoreLedgerError> {
                match journal.commit(journal.mark(), std::slice::from_ref(&change)) {
                    Ok(_) => (),
                    Err(JournalError::HighWater) => {
                        journal.checkpoint().map_err(StoreLedgerError::Journal)?;
                        journal.commit(journal.mark(), &[change]).map_err(StoreLedgerError::Journal)?;
                    }
                    Err(err) => return Err(StoreLedgerError::Journal(err)),
                }
                Ok(())
            };
            for account in legacy {
                let balance = confirmed_balances.get_mut(&account).expect("legacy account");
                let mut usage = totals.remove(&account).unwrap_or_default();
                let active = usage.entry(balance.active_day_bucket).or_default();
                *active = (*active).max(balance.day_honor_used);
                let known: u64 = usage.values().map(|&n| u64::from(n)).sum();
                let gap = LegacyHonorGap { before_day: balance.active_day_bucket,
                    amount: balance.total_honor.saturating_sub(known).min(u64::from(u32::MAX)) as u32 };
                if gap.amount != 0 { legacy_gaps.insert(account, gap); }
                for (day, used) in usage {
                    if !days.contains_key(&(account, day)) {
                        next_day_id = next_day_id.checked_add(1).ok_or(StoreLedgerError::CorruptRecord)?;
                        let row = DailyHonor { row_id: next_day_id, account, day, used };
                        persist(row.change())?;
                        days.insert((account, day), row);
                    }
                    if day >= balance.active_day_bucket {
                        balance.active_day_bucket = day;
                        balance.day_honor_used = used;
                    }
                }
                persist(Change { key: RecordKey { table: TABLE_SOVEREIGN_ACCOUNT, id: account },
                    value: Some(balance.encode(gap)) })?;
            }
        }

        let service = JournalService::start_with_auto_checkpoint(
            journal,
            ServiceOptions::default(),
            auto_checkpoint,
        )
        .map_err(StoreLedgerError::Service)?;

        Ok(Self {
            directory: dir,
            home_realm,
            policy,
            backend: LedgerStoreBackend::Exclusive {
                service,
                batcher: GroupCommitCoordinator::default(),
            },
            next_grant_id: max_grant_id.saturating_add(1),
            confirmed_open_visas,
            confirmed_redeemed,
            confirmed_balances,
            days, next_day_id, legacy_gaps,
            in_flight_visas: HashSet::new(),
            in_flight_redemptions: HashSet::new(),
            in_flight_accounts: HashSet::new(),
            pending_ops: BTreeMap::new(),
        })
    }

    /// Mount `DurableSovereignLedger` (`NF01` tables `201..=204`) onto a node-wide `SharedJournalHub`
    /// so `RealmBusinessService` and cross-realm sovereign visas share ONE WAL, ONE `IWLOCK1` lock,
    /// and coalesce commits into single `.txn` `fsync` batches!
    pub fn attach_shared(
        directory: impl AsRef<Path>,
        home_realm: RealmId,
        policy: HomeRewardPolicy,
        initial_records: &Records,
        hub: &Arc<SharedJournalHub>,
    ) -> Result<Self, StoreLedgerError> {
        Self::attach_shared_client(
            directory,
            home_realm,
            policy,
            initial_records,
            hub.register_client(),
        )
    }

    pub fn attach_shared_client(
        directory: impl AsRef<Path>,
        home_realm: RealmId,
        policy: HomeRewardPolicy,
        initial_records: &Records,
        client: SharedStoreClient,
    ) -> Result<Self, StoreLedgerError> {
        let mut confirmed_open_visas = HashMap::new();
        let mut confirmed_redeemed = HashMap::new();
        let mut confirmed_balances = HashMap::new();
        let mut days = HashMap::new();
        let mut next_day_id = 0u64;
        let mut legacy = HashSet::new();
        let mut legacy_gaps = HashMap::new();
        let mut max_grant_id = 0u64;

        for (key, val) in initial_records {
            match key.table {
                TABLE_OPEN_VISA => {
                    let v = DurableVisaEntry::decode(key.id, val)?;
                    max_grant_id = max_grant_id.max(v.grant_id);
                    confirmed_open_visas.insert(v.grant_id, v);
                }
                TABLE_REDEEMED_GRANT => {
                    let (r, mac) = DurableRedeemedRecord::decode(key.id, val)?;
                    max_grant_id = max_grant_id.max(r.grant_id);
                    confirmed_redeemed.insert(r.grant_id, (r, mac));
                }
                TABLE_SOVEREIGN_ACCOUNT => {
                    let b = SovereignPlayerBalance::decode(key.id, val)?;
                    if val.len() == 40 {
                        legacy.insert(key.id);
                    } else {
                        let gap = LegacyHonorGap {
                            before_day: u64::from_le_bytes(val[40..48].try_into().unwrap()),
                            amount: u32::from_le_bytes(val[48..52].try_into().unwrap()),
                        };
                        if gap.amount > 0 {
                            legacy_gaps.insert(key.id, gap);
                        }
                    }
                    confirmed_balances.insert(b.local_account_id, b);
                }
                TABLE_DAILY_HONOR => {
                    let row = DailyHonor::decode(key.id, val)?;
                    next_day_id = next_day_id.max(row.row_id);
                    if days.insert((row.account, row.day), row).is_some() {
                        return Err(StoreLedgerError::CorruptRecord);
                    }
                }
                _ => {}
            }
        }

        if !legacy.is_empty() {
            let mut totals = HashMap::<u64, BTreeMap<u64, u32>>::new();
            for receipt in confirmed_redeemed
                .values()
                .map(|(r, _)| r)
                .filter(|r| legacy.contains(&r.local_account_id))
            {
                let used = totals
                    .entry(receipt.local_account_id)
                    .or_default()
                    .entry(receipt.completed_ms / MILLIS_PER_DAY)
                    .or_default();
                *used = used.saturating_add(receipt.accepted_honor);
            }
            let mut migration_changes = Vec::new();
            for account in legacy {
                let balance = confirmed_balances.get_mut(&account).expect("legacy account");
                let mut usage = totals.remove(&account).unwrap_or_default();
                let active = usage.entry(balance.active_day_bucket).or_default();
                *active = (*active).max(balance.day_honor_used);
                let known: u64 = usage.values().map(|&n| u64::from(n)).sum();
                let gap = LegacyHonorGap {
                    before_day: balance.active_day_bucket,
                    amount: balance
                        .total_honor
                        .saturating_sub(known)
                        .min(u64::from(u32::MAX)) as u32,
                };
                if gap.amount != 0 {
                    legacy_gaps.insert(account, gap);
                }
                for (day, used) in usage {
                    if !days.contains_key(&(account, day)) {
                        next_day_id = next_day_id
                            .checked_add(1)
                            .ok_or(StoreLedgerError::CorruptRecord)?;
                        let row = DailyHonor {
                            row_id: next_day_id,
                            account,
                            day,
                            used,
                        };
                        migration_changes.push(row.change());
                        days.insert((account, day), row);
                    }
                    if day >= balance.active_day_bucket {
                        balance.active_day_bucket = day;
                        balance.day_honor_used = used;
                    }
                }
                migration_changes.push(Change {
                    key: RecordKey {
                        table: TABLE_SOVEREIGN_ACCOUNT,
                        id: account,
                    },
                    value: Some(balance.encode(gap)),
                });
            }
            if !migration_changes.is_empty() {
                migration_changes.sort_by_key(|c| c.key);
                let mig_tx = client
                    .stage(migration_changes)
                    .map_err(|_| StoreLedgerError::Submit(SubmitError::Full))?;
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    let _ = client.flush_batches();
                    let outs = client.poll_outcomes().map_err(StoreLedgerError::Service)?;
                    if let Some(done) = outs.into_iter().find(|o| o.tx_id == mig_tx) {
                        match done.result {
                            Ok(_) | Err(JournalError::Published { .. }) => break,
                            Err(e) => return Err(StoreLedgerError::Journal(e)),
                        }
                    }
                    if std::time::Instant::now() >= deadline {
                        return Err(StoreLedgerError::Submit(SubmitError::Full));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
        }

        Ok(Self {
            directory: directory.as_ref().to_path_buf(),
            home_realm,
            policy,
            backend: LedgerStoreBackend::Shared { client },
            next_grant_id: max_grant_id.saturating_add(1),
            confirmed_open_visas,
            confirmed_redeemed,
            confirmed_balances,
            days,
            next_day_id,
            legacy_gaps,
            in_flight_visas: HashSet::new(),
            in_flight_redemptions: HashSet::new(),
            in_flight_accounts: HashSet::new(),
            pending_ops: BTreeMap::new(),
        })
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn confirmed_mark(&self) -> JournalMark {
        self.backend.confirmed_mark()
    }

    pub fn confirmed_open_visa_count(&self) -> usize {
        self.confirmed_open_visas.len()
    }

    /// A lost delivery ACK can be reissued only for the exact authenticated
    /// receipt already committed. Legacy or pruned rows cannot prove a match.
    pub fn confirms_redemption(
        &self,
        registry: &FederationPeerRegistry,
        receipt: &FederatedAttestationWire,
    ) -> bool {
        registry.local_realm() == self.home_realm
            && registry.verify_inbound_attestation(receipt).is_ok()
            && self
                .confirmed_redeemed
                .get(&receipt.outbound_grant_id)
                .is_some_and(|(r, mac)| {
                    r.local_account_id == receipt.player.local_account_id
                        && r.attestation_id == receipt.attestation_id
                        && r.completed_ms == receipt.completed_ms
                        && *mac == Some(receipt.host_to_home_mac)
                })
    }

    pub fn confirmed_redeemed_count(&self) -> usize {
        self.confirmed_redeemed.len()
    }

    pub fn confirmed_balance(&self, local_account_id: u64) -> SovereignPlayerBalance {
        self.confirmed_balances
            .get(&local_account_id)
            .copied()
            .unwrap_or_else(|| SovereignPlayerBalance::fresh(local_account_id))
    }

    /// Stage an outbound `RealmPassportWire` visa for Group Commit persistence.
    /// All concurrent calls touch disjoint `RecordKey(TABLE_OPEN_VISA, grant_id)` keys so they
    /// coalesce into a single `.txn` `fsync`!
    #[allow(clippy::too_many_arguments)]
    pub fn stage_issue_passport(
        &mut self,
        registry: &FederationPeerRegistry,
        local_account_id: u64,
        display_tag: String,
        host_realm: RealmId,
        target_lease_id: u64,
        archetype: GameArchetype,
        mode: CrossRealmMode,
        cosmetic_skin_id: u32,
        character: CarriedCharacterSummary,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Result<(LogicalTxId, RealmPassportWire), StoreLedgerError> {
        if registry.local_realm() != self.home_realm {
            return Err(StoreLedgerError::Auth(FederationAuthError::WrongHostRealm));
        }
        let grant_id = self.next_grant_id;
        let next_id = grant_id.checked_add(1).ok_or(StoreLedgerError::GrantIdExhausted)?;
        let mmr_rating = self.confirmed_balance(local_account_id).mmr_rating;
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
        registry
            .sign_outbound_passport(&mut passport)
            .map_err(StoreLedgerError::Auth)?;

        let visa = DurableVisaEntry {
            grant_id,
            local_account_id,
            host_realm,
            target_lease_id,
            archetype_code: archetype.to_code(),
            issued_ms: now_ms,
            expires_ms: passport.expires_ms,
        };
        let tx_id = self.backend.stage(vec![Change {
            key: RecordKey {
                table: TABLE_OPEN_VISA,
                id: grant_id,
            },
            value: Some(visa.encode()),
        }])?;

        self.next_grant_id = next_id;
        self.in_flight_visas.insert(grant_id);
        self.pending_ops.insert(
            tx_id,
            PendingOp::VisaIssued {
                visa,
                passport: passport.clone(),
            },
        );
        Ok((tx_id, passport))
    }

    /// Validate a returned `FederatedAttestationWire` (`NF01` HMAC + one-time `grant_id` + daily
    /// Honor firewall) and stage atomic `[Delete(OPEN_VISA), Insert(REDEEMED_GRANT), Upsert(ACCOUNT)]`
    /// into Group Commit. Concurrent redemptions for distinct players coalesce into **1 `fsync`**!
    pub fn stage_redeem_attestation(
        &mut self,
        registry: &FederationPeerRegistry,
        attestation: &FederatedAttestationWire,
    ) -> Result<LogicalTxId, StoreLedgerError> {
        if registry.local_realm() != self.home_realm {
            return Err(StoreLedgerError::Auth(FederationAuthError::WrongHostRealm));
        }
        registry
            .verify_inbound_attestation(attestation)
            .map_err(|e| StoreLedgerError::Redeem(SovereignRedeemError::Auth(e)))?;

        let grant_id = attestation.outbound_grant_id;
        if self.confirmed_redeemed.contains_key(&grant_id) {
            return Err(StoreLedgerError::Redeem(
                SovereignRedeemError::UnknownOrAlreadyRedeemedVisa,
            ));
        }
        if self.in_flight_redemptions.contains(&grant_id) || self.in_flight_visas.contains(&grant_id) {
            return Err(StoreLedgerError::GrantAlreadyInFlight);
        }
        let visa = self
            .confirmed_open_visas
            .get(&grant_id)
            .copied()
            .ok_or(StoreLedgerError::Redeem(
                SovereignRedeemError::UnknownOrAlreadyRedeemedVisa,
            ))?;

        if visa.local_account_id != attestation.player.local_account_id
            || visa.host_realm != attestation.host_realm
            || visa.target_lease_id != attestation.target_lease_id
            || visa.archetype_code != attestation.archetype_code
        {
            return Err(StoreLedgerError::Redeem(
                SovereignRedeemError::VisaIdentityMismatch,
            ));
        }
        if self.in_flight_accounts.contains(&visa.local_account_id) {
            return Err(StoreLedgerError::AccountSettlementBusy);
        }

        let mut bal = self.confirmed_balance(visa.local_account_id);
        let day = attestation.completed_ms / MILLIS_PER_DAY;
        let account = visa.local_account_id;
        let mut daily = match self.days.get(&(account, day)) {
            Some(row) => *row,
            None => {
                self.next_day_id = self.next_day_id.checked_add(1).ok_or(StoreLedgerError::CorruptRecord)?;
                DailyHonor { row_id: self.next_day_id, account, day, used: 0 }
            }
        };
        let gap = self.legacy_gaps.get(&account).copied().unwrap_or_default();
        let uncertain = if day < gap.before_day { gap.amount } else { 0 };
        let remaining_daily = self.policy.daily_honor_cap_per_player
            .saturating_sub(daily.used.saturating_add(uncertain));
        let accepted_honor = attestation
            .raw_honor_points
            .min(self.policy.max_honor_per_attestation)
            .min(remaining_daily);
        let currency_add =
            u64::from(accepted_honor).saturating_mul(self.policy.local_currency_per_honor);
        let xp_add = u64::from(accepted_honor).saturating_mul(self.policy.local_xp_per_honor);

        daily.used = daily.used.saturating_add(accepted_honor);
        if day >= bal.active_day_bucket {
            bal.active_day_bucket = day;
            bal.day_honor_used = daily.used;
        }
        bal.total_honor = bal.total_honor.saturating_add(u64::from(accepted_honor));
        bal.total_currency = bal.total_currency.saturating_add(currency_add);
        bal.total_xp = bal.total_xp.saturating_add(xp_add);
        bal.mmr_rating =
            (i64::from(bal.mmr_rating) + i64::from(attestation.mmr_delta)).clamp(100, 10_000) as u32;

        let credit = SovereignHomeCredit {
            local_account_id: visa.local_account_id,
            accepted_honor,
            local_currency_granted: currency_add,
            local_xp_granted: xp_add,
            mmr_delta: attestation.mmr_delta,
        };
        let redeemed = DurableRedeemedRecord {
            grant_id,
            attestation_id: attestation.attestation_id,
            local_account_id: visa.local_account_id,
            accepted_honor,
            completed_ms: attestation.completed_ms,
        };

        let tx_id = self.backend.stage(vec![
            Change {
                key: RecordKey {
                    table: TABLE_OPEN_VISA,
                    id: grant_id,
                },
                value: None,
            },
            Change {
                key: RecordKey {
                    table: TABLE_REDEEMED_GRANT,
                    id: grant_id,
                },
                value: Some(redeemed.signed_record(attestation.host_to_home_mac)),
            },
            Change {
                key: RecordKey {
                    table: TABLE_SOVEREIGN_ACCOUNT,
                    id: visa.local_account_id,
                },
                value: Some(bal.encode(gap)),
            },
            daily.change(),
        ])?;

        self.in_flight_redemptions.insert(grant_id);
        self.in_flight_accounts.insert(visa.local_account_id);
        self.pending_ops.insert(
            tx_id,
            PendingOp::AttestationRedeemed {
                redeemed,
                mac: attestation.host_to_home_mac,
                credit,
                updated_balance: bal,
                daily,
            },
        );
        Ok(tx_id)
    }

    /// Flush all staged visa/attestation operations as coalesced Group Commit batches (`batches, logical_txs`).
    pub fn flush_batches(&mut self) -> Result<(usize, usize), StoreLedgerError> {
        self.backend
            .flush_batches()
            .map_err(StoreLedgerError::Submit)
    }

    /// Trigger a background non-blocking `Checkpoint` compaction on `JournalService`.
    pub fn request_checkpoint(&mut self) -> Result<u64, StoreLedgerError> {
        self.backend
            .request_checkpoint()
            .map_err(StoreLedgerError::Submit)
    }

    /// Lock-free snapshot of live journal log file count, log bytes, and completed auto-checkpoints.
    pub fn telemetry(&self) -> JournalTelemetrySnapshot {
        self.backend.telemetry()
    }

    /// Stage bounded pruning of historical `TABLE_REDEEMED_GRANT` rows completed strictly before
    /// `before_completed_ms` (capped at `max_batch` rows per call), ALWAYS retaining the highest
    /// `grant_id` watermark so `next_grant_id` monotonicity and replay immunity
    /// (`confirmed_open_visas` positive allowlist) remain 100% preserved across cold restarts!
    pub fn stage_prune_redeemed_before(
        &mut self,
        before_completed_ms: u64,
        max_batch: usize,
    ) -> Result<Option<(LogicalTxId, usize)>, StoreLedgerError> {
        let Some(&highest_grant_id) = self.confirmed_redeemed.keys().max() else {
            return Ok(None);
        };
        let cap = max_batch.clamp(1, 1024);
        let mut to_prune = Vec::new();
        for (&gid, (rec, _)) in &self.confirmed_redeemed {
            if gid == highest_grant_id || self.in_flight_redemptions.contains(&gid) {
                continue;
            }
            if rec.completed_ms < before_completed_ms {
                to_prune.push(gid);
                if to_prune.len() >= cap {
                    break;
                }
            }
        }
        if to_prune.is_empty() {
            return Ok(None);
        }
        to_prune.sort_unstable();
        let changes: Vec<Change> = to_prune
            .iter()
            .map(|&gid| Change {
                key: RecordKey {
                    table: TABLE_REDEEMED_GRANT,
                    id: gid,
                },
                value: None,
            })
            .collect();
        let count = to_prune.len();
        let tx_id = self.backend.stage(changes)?;
        for &gid in &to_prune {
            self.in_flight_redemptions.insert(gid);
        }
        self.pending_ops.insert(
            tx_id,
            PendingOp::HistoryPruned {
                grant_ids: to_prune,
            },
        );
        Ok(Some((tx_id, count)))
    }

    /// Non-blocking poll applying `fsync`-confirmed receipts into live spendable balances & visa tables.
    pub fn poll_confirmed(&mut self) -> Result<Vec<ConfirmedSovereignEvent>, StoreLedgerError> {
        let outcomes = self
            .backend
            .poll_outcomes()
            .map_err(StoreLedgerError::Service)?;
        let mut events = Vec::with_capacity(outcomes.len());
        let mut failures = Vec::new();
        for outcome in outcomes {
            if let Some(op) = self.pending_ops.remove(&outcome.tx_id) {
                let published_mark = match &outcome.result {
                    Ok(CommitReceipt { mark, .. }) => Some(*mark),
                    Err(JournalError::Published { mark, .. }) => Some(*mark),
                    Err(_) => None,
                };
                match (op, published_mark, outcome.result) {
                    (PendingOp::VisaIssued { visa, passport }, Some(mark), raw_res) => {
                        self.in_flight_visas.remove(&visa.grant_id);
                        self.confirmed_open_visas.insert(visa.grant_id, visa);
                        events.push(ConfirmedSovereignEvent::PassportCommitted {
                            tx_id: outcome.tx_id,
                            grant_id: visa.grant_id,
                            passport,
                            mark,
                        });
                        if let Err(e) = raw_res {
                            failures.push((outcome.tx_id, e));
                        }
                    }
                    (PendingOp::VisaIssued { visa, .. }, None, Err(e)) => {
                        self.in_flight_visas.remove(&visa.grant_id);
                        failures.push((outcome.tx_id, e));
                    }
                    (
                        PendingOp::AttestationRedeemed {
                            redeemed,
                            mac,
                            credit,
                            updated_balance,
                            daily,
                        },
                        Some(mark),
                        raw_res,
                    ) => {
                        self.in_flight_redemptions.remove(&redeemed.grant_id);
                        self.in_flight_accounts.remove(&redeemed.local_account_id);
                        self.confirmed_open_visas.remove(&redeemed.grant_id);
                        // A published-but-uncertain commit must be reopened before ACK.
                        let verified_mac = raw_res.is_ok().then_some(mac);
                        self.confirmed_redeemed.insert(redeemed.grant_id, (redeemed, verified_mac));
                        self.days.insert((daily.account, daily.day), daily);
                        self.confirmed_balances
                            .insert(updated_balance.local_account_id, updated_balance);
                        events.push(ConfirmedSovereignEvent::SettlementCommitted {
                            tx_id: outcome.tx_id,
                            grant_id: redeemed.grant_id,
                            credit,
                            balance: updated_balance,
                            mark,
                        });
                        if let Err(e) = raw_res {
                            failures.push((outcome.tx_id, e));
                        }
                    }
                    (PendingOp::AttestationRedeemed { redeemed, .. }, None, Err(e)) => {
                        self.in_flight_redemptions.remove(&redeemed.grant_id);
                        self.in_flight_accounts.remove(&redeemed.local_account_id);
                        failures.push((outcome.tx_id, e));
                    }
                    (PendingOp::HistoryPruned { grant_ids }, Some(mark), raw_res) => {
                        let pruned_count = grant_ids.len();
                        for gid in grant_ids {
                            self.in_flight_redemptions.remove(&gid);
                            self.confirmed_redeemed.remove(&gid);
                        }
                        events.push(ConfirmedSovereignEvent::HistoryPruned {
                            tx_id: outcome.tx_id,
                            pruned_count,
                            mark,
                        });
                        if let Err(e) = raw_res {
                            failures.push((outcome.tx_id, e));
                        }
                    }
                    (PendingOp::HistoryPruned { grant_ids }, None, Err(e)) => {
                        for gid in grant_ids {
                            self.in_flight_redemptions.remove(&gid);
                        }
                        failures.push((outcome.tx_id, e));
                    }
                    (_, None, Ok(_)) => unreachable!(),
                }
            }
        }
        if failures.is_empty() { Ok(events) } else { Err(StoreLedgerError::CommitFailures { committed: events, failures }) }
    }

    /// Gracefully flush and join the underlying `JournalService` worker thread.
    pub fn shutdown(mut self) -> Result<Vec<ConfirmedSovereignEvent>, StoreLedgerError> {
        let mut committed = Vec::new();
        let mut failures = Vec::new();
        let mut cause = None;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !self.pending_ops.is_empty() && std::time::Instant::now() < deadline {
            match self.backend.flush_batches() {
                Ok(_) | Err(SubmitError::Full) => {}
                Err(error) => { cause = Some(StoreLedgerError::Submit(error)); break; }
            }
            match self.poll_confirmed() {
                Ok(mut events) => committed.append(&mut events),
                Err(StoreLedgerError::CommitFailures { committed: mut events, failures: mut failed }) => {
                    committed.append(&mut events);
                    failures.append(&mut failed);
                }
                Err(error) => { cause = Some(error); break; }
            }
            if !self.pending_ops.is_empty() { std::thread::sleep(std::time::Duration::from_millis(1)); }
        }
        let worker_result = self.backend.finish_worker_if_exclusive();
        match self.poll_confirmed() {
            Ok(mut events) => committed.append(&mut events),
            Err(StoreLedgerError::CommitFailures { committed: mut events, failures: mut failed }) => {
                committed.append(&mut events);
                failures.append(&mut failed);
            }
            Err(error) => { cause = Some(error); }
        }
        if let Err(error) = worker_result { cause = Some(StoreLedgerError::Service(error)); }
        if cause.is_some() || !self.pending_ops.is_empty() {
            return Err(StoreLedgerError::ShutdownIncomplete {
                committed, failures, pending: self.pending_ops.keys().copied().collect(), cause: cause.map(Box::new),
            });
        }
        if failures.is_empty() { Ok(committed) } else { Err(StoreLedgerError::CommitFailures { committed, failures }) }
    }
}

#[cfg(test)]
mod daily_honor_tests {
    use super::*;

    #[test]
    fn upgrades_legacy_daily_usage_once_and_retains_pruned_uncertainty() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.local/g15-test-tmp")
            .join(format!("legacy-daily-{}-{}", std::process::id(), std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        let mut journal = Journal::create(&dir, [5; 16], JournalOptions::default()).unwrap();
        let balance = SovereignPlayerBalance { total_honor: 130, active_day_bucket: 5, day_honor_used: 50,
            ..SovereignPlayerBalance::fresh(7) };
        let receipt = DurableRedeemedRecord { grant_id: 1, attestation_id: 2, local_account_id: 7,
            accepted_honor: 60, completed_ms: 3 * MILLIS_PER_DAY };
        journal.commit(journal.mark(), &[
            Change { key: RecordKey { table: TABLE_REDEEMED_GRANT, id: 1 }, value: Some(receipt.encode()) },
            Change { key: RecordKey { table: TABLE_SOVEREIGN_ACCOUNT, id: 7 },
                value: Some(Arc::from(&balance.encode(Default::default())[..40])) },
        ]).unwrap();
        drop(journal);
        let open = || DurableSovereignLedger::open_or_create(&dir, [5; 16], RealmId(1), Default::default()).unwrap();
        let first = open();
        let mark = first.confirmed_mark();
        first.shutdown().unwrap();
        let recovered = open();
        assert_eq!(recovered.confirmed_mark(), mark);
        assert_eq!(recovered.confirmed_balance(7), balance);
        assert_eq!(recovered.days[&(7,3)].used, 60);
        assert_eq!(recovered.days[&(7,5)].used, 50);
        assert_eq!(recovered.legacy_gaps[&7].amount, 20);
        recovered.shutdown().unwrap();
    }
}
