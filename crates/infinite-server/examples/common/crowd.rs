//! Synthetic shard tick, real battle replicas, no sockets, sleeping or game assets.
use infinite_client::battle::{BattleClient, Update};
use infinite_core::{BuffModifiers, CadenceTiming, EntityId, GridPosition};
use infinite_protocol::{asset::MapAsset, bundle::RecordPacking};
use infinite_runtime::{BattleInput, BattleRuntime, BattleSkill, BuffSkill, ControlToken, Input};
use infinite_server::{
    WorldShardSpec,
    battle_application::{BattleApplication, OwnerProjection},
    world_worker_pool::{BattleWorldShard, ManagedWorldShard},
};
use std::{num::NonZeroU32, time::Instant};
use tokio::sync::mpsc;

struct Arena(RecordPacking);
impl BattleApplication for Arena {
    fn record_packing(&self, _: u64, _: ControlToken) -> RecordPacking { self.0 }
    fn can_spawn(&self, _: usize) -> bool { true }
    fn born(&mut self, _: &[EntityId]) -> Result<(), String> { Ok(()) }
    fn joined(&mut self, _: u64, _: EntityId) -> Result<(), String> { Ok(()) }
    fn observe(&mut self, _: &BattleRuntime) -> Result<(), String> { Ok(()) }
    fn projections(&self) -> &[OwnerProjection] { &[] }
}

/// Run the same workload for standalone diagnostics and deployment checks.
/// The optional uplink enables verbose console output. Return the decoded
/// digest and the actual application payload in kbps over the skill phase.
pub fn run(count: usize, groups: usize, varied: bool, stalls: bool, packed: RecordPacking, egress: Option<f64>) -> (u64, u64) {
    let (digest, total) = measure(count, groups, varied, stalls, packed, egress, 0);
    (digest, (total[1] as u64 * 8).div_ceil(80 * 50))
}

// Keep each player's attributes and action timing when replaying the
// second half of a crowd on an independent shard.
pub fn measure(count: usize, groups: usize, varied: bool, stalls: bool, packed: RecordPacking,
    egress: Option<f64>, first: usize) -> (u64, [usize; 2]) {
    assert!(count > 0 && count % (2 * groups) == 0 && first % 2 == 0);
    let mut bytes = b"IPACKMAP-V1:arena\0".to_vec();
    for value in [1024u32, 128, 256, 0] { bytes.extend_from_slice(&value.to_le_bytes()); }
    let map = || MapAsset::decode(&bytes).unwrap();
    let mut spec = WorldShardSpec::new(map());
    spec.autonomy = None;
    let mut attack = spec.default_attack;
    attack.timing_ms.cooldown = 300;
    attack.windup_ms = 100;
    attack.range = 8192;
    let mut shard = BattleWorldShard::from_spec(1, "arena", spec, Box::new(Arena(packed))).unwrap();
    shard.set_worker_coalesce(true);
    let mut clients = Vec::new();
    let mut ids = Vec::new();
    let mut modifiers = BuffModifiers::default();
    modifiers.flat[0] = 1;
    for i in 0..count {
        let account = i as u64 + 1;
        let token = ControlToken { id: account, epoch: 1 };
        let (tx, rx) = mpsc::channel(32);
        let p = GridPosition {
            x: 24000 + (i / (count / groups)) as i32 * 48000 + ((first + i) % 16) as i32 * 128,
            y: 14000 + ((first + i) / 16) as i32 * 128,
        };
        let variation = if varied { ((first + i) * 7919 % 997) as u32 } else { 0 };
        attack.damage = NonZeroU32::new(10 + variation % 89).unwrap();
        attack.timing_ms.cooldown = 300 + variation % 140;
        attack.windup_ms = 100 + variation % 70;
        let hp = NonZeroU32::new(50000 + variation).unwrap();
        let (id, _, _) = shard.attach_player(account, token, p, 1600 + variation as u16, hp, attack, tx).unwrap();
        shard.runtime_mut().grant_skill(token, BattleSkill::Buff(BuffSkill {
            id: 3, timing_ms: CadenceTiming { cooldown: 200, recovery: None },
            resource_cost: 1, duration_ms: NonZeroU32::new(350).unwrap(), modifiers,
        })).unwrap();
        let mut client = BattleClient::new(map());
        client.receive(&shard.build_welcome_frame(account, 1).unwrap(), 0).unwrap();
        clients.push((client, rx, 0u64));
        ids.push(id);
    }

    let mut now = 0;
    let mut times = [Vec::new(), Vec::new()];
    let mut delivered = vec![0; count];
    let mut total = [0usize; 2];
    let mut by_channel = [[0usize; 4]; 2];
    let mut digest = 0u64;
    let mut delayed_acks: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut controls = 0;
    for tick in 1..=160u64 {
        // Advance the wall clock without inventing extra simulation steps.
        now += if stalls && matches!(tick, 42 | 85 | 125) { 250 } else { 50 };
        if !delayed_acks.is_empty() && matches!(tick, 44 | 87 | 127) {
            for (account, ack) in delayed_acks.drain(..) {
                shard.process_client_packet(account, &ack, now).unwrap();
            }
        }
        let defer = stalls && matches!(tick, 41..=43 | 84..=86 | 124..=126);
        let phase = usize::from(tick > 64);
        if (17..=144).contains(&tick) {
            for (i, (client, _, sequence)) in clients.iter_mut().enumerate() {
                let slot = if varied { ((first + i) as u64 / 2 * 7) % 16 } else { 0 };
                let offset = (tick - 17 + slot) % 16;
                let move_input = || BattleInput::Move(Input::Direction {
                    x: if (tick - 17 + slot) % 32 < 16 { 32767 } else { -32767 }, y: 0,
                });
                let input = match offset {
                    0 => move_input(),
                    4 if phase == 1 => { controls += 1; BattleInput::Skill(3) }
                    6 if phase == 1 => BattleInput::Attack(ids[i ^ 1]),
                    _ => continue,
                };
                *sequence += 1;
                let cmd = client.command_at(*sequence, input, now * 1000).unwrap();
                client.commit(&cmd, now * 1000).unwrap();
                shard.process_client_packet(i as u64 + 1, &cmd, now).unwrap();
            }
        }
        let start = Instant::now();
        let stats = shard.step_tick(tick, now, 65536).unwrap();
        let elapsed = start.elapsed().as_nanos();
        assert_eq!(stats.active_players, count, "tick {tick}");
        assert_eq!(shard.combat_fanout().0, count * (count / groups), "visibility at tick {tick}");
        let measured = (17..=144).contains(&tick);
        if measured { times[phase].push(elapsed); }
        for (i, (client, rx, _)) in clients.iter_mut().enumerate() {
            while let Ok(packet) = rx.try_recv() {
                if measured { total[phase] += packet.len(); }
                use infinite_protocol::bundle::{visit_coalesced_subframes, BundleError};
                visit_coalesced_subframes::<BundleError, _>(&packet, |frame| {
                    digest = digest.rotate_left(9) ^ frame.len() as u64;
                    for &b in frame { digest = digest.wrapping_mul(31).wrapping_add(u64::from(b)); }
                    if measured {
                        let channel = match &frame[..2] {
                            b"IS" => 0, b"IC" => 1, b"IP" => 2, _ => 3,
                        };
                        by_channel[phase][channel] += frame.len();
                    }
                    Ok(())
                }).unwrap();
                let (updates, ack) = client.receive_coalesced(&packet, now * 1000).unwrap();
                for update in updates {
                    match update {
                        Update::Combat(c) => delivered[i] += c.events.len(),
                        Update::Rejected { reason, .. } => panic!("input rejected {reason}"),
                        _ => {}
                    }
                }
                if let Some(ack) = ack {
                    let account = i as u64 + 1;
                    if defer { delayed_acks.push((account, ack)); }
                    else { shard.process_client_packet(account, &ack, now).unwrap(); }
                }
            }
        }
    }
    for (i, (client, _, sequence)) in clients.iter().enumerate() {
        assert_eq!(client.vitals().len(), count / groups);
        assert_eq!(client.metadata().unwrap().received, *sequence);
        assert_eq!(client.movement().authority().unwrap().position,
            shard.runtime().movement().view(i as u64 + 1).unwrap().position);
        assert!(delivered[i] > 0);
    }
    assert!(delayed_acks.is_empty());
    assert_eq!([times[0].len(), times[1].len()], [48, 80]);
    let Some(egress) = egress else { return (digest, total); };
    for (phase, samples) in times.iter_mut().enumerate() {
        samples.sort_unstable();
        let p = |n| samples[(samples.len() * n + 99) / 100 - 1] as f64 / 1e6;
        let mbps = total[phase] as f64 * 8.0 / (samples.len() as f64 * 50_000.0);
        println!("players={count} groups={groups} stalls={stalls} packing={packed:?} phase={} p50_ms={:.3} p95_ms={:.3} max_ms={:.3} bytes={} mbps={mbps:.2} raw_channels={:?}",
            ["movement", "skills"][phase], p(50), p(95), p(100), total[phase], by_channel[phase]);
        if mbps > 0.88 * egress {
            println!("WARNING payload exceeds {:.2} Mbps target at 12% reserve. Test smaller groups or more bandwidth.", 0.88 * egress);
        }
    }
    println!("skill_inputs={controls} events={} digest={digest:016x}", delivered.iter().sum::<usize>());
    (digest, total)
}
