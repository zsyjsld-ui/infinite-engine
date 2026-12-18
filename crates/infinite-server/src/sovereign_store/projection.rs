//! Validate the complete ledger before publishing balances or writing migration
//! rows. Shared and exclusive writers use the same reconstruction rules.
use super::*;
use StoreLedgerError::CorruptRecord as Bad;

#[derive(Default)]
pub(super) struct Projection {
    pub(super) confirmed_open_visas: HashMap<u64, OpenVisa>,
    pub(super) confirmed_redeemed: HashMap<u64, (DurableRedeemedRecord, Option<[u8; 32]>)>,
    pub(super) confirmed_balances: HashMap<u64, SovereignPlayerBalance>,
    pub(super) days: HashMap<(u64, u64), DailyHonor>,
    pub(super) next_day_id: u64,
    pub(super) opening: HashMap<u64, OpeningBalance>,
    pub(super) max_grant_id: u64,
    pub(super) migration: Vec<Change>,
}

#[derive(Default)]
struct Totals {
    honor: u64,
    currency: u64,
    xp: u64,
}

impl Projection {
    pub(super) fn read(records: &Records) -> Result<Self, StoreLedgerError> {
        let mut p = Self::default();
        let mut legacy = BTreeMap::new();
        let mut clipped = HashSet::new();
        let mut receipts = HashMap::<(u64, u64), u32>::new();
        for (key, val) in records {
            let id = key.id;
            match key.table {
                TABLE_OPEN_VISA => {
                    p.max_grant_id = p.max_grant_id.max(id);
                    p.confirmed_open_visas
                        .insert(id, DurableVisaEntry::decode(id, val)?);
                }
                TABLE_REDEEMED_GRANT => {
                    p.max_grant_id = p.max_grant_id.max(id);
                    let (r, mac) = DurableRedeemedRecord::decode(id, val)?;
                    let entry = receipts
                        .entry((r.local_account_id, r.completed_ms / MILLIS_PER_DAY))
                        .or_default();
                    *entry = entry.checked_add(r.accepted_honor).ok_or(Bad)?;
                    p.confirmed_redeemed.insert(id, (r, mac));
                }
                TABLE_SOVEREIGN_ACCOUNT => {
                    let b = SovereignPlayerBalance::decode(id, val)?;
                    // Pre-upgrade exchange rates are unknown. Keep the confirmed
                    // currency and XP as opening amounts and audit subsequent deltas.
                    let mut opening = OpeningBalance {
                        currency: b.total_currency,
                        xp: b.total_xp,
                        ..Default::default()
                    };
                    if val.len() == 40 {
                        legacy.insert(id, BTreeMap::<u64, u32>::new());
                    } else {
                        opening.before_day = u64::from_le_bytes(val[40..48].try_into().unwrap());
                        if val.len() == 52 {
                            let gap = u32::from_le_bytes(val[48..52].try_into().unwrap());
                            opening.undated_honor = u64::from(gap);
                            if gap == u32::MAX {
                                clipped.insert(id);
                            }
                        } else {
                            opening.undated_honor =
                                u64::from_le_bytes(val[48..56].try_into().unwrap());
                            opening.currency = u64::from_le_bytes(val[56..64].try_into().unwrap());
                            opening.xp = u64::from_le_bytes(val[64..72].try_into().unwrap());
                        }
                    }
                    if opening != OpeningBalance::default() {
                        p.opening.insert(id, opening);
                    }
                    p.confirmed_balances.insert(id, b);
                }
                TABLE_DAILY_HONOR => {
                    let row = DailyHonor::decode(id, val)?;
                    p.next_day_id = p.next_day_id.max(id);
                    if p.days.insert((row.account, row.day), row).is_some() {
                        return Err(Bad);
                    }
                }
                _ => {}
            }
        }
        if p.confirmed_open_visas
            .keys()
            .any(|id| p.confirmed_redeemed.contains_key(id))
        {
            return Err(Bad);
        }

        if !legacy.is_empty() {
            p.rebuild_days(legacy, &receipts)?;
        }
        p.audit(receipts, clipped)?;
        Ok(p)
    }

    fn rebuild_days(
        &mut self,
        mut legacy: BTreeMap<u64, BTreeMap<u64, u32>>,
        receipts: &HashMap<(u64, u64), u32>,
    ) -> Result<(), StoreLedgerError> {
        // Reconstruct missing legacy days. A crash partway through migration
        // can leave some of these rows present. They must match exactly.
        for (&(account, day), &used) in receipts {
            if let Some(usage) = legacy.get_mut(&account) {
                usage.insert(day, used);
            }
        }
        for (&(account, day), row) in &self.days {
            if let Some(usage) = legacy.get(&account) {
                if day != self.confirmed_balances[&account].active_day_bucket
                    && !usage.contains_key(&day)
                    || row.currency != 0
                    || row.xp != 0
                {
                    return Err(Bad);
                }
            }
        }
        for (account, mut usage) in legacy {
            let balance = self.confirmed_balances.get_mut(&account).ok_or(Bad)?;
            let active = usage.entry(balance.active_day_bucket).or_default();
            *active = (*active).max(balance.day_honor_used);
            let known = usage
                .values()
                .try_fold(0u64, |sum, &n| sum.checked_add(u64::from(n)))
                .ok_or(Bad)?;
            let opening = self.opening.entry(account).or_default();
            opening.before_day = balance.active_day_bucket;
            opening.undated_honor = balance.total_honor.checked_sub(known).ok_or(Bad)?;
            for (day, used) in usage {
                if let Some(row) = self.days.get(&(account, day)) {
                    if row.used != used {
                        return Err(Bad);
                    }
                } else {
                    self.next_day_id = self.next_day_id.checked_add(1).ok_or(Bad)?;
                    let row = DailyHonor {
                        row_id: self.next_day_id,
                        account,
                        day,
                        used,
                        currency: 0,
                        xp: 0,
                    };
                    self.migration.push(row.change());
                    self.days.insert((account, day), row);
                }
                if day >= balance.active_day_bucket {
                    balance.active_day_bucket = day;
                    balance.day_honor_used = used;
                }
            }
            // Publish each account marker last on the exclusive writer.
            self.migration.push(Change {
                key: RecordKey {
                    table: TABLE_SOVEREIGN_ACCOUNT,
                    id: account,
                },
                value: Some(balance.encode(*opening)),
            });
        }

        Ok(())
    }

    fn audit(
        &mut self,
        receipts: HashMap<(u64, u64), u32>,
        clipped: HashSet<u64>,
    ) -> Result<(), StoreLedgerError> {
        // Receipt history may be pruned. Retained honor must be covered by
        // the corresponding permanent daily record, including zero awards.
        for (key, used) in receipts {
            if self.days.get(&key).ok_or(Bad)?.used < used {
                return Err(Bad);
            }
        }
        let mut totals = HashMap::<u64, Totals>::new();
        for day in self.days.values() {
            let balance = self.confirmed_balances.get(&day.account).ok_or(Bad)?;
            if day.day > balance.active_day_bucket {
                return Err(Bad);
            }
            let t = totals.entry(day.account).or_default();
            t.honor = t.honor.checked_add(u64::from(day.used)).ok_or(Bad)?;
            t.currency = t.currency.checked_add(day.currency).ok_or(Bad)?;
            t.xp = t.xp.checked_add(day.xp).ok_or(Bad)?;
        }
        for (&id, b) in &self.confirmed_balances {
            let t = totals.get(&id).ok_or(Bad)?;
            let mut start = self.opening.get(&id).copied().unwrap_or_default();
            if clipped.contains(&id) {
                // Older markers stored min(actual gap, u32::MAX).
                let actual = b.total_honor.checked_sub(t.honor).ok_or(Bad)?;
                if actual < start.undated_honor {
                    return Err(Bad);
                }
                start.undated_honor = actual;
                self.opening.insert(id, start);
            }
            if self.days.get(&(id, b.active_day_bucket)).ok_or(Bad)?.used != b.day_honor_used
                || start.before_day > b.active_day_bucket
                || t.honor.checked_add(start.undated_honor) != Some(b.total_honor)
                || t.currency.checked_add(start.currency) != Some(b.total_currency)
                || t.xp.checked_add(start.xp) != Some(b.total_xp)
            {
                return Err(Bad);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BALANCE: RecordKey = RecordKey {
        table: TABLE_SOVEREIGN_ACCOUNT,
        id: 7,
    };
    const DAILY: RecordKey = RecordKey {
        table: TABLE_DAILY_HONOR,
        id: 1,
    };
    const RECEIPT: RecordKey = RecordKey {
        table: TABLE_REDEEMED_GRANT,
        id: 8,
    };

    fn records() -> Records {
        let balance = SovereignPlayerBalance {
            total_currency: 100,
            total_xp: 80,
            total_honor: 30,
            active_day_bucket: 4,
            day_honor_used: 30,
            ..SovereignPlayerBalance::fresh(7)
        };
        let day = DailyHonor {
            row_id: 1,
            account: 7,
            day: 4,
            used: 30,
            currency: 100,
            xp: 80,
        };
        let r = DurableRedeemedRecord {
            grant_id: 8,
            attestation_id: 5,
            local_account_id: 7,
            accepted_honor: 20,
            completed_ms: 4 * MILLIS_PER_DAY,
        };
        Records::from([
            (BALANCE, balance.encode(Default::default())),
            (DAILY, day.change().value.unwrap()),
            (RECEIPT, r.encode()),
        ])
    }

    #[test]
    fn only_legacy_visas_can_omit_the_mode() {
        let visa = DurableVisaEntry {
            grant_id: 17,
            local_account_id: 7,
            host_realm: RealmId(2),
            target_lease_id: 42,
            archetype_code: 1,
            issued_ms: 1,
            expires_ms: 1001,
        };
        let mode = CrossRealmMode::NormalizedBracket;
        let bytes = visa.encode(mode);
        let key = RecordKey {
            table: TABLE_OPEN_VISA,
            id: visa.grant_id,
        };
        let project = |row: &[u8]| Projection::read(&Records::from([(key, Arc::from(row))]));
        let new = project(&bytes).unwrap();
        assert_eq!(new.confirmed_open_visas[&17], (visa, Some(mode)));
        let old = project(&bytes[..38]).unwrap();
        assert_eq!(old.confirmed_open_visas[&17], (visa, None));
        let mut invalid = bytes.to_vec();
        invalid[38] = 0;
        assert!(matches!(project(&invalid), Err(Bad)));
        assert!(matches!(project(&invalid[..37]), Err(Bad)));
        invalid.push(1);
        assert!(matches!(project(&invalid), Err(Bad)));
    }

    fn reject(rows: &Records) {
        assert!(matches!(Projection::read(rows), Err(Bad)));
    }

    #[test]
    fn inconsistent_grants_daily_totals_and_balances_block_startup() {
        let valid = records();
        Projection::read(&valid).unwrap();
        for (key, offset) in [
            (BALANCE, 0),
            (BALANCE, 8),
            (BALANCE, 16),
            (BALANCE, 28),
            (BALANCE, 36),
            (BALANCE, 48),
            (BALANCE, 56),
            (BALANCE, 64),
            (DAILY, 0),
            (DAILY, 8),
            (DAILY, 16),
            (DAILY, 20),
            (DAILY, 28),
            (RECEIPT, 8),
            (RECEIPT, 16),
        ] {
            let mut rows = valid.clone();
            Arc::make_mut(rows.get_mut(&key).unwrap())[offset] ^= 64;
            reject(&rows);
        }
        for key in [DAILY, BALANCE] {
            let mut rows = valid.clone();
            rows.remove(&key);
            reject(&rows);
        }
        let mut rows = valid.clone();
        rows.insert(
            RecordKey {
                table: TABLE_OPEN_VISA,
                id: 8,
            },
            vec![0; 38].into(),
        );
        reject(&rows);
        let mut rows = valid.clone();
        rows.insert(RecordKey { id: 2, ..DAILY }, rows[&DAILY].clone());
        reject(&rows);
        let mut rows = valid;
        rows.insert(RecordKey { id: 9, ..RECEIPT }, rows[&RECEIPT].clone());
        reject(&rows);
    }

    #[test]
    fn legacy_opening_amounts_survive_partial_migration_and_first_new_credit() {
        for size in [40, 52] {
            let mut rows = records();
            rows.insert(BALANCE, Arc::from(&rows[&BALANCE][..size]));
            rows.insert(DAILY, Arc::from(&rows[&DAILY][..20]));
            let p = Projection::read(&rows).unwrap();
            assert_eq!(p.migration.len(), usize::from(size == 40));
            let start = p.opening[&7];
            assert_eq!((start.currency, start.xp), (100, 80));
            let mut b = p.confirmed_balances[&7];
            let mut day = p.days[&(7, 4)];
            b.total_currency += 7;
            b.total_xp += 4;
            b.total_honor += 1;
            b.day_honor_used += 1;
            day.used += 1;
            day.currency = 7;
            day.xp = 4;
            rows.insert(BALANCE, b.encode(start));
            rows.insert(DAILY, day.change().value.unwrap());
            let checked = Projection::read(&rows).unwrap();
            assert_eq!(checked.confirmed_balances[&7], b);
            assert!(checked.migration.is_empty());
        }
        let mut rows = records();
        rows.insert(BALANCE, Arc::from(&rows[&BALANCE][..40]));
        reject(&rows);
    }
}
