//! A real combat timeline, a shared virtual uplink and delayed client ACKs.
//! Keep the reference independent of what the server admitted for each viewer.
use super::EgressController;
use crate::{
    adaptive::{PackingEffort, TickPacer},
    multi_room_daemon::packing,
    battle_application::{BattleApplication, OwnerProjection},
    datagram_health::DatagramHealth,
    world_worker_pool::{BattleWorldShard, ManagedWorldShard, WorldShardSpec},
};
use infinite_client::battle::{BattleClient, Update};
use infinite_core::{
    ApplicationTreatment, ApplicationTreatmentRequest, CadenceTiming, CombatFeedback,
    CombatFeedbackKind::*, DamageRuleRejected, EntityId, GridPosition, Interaction,
    InteractionPolicy, World,
};
use infinite_protocol::{asset::MapAsset, bundle::RecordPacking};
use infinite_runtime::{AreaRule, AreaShape, BattleInput, BattleRuntime, ControlToken, Input, TreatmentSkill};
use std::{collections::VecDeque, num::NonZeroU32, sync::{Arc, Mutex}};
use tokio::sync::mpsc;

const FIRST: u64 = 31;
const END: u64 = FIRST + 160;
const HALF_RTT: u64 = 40_000; // microseconds
type Timeline = Arc<Mutex<Vec<CombatFeedback>>>;

struct Arena {
    events: Timeline,
    players: Vec<EntityId>,
    worker: RecordPacking,
}

impl InteractionPolicy for Arena {
    fn permits(&self, _: &World, _: Interaction) -> bool { true }
    fn treatment(&mut self, _: &World, request: ApplicationTreatmentRequest)
        -> Result<ApplicationTreatment, DamageRuleRejected>
    {
        let i = self.players.iter().position(|&id| id == request.source).unwrap();
        Ok(ApplicationTreatment { target: self.players[i % 2], amount: 50, shield: None })
    }
}

impl BattleApplication for Arena {
    fn interaction_policy(&mut self) -> Option<&mut dyn InteractionPolicy> { Some(self) }
    fn treatment_skills(&self, _: u64) -> &[TreatmentSkill] {
        &[TreatmentSkill { id: 16, resource_cost: 1, timing_ms: CadenceTiming { cooldown: 300, recovery: None } }]
    }
    fn record_packing(&self, _: u64, _: ControlToken) -> RecordPacking { self.worker }
    fn can_spawn(&self, _: usize) -> bool { true }
    fn born(&mut self, _: &[EntityId]) -> Result<(), String> { Ok(()) }
    fn joined(&mut self, _: u64, id: EntityId) -> Result<(), String> {
        self.players.push(id);
        Ok(())
    }
    fn observe(&mut self, world: &BattleRuntime) -> Result<(), String> {
        self.events.lock().unwrap().extend_from_slice(world.timeline());
        Ok(())
    }
    fn projections(&self) -> &[OwnerProjection] { &[] }
}

// Decode the actual delivered movement stream independently from the
// application. A fresh packet may still hold coordinates of particular rows.
struct Probe {
    replica: infinite_core::Replica,
    matched: Vec<u64>,
    incoming_until: Vec<u64>,
}

impl Probe {
    fn new(stream: u64, datagrams: bool, n: usize) -> Self {
        let mut replica = infinite_core::Replica::new_windowed(stream);
        replica.set_datagram_mode(datagrams);
        Self { replica, matched: vec![0; n], incoming_until: vec![0; n] }
    }

    fn receive(&mut self, bytes: &[u8]) {
        use infinite_protocol::bundle::{BundleError, visit_coalesced_subframes};
        visit_coalesced_subframes::<BundleError, _>(bytes, |sub| {
            if sub.starts_with(b"IS") {
                self.replica.apply(sub).unwrap();
            }
            Ok(())
        }).unwrap();
    }
}

#[derive(Default)]
struct Positions {
    target: Vec<u64>,
    incoming: Vec<u64>,
    ordinary: Vec<u64>,
    target_error: Vec<u64>,
    incoming_error: Vec<u64>,
}

impl Positions {
    // Compare at the start of the next step, before accepting new inputs.
    // Duration since last agreement covers held stops as well as moving
    // actors. Never count a stationary, correct coordinate as stale.
    fn measure(&mut self, zone: &mut Zone, now: u64, tick: u64, measuring: bool) {
        let runtime = zone.shard.runtime();
        let world = runtime.movement().world();
        let rows: Vec<_> = zone.players.iter().map(|p| (p.id, world.position(p.id).unwrap())).collect();
        for (i, player) in zone.players.iter_mut().enumerate() {
            let target = runtime.view(i as u64 + 1).unwrap().target;
            let probe = &mut player.probe;
            if measuring { assert_eq!(probe.replica.states().len(), rows.len()); }
            for (j, (s, &(id, actual))) in probe.replica.states().iter().zip(&rows).enumerate() {
                assert_eq!(s.entity, id);
                if i == j { continue; }
                if s.position == actual { probe.matched[j] = now; }
                if !measuring { continue; }
                let age = now - probe.matched[j];
                let dx = i64::from(s.position.x) - i64::from(actual.x);
                let dy = i64::from(s.position.y) - i64::from(actual.y);
                let error = (dx * dx + dy * dy).isqrt() as u64;
                if target == Some(id) {
                    self.target.push(age);
                    self.target_error.push(error);
                } else if probe.incoming_until[j] >= tick {
                    self.incoming.push(age);
                    self.incoming_error.push(error);
                } else {
                    self.ordinary.push(age);
                }
            }
        }
    }

    fn finish(&mut self) {
        self.target.sort_unstable();
        self.incoming.sort_unstable();
        self.ordinary.sort_unstable();
        self.target_error.sort_unstable();
        self.incoming_error.sort_unstable();
    }
}

struct Player {
    probe: Probe,
    id: EntityId,
    client: BattleClient,
    rx: mpsc::Receiver<Vec<u8>>,
    acks: VecDeque<(u64, Vec<u8>, bool)>,
    expected: VecDeque<(CombatFeedback, u64, bool)>,
    path: DatagramHealth,
    packing: packing::Session,
    last_owner: Option<u64>,
}

struct Zone {
    shard: BattleWorldShard,
    meter: EgressController,
    packing: packing::Controller,
    counters: packing::Meter,
    submitted: u64,
    events: Timeline,
    players: Vec<Player>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Encoding { Worker, Previous, Joint }

fn zone(n: usize, target: u32, datagrams: bool, encoding: Encoding) -> Zone {
    let mut bytes = b"IPACKMAP-V1:arena\0".to_vec();
    for value in [128u32, 128, 256, 0] { bytes.extend_from_slice(&value.to_le_bytes()); }
    let map = || MapAsset::decode(&bytes).unwrap();
    let mut spec = WorldShardSpec::new(map());
    spec.autonomy = None;
    let mut atk = spec.default_attack;
    atk.range = 8192;
    let events = Timeline::default();
    let worker = if encoding == Encoding::Worker { RecordPacking::V2 } else { RecordPacking::Off };
    let app = Arena { events: events.clone(), players: vec![], worker };
    let counters = packing::Meter::default();
    let mut shard = BattleWorldShard::from_spec(1, "mixed", spec, Box::new(app)).unwrap();
    shard.set_worker_coalesce(true);
    let players = (0..n).map(|i| {
        let account = i as u64 + 1;
        let token = ControlToken { id: account, epoch: 1 };
        let (tx, rx) = mpsc::channel(128);
        let pos = GridPosition { x: 14000 + (i % 10) as i32 * 128, y: 14000 + (i / 10) as i32 * 128 };
        atk.timing_ms.cooldown = 300 + (i * 31 % 140) as u32;
        atk.windup_ms = 100 + (i * 37 % 70) as u32;
        atk.damage = NonZeroU32::new(10 + (i * 53 % 89) as u32).unwrap();
        let hp = NonZeroU32::new(100_000 + i as u32).unwrap();
        let (id, _, _) = shard.attach_player(account, token, pos, 1600, hp, atk, tx).unwrap();
        if datagrams { shard.set_peer_datagram_mode(account, true).unwrap(); }
        if i < 10 { shard.runtime_mut().set_area_target(id, 1, account).unwrap(); }
        if i % 25 == 12 {
            shard.runtime_mut().set_area_rule(token, Some(AreaRule {
                shape: AreaShape::Circle, target_mask: 1, scale_per_mille: [1000, 750, 500, 250],
                overlap_direction: GridPosition { x: 1, y: 0 },
            })).unwrap();
        }
        let mut client = BattleClient::new(map());
        client.set_datagram_mode(datagrams);
        let welcome = shard.build_welcome_frame(account, 1).unwrap();
        client.receive(&welcome, 0).unwrap();
        let mut packing = packing::Session::default();
        if encoding != Encoding::Worker {
            packing.bind(&welcome);
            assert!(packing.consume(&client.edge_packed_records_ack().unwrap(), &counters));
        }
        let probe = Probe::new(client.stream_id(), datagrams, n);
        Player { probe, id, client, rx, packing, acks: VecDeque::new(), expected: VecDeque::new(), path: Default::default(), last_owner: None }
    }).collect();
    if encoding != Encoding::Worker { assert_eq!(counters.v2_sessions(), n as u64); }
    Zone { shard, counters, packing: Default::default(), meter: EgressController::new(target), submitted: 0, events, players }
}

fn input(t: u64, i: usize, ids: &[EntityId]) -> Option<BattleInput> {
    if t == END { return Some(BattleInput::CancelAttack); }
    if t == END + 1 { return Some(BattleInput::Move(Input::Stop)); }
    if !(FIRST..END).contains(&t) { return None; }
    let phase = t - FIRST + (i * 7 % 16) as u64;
    let round = phase as usize / 16;
    Some(match phase % 16 {
        0 => BattleInput::Move(Input::Direction { x: if phase % 32 == 0 { 32767 } else { -32767 }, y: 0 }),
        4 if i % 10 == 8 || i % 10 == 9 => BattleInput::Skill(16),
        6 => {
            let target = if i % 25 == 12 { round % 10 }
                else if i >= 2 && i % 4 < 2 { (round + i) % 2 }
                else { (i + 1 + 2 * round) % ids.len() };
            BattleInput::Attack(ids[target])
        }
        _ => return None,
    })
}

#[derive(Default)]
struct Stats {
    positions: Positions,
    delays: Vec<u64>,
    ages: Vec<u64>,
    gaps: Vec<u64>,
    queue: Vec<u64>,
    bytes: u64,
    wire: u64,
    dropped: u64,
    area: usize,
    healed: usize,
    focus: usize,
    controlled: usize,
    alerts: usize,
    reduced: usize,
    saved: u64,
}

fn quantile(values: &[u64], p: usize) -> u64 {
    values[(values.len() * p).div_ceil(100) - 1].div_ceil(1000)
}

fn run(hosts: usize, kbps: u64, paced: bool, datagrams: bool) -> Stats {
    run_policy(hosts, kbps, paced, datagrams, true)
}

fn run_policy(hosts: usize, kbps: u64, paced: bool, datagrams: bool, prioritize: bool) -> Stats {
    replay(hosts, kbps, paced, datagrams, prioritize, Encoding::Worker)
}

fn replay(hosts: usize, kbps: u64, paced: bool, datagrams: bool, prioritize: bool, encoding: Encoding) -> Stats {
    let mut pacer = TickPacer::new(50, 50);
    let n = 100 / hosts;
    let mut zones: Vec<_> = (0..hosts).map(|_| zone(n, (kbps * 88 / 100 / hosts as u64) as u32, datagrams, encoding)).collect();
    if !paced {
        for z in &mut zones { z.shard.visibility_mut().set_crowd_motion_pacing(false); }
    }
    if !prioritize {
        for z in &mut zones { z.shard.visibility_mut().set_combat_motion_priority(false); }
    }
    let mut times = vec![0];
    let mut stats = Stats::default();
    let mut samples = Vec::new();
    let mut wire = VecDeque::<(u64, usize, usize, Vec<u8>, bool)>::new();
    let (mut now, mut depart, mut arrival) = (0u64, 0u64, 0u64);
    // Include stalls in the wall-clock rate. Continue processing ACKs
    // and checking event delivery after the measurement window ends.
    let mut elapsed = 0;
    for t in 1..=END + 800 {
        let pause = matches!(t, 65 | 66 | 121 | 161);
        now += if pause { 200_000 } else { 50_000 };
        pacer.wake(now / 1000);
        times.push(now);
        let measuring = (FIRST..END).contains(&t);
        if measuring { elapsed += (now - times[t as usize - 1]) / 1000; }
        while wire.front().is_some_and(|p| p.0 <= now) {
            let (at, h, i, packet, lossy) = wire.pop_front().unwrap();
            let player = &mut zones[h].players[i];
            player.probe.receive(&packet);
            let old = player.client.movement().authority().map(|a| a.tick);
            let (updates, ack) = player.client.receive_coalesced(&packet, at).unwrap();
            if let Some(a) = player.client.movement().authority() {
                if old != Some(a.tick) && (FIRST..END).contains(&a.tick) {
                    stats.ages.push(at - times[a.tick as usize]);
                    if let Some(last) = player.last_owner.replace(at) {
                        stats.gaps.push(at - last);
                    }
                }
            }
            for update in updates {
                if let Update::Combat(batch) = update {
                    assert!(!lossy);
                    for event in batch.events {
                        loop {
                            let (expected, issued, required) = player.expected.pop_front().expect("extra event");
                            if expected == event {
                                if event.attacker == player.id || event.target == player.id {
                                    stats.delays.push(at - issued);
                                }
                                break;
                            }
                            assert!(!required, "missing or reordered {expected:?}, received {event:?}");
                        }
                    }
                }
            }
            if let Some(ack) = ack { player.acks.push_back((at + HALF_RTT, ack, lossy)); }
        }
        for z in &mut zones {
            let ids = z.players.iter().map(|p| p.id).collect::<Vec<_>>();
            stats.positions.measure(z, now, t, measuring);
            for (i, p) in z.players.iter_mut().enumerate() {
                let account = i as u64 + 1;
                while p.acks.front().is_some_and(|a| a.0 <= now) {
                    let (_, ack, lossy) = p.acks.pop_front().unwrap();
                    p.path.observe(&ack, lossy, now / 1000);
                    z.shard.process_client_packet(account, &ack, now / 1000).unwrap();
                }
                if let Some(action) = input(t, i, &ids) {
                    let seq = p.client.movement().sent_sequence() + 1;
                    let cmd = p.client.command_at(seq, action, now).unwrap();
                    p.client.commit(&cmd, now).unwrap();
                    z.shard.process_client_packet(account, &cmd, now / 1000).unwrap();
                }
            }
            // The worker control keeps the historical fixed compression and
            // pressure trace. Both negotiated runs see the same simulated work.
            let pressure = if encoding == Encoding::Worker { pause } else { pacer.health.under_pressure };
            let effort = match encoding {
                Encoding::Previous if pacer.defer_packing() => PackingEffort::Paused,
                Encoding::Joint => pacer.packing_effort(),
                _ => PackingEffort::Full,
            };
            z.meter.set_cpu_busy(pressure || (encoding == Encoding::Joint && effort != PackingEffort::Full));
            if z.meter.sample(now / 1000, z.submitted).is_some_and(|s| s != super::BandwidthState::Healthy) {
                stats.alerts += 1;
            }
            let health = z.meter.effective_health();
            if encoding != Encoding::Worker {
                z.packing.observe(&z.counters, now / 1000, z.submitted, health, effort);
            }
            let stride = health.coordinate_stride;
            if measuring && stride > 1 { stats.controlled += 1; }
            z.shard.set_coordinate_stride(stride);
            z.shard.set_motion_headroom(z.meter.motion_headroom());
            z.shard.set_motion_quality(z.meter.motion_quality());
            z.shard.set_tick_pressure(pressure);
        }
        // Advance the two independent simulations concurrently. Join before
        // charging bytes to keep the order at the shared bottleneck stable.
        if let [left, right] = zones.as_mut_slice() {
            std::thread::scope(|scope| {
                scope.spawn(|| left.shard.step_tick(t, now / 1000, 262144).unwrap());
                right.shard.step_tick(t, now / 1000, 262144).unwrap();
            });
        } else {
            zones[0].shard.step_tick(t, now / 1000, 262144).unwrap();
        }
        for z in &mut zones {
            let ids = z.players.iter().map(|p| p.id).collect::<Vec<_>>();
            z.meter.record_motion(n, z.shard.delayed_motion_players());
            assert_eq!(z.shard.player_count(), n);
            assert_eq!(z.shard.combat_fanout().0, n*n);
            for e in z.events.lock().unwrap().drain(..) {
                let source = ids.iter().position(|&id| id == e.attacker).unwrap();
                let area = source % 25 == 12;
                if matches!(e.kind, Hit {..} | WindupStarted {..} | ReflectedHit {..}) {
                    let recipient = ids.iter().position(|&id| id == e.target).unwrap();
                    z.players[recipient].probe.incoming_until[source] = t + 12;
                }
                if matches!(e.kind, Hit {..}) {
                    stats.area += usize::from(area && ids[..10].contains(&e.target));
                    stats.focus += usize::from(ids[..2].contains(&e.target));
                }
                stats.healed += usize::from(matches!(e.kind, Treatment { amount: 1.., .. }));
                for p in &mut z.players {
                    // May omit only ordinary public hits and basic starts.
                    // Match the rest by identity, original tick and exact payload.
                    let required = e.attacker == p.id || e.target == p.id || match e.kind {
                        WindupStarted {..} => area,
                        Hit {damage:1.., remaining:1..} => false,
                        _ => true,
                    };
                    p.expected.push_back((e, now, required));
                }
            }
        }

        // Three expensive turns, then moderately busy work during recovery.
        let cost = match t { 75..=77 => 44_000, 78..=140 => 28_000, _ => 5_000 };
        pacer.finish(now / 1000 + cost / 1000, cost);
        for offset in 0..100 {
            let slot = (offset + t as usize) % 100;
            let (h, i) = (slot % hosts, slot / hosts);
            let z = &mut zones[h];
            let p = &mut z.players[i];
            while let Ok(packet) = p.rx.try_recv() {
                let (reliable, datagram) = if datagrams {
                    let (parts, fallback) = p.path.split(packet, 1100, now / 1000).unwrap();
                    if fallback { p.packing.slow_path(now / 1000); }
                    (parts.reliable, parts.datagram)
                } else {
                    (Some(packet), None)
                };
                for (part, lossy) in [(reliable, false), (datagram, true)] {
                    let Some(packet) = part else { continue; };
                    let mut plan = p.packing.plan(&z.counters, now / 1000, &packet);
                    // Before the joint controller, pauses returned directly to full effort.
                    if encoding == Encoding::Previous {
                        plan.reduced = false;
                        if !packet.starts_with(b"ITB2") { plan.version = RecordPacking::Off; }
                    }
                    if measuring && plan.reduced && hosts == 1 && kbps == 5000 && datagrams {
                        samples.push(packet.clone());
                    }
                    let packet = if plan.version == RecordPacking::Off { packet } else {
                        let (out, saved) = crate::guard_session::SessionGuardContext::Plaintext
                            .prepare_edge_outbound_mode(packet, now / 1000, lossy, plan).unwrap();
                        z.counters.record(saved);
                        if measuring {
                            stats.reduced += usize::from(plan.reduced);
                            stats.saved += saved as u64;
                        }
                        out
                    };
                    // Budget a session envelope and a transport header for each
                    // segment. Even dropped datagrams consume link capacity.
                    let payload = packet.len() as u64 + 36;
                    let cost = payload + 28 * payload.div_ceil(1200);
                    z.submitted += payload;
                    if measuring { stats.bytes += payload; stats.wire += cost; }
                    depart = depart.max(now) + (cost * 8000).div_ceil(kbps);
                    let jitter = (t * 731 + slot as u64 * 113) % 15_000;
                    arrival = arrival.max(depart + HALF_RTT + jitter);
                    if lossy && measuring && ((t * 17 + slot as u64 * 11) % 10 == 0 || (90..=93).contains(&t)) {
                        stats.dropped += 1;
                    } else {
                        wire.push_back((arrival, h, i, packet, lossy));
                    }
                }
            }
        }
        if measuring { stats.queue.push(depart.saturating_sub(now)); }
        if t > END + 20 && wire.is_empty() && zones.iter().all(|z| {
            let health = z.meter.effective_health();
            health.coordinate_stride == 1 && !health.saturated && z.players.iter().all(|p| p.acks.is_empty())
        }) {
            break;
        }
        assert!(t < END + 800, "backlog or pressure did not clear");
    }
    if !samples.is_empty() { compare_efforts(&samples); }
    if encoding != Encoding::Worker {
        eprintln!("policy={encoding:?} zones={hosts} link={kbps} datagrams={datagrams} reduced={} saved={}", stats.reduced, stats.saved);
    }
    stats.positions.finish();
    let m = &stats.positions;
    let error95 = |v: &[u64]| v[(v.len() * 95).div_ceil(100) - 1];
    eprintln!("zones={hosts} link={kbps} priority={prioritize} paced={paced} datagrams={datagrams} targets={} incoming={} target_ms={} incoming_ms={} ordinary_ms={} target_units={} incoming_units={}",
        m.target.len(), m.incoming.len(), quantile(&m.target,95), quantile(&m.incoming,95),
        quantile(&m.ordinary,95), error95(&m.target_error), error95(&m.incoming_error));
    stats.ages.sort_unstable();
    stats.gaps.sort_unstable();
    stats.queue.sort_unstable();
    stats.delays.sort_unstable();
    let p = |percent| quantile(&stats.delays, percent);
    eprintln!("zones={hosts} link={kbps} priority={prioritize} paced={paced} datagrams={datagrams} owner_age_p99={} owner_gap_p99={} payload={} wire={} queue_p99={} peak={} personal={} p50={} p95={} p99={} max={} dropped={} area={} healed={} focus={} controlled={} alerts={}",
        quantile(&stats.ages,99),quantile(&stats.gaps,99),stats.bytes*8/elapsed,stats.wire*8/elapsed,quantile(&stats.queue,99),quantile(&stats.queue,100),
        stats.delays.len(),p(50),p(95),p(99),p(100),stats.dropped,stats.area,stats.healed,stats.focus,stats.controlled,stats.alerts);
    for z in &zones {
        for (i,p) in z.players.iter().enumerate() {
            assert_eq!(p.client.metadata().unwrap().received, p.client.movement().sent_sequence());
            assert_eq!(p.client.movement().authority().unwrap().position,
                z.shard.runtime().movement().view(i as u64 + 1).unwrap().position);
            assert!(!p.expected.iter().any(|e| e.2), "undelivered feedback");
            assert_eq!(p.client.vitals().len(), n);
            for state in p.client.vitals() {
                assert_eq!(state.health, Some(z.shard.runtime().movement().world().health(state.entity).unwrap()));
            }
        }
    }
    assert!(stats.area > 100 && stats.healed > 10 && stats.focus > 100);
    assert_eq!(stats.dropped > 0, datagrams);
    if datagrams { assert!(stats.controlled > 0); }
    stats
}

#[test]
fn mixed_combat() {
    for hosts in [1, 2] {
        let control = run_policy(hosts, 5000, true, true, false);
        let s = run(hosts, 5000, true, true);
        assert_eq!(s.delays.len(), control.delays.len());
        assert_eq!(s.positions.target.len(), control.positions.target.len());
        assert_eq!(s.positions.incoming.len(), control.positions.incoming.len());
        let p95 = |v: &[u64]| v[(v.len() * 95).div_ceil(100) - 1];
        assert!(p95(&s.positions.target) <= p95(&control.positions.target));
        assert!(p95(&s.positions.incoming) < p95(&control.positions.incoming));
        assert!(p95(&s.positions.target_error) < p95(&control.positions.target_error));
        assert!(p95(&s.positions.incoming_error) < p95(&control.positions.incoming_error));
        assert!(p95(&s.positions.ordinary) <= p95(&control.positions.ordinary));
        assert!(quantile(&s.delays, 99) <= quantile(&control.delays, 99));
        assert!(quantile(&s.queue, 100) <= 150);
        assert!(quantile(&s.delays, 99) <= 350);
        assert!(quantile(&s.ages, 99) <= 200);
        assert!(quantile(&s.gaps, 99) <= 550);
        assert_eq!(s.alerts, 0);
    }
}

#[test]
#[ignore = "long shared-link sweep including deliberately overloaded controls"]
fn mixed_link_profiles() {
    for hosts in [1, 2] {
        let original = run(hosts, 5000, false, true);
        let paced = run(hosts, 5000, true, true);
        assert_eq!(original.delays.len(), paced.delays.len());
        assert!(paced.wire < original.wire);
        if hosts == 1 {
            assert!(quantile(&paced.delays, 99) < quantile(&original.delays, 99));
        }
        for cap in [4000, 3000, 2000] {
            let control = run_policy(hosts, cap, true, true, false);
            let s = run(hosts, cap, true, true);
            assert_eq!(s.delays.len(), control.delays.len());
            if cap == 2000 {
                assert_eq!(s.wire, control.wire);
                assert_eq!(s.delays, control.delays);
            }
            assert_eq!(s.delays.len(), paced.delays.len());
            if cap >= 3000 {
                assert!(quantile(&s.delays, 99) < 400);
                assert!(quantile(&s.queue, 100) < 200);
            }
            if cap == 2000 {
                assert!(s.alerts > 0, "missing bandwidth warning");
                if hosts == 2 { assert!(quantile(&s.delays, 99) < 500); }
            }
        }
    }
}

#[test]
#[ignore = "compare ordered stream delivery with immediate and paced starts/stops"]
fn mixed_ordered_profiles() {
    for hosts in [1, 2] {
        for cap in [5000, 4000, 3000] {
            let original = run(hosts, cap, false, false);
            let control = run_policy(hosts, cap, true, false, false);
            let paced = run(hosts, cap, true, false);
            assert_eq!(paced.delays.len(), control.delays.len());
            assert_eq!(original.delays.len(), paced.delays.len());
            if cap == 3000 {
                assert!(quantile(&paced.delays, 99) < quantile(&original.delays, 99));
                assert!(paced.wire < original.wire);
            }
        }
    }
}

// Compare exactly the same frames. Elapsed time is diagnostic only: never
// turn host scheduling noise into a correctness assertion.
fn compare_efforts(samples: &[Vec<u8>]) {
    use crate::guard_session::SessionGuardContext;
    use infinite_protocol::bundle::PackingPlan;
    let mut times = [vec![], vec![]];
    let mut sizes = [0; 2];
    for i in 0..10 {
        for index in [i % 2, 1 - i % 2] {
            let plan = PackingPlan { version: RecordPacking::V2, reduced: index == 1 };
            let start = std::time::Instant::now();
            let bytes: usize = samples.iter().map(|packet| {
                let (wire, _) = SessionGuardContext::Plaintext
                    .prepare_edge_outbound_mode(packet.clone(), 0, false, plan).unwrap();
                std::hint::black_box(wire).len()
            }).sum();
            if i != 0 { times[index].push(start.elapsed().as_micros()); }
            sizes[index] = bytes;
        }
    }
    // This fixture has no profitable long-distance stride search. In
    // particular a rejected dense candidate must still try the prefix code.
    assert_eq!(sizes[0], sizes[1]);
    for t in &mut times { t.sort_unstable(); }
    eprintln!("reencode packets={} full_us={} reduced_us={} full_bytes={} reduced_bytes={}",
        samples.len(), times[0][4], times[1][4], sizes[0], sizes[1]);
}

#[test]
#[ignore = "negotiated packing with injected CPU load, shared egress and delayed ACKs"]
fn joint_profiles() {
    for hosts in [1, 2] {
        for cap in [5000, 4000, 3000, 2000] {
            for datagrams in [true, false] {
                let run = |mode| replay(hosts, cap, true, datagrams, true, mode);
                let old = run(Encoding::Previous);
                let new = run(Encoding::Joint);
                assert_eq!(new.delays.len(), old.delays.len());
                assert_eq!(old.reduced, 0);
                assert!(new.reduced > 0);
                assert!(new.saved > old.saved);
                if cap >= 4000 {
                    assert!(quantile(&new.delays, 99) <= 350);
                    assert!(quantile(&new.ages, 99) <= 200);
                }
                if cap <= 3000 {
                    assert!(new.wire < old.wire);
                    assert!(quantile(&new.delays, 99) <= quantile(&old.delays, 99));
                }
                if cap == 2000 {
                    assert!(new.alerts > 0);
                    assert!(quantile(&new.ages, 99) < quantile(&old.ages, 99));
                }
            }
        }
    }
}
