use super::*;
use infinite_client::battle::BattleClient;
use infinite_runtime::ControlToken;
use infinite_server::world_worker_pool::{BattleWorldShard, ManagedWorldShard};
use tokio::sync::mpsc;

fn shard(players: usize) -> BattleWorldShard {
    let mut spec = world_spec();
    spec.keep_awake_when_empty = false;
    spec.reconnect_grace = Duration::ZERO;
    spec.max_connections = players;
    spec.max_controllers = players.max(256);
    BattleWorldShard::from_spec(1, "retirement", spec, Box::new(LocalApp(Arc::default()))).unwrap()
}

fn enter(s: &mut BattleWorldShard, id: u64, epoch: u64) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel(64);
    s.attach_default_player(id, ControlToken { id, epoch }, None, tx).unwrap();
    rx
}

#[test]
fn idle_backlog_drains_in_batches_and_a_late_return_reuses_only_its_own_image() {
    const N: u64 = 384;
    let mut s = shard(N as usize);
    let receivers: Vec<_> = (1..=N).map(|id| enter(&mut s, id, 1)).collect();
    let old = ControlToken { id: N, epoch: 1 };
    let home = GridPosition { x: 1536, y: 2048 };
    s.runtime_mut().relocate(old, home).unwrap();
    s.runtime_mut().apply_trusted_damage(old, 37).unwrap();
    for id in 1..=N {
        assert!(s.detach_session(ControlToken { id, epoch: 1 }).unwrap());
    }
    drop(receivers);
    assert_eq!(s.pending_retirement_count(), N as usize);
    s.step_tick(1, 50, 262144).unwrap();
    assert_eq!(s.offline_player_count(), 128);
    assert_eq!(s.pending_retirement_count(), 256);
    assert!(!s.is_dormant());

    // The returning controller is last in the expiry queue. A different
    // account entering the same turn only needs one extra free slot.
    let _returning = enter(&mut s, N, 2);
    assert_eq!(s.pending_retirement_count(), 255);
    assert!(!s.detach_session(old).unwrap());
    let _new = enter(&mut s, N + 1, 1);
    assert_eq!(s.pending_retirement_count(), 254);
    s.step_tick(2, 100, 262144).unwrap();
    assert_eq!(s.pending_retirement_count(), 0);
    assert_eq!(s.offline_player_count(), N as usize - 1);
    assert_eq!(s.runtime().movement().world().len(), 2);
    let actor = s.runtime().movement().view(N).unwrap();
    assert_eq!(actor.position, home);
    let world = s.runtime().movement().world();
    assert_eq!(world.health(actor.entity).unwrap().current, 63);
    assert_eq!(world.resource(actor.entity).unwrap().current, 100);
}

#[test]
fn repeated_crowds_release_idle_frames_and_rebuild_the_full_client_baseline() {
    const N: u64 = 32;
    let mut s = shard(N as usize);
    let mut warm = 0;
    let mut peak = 0;
    let mut detached_peak = 0;
    s.set_worker_coalesce(true);
    for epoch in 1..=128 {
        let mut receivers: Vec<_> = (1..=N).map(|id| enter(&mut s, id, epoch)).collect();
        let mut client = BattleClient::new(world_spec().map);
        client.receive(&s.build_welcome_frame(1, 1).unwrap(), 0).unwrap();
        let inbound = s.peer_inbound_sender(1).unwrap();
        for step in 0..6 {
            let tick = (epoch - 1) * 7 + step + 1;
            s.step_tick(tick, tick * 50, 262144).unwrap();
            while let Ok(frame) = receivers[0].try_recv() {
                let (_, ack) = client.receive_coalesced(&frame, (step + 1) * 50_000).unwrap();
                if let Some(ack) = ack { inbound.try_send(ack).unwrap(); }
            }
        }
        assert!(client.movement().authority().is_some());
        assert_eq!(client.vitals().len(), N as usize);
        assert!(!client.components().is_empty());
        peak = peak.max(s.visibility_mut().retained_payload_capacity_bytes());
        for id in 1..=N {
            s.detach_session(ControlToken { id, epoch }).unwrap();
        }
        detached_peak = detached_peak.max(s.visibility_mut().retained_payload_capacity_bytes());
        s.step_tick(epoch * 7, epoch * 350, 262144).unwrap();
        assert_eq!(s.visibility_mut().retained_payload_capacity_bytes(), 0);
        assert_eq!(s.offline_player_count(), N as usize);
        assert_eq!(s.pending_retirement_count(), 0);
        assert!(s.is_dormant());
        let bytes = s.retained_memory_bytes_estimate();
        // The bounded component revision journal grows until its 4096 slots
        // are full. Keep exercising the same accounts well past that point.
        if epoch == 64 { warm = bytes; }
        if epoch > 64 { assert_eq!(bytes, warm); }
    }
    assert!(peak > detached_peak && detached_peak > 0);
    eprintln!("visibility bytes active {peak}, detached {detached_peak}, retired 0, idle shard {warm}");
}
