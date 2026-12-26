//! Optional owner feedback between full steps. Never advance the world,
//! run application requests, or visit a command past an earlier input.
use super::*;

#[derive(Default)]
pub(super) struct Turn {
    consumed: usize,
    head: Option<Vec<u8>>,
}

impl Turn {
    pub(super) fn finish(&mut self, packets: &mut Vec<Vec<u8>>) -> usize {
        if let Some(packet) = self.head.take() {
            packets.push(packet);
        }
        std::mem::take(&mut self.consumed) + packets.len()
    }
}

impl ShardPlayerPeer {
    pub(super) fn publish_owner(
        &mut self,
        runtime: &BattleRuntime,
        visibility: &mut BattleVisibility,
        view: ActorView,
        owner: Owner,
        scratch: &mut Vec<u8>,
        now_ms: u64,
    ) -> bool {
        let Ok(cursor) = runtime.movement().checkpoint(self.token.id) else { return false };
        let full = wire::state(view, cursor.as_ref(), now_ms.saturating_mul(1000));
        if self.state_encoder.encode_compact_into(&full, scratch).is_err() {
            return false;
        }
        let accepted = if visibility.worker_coalesce() {
            visibility.stage_owner_compact(self.conn_id, owner, scratch)
        } else {
            battle::owner_compact(owner, scratch)
                .is_ok_and(|frame| visibility.send_frame(self.conn_id, frame))
        };
        if accepted {
            let _ = self.state_encoder.commit_sent(full.into());
            self.owner_gate.published(view, owner, now_ms);
        }
        accepted
    }
}

impl BattleWorldShard {
    fn early_attack(&mut self, token: ControlToken, now: u64) -> Result<(), String> {
        if let Some(archive) = &self.archive {
            archive.check_authority()?;
            if archive.authority.as_ref().is_some_and(|a| !a.ready()) {
                return Ok(());
            }
        }
        let Some(id) = self.session_account(token) else { return Ok(()) };
        let peer = &self.players[&id];
        // A client must never get two different snapshots for the same tick.
        let Some((last, _)) = peer.owner_gate.last else { return Ok(()) };
        if last.tick >= self.runtime.movement().tick() || peer.early.consumed != 0
            || peer.early.head.is_some() || peer.pending_map.is_some()
            || peer.geometry.epoch != self.geometry.epoch || peer.deferred_app_reply.is_some()
            || self.burst_pressure || !self.session_rx.is_empty() || !self.inbound_rx.is_empty()
            || !self.application.allow_early_attack_input() {
            return Ok(());
        }
        // Acks may precede the command. Charge them to the SAME tick budget.
        for _ in 0..4 {
            let peer = self.players.get_mut(&id).unwrap();
            let Ok(packet) = peer.peer_inbound_rx.try_recv() else { break };
            let ack = packet.starts_with(b"IACK") || packet.starts_with(b"NB01\x03")
                || packet.len() == 20 && matches!(&packet[..2], b"IA"|b"CA"|b"IQ");
            let seq = if ack {
                None
            } else if let Some((cmd, _)) = battle::decode_extended_command_stamped(&packet).ok().filter(|(cmd, _)| {
                cmd.epoch == token.epoch
                && matches!(cmd.input, battle::ExtendedBattleInput::Runtime(
                    BattleInput::Attack(_) | BattleInput::CancelAttack))
                && self.runtime.movement().world().motion_revision(peer.entity).ok() == Some(cmd.revision)
                && self.runtime.view(token.id).is_ok_and(|v| v.received_sequence < cmd.sequence)
            }) {
                Some(cmd.sequence)
            } else {
                peer.early.head = Some(packet);
                break;
            };
            peer.early.consumed += 1;
            self.process_client_packet(id, &packet, now)?;
            if let Some(seq) = seq {
                let Some(peer) = self.players.get_mut(&id) else { break };
                if let (Ok(view), Ok(meta)) = (self.runtime.movement().view(token.id), self.runtime.view(token.id)) {
                    if meta.received_sequence == seq {
                        peer.publish_owner(&self.runtime, &mut self.visibility, view, meta.into(),
                            &mut self.owner_inner_scratch, now);
                    }
                }
                break;
            }
        }
        if self.visibility.worker_coalesce() { self.visibility.flush_coalesced(); }
        Ok(())
    }
}

impl MultiWorldWorkerPool {
    pub(crate) fn process_early_attacks(&mut self, targets: &[(u64, ControlToken)], now: u64, started: Instant) {
        if self.under_pressure { return; }
        for &(id, token) in targets {
            if started.elapsed().as_micros() >= 1000 { break; }
            let Some(slot) = self.shards.get(&id) else { continue };
            if self.failures.contains_key(&id) { continue; }
            let Ok(mut shard) = slot.shard.try_lock() else { continue };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if let Some(world) = shard.as_any_mut().downcast_mut::<BattleWorldShard>() {
                    return world.early_attack(token, now);
                }
                Ok(())
            })).unwrap_or_else(|_| Err("early attack panicked".into()));
            drop(shard);
            if let Err(reason) = result {
                Self::fence_failure(&mut self.failures, self.tick, slot, reason);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::battle_application::OwnerProjection;
    use infinite_core::CollisionMap;

    struct App(bool);
    impl BattleApplication for App {
        fn allow_early_attack_input(&self) -> bool { self.0 }
        fn can_spawn(&self, _: usize) -> bool { true }
        fn born(&mut self, _: &[EntityId]) -> Result<(), String> { Ok(()) }
        fn joined(&mut self, _: u64, _: EntityId) -> Result<(), String> { Ok(()) }
        fn observe(&mut self, _: &BattleRuntime) -> Result<(), String> { Ok(()) }
        fn projections(&self) -> &[OwnerProjection] { &[] }
    }

    const FIRST: ControlToken = ControlToken { id: 1, epoch: 7 };
    fn pair(enabled: bool) -> (BattleWorldShard, mpsc::Receiver<Vec<u8>>, EntityId) {
        pair_with_transport(enabled, false)
    }

    fn pair_with_transport(enabled: bool, datagrams: bool) -> (BattleWorldShard, mpsc::Receiver<Vec<u8>>, EntityId) {
        let n = |v| NonZeroU32::new(v).unwrap();
        let spec = WorldShardSpec::new(MapAsset {
            map: CollisionMap::new(GridPosition::default(), n(16), n(16), n(256)).unwrap(),
            hash: [3; 32],
        });
        let mut map = BattleWorldShard::from_spec(1, "pk", spec, Box::new(App(enabled))).unwrap();
        let (tx, mut rx) = mpsc::channel(64);
        map.attach_default_player(1, FIRST, None, tx.clone()).unwrap();
        if datagrams { map.set_peer_datagram_mode(1, true).unwrap(); }
        let other = ControlToken { id: 2, epoch: 8 };
        let (entity, ..) = map.attach_default_player(2, other, None, tx).unwrap();
        map.step_tick(1, 50, 1024).unwrap();
        map.step_tick(2, 100, 1024).unwrap();
        while rx.try_recv().is_ok() {}
        (map, rx, entity)
    }

    fn enqueue(map: &BattleWorldShard, sequence: u64, input: BattleInput) {
        let packet = battle::command(battle::Command {
            epoch: FIRST.epoch, sequence, revision: 0, input,
        }).unwrap();
        map.peer_inbound_sender(1).unwrap().try_send(packet).unwrap();
    }

    #[test]
    fn hybrid_copies_match_one_hit_and_late_attacks_cannot_undo_cancel() {
        for early in [false, true] {
            let exercise = |copies| {
                let (mut map, _rx, enemy) = pair_with_transport(early, true);
                let health = |m: &BattleWorldShard| m.runtime.movement().world().health(enemy).unwrap();
                let before = health(&map);
                for _ in 0..copies {
                    enqueue(&map, 1, BattleInput::Attack(enemy));
                }
                if early { map.early_attack(FIRST, 116).unwrap(); }
                map.step_tick(3, 150, 1024).unwrap();
                assert_eq!(map.runtime.view(1).unwrap().target, Some(enemy));
                // The default swing has a 150 ms windup and a 500 ms cooldown.
                assert_eq!(health(&map), before);
                for tick in 4..=7 {
                    map.step_tick(tick, tick * 50, 1024).unwrap();
                }
                let after = health(&map);
                assert_eq!(before.current - after.current, 10);
                for _ in 0..copies {
                    enqueue(&map, 2, BattleInput::CancelAttack);
                }
                map.step_tick(8, 400, 1024).unwrap();
                if copies > 1 { enqueue(&map, 1, BattleInput::Attack(enemy)); }
                for tick in 9..=18 {
                    map.step_tick(tick, tick * 50, 1024).unwrap();
                }
                let view = map.runtime.view(1).unwrap();
                assert_eq!(view.received_sequence, 2);
                assert_eq!(view.target, None);
                assert_eq!(health(&map), after);
                after
            };
            assert_eq!(exercise(1), exercise(3));
        }
    }

    #[cfg(feature = "webtransport")]
    #[test]
    fn assisted_ws_hits_once_and_late_movement_cannot_restart_after_stop() {
        use crate::multi_room_daemon::assist::Session;
        for early in [true, false] {
            let (mut map, _rx, enemy) = pair(early);
            let health = |m: &BattleWorldShard| m.runtime.movement().world().health(enemy).unwrap().current;
            let before = health(&map);
            let tx = map.peer_inbound_sender(1).unwrap();
            let mut route = Session::default();
            let mut send = |sequence, input, auxiliary| {
                let bytes = battle::command(battle::Command {
                    epoch: FIRST.epoch, sequence, revision: 0, input,
                }).unwrap();
                route.forward(FIRST.epoch, bytes, auxiliary, |b| tx.try_send(b).is_ok())
            };
            let attack = BattleInput::Attack(enemy);
            let movement = BattleInput::Move(Input::Direction { x: 32767, y: 0 });
            let stop = BattleInput::Move(Input::Stop);
            assert!(send(1, attack, true));
            assert!(!send(1, attack, true));
            if early { map.early_attack(FIRST, 116).unwrap(); }
            for tick in 3..=7 { map.step_tick(tick, tick * 50, 1024).unwrap(); }
            assert_eq!(before - health(&map), 10);
            assert!(send(2, BattleInput::CancelAttack, true));
            assert!(send(3, movement, true));
            map.step_tick(8, 400, 1024).unwrap();
            assert!(send(4, stop, true));
            map.step_tick(9, 450, 1024).unwrap();
            let stopped = map.runtime.movement().view(1).unwrap().position;
            // The entire reliable backlog arrives after the stop.
            assert!(send(1, attack, false));
            assert!(send(2, BattleInput::CancelAttack, false));
            assert!(send(3, movement, false));
            assert!(send(4, stop, false));
            assert!(!send(3, movement, true));
            for tick in 10..=24 {
                map.step_tick(tick, tick * 50, 1024).unwrap();
                let view = map.runtime.view(1).unwrap();
                assert_eq!(view.received_sequence, 4);
                assert_eq!(view.target, None);
                let actor = map.runtime.movement().view(1).unwrap();
                assert_eq!(actor.input, Input::Stop);
                assert_eq!(actor.position, stopped);
            }
            assert_eq!(before - health(&map), 10);
        }
    }

    #[test]
    fn personal_hit_reaches_both_clients_in_its_simulation_step() {
        use infinite_client::battle::{BattleClient, Update};
        use infinite_core::CombatFeedbackKind;

        // Vary which channel was last served before the hit. There is no
        // packet loss, backpressure or pending acknowledgement on this link.
        for (attack_at, datagrams) in (3..=9).flat_map(|t| [(t, false), (t, true)]) {
            let n = |v| NonZeroU32::new(v).unwrap();
            let asset = || MapAsset {
                map: CollisionMap::new(GridPosition::default(), n(16), n(16), n(256)).unwrap(),
                hash: [3; 32],
            };
            let mut spec = WorldShardSpec::new(asset());
            spec.default_attack.windup_ms = 0;
            let mut map = BattleWorldShard::from_spec(1, "pk", spec, Box::new(App(false))).unwrap();
            map.set_worker_coalesce(true);
            let mut clients = Vec::new();
            for id in 1..=3 {
                let (tx, rx) = mpsc::channel(64);
                let token = ControlToken { id, epoch: 6 + id };
                let (entity, ..) = map.attach_default_player(id, token, None, tx).unwrap();
                let mut client = BattleClient::new(asset());
                if datagrams {
                    map.set_peer_datagram_mode(id, true).unwrap();
                    client.set_datagram_mode(true);
                }
                client.receive(&map.build_welcome_frame(id, 1).unwrap(), 0).unwrap();
                clients.push((entity, client, rx, map.peer_inbound_sender(id).unwrap()));
            }
            let target = clients[1].0;
            let mut hits = [0; 2];
            for tick in 1..=attack_at + 2 {
                if tick > 1 {
                    let mut send = |i: usize, input| {
                        let (_, client, _, tx) = &mut clients[i];
                        let cmd = client.command(client.movement().sent_sequence() + 1, input).unwrap();
                        client.commit(&cmd, tick * 50_000).unwrap();
                        tx.try_send(cmd).unwrap();
                    };
                    if tick == attack_at {
                        send(0, BattleInput::Attack(target));
                    }
                    let x = if tick % 2 == 0 { 32766 } else { -32766 };
                    send(2, BattleInput::Move(Input::Direction { x, y: 0 }));
                }
                map.step_tick(tick, tick * 50, 1024).unwrap();
                for (i, (_, client, rx, tx)) in clients.iter_mut().enumerate() {
                    while let Ok(frame) = rx.try_recv() {
                        let (updates, ack) = client.receive_coalesced(&frame, tick * 50_000).unwrap();
                        if let Some(ack) = ack { tx.try_send(ack).unwrap(); }
                        for update in updates {
                            if let Update::Combat(batch) = update {
                                for event in batch.events {
                                    if i < 2 && matches!(event.kind, CombatFeedbackKind::Hit { damage: 10, .. }) {
                                        assert_eq!(event.target, target);
                                        hits[i] += 1;
                                    }
                                }
                            }
                        }
                    }
                }
                let walker = &clients[2].1;
                assert_eq!(walker.metadata().unwrap().received, tick - 1);
                let hp = map.runtime.movement().world().health(target).unwrap().current;
                let expected = u32::from(tick >= attack_at);
                assert_eq!(hp, 100 - 10 * expected, "attack {attack_at} step {tick}");
                assert_eq!(hits, [expected; 2], "attack {attack_at} step {tick} datagrams {datagrams}");
            }
        }
    }

    #[test]
    fn ordinary_step_can_release_one_new_attack_before_observer_frames() {
        use infinite_protocol::bundle::{BundleError, visit_coalesced_subframes};
        for (pressured, datagrams) in [(true, false), (false, true), (false, false)] {
            let (mut map, mut rx, enemy) = pair_with_transport(false, datagrams);
            map.set_worker_coalesce(true);
            map.set_tick_pressure(pressured);
            let priority = !pressured && !datagrams;
            enqueue(&map, 1, BattleInput::Attack(enemy));
            map.step_tick(3, 150, 1024).unwrap();
            let peer = &map.players[&1];
            assert_eq!(peer.owner_gate.last_priority_ms, priority.then_some(150));
            let mut found = 0;
            let mut batches = 0;
            while let Ok(frame) = rx.try_recv() {
                visit_coalesced_subframes::<BundleError, _>(&frame, |sub| {
                    if let Ok(battle::ServerFrame::Owner(owner, _)) = battle::decode_server(sub) {
                        if owner.received == 1 {
                            assert_eq!(owner.target, Some(enemy));
                            if priority { assert_eq!(batches, 0); }
                            found += 1;
                        }
                    }
                    Ok(())
                }).unwrap();
                batches += 1;
            }
            assert_eq!(found, 1);
        }
    }

    #[test]
    fn fresh_intent_needs_a_target_and_a_new_priority_window() {
        let (mut map, _rx, enemy) = pair(true);
        let gate = &mut map.players.get_mut(&1).unwrap().owner_gate;
        let (view, old) = gate.last.unwrap();
        let attack = Owner { received: 1, intent: 1, target: Some(enemy), ..old };
        assert!(!ShardOwnerGate::default().priority_attack(attack, 100));
        assert!(gate.priority_attack(attack, 100));
        assert!(!gate.priority_attack(Owner { target: None, ..attack }, 100));
        assert!(!gate.priority_attack(Owner { received: 2, ..attack }, 100));
        gate.published(view, attack, 100);
        gate.last_priority_ms = Some(100);
        assert!(!gate.priority_attack(attack, 500));
        let next = Owner { received: 2, intent: 2, ..attack };
        assert!(!gate.priority_attack(next, 99));
        assert!(!gate.priority_attack(next, 349));
        assert!(gate.priority_attack(next, 350));
    }

    #[test]
    fn early_owner_is_authoritative_and_does_not_step_or_hit_twice() {
        let (mut map, mut rx, enemy) = pair(true);
        let tick = map.runtime.movement().tick();
        let hp = map.runtime.movement().world().health(enemy).unwrap();
        enqueue(&map, 1, BattleInput::Attack(enemy));
        map.early_attack(FIRST, 116).unwrap();
        assert_eq!(map.runtime.view(1).unwrap().target, Some(enemy));
        assert_eq!(map.runtime.movement().tick(), tick);
        assert_eq!(map.runtime.movement().world().health(enemy).unwrap(), hp);
        let frame = rx.try_recv().unwrap();
        use infinite_protocol::bundle::{BundleError, visit_coalesced_subframes};
        let mut replies = 0;
        visit_coalesced_subframes::<BundleError, _>(&frame, |packet| {
            if let Ok(battle::ServerFrame::Owner(meta, _)) = battle::decode_server(packet) {
                assert_eq!(meta.received, 1);
                assert_eq!(meta.target, Some(enemy));
                replies += 1;
            }
            Ok(())
        }).unwrap();
        assert_eq!(replies, 1);
        enqueue(&map, 2, BattleInput::CancelAttack);
        map.early_attack(FIRST, 132).unwrap();
        assert_eq!(map.runtime.view(1).unwrap().received_sequence, 1);
        assert!(rx.try_recv().is_err());
        map.step_tick(3, 150, 1024).unwrap();
        assert_eq!(map.runtime.view(1).unwrap().received_sequence, 2);
        assert_eq!(map.runtime.view(1).unwrap().target, None);
    }

    #[test]
    fn custom_hooks_stale_sessions_and_earlier_moves_keep_the_full_turn() {
        for enabled in [false, true] {
            let (mut map, _rx, enemy) = pair(enabled);
            if enabled { enqueue(&map, 1, BattleInput::Move(Input::Stop)); }
            enqueue(&map, 2, BattleInput::Attack(enemy));
            map.early_attack(ControlToken { epoch: 6, ..FIRST }, 112).unwrap();
            assert!(map.players[&1].early.head.is_none());
            map.early_attack(FIRST, 116).unwrap();
            map.early_attack(FIRST, 132).unwrap();
            assert_eq!(map.runtime.view(1).unwrap().received_sequence, 0);
            assert_eq!(map.players[&1].early.head.is_some(), enabled);
            map.step_tick(3, 150, 1024).unwrap();
            assert_eq!(map.runtime.view(1).unwrap().received_sequence, 2);
        }
    }

    #[test]
    fn pressure_and_elapsed_budget_leave_commands_for_the_regular_turn() {
        let (map, _rx, enemy) = pair(true);
        enqueue(&map, 1, BattleInput::Attack(enemy));
        let mut pool = MultiWorldWorkerPool::new(NonZeroUsize::new(1).unwrap());
        pool.tick = 2;
        pool.insert_shard(Box::new(map), 1024).unwrap();
        pool.set_tick_pressure(true);
        pool.process_early_attacks(&[(1, FIRST)], 116, Instant::now());
        pool.set_tick_pressure(false);
        pool.process_early_attacks(&[(1, FIRST)], 132, Instant::now() - std::time::Duration::from_millis(2));
        let received = |pool: &mut MultiWorldWorkerPool| {
            pool.with_shard_mut(1, |s| {
                s.as_any().downcast_ref::<BattleWorldShard>().unwrap().runtime.view(1).unwrap().received_sequence
            }).unwrap()
        };
        assert_eq!(received(&mut pool), 0);
        pool.step_all_once(150).unwrap();
        assert_eq!(received(&mut pool), 1);
    }

    #[test]
    fn a_published_owner_tick_and_skills_wait_for_the_next_step() {
        let (mut map, _rx, enemy) = pair(true);
        let tick = map.runtime.movement().tick();
        map.players.get_mut(&1).unwrap().owner_gate.last.as_mut().unwrap().0.tick = tick;
        enqueue(&map, 1, BattleInput::Attack(enemy));
        map.early_attack(FIRST, 116).unwrap();
        assert_eq!(map.runtime.view(1).unwrap().received_sequence, 0);
        map.step_tick(3, 150, 1024).unwrap();
        assert_eq!(map.runtime.view(1).unwrap().received_sequence, 1);
        map.step_tick(4, 200, 1024).unwrap();
        map.step_tick(5, 250, 1024).unwrap();
        enqueue(&map, 2, BattleInput::Skill(1));
        enqueue(&map, 3, BattleInput::CancelAttack);
        map.early_attack(FIRST, 266).unwrap();
        assert_eq!(map.runtime.view(1).unwrap().received_sequence, 1);
        map.step_tick(6, 300, 1024).unwrap();
        assert_eq!(map.runtime.view(1).unwrap().received_sequence, 3);
    }

    #[test]
    fn early_acks_and_deferred_head_do_not_increase_the_packet_cap() {
        let (mut map, _rx, enemy) = pair(true);
        let tx = map.peer_inbound_sender(1).unwrap();
        tx.try_send(battle::acknowledge(7, 1, 0)).unwrap();
        enqueue(&map, 1, BattleInput::Move(Input::Stop));
        for seq in 2..=PER_PEER_TICK_PACKET_CAP as u64 {
            enqueue(&map, seq, BattleInput::Attack(enemy));
        }
        enqueue(&map, 17, BattleInput::CancelAttack);
        map.early_attack(FIRST, 116).unwrap();
        assert_eq!(map.players[&1].early.consumed, 1);
        map.step_tick(3, 150, 1024).unwrap();
        assert_eq!(map.runtime.view(1).unwrap().received_sequence, 15);
        map.step_tick(4, 200, 1024).unwrap();
        assert_eq!(map.runtime.view(1).unwrap().received_sequence, 17);
    }
}
