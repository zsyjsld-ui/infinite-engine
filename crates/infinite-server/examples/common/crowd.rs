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

use infinite_server::visibility::BossDamageRate;
use infinite_core::{CombatFeedback, CombatFeedbackKind};
use std::sync::{Arc,OnceLock};
type Rates=Arc<OnceLock<Vec<(EntityId,BossDamageRate)>>>;
struct Arena(RecordPacking,Rates);
impl BattleApplication for Arena {
    fn boss_damage_rates(&self)->&[(EntityId,BossDamageRate)] {
        self.1.get().map_or(&[],Vec::as_slice)
    }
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
    let mut trace = Trace::default();
    replay(count, groups, varied, stalls, packed, egress, first, &mut trace)
}

#[derive(Default)]
struct Trace {
    boss: bool,
    stationary:bool,
    interest:bool,
    hp_lag:u64,
    ic_frames:usize,
    budget_kbps:u32,
    uplink:u64,
    charge:bool,
    wire:u64,
    queue:Vec<u64>,
    timings:Vec<u128>,
    controlled_steps:usize,
    second_half:usize,
    crowd: Option<bool>,
    rate: Option<BossDamageRate>,
    stride: u8,
    events: Vec<Vec<(u64,CombatFeedback)>>,
    hp: Vec<(u64,u32)>,
    owners: Vec<EntityId>,
    target: Option<EntityId>,
}

fn replay(count:usize, groups:usize, varied:bool, stalls:bool, packed:RecordPacking,
    egress:Option<f64>,first:usize,trace:&mut Trace)->(u64,[usize;2]) {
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
    let rates=Rates::default();
    let mut shard = BattleWorldShard::from_spec(1, "arena", spec, Box::new(Arena(packed,rates.clone()))).unwrap();
    // Exercise the automatic path when the egress controller has
    // requested a slower cadence. Otherwise isolate the policy switch.
    if trace.stride == 1 && !(trace.rate.is_some() && trace.crowd==Some(false)) {
        shard.visibility_mut().set_crowd_mode(trace.crowd);
    }
    if trace.crowd.is_some() {
        shard.visibility_mut().set_observer_sampling(trace.interest);
        trace.events.resize_with(count,Vec::new);
    }
    if trace.stride>1 { shard.set_coordinate_stride(trace.stride); }
    if trace.boss {
        let boss=shard.runtime_mut().attach(ControlToken{id:10001,epoch:1},GridPosition{x:25000,y:14400},
            100,1_000_000,NonZeroU32::new(1_000_000).unwrap(),attack).unwrap();
        trace.target=Some(boss);
        if let Some(rate)=trace.rate {rates.set(vec![(boss,rate)]).unwrap();}
    }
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
    let mut link=infinite_server::EgressReplay::new(trace.budget_kbps);
    let mut emitted=0u64;
    let mut excess=0;
    let mut queued=0u64;
    let mut interval=1;
    let mut last_limited=0;
    let mut stale=if trace.interest {vec![vec![0u64;count];count]} else { Vec::new() };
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
                    0 if !trace.stationary => move_input(),
                    4 if phase == 1 && !trace.stationary => { controls += 1; BattleInput::Skill(3) }
                    6 if phase == 1 => BattleInput::Attack(trace.target.unwrap_or(ids[i ^ 1])),
                    _ => continue,
                };
                *sequence += 1;
                let cmd = client.command_at(*sequence, input, now * 1000).unwrap();
                client.commit(&cmd, now * 1000).unwrap();
                shard.process_client_packet(i as u64 + 1, &cmd, now).unwrap();
            }
        }
        // Finish with one identical full-rate drain step even when actors
        // continue their autoattacks after the measured interval.
        if tick==160 && trace.crowd.is_some() {shard.visibility_mut().set_crowd_mode(Some(false));}
        queued=queued.saturating_sub(trace.uplink*50);
        if trace.charge {link.set_excess(excess);}
        if trace.budget_kbps>0 && tick>=17 {
            let (health, headroom) = link.sample_motion(
                (tick-17)*50, emitted, count, shard.delayed_motion_players(),
            );
            interval=health.coordinate_stride;
            shard.set_motion_headroom(headroom);
            shard.set_motion_quality(link.motion_quality());
            if !headroom && link.motion_quality()==infinite_server::MotionQuality::Economy {
                last_limited=tick;
            }
            if (65..=144).contains(&tick) && interval>1 {trace.controlled_steps+=1;}
            shard.set_coordinate_stride(interval);
        }
        let start = Instant::now();
        let stats = shard.step_tick(tick, now, 65536).unwrap();
        let elapsed = start.elapsed().as_nanos();
        assert_eq!(stats.active_players, count, "tick {tick}");
        assert_eq!(shard.combat_fanout().0, count * (count / groups + usize::from(trace.boss)), "visibility at tick {tick}");
        let measured = (17..=144).contains(&tick);
        if measured { times[phase].push(elapsed); }
        if measured && phase==1 && trace.uplink!=0 {
            trace.timings.push(elapsed);
            trace.queue.push(queued.div_ceil(trace.uplink));
        }
        // A partial frame from the previous step can still be awaiting
        // the current ACK. Drain after delivery, without advancing the world.
        let drains=if tick==160 && trace.crowd.is_some() {2} else {0};
        for pass in 0..=drains {
        if pass>0 {
            let visibility=shard.visibility_mut();
            let mut budget=infinite_core::NetworkBudget{work:count*8,bytes:512*1024};
            for _ in 0..6 {visibility.poll(now,&mut budget).unwrap();}
            visibility.flush_coalesced();
        }
        for (i, (client, rx, _)) in clients.iter_mut().enumerate() {
            while let Ok(packet) = rx.try_recv() {
                if measured { total[phase] += packet.len(); }
                if measured {
                    emitted+=packet.len() as u64;
                    if trace.uplink!=0 {
                        // Match the session envelope in the mixed-link replay.
                        let sealed=packet.len()+36;
                        emitted+=36;
                        excess+=infinite_server::EgressReplay::websocket_excess(sealed);
                        let bits=infinite_server::EgressReplay::websocket_bytes(sealed)*8;
                        queued+=bits;
                        if phase==1 {trace.wire+=bits;}
                    }
                    if tick>=105 {trace.second_half+=packet.len();}
                }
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
                        Update::Combat(c) => {
                            if measured && phase==1 {trace.ic_frames+=1;}
                            delivered[i] += c.events.len();
                            if !trace.events.is_empty() {
                                trace.events[i].extend(c.events.into_iter().map(|e|(tick,e)));
                            }
                        }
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
            if pass<drains {continue;}
            if trace.interest && tick>64 {
                for (j,v) in client.vitals().iter().filter(|v|Some(v.entity)!=trace.target).enumerate() {
                    let actual=shard.runtime().movement().world().health(v.entity).unwrap();
                    let row=&mut stale[i][j];
                    if v.health==Some(actual) {*row=0;} else {
                        *row+=1;
                        trace.hp_lag=trace.hp_lag.max(*row);
                        // Only an unrelated HP change that actually crossed
                        // a limited slot can wait past the usual four steps.
                        let limited = last_limited > tick.saturating_sub(*row);
                        let deadline = if limited {12} else {4};
                        if (trace.boss || count>=48) && (trace.budget_kbps==0 || interval>1 || trace.rate.is_some() || limited) {
                            assert!(v.entity!=ids[i] && (trace.boss || v.entity!=ids[i^1]),
                                "outdated personal HP at step {tick}");
                        }
                        assert!(*row<=deadline && tick!=160, "stale HP at tick {tick} client {i} entity {j}, stale steps {row}, interval {interval}, actual {actual:?}, got {:?}",v.health);
                    }
                }
            }
            if let Some(target)=trace.target.filter(|_|i==0) {
                let hp=client.vitals().iter().find(|v|v.entity==target).unwrap().health.unwrap().current;
                if trace.hp.last().is_none_or(|v|v.1!=hp) {trace.hp.push((tick,hp));}
            }
        }
        }
    }
    trace.owners=ids;
    for (i, (client, _, sequence)) in clients.iter().enumerate() {
        assert_eq!(client.vitals().len(), count / groups+usize::from(trace.boss));
        if let Some(target)=trace.target {
            assert_eq!(client.vitals().iter().find(|v|v.entity==target).unwrap().health.unwrap(),
                shard.runtime().movement().world().health(target).unwrap());
        }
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

// Compare actual ordered feedback (including identity and simulation time)
// rather than packet bytes, since intentional grouping changes the frames.
#[allow(dead_code)]
pub fn compare(count:usize,egress:f64,interest:bool) {
    use BossDamageRate::*;
    for (boss,stationary) in [(false,false),(true,false),(true,true)] {
        let play=|enabled,rate:Option<BossDamageRate>,stride| {
            let budget_kbps=if stride==0 {(egress*880.0).round().max(1.0) as u32} else {0};
            let mut trace=Trace{boss,stationary,interest:interest && (enabled || rate.is_some()),
                budget_kbps,crowd:Some(enabled),rate,stride,..Default::default()};
            let (_,bytes)=replay(count,1,true,false,RecordPacking::V2,None,0,&mut trace);
            let changes=trace.hp.iter().filter(|(t,_)|(65..=144).contains(t)).count();
            let mode=if stride==0 {"feedback"} else if stride>1 || (!enabled && rate.is_some()) {"auto"} else if enabled {"on"} else {"off"};
            println!("players={count} boss={boss} stationary={stationary} crowd={mode} rate={rate:?} stride={stride} movement={:.3} skills={:.3} Mbps hp_updates={changes} last={:?}",
                bytes[0] as f64/300_000.0,bytes[1] as f64/500_000.0,trace.hp.last());
            if bytes[1] as f64/500_000.0 > egress*0.88 {
                println!("WARNING combat payload exceeds {:.3} Mbps target",egress*0.88);
            }
            trace
        };
        let original=play(false,None,1);
        for (enabled,stride) in [(false,1),(true,1),(true,6),(true,0)] {
            if stride==0 && !interest {continue;}
            if stationary && stride>1 {continue;}
            for rate in [None,Some(TwicePerSecond),Some(OncePerSecond)] {
                if stride==0 && boss && rate!=Some(TwicePerSecond) {continue;}
                if (!enabled && rate.is_none()) || (!boss && rate.is_some()) {continue;}
                let next=play(enabled,rate,stride);
                let mut urgent=0;
                let mut retained=0;
                let mut delay=0;
                let mut earlier=0;
                for (i,events) in original.events.iter().enumerate() {
                    let owner=original.owners[i];
                    let mut delivered=next.events[i].iter();
                    for &(tick,e) in events {
                        if rate.is_some() && Some(e.target)==original.target && e.attacker!=owner &&
                            matches!(e.kind,CombatFeedbackKind::Hit{damage:1..,remaining:1..}) {continue;}
                        // These inputs use only ordinary single-target autoattacks.
                        // Only unrelated public hits and starts may be summarized.
                        if next.interest && count+usize::from(boss)>=48
                            && e.attacker!=owner && e.target!=owner
                            && (boss || (e.attacker!=original.owners[i^1] && e.target!=original.owners[i^1]))
                            && matches!(e.kind,CombatFeedbackKind::Hit{damage:1..,remaining:1..}|CombatFeedbackKind::WindupStarted{..})
                            && delivered.as_slice().first().is_none_or(|(_,got)|*got!=e) {continue;}
                        let &(at,got)=delivered.next().expect("missing event");
                        assert_eq!(got,e);
                        retained+=1;
                        if e.attacker==owner || e.target==owner {
                            urgent+=1;
                            assert!(at<=tick,"personal feedback delayed from {tick} to {at}: {e:?}");
                            earlier+=usize::from(at<tick);
                        }
                        assert!(at<=tick+2,"observer feedback delayed");
                        delay=delay.max(at.saturating_sub(tick));
                    }
                    assert!(delivered.next().is_none());
                }
                assert!(urgent>0);
                if interest {println!("health_lag_ms={} combat_frames={} controlled_steps={} last_two_seconds={:.3}",
                    next.hp_lag*50,next.ic_frames,next.controlled_steps,next.second_half as f64/250_000.0);}
                if boss {assert!(next.hp.last().unwrap().1<1_000_000);}
                assert_eq!(original.hp.last().map(|row|row.1),next.hp.last().map(|row|row.1));
                if let Some(rate)=rate {
                    let period=if rate==TwicePerSecond {10} else {20};
                    assert!(next.hp.len()>1 && next.hp.windows(2).all(|p|p[1].0-p[0].0>=period));
                }
                println!("ordered={retained} personal={urgent} earlier={earlier} max_extra_ms={}",delay*50);
            }
        }
    }
}

/// Replay the live controller with the same movement, attacks and buff timing.
/// The witness is a sealed WebSocket estimate, not a link speed measurement.
#[allow(dead_code)]
pub fn budgeted(count: usize, budget_kbps: u32, uplink_kbps: u32, boss: bool) -> (u64,u64,u64) {
    let mut t=Trace {
        boss, interest:true, charge:true, crowd:Some(true),
        rate:boss.then_some(BossDamageRate::TwicePerSecond),
        budget_kbps, uplink:u64::from(uplink_kbps.max(1)), ..Default::default()
    };
    let (_,bytes)=replay(count,1,true,false,RecordPacking::V2,None,0,&mut t);
    t.queue.sort_unstable();
    ((bytes[1] as u64*8).div_ceil(4000),t.wire.div_ceil(4000),t.queue[75])
}

/// Compare sealed payload and WSS-aware control with the same game inputs.
/// Queue samples are outstanding service time just before each tick.
#[allow(dead_code)]
pub fn uplink(count:usize,mbps:f64) {
    for (scenario,boss,stationary) in [("pvp",false,false),("raid",true,false),("static",true,true)] {
        let mut reference=None;
        for charge in [false,true] {
            let mut t=Trace {
                boss, stationary, interest:true, charge, crowd:Some(true),
                rate:boss.then_some(BossDamageRate::TwicePerSecond),
                budget_kbps:(mbps*880.0) as u32, uplink:(mbps*1000.0) as u64, ..Default::default()
            };
            replay(count,1,true,false,RecordPacking::V2,None,0,&mut t);
            let personal=t.events.iter().zip(&t.owners).map(|(events,id)|
                events.iter().filter(|(_,e)| e.attacker==*id || e.target==*id)
                    .copied().collect::<Vec<_>>()).collect::<Vec<_>>();
            let original=reference.get_or_insert_with(||personal.clone());
            for (a,b) in original.iter().zip(&personal) {
                assert_eq!(a.len(),b.len());
                for ((before,event),(after,got)) in a.iter().zip(b) {
                    assert_eq!(event,got);
                    assert!(after<=before,"personal feedback delayed from {before} to {after}");
                }
            }
            t.queue.sort_unstable();
            t.timings.sort_unstable();
            println!("scenario={scenario} players={count} charge={charge} wire_kbps={} queue_p95_ms={} queue_peak_ms={} tick_p95_us={} tick_max_us={} personal={} hp_lag_ms={}",
                t.wire/4000,t.queue[75],t.queue[79],t.timings[75]/1000,t.timings[79]/1000,
                personal.iter().map(Vec::len).sum::<usize>(),t.hp_lag*50);
        }
    }
}
