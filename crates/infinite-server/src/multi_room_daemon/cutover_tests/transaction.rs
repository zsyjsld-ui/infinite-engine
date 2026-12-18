use super::*;
use crate::battle_application::{BattleApplication, OwnerProjection};
use infinite_core::{CadenceTiming, EntityId};
use infinite_runtime::{AttackSkill, BattleInput, BattleRuntime, ProjectileRule, TargetedAttack};

#[derive(Default, Clone)]
struct Hooks {
    deny: Arc<AtomicBool>,
    closing_fails: Arc<AtomicBool>,
    retain: bool,
    expired: Arc<AtomicU64>,
}

impl BattleApplication for Hooks {
    fn can_spawn(&self, _: usize) -> bool {
        true
    }
    fn born(&mut self, _: &[EntityId]) -> Result<(), String> {
        Ok(())
    }
    fn joined(&mut self, _: u64, _: EntityId) -> Result<(), String> {
        Ok(())
    }
    fn observe(&mut self, _: &BattleRuntime) -> Result<(), String> {
        Ok(())
    }
    fn projections(&self) -> &[OwnerProjection] {
        &[]
    }
    fn admit_session(
        &mut self,
        _: &mut BattleRuntime,
        _: u64,
        _: ControlToken,
        _: EntityId,
    ) -> Result<bool, String> {
        Ok(!self.deny.load(Ordering::Acquire))
    }
    fn session_closed(&mut self, _: ControlToken, _: EntityId) -> Result<(), String> {
        if self.closing_fails.load(Ordering::Acquire) {
            Err("source refused to close".into())
        } else {
            Ok(())
        }
    }
    fn retain_disconnected(
        &mut self,
        _: &mut BattleRuntime,
        _: ControlToken,
        _: EntityId,
    ) -> Option<std::time::Instant> {
        self.retain
            .then(|| std::time::Instant::now() + Duration::from_secs(60))
    }
    fn expire_disconnected(
        &mut self,
        _: &mut BattleRuntime,
        _: ControlToken,
        _: EntityId,
    ) -> Result<(), String> {
        if self.closing_fails.load(Ordering::Acquire) {
            return Err("offline cleanup failed".into());
        }
        self.expired.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

fn token(j: &ShardJoinInfo) -> ControlToken {
    ControlToken {
        id: j.internal_account_id,
        epoch: j.session_epoch,
    }
}

fn destination(host: &UnifiedEdgeHost) -> u64 {
    host.world_map_shard_id(MapId(22), ChannelId::PRIMARY)
        .unwrap()
}

fn assert_empty_destination(host: &UnifiedEdgeHost) {
    host.with_world_map_shard_mut(MapId(22), ChannelId::PRIMARY, |s| {
        let id = s.account_handle(PLAYER);
        assert_eq!(s.player_count(), 0);
        assert_eq!(
            s.pending_retirement_count(),
            0,
            "a rejected transfer cannot enter reconnect grace"
        );
        assert!(
            s.runtime().movement().view(id).is_err(),
            "provisional body is still on the map"
        );
        assert_eq!(s.offline_player_count(), 0);
    })
    .unwrap();
}

#[tokio::test]
async fn denied_destination_leaves_no_phantom_and_source_still_owns_retry() {
    let target = Hooks::default();
    target.deny.store(true, Ordering::Release);
    let (host, source, _) = start_apps(Box::new(NoApplication), Box::new(target.clone())).await;
    let turn = host.shared.simulation_turn.lock().await;
    let (tx, _rx) = mpsc::channel(8);
    let old = host
        .shared
        .attach_to_shard(source, PLAYER, None, tx, false, None)
        .unwrap();
    let (tx, _rx2) = mpsc::channel(8);
    let join = || {
        host.shared
            .attach_to_shard(destination(&host), PLAYER, None, tx.clone(), false, None)
    };
    assert!(join().is_err());
    assert_eq!(players(&host), 1);
    assert_empty_destination(&host);
    target.deny.store(false, Ordering::Release);
    let new = join().unwrap();
    assert_eq!(players(&host), 0);
    assert!(new.session_epoch > old.session_epoch);
    drop(turn);
    host.shutdown().await;
}

#[tokio::test]
async fn close_failure_keeps_the_exact_source_and_does_not_issue_a_redirect() {
    let source = Hooks::default();
    source.closing_fails.store(true, Ordering::Release);
    let (host, id, route) = start_apps(Box::new(source.clone()), Box::new(NoApplication)).await;
    let turn = host.shared.simulation_turn.lock().await;
    let (tx, mut rx) = mpsc::channel(8);
    let old = host
        .shared
        .attach_to_shard(id, PLAYER, None, tx.clone(), false, None)
        .unwrap();
    publish(&host, id, &old, tx);
    let redirect = || host.push_scoped_map_cutover(PLAYER, 10, &route, host.now_ms(), 10000);
    assert!(redirect().is_none());
    assert!(rx.try_recv().is_err());
    let (tx, _rx2) = mpsc::channel(8);
    assert!(
        host.shared
            .attach_to_shard(destination(&host), PLAYER, None, tx, false, None)
            .is_err()
    );
    assert_empty_destination(&host);
    host.with_world_map_shard_mut(SOURCE, ChannelId::PRIMARY, |s| {
        assert_eq!(
            s.session_account(token(&old)),
            Some(old.internal_account_id)
        );
        assert_eq!(
            s.runtime_mut()
                .apply_trusted_damage(token(&old), 17)
                .unwrap()
                .after
                .current,
            83
        );
    })
    .unwrap();
    source.closing_fails.store(false, Ordering::Release);
    assert_eq!(rx.try_recv().ok(), None);
    let wire = redirect().unwrap();
    assert_eq!(rx.try_recv().unwrap(), wire.encode().unwrap());
    let (tx, _rx3) = mpsc::channel(8);
    let back = host
        .shared
        .attach_to_shard(id, PLAYER, None, tx, false, None)
        .unwrap();
    host.with_world_map_shard_mut(SOURCE, ChannelId::PRIMARY, |s| {
        let view = s
            .runtime()
            .movement()
            .view(back.internal_account_id)
            .unwrap();
        assert_eq!(
            s.runtime()
                .movement()
                .world()
                .health(view.entity)
                .unwrap()
                .current,
            83
        );
    })
    .unwrap();
    drop(turn);
    host.shutdown().await;
}

#[tokio::test]
async fn retained_disconnect_must_finish_before_the_next_map_can_own_the_account() {
    let hooks = Hooks {
        retain: true,
        ..Default::default()
    };
    hooks.closing_fails.store(true, Ordering::Release);
    let (host, source, _) = start_apps(Box::new(hooks.clone()), Box::new(NoApplication)).await;
    let turn = host.shared.simulation_turn.lock().await;
    let (tx, _rx) = mpsc::channel(8);
    let old = host
        .shared
        .attach_to_shard(source, PLAYER, None, tx, false, None)
        .unwrap();
    host.with_world_map_shard_mut(SOURCE, ChannelId::PRIMARY, |s| {
        assert!(s.detach_session(token(&old)).unwrap());
    })
    .unwrap();
    let (tx, _rx2) = mpsc::channel(8);
    let move_to_target = || {
        host.shared
            .attach_to_shard(destination(&host), PLAYER, None, tx.clone(), true, None)
    };
    assert!(
        move_to_target().is_err(),
        "ignored a failed disconnected-session callback"
    );
    assert_empty_destination(&host);
    host.with_world_map_shard_mut(SOURCE, ChannelId::PRIMARY, |s| {
        assert_eq!(s.pending_retirement_count(), 1);
        assert!(s.runtime().movement().view(old.internal_account_id).is_ok());
    })
    .unwrap();
    hooks.closing_fails.store(false, Ordering::Release);
    let new = move_to_target().unwrap();
    assert_eq!(hooks.expired.load(Ordering::Relaxed), 1);
    host.with_world_map_shard_mut(SOURCE, ChannelId::PRIMARY, |s| {
        assert_eq!(s.pending_retirement_count(), 0);
        assert!(
            s.runtime()
                .movement()
                .view(old.internal_account_id)
                .is_err()
        );
        assert!(!s.detach_session(token(&old)).unwrap());
    })
    .unwrap();
    host.with_world_map_shard_mut(MapId(22), ChannelId::PRIMARY, |s| {
        assert!(s.session_account(token(&new)).is_some());
    })
    .unwrap();
    drop(turn);
    host.shutdown().await;
}

#[tokio::test]
async fn retained_shooter_cannot_leave_a_live_projectile_on_the_old_map() {
    let hooks = Hooks {
        retain: true,
        ..Default::default()
    };
    let (host, source, _) = start_apps(Box::new(hooks), Box::new(NoApplication)).await;
    let turn = host.shared.simulation_turn.lock().await;
    let (tx, _rx) = mpsc::channel(8);
    let old = host
        .shared
        .attach_to_shard(source, PLAYER, None, tx, false, None)
        .unwrap();
    let victim = host
        .with_world_map_shard_mut(SOURCE, ChannelId::PRIMARY, |s| {
            let n = |v| NonZeroU32::new(v).unwrap();
            let b = s.runtime_mut();
            let profile = TargetedAttack {
                skill: 7,
                timing_ms: CadenceTiming {
                    cooldown: 4000,
                    recovery: None,
                },
                windup_ms: 87,
                range: 3000,
                damage: n(24),
                require_sight: true,
            };
            let victim = b
                .attach(
                    ControlToken { id: 991, epoch: 1 },
                    GridPosition { x: 1512, y: 512 },
                    0,
                    100,
                    n(100),
                    profile,
                )
                .unwrap();
            b.bind_projectile_skill(
                token(&old),
                AttackSkill {
                    profile,
                    area: None,
                    resource_cost: 0,
                    physical: None,
                },
                ProjectileRule::single(n(1000), 10, 1),
            )
            .unwrap();
            b.set_area_target(victim, 1, 1).unwrap();
            b.submit(token(&old), 1, BattleInput::Attack(victim))
                .unwrap();
            for _ in 0..3 {
                b.clear_feedback();
                b.step().unwrap();
            }
            assert_eq!(b.active_projectiles(), 1);
            assert!(s.detach_session(token(&old)).unwrap());
            victim
        })
        .unwrap();
    let (tx, _rx2) = mpsc::channel(8);
    host.shared
        .attach_to_shard(destination(&host), PLAYER, None, tx, false, None)
        .unwrap();
    host.with_world_map_shard_mut(SOURCE, ChannelId::PRIMARY, |s| {
        let b = s.runtime_mut();
        assert_eq!(b.active_projectiles(), 0);
        for _ in 0..30 {
            b.clear_feedback();
            b.step().unwrap();
        }
        assert_eq!(b.movement().world().health(victim).unwrap().current, 100);
    })
    .unwrap();
    drop(turn);
    host.shutdown().await;
}

#[tokio::test]
async fn invalid_or_paused_destination_cannot_consume_the_source() {
    let (host, source, route) = start().await;
    let turn = host.shared.simulation_turn.lock().await;
    let (tx, mut rx) = mpsc::channel(8);
    let join = host
        .shared
        .attach_to_shard(source, PLAYER, None, tx.clone(), false, None)
        .unwrap();
    publish(&host, source, &join, tx);
    let go = |to, ttl| host.push_scoped_map_cutover(PLAYER, 10, to, host.now_ms(), ttl);
    let missing = MapEntryRoute {
        ws_endpoint: String::new(),
        ..route.clone()
    };
    assert!(go(&missing, 10000).is_none());
    assert!(go(&route, 0).is_none());
    host.toggle_maintenance(true).unwrap();
    assert!(go(&route, 10000).is_none());
    host.toggle_maintenance(false).unwrap();
    assert_eq!(players(&host), 1);
    assert!(rx.try_recv().is_err());
    let wire = go(&route, 10000).unwrap();
    assert_eq!(wire.encode().unwrap(), rx.try_recv().unwrap());
    drop(turn);
    host.shutdown().await;
}

#[tokio::test]
async fn destination_without_a_free_connection_does_not_evict_the_source() {
    let (host, source, route) = start().await;
    let turn = host.shared.simulation_turn.lock().await;
    let (tx, mut rx) = mpsc::channel(8);
    let join = host
        .shared
        .attach_to_shard(source, PLAYER, None, tx.clone(), false, None)
        .unwrap();
    publish(&host, source, &join, tx.clone());
    host.with_world_map_shard_mut(route.map_id, ChannelId::PRIMARY, |s| {
        for id in 100..228 {
            s.attach_default_player(id, ControlToken { id, epoch: 1 }, None, tx.clone())
                .unwrap();
        }
    })
    .unwrap();
    let go = || host.push_scoped_map_cutover(PLAYER, 10, &route, host.now_ms(), 10000);
    assert!(go().is_none());
    assert_eq!(players(&host), 1);
    assert!(rx.try_recv().is_err());
    host.with_world_map_shard_mut(route.map_id, ChannelId::PRIMARY, |s| {
        s.detach_player_with_grace(100, Some(Duration::ZERO))
            .unwrap();
    })
    .unwrap();
    assert!(go().is_some());
    drop(turn);
    host.shutdown().await;
}
