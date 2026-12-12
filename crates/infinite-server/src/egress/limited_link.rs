//! A single deterministic FIFO for the entire shard. Each packet, including
//! retries, takes real link capacity in virtual time. No wall-clock sleeps.
use super::EgressController;
use crate::{
    battle_application::{BattleApplication, OwnerProjection, PrivateDeltaEnvelope},
    world_worker_pool::{BattleWorldShard, ManagedWorldShard, WorldShardSpec},
};
use infinite_client::battle::BattleClient;
use infinite_cluster::GamePackManifest;
use infinite_core::{EntityId, GridPosition};
use infinite_runtime::{BattleInput, BattleRuntime, ControlToken, Input};
use std::collections::VecDeque;
use tokio::sync::mpsc;

const PLAYERS: usize = 64;
const LINK_KBPS: u64 = 2000;
const HALF_RTT_US: u64 = 40_000;
const LAST: u64 = 240;

struct App(u64);
impl BattleApplication for App {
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
        self.0 += 1;
        Ok(())
    }
    fn projections(&self) -> &[OwnerProjection] {
        &[]
    }
    fn drain_private_deltas(&mut self, _: u64, out: &mut Vec<PrivateDeltaEnvelope>) {
        if self.0 % 40 == 0 && self.0 <= LAST {
            out.push(PrivateDeltaEnvelope {
                channel: 2,
                flags: 0,
                payload: vec![0; 48],
            });
        }
    }
}
fn spawn(i: usize) -> GridPosition {
    GridPosition {
        x: 12160 + ((i % 8) * 768) as i32,
        y: 11008 + ((i / 8) * 640) as i32,
    }
}

struct Peer {
    client: BattleClient,
    outbound: mpsc::Receiver<Vec<u8>>,
    inbound: mpsc::Sender<Vec<u8>>,
    acks: VecDeque<(u64, Vec<u8>)>,
}

#[test]
fn shared_fifo_drains_after_join_and_simultaneous_direction_changes() {
    let pack = include_str!("../../tests/fixtures/lifecycle_map.toml")
        .replace("width = 24", "width = 128")
        .replace("height = 24", "height = 128")
        .replace("cell_size = 128", "cell_size = 256");
    let manifest = GamePackManifest::parse_toml(&pack).unwrap();
    let map = || manifest.build_map_asset().unwrap();
    let spec = WorldShardSpec::new(map());
    let hp = spec.default_player_max_health;
    let atk = spec.default_attack;
    let mut shard = BattleWorldShard::from_spec(1, "link", spec, Box::new(App(0))).unwrap();
    shard.set_worker_coalesce(true);
    let mut peers = Vec::new();
    for i in 0..PLAYERS {
        let id = i as u64 + 1;
        let (tx, outbound) = mpsc::channel(512);
        shard
            .attach_player(
                id,
                ControlToken { id, epoch: 1 },
                spawn(i),
                3200,
                hp,
                atk,
                tx,
            )
            .unwrap();
        let mut client = BattleClient::new(map());
        client
            .receive(&shard.build_welcome_frame(id, 1).unwrap(), 0)
            .unwrap();
        peers.push(Peer {
            client,
            outbound,
            inbound: shard.peer_inbound_sender(id).unwrap(),
            acks: VecDeque::new(),
        });
    }
    let mut meter = EgressController::new((LINK_KBPS * 88 / 100) as u32);
    let mut wire = VecDeque::<(u64, usize, Vec<u8>)>::new();
    let (mut departure, mut arrival, mut bytes, mut peak) = (0u64, 0u64, 0u64, 0u64);
    for tick in 1..=LAST + 60 {
        let now = tick * 50_000;
        while wire.front().is_some_and(|p| p.0 <= now) {
            let (at, i, packet) = wire.pop_front().unwrap();
            let p = &mut peers[i];
            let (_, ack) = p.client.receive_coalesced(&packet, at).unwrap();
            if let Some(a) = ack {
                p.acks.push_back((at + HALF_RTT_US, a));
            }
        }
        for (i, p) in peers.iter_mut().enumerate() {
            while p.acks.front().is_some_and(|a| a.0 <= now) {
                p.inbound.try_send(p.acks.pop_front().unwrap().1).unwrap();
            }
            if i != 0 && (31..=LAST + 1).contains(&tick) && (tick - 31) % 10 == 0 {
                let seq = 1 + (tick - 31) / 10;
                let mut goal = spawn(i);
                goal.x += if seq % 2 == 1 { 1400 } else { -1400 };
                let input = if tick > LAST {
                    Input::Stop
                } else {
                    Input::Goal(goal)
                };
                let cmd = p.client.command(seq, BattleInput::Move(input)).unwrap();
                p.client.commit(&cmd, now).unwrap();
                p.inbound.try_send(cmd).unwrap();
            }
        }
        meter.sample(now / 1000, bytes);
        shard.set_coordinate_stride(meter.health.coordinate_stride);
        shard.step_tick(tick, tick * 50, 262144).unwrap();
        assert_eq!(shard.player_count(), PLAYERS);
        for offset in 0..PLAYERS {
            let i = (offset + tick as usize) % PLAYERS;
            while let Ok(packet) = peers[i].outbound.try_recv() {
                let cost = packet.len() as u64 + 28;
                bytes += cost;
                departure = departure.max(now) + (cost * 8000).div_ceil(LINK_KBPS);
                let jitter = (tick * 731 + i as u64 * 113) % 15_000;
                arrival = arrival.max(departure + HALF_RTT_US + jitter);
                wire.push_back((arrival, i, packet));
            }
        }
        peak = peak.max(departure.saturating_sub(now));
    }
    assert!(peak >= 200_000 && peak < 1_000_000, "peak queue {peak} us");
    assert!(departure.saturating_sub((LAST + 60) * 50_000) < 50_000);
    for (i, p) in peers.iter().enumerate() {
        let id = i as u64 + 1;
        assert_eq!(p.client.private_sequence(), LAST / 40);
        assert_eq!(shard.unacked_private_delta_count(id), 0);
        assert_eq!(shard.pending_private_delta_count(id), 0);
        if i != 0 {
            let auth = p.client.movement().authority().unwrap();
            assert_eq!(auth.processed_seq, 22);
            assert_eq!(
                auth.position,
                shard.runtime().movement().view(id).unwrap().position
            );
        }
    }
}
