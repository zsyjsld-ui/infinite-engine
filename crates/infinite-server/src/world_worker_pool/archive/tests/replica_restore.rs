use super::*;
use crate::quorum::players::Recovery;

fn archive(tmp: &Temp, name: &str) -> OfflineArchive {
    OfflineArchive::create(tmp.0.join(name), [1;16], MapId(1), ChannelId::PRIMARY, [11;32]).unwrap()
}

fn shard(archive: OfflineArchive) -> BattleWorldShard {
    let n = |v| NonZeroU32::new(v).unwrap();
    let spec = WorldShardSpec::new(MapAsset {
        map: CollisionMap::new(GridPosition::default(), n(16), n(16), n(256)).unwrap(),
        hash: [11;32],
    });
    let mut shard = BattleWorldShard::from_spec(1, "replica", spec, Box::new(NoApplication)).unwrap();
    shard.enable_offline_archive(archive).unwrap();
    shard
}

fn payload(tmp: &Temp) -> Vec<u8> {
    let mut s = tmp.shard(1, &Writers::shared().unwrap());
    retire(&mut s, 1, 1);
    let bytes = s.offline[&1].1.encode_snapshot();
    s.flush_offline_archive().unwrap();
    bytes
}

fn row(payload: &[u8], account: u64, realm: Option<u32>) -> Arc<[u8]> {
    let mut data = 3u64.to_le_bytes().to_vec();
    data.push(1);
    data.extend(7u64.to_le_bytes());
    data.extend(account.to_le_bytes());
    data.push(u8::from(realm.is_some()));
    data.extend(realm.unwrap_or_default().to_le_bytes());
    data.extend(500u64.to_le_bytes());
    data.extend(payload);
    data.into()
}

#[test]
fn shared_and_disk_rebase_the_same_guest_cooldown_once() {
    let tmp = Temp::new();
    let mut bytes = payload(&tmp);
    // IOP1 test fixture: skip position, HP, optional resource and cadence grace.
    let at = 4 + 8 + 8 + 1 + if bytes[20] == 1 { 8 } else { 0 } + 8;
    assert_eq!(&bytes[at..at+11], &[0;11]);
    let mut cooldown = vec![1];
    cooldown.extend(3u16.to_le_bytes());
    cooldown.extend(300u64.to_le_bytes());
    cooldown.push(1);
    cooldown.extend(3u16.to_le_bytes());
    cooldown.extend(900u64.to_le_bytes());
    cooldown.extend(600u32.to_le_bytes());
    cooldown.push(0);
    bytes.splice(at..at+11, cooldown);
    let rows = [(10, row(&bytes, 42, Some(8))), (11, row(&bytes, 42, Some(9)))];
    let budget = Recovery::new(rows[0].1.len() as u64 + 256);
    let mut a = archive(&tmp, "mixed");
    a.bootstrap(&rows, &budget, || Ok(())).unwrap();
    assert_eq!(a.next_epoch().unwrap(), 8);
    assert_eq!(fs::read_dir(&a.dir).unwrap().count(), 1);
    assert_eq!((budget.stats().shared_roles, budget.stats().disk_roles), (1, 1));
    assert_eq!(budget.stats().charged_bytes, budget.stats().budget_bytes);
    let mut other = archive(&tmp, "other-map");
    other.bootstrap(&rows[..1], &budget, || Ok(())).unwrap();
    assert_eq!(budget.stats().disk_roles, 2);
    let s = shard(a);
    assert!(s.archive_read(ShardAccount::Local(42)).is_none());
    let fetch = |realm| {
        let Some(ArchiveLookup::Cold(read)) = s.archive_read(ShardAccount::from_parts(42, Some(realm))) else { panic!() };
        let image = read.read();
        assert_eq!(image.identity.home_realm(), Some(realm));
        let player = image.state.unwrap();
        assert_eq!(player.recovery_clock_ms(u64::MAX), 400);
        player.encode_snapshot()
    };
    assert_eq!(fetch(8), fetch(9));
    assert_eq!(fetch(8), fetch(9));
    drop(s);
    assert_eq!(budget.stats().charged_bytes, 0);
}

#[test]
fn delayed_reader_keeps_one_pin_until_completion_and_cannot_replace_new_state() {
    let tmp = Temp::new();
    let data = payload(&tmp);
    let rows = [(42, row(&data, 42, None))];
    let weak = Arc::downgrade(&rows[0].1);
    let budget = Recovery::new(4096);
    let mut a = archive(&tmp, "shared");
    a.bootstrap(&rows, &budget, || Ok(())).unwrap();
    assert_eq!(fs::read_dir(&a.dir).unwrap().count(), 0);
    assert_eq!(Arc::strong_count(&rows[0].1), 2);
    drop(rows);
    let mut s = shard(a);
    let token = |epoch| ControlToken { id:42, epoch };
    let tx = || tokio::sync::mpsc::channel(1).0;
    let fetch = || {
        let Some(ArchiveLookup::Cold(read)) = s.archive_read(ShardAccount::Local(42)) else { panic!() };
        read
    };
    let (early, late, wrong) = (fetch(), fetch(), fetch());
    let mut bad = wrong.read();
    bad.digest = Some([0;32]);
    assert!(s.attach_prepared_player(token(8), None, tx(), Some(bad)).is_err());
    assert!(s.attach_default_player(42, token(7), None, tx()).is_err());
    s.attach_prepared_player(token(8), None, tx(), Some(early.read())).unwrap();
    assert_eq!(budget.stats().pinned_roles, 1);
    assert!(weak.upgrade().is_some());
    s.runtime_mut().apply_trusted_damage(token(8), 7).unwrap();
    s.detach_player_with_grace(42, Some(Duration::ZERO)).unwrap();
    s.flush_offline_archive().unwrap();
    let old = late.read();
    assert!(weak.upgrade().is_none());
    let stats = budget.stats();
    assert_eq!((stats.pinned_roles, stats.charged_bytes), (0, 0));
    assert_eq!(stats.avoided_read_bytes, 4 * data.len() as u64);
    assert!(s.attach_prepared_player(token(9), None, tx(), Some(old)).is_err());
    s.attach_default_player(42, token(9), None, tx()).unwrap();
    assert_eq!(s.runtime().snapshot_player(token(9)).unwrap().health.current, 93);
}

#[test]
fn corrupt_rows_and_lost_authority_fail_closed_even_with_no_disk_fallback() {
    let tmp = Temp::new();
    let good = row(&payload(&tmp), 42, None);
    let recovery = Recovery::new(1 << 20);
    for (i, at) in [8,25,38].into_iter().enumerate() {
        let mut raw = good.to_vec();
        raw[at] = 2;
        let mut a = archive(&tmp, &format!("corrupt-{i}"));
        assert!(a.bootstrap(&[(42, raw.into())], &recovery, || Ok(())).is_err());
    }
    let calls = std::cell::Cell::new(0);
    let mut a = archive(&tmp, "revoked");
    assert!(a.bootstrap(&[(42, good.clone())], &recovery, || {
        calls.set(calls.get()+1);
        if calls.get() == 3 { Err("authority lost".into()) } else { Ok(()) }
    }).is_err());
    drop(a);
    assert_eq!(recovery.stats().charged_bytes, 0);
    let mut a = archive(&tmp, "damaged");
    a.bootstrap(&[(42, good)], &recovery, || Ok(())).unwrap();
    let Cold::Replica(pin) = a.cold.get_mut(&42).unwrap() else { panic!() };
    Arc::get_mut(pin).unwrap().digest[0] ^= 1;
    assert!(a.cold[&42].read(&a.dir).is_err());
    assert_eq!(recovery.stats().pinned_roles, 1);
}

#[test]
fn zero_budget_uses_verified_disk_and_never_ignores_io_failure() {
    let tmp = Temp::new();
    let rows = [(42, row(&payload(&tmp), 42, None))];
    let recovery = Recovery::new(0);
    let mut a = archive(&tmp, "fallback");
    a.bootstrap(&rows, &recovery, || Ok(())).unwrap();
    assert_eq!((recovery.stats().shared_roles, recovery.stats().disk_roles), (0, 1));
    assert!(a.cold[&42].read(&a.dir).is_ok());
    drop(a);
    assert!(OfflineArchive::open(tmp.0.join("fallback"), [1;16], MapId(1),
        ChannelId::PRIMARY, [11;32]).is_err());
    let mut b = archive(&tmp, "missing");
    fs::rename(&b.dir, tmp.0.join("away")).unwrap();
    assert!(b.bootstrap(&rows, &recovery, || Ok(())).is_err());
    assert_eq!(recovery.stats().disk_roles, 1);
}
