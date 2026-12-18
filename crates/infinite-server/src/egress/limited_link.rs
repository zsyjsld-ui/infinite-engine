//! A single deterministic FIFO for one or more independent hosts. Each packet, including
//! retries, takes real link capacity in virtual time. No wall-clock sleeps.
use super::EgressController;
use crate::multi_room_daemon::{admission, packing};
use crate::{
    battle_application::{BattleApplication, OwnerProjection, PrivateDeltaEnvelope},
    world_worker_pool::{BattleWorldShard, ManagedWorldShard, WorldShardSpec},
};
use infinite_client::battle::{BattleClient, Update};
use infinite_cluster::{ClusterDirector, GamePackManifest, NodeCapacity, NodeId, SlidingBandwidthMeter};
use infinite_protocol::cluster::EdgeHeartbeatWire;
use infinite_core::{
    ApplicationTreatment, ApplicationTreatmentRequest, CadenceTiming, CombatFeedbackKind,
    DamageRuleRejected, EntityId, GridPosition, Interaction, InteractionPolicy, World,
};
use infinite_runtime::{BattleInput, BattleRuntime, ControlToken, Input};
use std::collections::VecDeque;
use tokio::sync::mpsc;

const LINK_KBPS: u64 = 2000;
const REJOIN: u64 = 101;
const LAST: u64 = 240;

const CASTERS_PER_HOST: usize = 2;

struct App {
    tick: u64,
    skill_accounts: u64,
}

impl InteractionPolicy for App {
    fn permits(&self, _: &World, _: Interaction) -> bool { true }
    fn treatment(&mut self, _: &World, request: ApplicationTreatmentRequest)
        -> Result<ApplicationTreatment, DamageRuleRejected>
    {
        Ok(ApplicationTreatment { target: request.source, amount: 1, shield: None })
    }
}
impl BattleApplication for App {
    fn interaction_policy(&mut self) -> Option<&mut dyn InteractionPolicy> {
        if self.skill_accounts > 0 { Some(self) } else { None }
    }
    fn treatment_skills(&self, account: u64) -> &[infinite_runtime::TreatmentSkill] {
        if account > self.skill_accounts { return &[]; }
        &[infinite_runtime::TreatmentSkill {
            id: 16, resource_cost: 1, timing_ms: CadenceTiming { cooldown: 200, recovery: None },
        }]
    }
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
        self.tick += 1;
        Ok(())
    }
    fn projections(&self) -> &[OwnerProjection] {
        &[]
    }
    fn drain_private_deltas(&mut self, _: u64, out: &mut Vec<PrivateDeltaEnvelope>) {
        if self.tick % 40 == 0 && self.tick <= LAST {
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
    packing: packing::Session,
    client: BattleClient,
    outbound: mpsc::Receiver<Vec<u8>>,
    inbound: mpsc::Sender<Vec<u8>>,
    acks: VecDeque<(u64, Vec<u8>, bool)>,
    #[cfg(feature = "webtransport")]
    path: crate::datagram_health::DatagramHealth,
}

#[test]
fn shared_fifo_drains_after_join_and_simultaneous_direction_changes() {
    simulate::<64, 1>(LINK_KBPS, false, false);
}

#[test]
fn shared_fifo_survives_datagram_loss_cpu_stalls_and_reentry_below_nominal_bandwidth() {
    simulate::<64, 1>(LINK_KBPS, true, false);
}

#[cfg(feature = "webtransport")]
#[test]
fn shared_fifo_bounds_owner_gaps_when_coalesced_datagrams_drop() {
    simulate::<96, 1>(LINK_KBPS, true, true);
}

#[cfg(feature = "webtransport")]
#[test]
fn shared_fifo_bounds_two_hosts_under_pressure_and_recovers() {
    simulate::<128, 2>(2000, true, true);
}

#[cfg(feature = "webtransport")]
#[test]
fn shared_fifo_two_hosts_avoid_false_alarms_with_more_headroom() {
    for link in [3000, 5000] {
        simulate::<128, 2>(link, true, true);
    }
}

#[cfg(feature = "webtransport")]
#[test]
fn shared_fifo_two_hosts_negotiate_packing_and_drain_after_cpu_stalls() {
    let (plain, age, peak) = simulate_link::<128, 2>(2000, true, true, false, &[]);
    let (packed, packed_age, packed_peak) = simulate_link::<128, 2>(2000, true, true, true, &[]);
    assert!(packed < plain && packed_age < age && packed_peak < peak);
}

#[cfg(feature = "webtransport")]
#[test]
fn shared_fifo_keeps_skill_feedback_during_stalls_and_loss() {
    simulate_link::<128, 2>(2000, true, true, true, &[145, 165, 185, 205, 212, 225]);
}

fn simulate<const PLAYERS: usize, const HOSTS: usize>(link: u64, stress: bool, mixed: bool) {
    simulate_link::<PLAYERS, HOSTS>(link, stress, mixed, false, &[]);
}

#[cfg(feature = "webtransport")]
#[test]
fn rolling_admission_reduces_resident_delay_during_reentry() {
    // Compare identical scheduling phases with both compact local ids and
    // long host ids. Count the actual variable-width encodings on the link.
    for (first_shard, first_epoch) in [(1, 1), (1 + 3 * u64::from(u32::MAX), 1 << 41)] {
        let run = |paced| {
            run_link_from::<128, 2>(
                2000, true, true, true, &[145, 165, 185, 205, 212, 225], paced,
                first_shard, first_epoch,
            )
        };
        let burst = run(false);
        let paced = run(true);
        assert!(paced.rejoin_age < burst.rejoin_age);
        assert!(paced.rejoin_peak < burst.rejoin_peak);
        assert!(paced.age <= burst.age && paced.peak <= burst.peak);
        assert!(paced.next_age <= burst.next_age && paced.next_peak <= burst.next_peak);
    }
}

#[derive(Default)]
struct ResultStats {
    payload: u64,
    age: u64,
    peak: u64,
    #[cfg(feature = "webtransport")]
    rejoin_age: u64,
    #[cfg(feature = "webtransport")]
    rejoin_peak: u64,
    #[cfg(feature = "webtransport")]
    next_age: u64,
    #[cfg(feature = "webtransport")]
    next_peak: u64,
}

// Compare total payload, P99 age of authoritative state and peak queue time.
fn simulate_link<const PLAYERS: usize, const HOSTS: usize>(
    link: u64, stress: bool, mixed: bool, auto: bool, casts: &[u64],
) -> (u64, u64, u64) {
    let stats = run_link::<PLAYERS, HOSTS>(link, stress, mixed, auto, casts, false);
    (stats.payload, stats.age, stats.peak)
}

fn run_link<const PLAYERS: usize, const HOSTS: usize>(
    link: u64, stress: bool, mixed: bool, auto: bool, casts: &[u64], paced: bool,
) -> ResultStats {
    run_link_from::<PLAYERS, HOSTS>(link, stress, mixed, auto, casts, paced, 1, 1)
}

fn run_link_from<const PLAYERS: usize, const HOSTS: usize>(
    link: u64, stress: bool, mixed: bool, auto: bool, casts: &[u64], paced: bool,
    first_shard: u64, first_epoch: u64,
) -> ResultStats {
    let mut windows: [admission::Window; HOSTS] = std::array::from_fn(|_| Default::default());
    let mut protect_until = [0; HOSTS];
    // Compare the first second from the scheduled request including CPU pauses,
    // and keep the existing whole-run latency and reliable-delivery checks.
    let reentry = REJOIN * 50_000..REJOIN * 50_000 + 1_000_000;
    let mut rejoin_ages = Vec::new();
    let mut rejoin_peak = 0;
    let mut next_ages = Vec::new();
    let mut next_peak = 0;
    let next = reentry.end..reentry.end + 1_000_000;
    let counters: [packing::Meter; HOSTS] = std::array::from_fn(|_| Default::default());
    let mut controllers: [packing::Controller; HOSTS] = std::array::from_fn(|_| Default::default());
    let mut pacer = crate::adaptive::TickPacer::new(50, 50);
    let share = HOSTS > 1;
    let end = LAST + if share { 200 } else { 60 };
    let half_rtt = if stress { 80_000 } else { 40_000 };
    let target = if stress { 5000 } else { LINK_KBPS };
    let resident = if stress { PLAYERS - 32 } else { PLAYERS };
    let pack = include_str!("../../tests/fixtures/lifecycle_map.toml")
        .replace("width = 24", "width = 128")
        .replace("height = 24", "height = 128")
        .replace("cell_size = 128", "cell_size = 256");
    let manifest = GamePackManifest::parse_toml(&pack).unwrap();
    let map = || manifest.build_map_asset().unwrap();
    let spec = || {
        let mut spec = WorldShardSpec::new(map());
        spec.reconnect_grace = std::time::Duration::from_secs(60);
        spec
    };
    let casters = if casts.is_empty() { 0 } else { HOSTS * CASTERS_PER_HOST };
    let hp = spec().default_player_max_health;
    let atk = spec().default_attack;
    let mut shards: [_; HOSTS] = std::array::from_fn(|host| {
        let mut shard = BattleWorldShard::from_spec(
            host as u64 + first_shard, "link", spec(), Box::new(App { tick: 0, skill_accounts: casters as u64 }),
        ).unwrap();
        shard.set_worker_coalesce(!stress || mixed);
        shard
    });
    let mut peers = Vec::new();
    let attach = |shard: &mut BattleWorldShard, i: usize, epoch| {
        let id = i as u64 + 1;
        let (tx, outbound) = mpsc::channel(512);
        shard
            .attach_player(id, ControlToken { id, epoch }, spawn(i / HOSTS), 3200, hp, atk, tx)
            .unwrap();
        if stress {
            shard.set_peer_datagram_mode(id, true).unwrap();
        }
        let mut client = BattleClient::new(map());
        client.set_datagram_mode(stress);
        let welcome = shard.build_welcome_frame(id, 1).unwrap();
        let mut packing = packing::Session::default();
        if auto { packing.bind(&welcome); }
        (
            Peer {
                packing,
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
        let (mut peer, welcome) = attach(&mut shards[i % HOSTS], i, first_epoch);
        if i >= resident {
            shards[i % HOSTS].detach_player(i as u64 + 1).unwrap();
        } else {
            peer.client.receive(&welcome, 0).unwrap();
            if auto {
                let mut ack = peer.client.edge_packed_records_ack().unwrap();
                // Keep v1 and v2 readers on each node during the same workload.
                if i / HOSTS % 2 == 0 { ack[5] = 1; }
                peer.acks.push_back((half_rtt, ack.to_vec(), false));
            }
            peers.push(peer);
        }
    }
    let mut director = ClusterDirector::new(10_000);
    let ids: Vec<_> = (1..=HOSTS as u32).map(NodeId).collect();
    let mut samples = [const { SlidingBandwidthMeter::new() }; HOSTS];
    let mut previous = [0; HOSTS];
    let mut warnings = [0; HOSTS];
    let mut recoveries = [0; HOSTS];
    if share {
        assert!(director.set_shared_egress_mbps(1, (link / 1000) as u32, &ids));
        for &id in &ids {
            director.register_node(id, "ws://local", NodeCapacity::default(), 0);
        }
    }
    let mut meters: [_; HOSTS] =
        std::array::from_fn(|_| EgressController::new((target * 88 / 100) as u32));
    let mut paused = 0;
    let mut dropped = 0;
    let mut joined = 0;
    let mut last_owner = vec![None; resident];
    let mut worst_gap = 0;
    let mut max_join = 0;
    let mut wire = VecDeque::<(u64, usize, Vec<u8>, bool)>::new();
    let mut protected = false;
    let mut gaps = Vec::new();
    let (mut departure, mut arrival, mut peak) = (0u64, 0u64, 0u64);
    let mut bytes = [0u64; HOSTS];
    // Hold the CPU input constant to isolate the effect of the FIFO on
    // capacity advice. Transport counters are not available in this model.
    let mut monitors: [_; HOSTS] = std::array::from_fn(|h| {
        crate::capacity::Monitor::new(ids[h], 50, NodeCapacity::default(), 512)
    });
    let reports: [_; HOSTS] = std::array::from_fn(|_| {
        let telemetry = crate::capacity::Telemetry::default();
        telemetry.set_logging(false);
        telemetry
    });
    let mut ages = Vec::new();
    let mut returning_ages = Vec::new();
    let mut combat_ages = Vec::new();
    let mut receipts = vec![Vec::new(); PLAYERS];
    let mut times = [0; LAST as usize + 1];
    for tick in 1..=end {
        // Six 150 ms scheduling stalls. Queued packets can keep draining
        // during each gap, while the simulation does not advance.
        if stress && matches!(tick, 101..=103 | 211..=213) {
            paused += 150_000;
        }
        let now = tick * 50_000 + paused;
        pacer.wake(now / 1000);
        if tick <= LAST {
            times[tick as usize] = now;
        }
        if stress && tick >= REJOIN {
            for i in peers.len()..PLAYERS {
                if paced {
                    let h = i % HOSTS;
                    let limit = admission::batch_size(meters[h].snapshot().measured, pacer.health.under_pressure);
                    if windows[h].wait_ms(now / 1000, limit) != 0 { break; }
                    if let Some(until) = windows[h].record(now / 1000, limit) {
                        protect_until[h] = until;
                    }
                }
                let (peer, welcome) = attach(&mut shards[i % HOSTS], i, first_epoch + 1);
                peers.push(peer);
                departure =
                    departure.max(now) + ((welcome.len() as u64 + 28) * 8000).div_ceil(link);
                arrival = arrival.max(departure + half_rtt);
                wire.push_back((arrival, i, welcome, false));
            }
        }
        while wire.front().is_some_and(|p| p.0 <= now) {
            let (at, i, packet, lossy) = wire.pop_front().unwrap();
            let p = &mut peers[i];
            let prev = p.client.movement().authority().map(|a| a.tick);
            let (updates, ack) = p.client.receive_coalesced(&packet, at).unwrap();
            for update in updates {
                if let Update::Combat(batch) = update {
                    assert!(!lossy);
                    for event in batch.events {
                        assert!(matches!(event.kind, CombatFeedbackKind::Treatment { skill: 16, .. }));
                        let seen = &mut receipts[i];
                        // Each scheduled cast targets the caster. Every client
                        // on that host sees the same pair of ordered events.
                        assert_eq!(event.attacker, event.target);
                        let issued = casts[seen.len() / CASTERS_PER_HOST];
                        combat_ages.push(at - times[issued as usize]);
                        seen.push((event.tick, event.attacker));
                    }
                }
            }
            if auto && packet.starts_with(b"NB01\x80") {
                let mut offer = p.client.edge_packed_records_ack().unwrap();
                if i / HOSTS % 2 == 0 { offer[5] = 1; }
                p.acks.push_back((at + half_rtt, offer.to_vec(), false));
            }
            if let Some(a) = p.client.movement().authority() {
                if i >= resident && prev.is_none() {
                    joined += 1;
                    max_join = max_join.max(at - REJOIN * 50_000);
                } else if i >= resident && a.tick <= LAST && prev != Some(a.tick) {
                    returning_ages.push(at - times[a.tick as usize]);
                } else if i < resident && (51..=LAST).contains(&a.tick) && prev != Some(a.tick) {
                    ages.push(at - times[a.tick as usize]);
                    if reentry.contains(&times[a.tick as usize]) {
                        rejoin_ages.push(at - times[a.tick as usize]);
                    } else if next.contains(&times[a.tick as usize]) {
                        next_ages.push(at - times[a.tick as usize]);
                    }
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
                if auto && p.packing.consume(&ack, &counters[i % HOSTS]) { continue; }
                #[cfg(feature = "webtransport")]
                if mixed {
                    p.path.observe(&ack, _lossy, now / 1000);
                }
                p.inbound.try_send(ack).unwrap();
            }
            if i < casters && casts.contains(&tick) {
                let seq = p.client.movement().sent_sequence() + 1;
                let cmd = p.client.command(seq, BattleInput::Skill(16)).unwrap();
                p.client.commit(&cmd, now).unwrap();
                p.inbound.try_send(cmd).unwrap();
            }
            let first = if i >= resident { 151 } else { 31 };
            if (i != 0 || stress) && (first..=LAST + 1).contains(&tick) && (tick - first) % 10 == 0
            {
                let seq = 1 + (tick - first) / 10;
                let mut goal = spawn(i / HOSTS);
                goal.x += if seq % 2 == 1 { 1400 } else { -1400 };
                let input = if tick > LAST {
                    Input::Stop
                } else {
                    Input::Goal(goal)
                };
                let cmd = p.client.command(p.client.movement().sent_sequence() + 1, BattleInput::Move(input)).unwrap();
                p.client.commit(&cmd, now).unwrap();
                p.inbound.try_send(cmd).unwrap();
            }
        }
        if share && (tick == 1 || tick % 10 == 0) {
            let ms = now / 1000;
            for (i, id) in ids.iter().enumerate() {
                samples[i].record_traffic(ms, (bytes[i] - previous[i]) as usize, 0);
                previous[i] = bytes[i];
                let (_, measured_egress_kbps, _) = samples[i].sample(ms);
                let hb = EdgeHeartbeatWire {
                    node_id: id.0,
                    timestamp_ms: ms,
                    lifecycle_code: 0,
                    measured_cpu_millicores: 0,
                    measured_egress_kbps,
                    measured_ingress_kbps: 0,
                    used_memory_mib: 0,
                    active_match_rooms: 1,
                    active_gateway_conns: 0,
                    reserved_cpu_millicores: 0,
                    reserved_egress_kbps: if meters[i].effective_health().saturated { 5000 } else { 0 },
                };
                assert!(director.ingest_heartbeat(hb));
            }
            for target in director.egress_shares(1) {
                meters[target.node_id.0 as usize - 1].set_share(Some(target), ms);
            }
        }
        for (h, (shard, meter)) in shards.iter_mut().zip(&mut meters).enumerate() {
            meter.set_join_burst(protect_until[h] > now / 1000);
            meter.set_cpu_busy(share && pacer.health.under_pressure);
            if let Some(state) = meter.sample(now / 1000, bytes[h]) {
                if state == super::BandwidthState::Healthy {
                    recoveries[h] += 1;
                } else {
                    warnings[h] += 1;
                }
            }
            let health = meter.effective_health();
            if share { shard.set_tick_pressure(pacer.health.under_pressure); }
            if auto {
                controllers[h].observe(&counters[h], now / 1000, bytes[h], health, pacer.packing_effort());
            }
            protected |= health.saturated && health.payload_kbps < health.target_kbps;
            shard.set_coordinate_stride(health.coordinate_stride);
            shard.set_motion_headroom(meter.motion_headroom());
            shard.set_motion_quality(meter.motion_quality());
            shard.step_tick(tick, now / 1000, 262144).unwrap();
            meter.record_motion(shard.player_count(), if mixed { shard.delayed_motion_players() } else { 0 });
            if share && tick <= LAST {
                let active = shard.player_count();
                let mut peaks = crate::ShardPeaks::default();
                let (visible_entities, combat_deliveries) = shard.combat_fanout();
                peaks.record(crate::ShardSample {
                    shard_id: shard.shard_id(), players: active, visible_entities,
                    combat_deliveries, ..Default::default()
                });
                let t = crate::capacity::Turn {
                    shards: peaks,
                    now: now / 1000,
                    tick: crate::TickHealth {
                        last_work_us: 5000,
                        last_lateness_ms: if matches!(tick, 101..=103 | 211..=213) { 150 } else { 0 },
                        ..Default::default()
                    },
                    worker_us: 5000,
                    players: active,
                    delayed: shard.delayed_motion_players(),
                    bytes: bytes[h],
                    egress: health,
                    share: meter.current_share(),
                };
                monitors[h].observe(t, &reports[h]);
                if tick == LAST {
                    let d = reports[h].report(now / 1000).unwrap().diagnostics;
                    assert_eq!(d.dense_combat(), !casts.is_empty(), "{d:?}");
                    if !casts.is_empty() {
                        let peak = d.shards.busiest_combat.unwrap();
                        assert_eq!(peak.players, PLAYERS / HOSTS);
                        assert_eq!(peak.visible_entities, peak.players * peak.players);
                        assert_eq!(peak.combat_deliveries, peak.players * CASTERS_PER_HOST);
                    }
                }
                if let Some(r) = reports[h].latest(now / 1000) {
                    if r.observed_ms == now / 1000 && health.coordinate_stride > 1 {
                        assert!(r.motion_thinned);
                        assert!(r.additional_players().is_none_or(|extra| extra == 0));
                    }
                }
            }
        }
        assert_eq!(shards.iter().map(|s| s.player_count()).sum::<usize>(), peers.len());
        for offset in 0..peers.len() {
            let i = (offset + tick as usize) % peers.len();
            while let Ok(packet) = peers[i].outbound.try_recv() {
                let peer = &mut peers[i];
                let mut enqueue = |peer: &Peer, packet: Vec<u8>, lossy: bool| {
                    let meter = &counters[i % HOSTS];
                    let mode = peer.packing.plan(meter, now / 1000, &packet);
                    let packet = if mode.version != infinite_protocol::bundle::RecordPacking::Off {
                        let (out, saved) = crate::guard_session::SessionGuardContext::Plaintext
                            .prepare_edge_outbound_mode(packet, now / 1000, lossy, mode).unwrap();
                        meter.record(saved);
                        out
                    } else { packet };
                    let payload = packet.len() as u64 + if mixed { 36 } else { 0 };
                    let cost = payload + 28;
                    bytes[i % HOSTS] += if stress { payload } else { cost };
                    departure = departure.max(now) + (cost * 8000).div_ceil(link);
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
                    let (parts, fallback) = peer.path.split(packet, 1100, now / 1000).unwrap();
                    if fallback { peer.packing.slow_path(now / 1000); }
                    if let Some(p) = parts.reliable { enqueue(peer, p, false); }
                    if let Some(p) = parts.datagram { enqueue(peer, p, true); }
                    continue;
                }
                let lossy = stress && packet.starts_with(b"IS") && packet[3] == 0;
                enqueue(peer, packet, lossy);
            }
        }
        peak = peak.max(departure.saturating_sub(now));
        if reentry.contains(&now) {
            rejoin_peak = rejoin_peak.max(departure.saturating_sub(now));
        } else if next.contains(&now) {
            next_peak = next_peak.max(departure.saturating_sub(now));
        }
        pacer.finish(now / 1000, 5000);
    }
    if auto {
        assert!(pacer.health.pressure_events > 0);
        for meter in &counters {
            let stats = meter.stats();
            eprintln!("adaptive {stats:?}");
            assert_eq!(stats.negotiated_sessions as usize, PLAYERS / HOSTS);
            assert!(stats.saved_body_bytes > 0 && stats.packed_batches > 0);
            assert!(!stats.cpu_paused && !stats.egress_pressure);
        }
    }
    if !casts.is_empty() {
        for (i, seen) in receipts.iter().enumerate() {
            assert_eq!(seen.len(), casts.len() * CASTERS_PER_HOST, "peer {i}");
            assert_eq!(seen, &receipts[i % HOSTS]);
            let mut previous = None;
            for wave in seen.chunks_exact(CASTERS_PER_HOST) {
                assert_eq!(wave[0].0, wave[1].0);
                assert_ne!(wave[0].1, wave[1].1);
                assert!(previous.is_none_or(|tick| tick < wave[0].0));
                previous = Some(wave[0].0);
            }
        }
        combat_ages.sort_unstable();
        let p99 = combat_ages[(combat_ages.len() * 99).div_ceil(100) - 1];
        eprintln!("combat deliveries {} P99 {p99} us max {} us", combat_ages.len(), combat_ages.last().unwrap());
        assert!(p99 < 450_000 && *combat_ages.last().unwrap() < 500_000);
    }
    let mut owner_age = 0;
    if stress {
        assert!(dropped > 100);
        assert_eq!(joined, PLAYERS - resident);
        returning_ages.sort_unstable();
        let p99 = returning_ages[(returning_ages.len() * 99).div_ceil(100) - 1];
        eprintln!("returning players after first update, P99 age {p99} us");
        assert!(p99 < 900_000);
        assert!(max_join < 900_000, "last rejoin {max_join} us");
        assert!(last_owner.iter().all(Option::is_some));
        assert!(
            worst_gap > 0 && worst_gap < 900_000,
            "owner gap {worst_gap} us"
        );
    }
    if mixed {
        if !share {
            assert!(protected);
        }
        gaps.sort_unstable();
        let p99 = gaps[(gaps.len() * 99).div_ceil(100) - 1];
        assert!(p99 < 550_000, "owner P99 gap {p99} us");
    }
    if share {
        for report in reports {
            let r = report.latest(times[LAST as usize] / 1000).unwrap();
            eprintln!("{link} kbps, {r}");
            assert_eq!(r.players, 64);
            assert_eq!(r.additional_players(), Some(0));
            assert!(r.quic.is_none());
            if link == 2000 && !auto {
                assert!(r.recommended_players.unwrap() < r.players);
            }
        }
        ages.sort_unstable();
        let p99 = ages[(ages.len() * 99).div_ceil(100) - 1];
        owner_age = p99;
        eprintln!("auto={auto} payload={bytes:?} dropped={dropped}");
        let gap = gaps[(gaps.len() * 99).div_ceil(100) - 1];
        eprintln!(
            "{link} kbps, owner P99 age {p99} us, P99 gap {gap} us, max gap {worst_gap} us, \
             peak queue {peak} us, last rejoin {max_join} us"
        );
        let (age_limit, queue_limit) = match link {
            2000 => (620_000, 700_000),
            3000 => (400_000, 400_000),
            _ => (260_000, 230_000),
        };
        assert!(p99 < age_limit && peak < queue_limit);
        assert!(gap < 520_000 && worst_gap < 700_000);
        if auto {
            assert!(gap < 450_000 && worst_gap < 525_000);
        }
        let deadline = if paced { 550_000 } else if auto { 490_000 } else { 600_000 };
        assert!(max_join < deadline);
        eprintln!("warnings {warnings:?}, recoveries {recoveries:?}");
        assert_eq!(warnings, [usize::from(link == 2000); HOSTS]);
        assert_eq!(recoveries, warnings);
        assert!(meters.iter().all(|m| m.effective_health().coordinate_stride == 1));
        assert!(wire.is_empty());
    } else {
        assert!(peak >= 200_000 && peak < 1_000_000, "peak queue {peak} us");
    }
    assert!(departure.saturating_sub(end * 50_000 + paused) < 50_000);
    for (i, p) in peers.iter().enumerate() {
        let id = i as u64 + 1;
        let first = if i >= resident { REJOIN } else { 0 };
        assert_eq!(p.client.private_sequence(), LAST / 40 - first / 40);
        let shard = &shards[i % HOSTS];
        assert_eq!(shard.unacked_private_delta_count(id), 0);
        assert_eq!(shard.pending_private_delta_count(id), 0);
        if i != 0 || stress {
            let auth = p.client.movement().authority().unwrap();
            let skills = if i < casters { casts.len() as u64 } else { 0 };
            assert_eq!(auth.processed_seq, if i >= resident { 10 } else { 22 + skills });
            assert_eq!(
                auth.position,
                shard.runtime().movement().view(id).unwrap().position
            );
        }
    }
    let percentile = |ages: &mut Vec<u64>| {
        ages.sort_unstable();
        ages[(ages.len() * 99).div_ceil(100) - 1]
    };
    let rejoin_age = percentile(&mut rejoin_ages);
    let next_age = percentile(&mut next_ages);
    eprintln!("paced={paced} following second P99 {next_age} us, peak {next_peak} us");
    eprintln!("paced={paced} resident reentry P99 {rejoin_age} us, reentry peak {rejoin_peak} us");
    ResultStats {
        payload: bytes.iter().sum(), age: owner_age, peak,
        #[cfg(feature = "webtransport")]
        rejoin_age,
        #[cfg(feature = "webtransport")]
        rejoin_peak,
        #[cfg(feature = "webtransport")]
        next_age,
        #[cfg(feature = "webtransport")]
        next_peak,
    }
}
