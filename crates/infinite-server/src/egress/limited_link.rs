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

const LINK_KBPS: u64 = 2000;
const REJOIN: u64 = 101;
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
    acks: VecDeque<(u64, Vec<u8>, bool)>,
    #[cfg(feature = "webtransport")]
    path: crate::datagram_health::DatagramHealth,
}

#[test]
fn shared_fifo_drains_after_join_and_simultaneous_direction_changes() {
    exercise::<64>(false, false);
}

#[test]
fn shared_fifo_survives_datagram_loss_cpu_stalls_and_reentry_below_nominal_bandwidth() {
    exercise::<64>(true, false);
}

#[cfg(feature = "webtransport")]
#[test]
fn shared_fifo_bounds_owner_gaps_when_coalesced_datagrams_drop() {
    exercise::<96>(true, true);
}

fn exercise<const PLAYERS: usize>(stress: bool, mixed: bool) {
    let half_rtt = if stress { 80_000 } else { 40_000 };
    let target = if stress { 5000 } else { LINK_KBPS };
    let resident = if stress { PLAYERS - 32 } else { PLAYERS };
    let pack = include_str!("../../tests/fixtures/lifecycle_map.toml")
        .replace("width = 24", "width = 128")
        .replace("height = 24", "height = 128")
        .replace("cell_size = 128", "cell_size = 256");
    let manifest = GamePackManifest::parse_toml(&pack).unwrap();
    let map = || manifest.build_map_asset().unwrap();
    let mut spec = WorldShardSpec::new(map());
    spec.reconnect_grace = std::time::Duration::from_secs(60);
    let hp = spec.default_player_max_health;
    let atk = spec.default_attack;
    let mut shard = BattleWorldShard::from_spec(1, "link", spec, Box::new(App(0))).unwrap();
    shard.set_worker_coalesce(!stress || mixed);
    let mut peers = Vec::new();
    let attach = |shard: &mut BattleWorldShard, i: usize, epoch| {
        let id = i as u64 + 1;
        let (tx, outbound) = mpsc::channel(512);
        shard
            .attach_player(id, ControlToken { id, epoch }, spawn(i), 3200, hp, atk, tx)
            .unwrap();
        if stress {
            shard.set_peer_datagram_mode(id, true).unwrap();
        }
        let mut client = BattleClient::new(map());
        client.set_datagram_mode(stress);
        let welcome = shard.build_welcome_frame(id, 1).unwrap();
        (
            Peer {
                client,
                outbound,
                inbound: shard.peer_inbound_sender(id).unwrap(),
                acks: VecDeque::new(),
                #[cfg(feature = "webtransport")]
                path: Default::default(),
            },
            welcome,
        )
    };
    for i in 0..PLAYERS {
        let (mut peer, welcome) = attach(&mut shard, i, 1);
        if i >= resident {
            shard.detach_player(i as u64 + 1).unwrap();
        } else {
            peer.client.receive(&welcome, 0).unwrap();
            peers.push(peer);
        }
    }
    let mut meter = EgressController::new((target * 88 / 100) as u32);
    let mut paused = 0;
    let mut dropped = 0;
    let mut joined = 0;
    let mut last_owner = vec![None; resident];
    let mut worst_gap = 0;
    let mut max_join = 0;
    let mut wire = VecDeque::<(u64, usize, Vec<u8>, bool)>::new();
    let mut protected = false;
    let mut gaps = Vec::new();
    let (mut departure, mut arrival, mut bytes, mut peak) = (0u64, 0u64, 0u64, 0u64);
    for tick in 1..=LAST + 60 {
        // Six 150 ms scheduling stalls. Queued packets can keep draining
        // during each gap, while the simulation does not advance.
        if stress && matches!(tick, 101..=103 | 211..=213) {
            paused += 150_000;
        }
        let now = tick * 50_000 + paused;
        if stress && tick == REJOIN {
            for i in resident..PLAYERS {
                let (peer, welcome) = attach(&mut shard, i, 2);
                peers.push(peer);
                departure =
                    departure.max(now) + ((welcome.len() as u64 + 28) * 8000).div_ceil(LINK_KBPS);
                arrival = arrival.max(departure + half_rtt);
                wire.push_back((arrival, i, welcome, false));
            }
        }
        while wire.front().is_some_and(|p| p.0 <= now) {
            let (at, i, packet, lossy) = wire.pop_front().unwrap();
            let p = &mut peers[i];
            let prev = p.client.movement().authority().map(|a| a.tick);
            let (_, ack) = p.client.receive_coalesced(&packet, at).unwrap();
            if let Some(a) = p.client.movement().authority() {
                if i >= resident && prev.is_none() {
                    joined += 1;
                    max_join = max_join.max(at - REJOIN * 50_000);
                } else if i < resident && (51..=LAST).contains(&a.tick) && prev != Some(a.tick) {
                    if let Some(last) = last_owner[i].replace(at) {
                        worst_gap = worst_gap.max(at - last);
                        gaps.push(at - last);
                    }
                }
            }
            if let Some(a) = ack {
                p.acks.push_back((at + half_rtt, a, lossy));
            }
        }
        for (i, p) in peers.iter_mut().enumerate() {
            while p.acks.front().is_some_and(|a| a.0 <= now) {
                let (_, ack, _lossy) = p.acks.pop_front().unwrap();
                #[cfg(feature = "webtransport")]
                if mixed && _lossy {
                    p.path.observe(&ack);
                }
                p.inbound.try_send(ack).unwrap();
            }
            let first = if i >= resident { 151 } else { 31 };
            if (i != 0 || stress) && (first..=LAST + 1).contains(&tick) && (tick - first) % 10 == 0
            {
                let seq = 1 + (tick - first) / 10;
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
        let health = meter.effective_health();
        protected |= health.saturated && health.payload_kbps < health.target_kbps;
        shard.set_coordinate_stride(health.coordinate_stride);
        shard.step_tick(tick, now / 1000, 262144).unwrap();
        assert_eq!(shard.player_count(), peers.len());
        if mixed {
            meter.record_motion(shard.player_count(), shard.delayed_motion_players());
        }
        for offset in 0..peers.len() {
            let i = (offset + tick as usize) % peers.len();
            while let Ok(packet) = peers[i].outbound.try_recv() {
                let mut enqueue = |packet: Vec<u8>, lossy: bool| {
                    let payload = packet.len() as u64 + if mixed { 36 } else { 0 };
                    let cost = payload + 28;
                    bytes += if stress { payload } else { cost };
                    departure = departure.max(now) + (cost * 8000).div_ceil(LINK_KBPS);
                    let jitter = (tick * 731 + i as u64 * 113) % 15_000;
                    arrival = arrival.max(departure + half_rtt + jitter);
                    // A lost datagram still occupies capacity on the shared egress.
                    if lossy && ((tick * 17 + i as u64 * 11) % 13 < 2 || (105..=111).contains(&tick)) {
                        dropped += 1;
                    } else {
                        wire.push_back((arrival, i, packet, lossy));
                    }
                };
                #[cfg(feature = "webtransport")]
                if mixed {
                    let (parts, _) = peers[i].path.split(packet, 1100, now / 1000).unwrap();
                    if let Some(p) = parts.reliable { enqueue(p, false); }
                    if let Some(p) = parts.datagram { enqueue(p, true); }
                    continue;
                }
                let lossy = stress && packet.starts_with(b"IS") && packet[3] == 0;
                enqueue(packet, lossy);
            }
        }
        peak = peak.max(departure.saturating_sub(now));
    }
    if stress {
        assert!(dropped > 100);
        assert_eq!(joined, PLAYERS - resident);
        assert!(max_join < 900_000, "last rejoin {max_join} us");
        assert!(last_owner.iter().all(Option::is_some));
        assert!(
            worst_gap > 0 && worst_gap < 900_000,
            "owner gap {worst_gap} us"
        );
    }
    if mixed {
        assert!(protected);
        gaps.sort_unstable();
        let p99 = gaps[(gaps.len() * 99).div_ceil(100) - 1];
        assert!(p99 < 550_000, "owner P99 gap {p99} us");
    }
    assert!(peak >= 200_000 && peak < 1_000_000, "peak queue {peak} us");
    assert!(departure.saturating_sub((LAST + 60) * 50_000 + paused) < 50_000);
    for (i, p) in peers.iter().enumerate() {
        let id = i as u64 + 1;
        let first = if i >= resident { REJOIN } else { 0 };
        assert_eq!(p.client.private_sequence(), LAST / 40 - first / 40);
        assert_eq!(shard.unacked_private_delta_count(id), 0);
        assert_eq!(shard.pending_private_delta_count(id), 0);
        if i != 0 || stress {
            let auth = p.client.movement().authority().unwrap();
            assert_eq!(auth.processed_seq, if i >= resident { 10 } else { 22 });
            assert_eq!(
                auth.position,
                shard.runtime().movement().view(id).unwrap().position
            );
        }
    }
}
