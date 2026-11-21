use infinite_core::*;use infinite_runtime::*;use std::{num::NonZeroU32,time::Instant};fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}fn p(x:i32,y:i32)->GridPosition{GridPosition{x,y}}fn t(id:u64)->ControlToken{ControlToken{id,epoch:1}}
fn main(){let mode=std::env::args().nth(1).unwrap_or("pierce".into());if mode.starts_with("geometry-"){geometry(&mode);return;}let count=32;let r=MovementRuntime::new(CollisionMap::new(p(0,0),n(128),n(128),n(256)).unwrap(),Config::default()).unwrap();let mut b=BattleRuntime::with_hit_capacity(r,128,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:128,..ChasePolicy::default()},8192).unwrap();let profile=TargetedAttack{skill:1,timing_ms:CadenceTiming{cooldown:2000,recovery:None},windup_ms:100,range:2000,damage:n(10),require_sight:true};let mut targets=vec![];
for i in 0..count{b.attach(t(i+1),p(1000,1000+i as i32*512),0,1000000,n(1000000),profile).unwrap();}
for i in 0..count{for (j,pos)in [p(1500,1000+i as i32*512),p(2000,1000+i as i32*512),p(2000,1100+i as i32*512)].into_iter().enumerate(){let token=t(1000+i*3+j as u64);let e=b.attach(token,pos,0,1000000,n(1000000),profile).unwrap();b.enable_components(token,ComponentScope::Nearby).unwrap();b.grant_shield(token,ShieldProfile::Absorb{capacity:n(1000000)},None).unwrap();b.set_area_target(e,1,i*3+j as u64).unwrap();targets.push(e);}}
let (pattern,volley,radius)=match mode.as_str(){"pierce"=>(ProjectileMode::Pierce,ProjectileVolley::default(),40),"burst"=>(ProjectileMode::First,ProjectileVolley::burst(3,100,3).unwrap(),48),"blast"=>(ProjectileMode::Explosion{radius:n(160)},ProjectileVolley::default(),40),_=>panic!("mode")};
for i in 0..count{b.bind_projectile_skill(t(i+1),AttackSkill{profile,area:None,resource_cost:0,physical:None},ProjectileRule{mode:pattern,volley,..ProjectileRule::single(n(2000),radius,1)}).unwrap();b.submit(t(i+1),1,BattleInput::Attack(targets[i as usize*3+1])).unwrap();}
let mut digest=2166136261u32;
let view=ViewRect{min:p(0,0),max:p(32000,32000)};let mut f=ComponentFrame::new(n(4096));
let mut senders:Vec<_>=(1..=4).map(|id|ComponentSender::new_with_definitions(id,None)).collect();let mut replicas:Vec<_>=(1..=4).map(ComponentReplica::new_with_definitions).collect();let(mut sim,mut projection,mut encode,mut decode,mut bytes,mut hits,mut absorbed)=(0u128,0u128,0u128,0u128,0usize,0usize,0u64);let mut steps=vec![];
for tick in 0..2400{b.clear_feedback();let at=Instant::now();b.step().unwrap();let elapsed=at.elapsed().as_nanos();if tick>=400{sim+=elapsed;steps.push(elapsed);}hits+=b.impacts().len();for h in b.impacts(){for v in [((h.tick.0-1)*50+u64::from(h.offset_micros/1000))as u32,h.target.index,h.outcome.health.before.current-h.outcome.health.after.current,h.outcome.absorbed]{digest=(digest^v).wrapping_mul(16777619);}}absorbed+=b.impacts().iter().map(|h|u64::from(h.outcome.absorbed)).sum::<u64>();let at=Instant::now();b.publish_components().unwrap();f.capture(b.movement().world()).unwrap();if tick>=400{projection+=at.elapsed().as_nanos();}for (s,r)in senders.iter_mut().zip(&mut replicas){let at=Instant::now();let packet=s.prepare(&f,view).unwrap().map(|p|p.to_vec());if tick>=400{encode+=at.elapsed().as_nanos();}if let Some(packet)=packet{let at=Instant::now();let ack=r.apply(&packet).unwrap().acknowledgement();if tick>=400{decode+=at.elapsed().as_nanos();bytes+=packet.len()+ack.len();}s.acknowledge_packet(&ack).unwrap();}}}
steps.sort();let hp:u64=targets.iter().map(|&e|u64::from(b.movement().world().health(e).unwrap().current)).sum();let memory=f.retained_payload_capacity_bytes()+senders.iter().map(|s|s.retained_payload_capacity_bytes()).sum::<usize>()+replicas.iter().map(|s|s.retained_payload_capacity_bytes()).sum::<usize>()+b.projectile_retained_bytes();println!("{{\"digest\":{},\"sim_us\":{},\"projection_us\":{},\"encode_us\":{},\"decode_us\":{},\"p95_sim_us\":{},\"bytes\":{},\"cache_bytes\":{},\"hits\":{},\"absorbed\":{},\"hp\":{}}}",digest,sim as f64/2000000.0,projection as f64/2000000.0,encode as f64/2000000.0,decode as f64/2000000.0,steps[1899]as f64/1000.0,bytes,memory,hits,absorbed,hp);}

// Shared query-only workload: excludes snapshot construction in all engines.
fn geometry(mode: &str) {
    let mut world = World::default();
    for i in 0..512 { world.spawn(p((i % 32) * 32, (i / 32) * 32)).unwrap(); }
    let mut frame = SpatialFrame::new(n(128));
    frame.capture(&world).unwrap();
    let context = CombatQueryContext::new(&frame, None);
    let mut output = Vec::new();
    let mut digest = 2166136261u32;
    let mut samples = Vec::new();
    for batch in 0..7 {
        let start = Instant::now();
        for i in 0..2000 {
            let y = (i % 16) * 32;
            let query = CombatSegmentQuery {
                sweep: SegmentSweep { from: p(0, y), to: p(1024, y), radius: 10, strict_ends: false },
                exclude: None, sight_origin: None,
            };
            let mut budget = CombatQueryBudget::new(u32::MAX);
            if mode == "geometry-pierce" {
                context.collect_segment(query, &mut budget, &mut output, |_| true).unwrap();
                for hit in &output { digest = (digest ^ hit.hit.entity.index).wrapping_mul(16777619); }
            } else {
                let hit = context.first_segment(query, &mut budget, |_| true).unwrap().unwrap();
                digest = (digest ^ hit.hit.entity.index).wrapping_mul(16777619);
            }
        }
        if batch > 0 { samples.push(start.elapsed().as_nanos()); }
    }
    samples.sort();
    println!("{{\"us_per_query\":{},\"digest\":{}}}", samples[3] as f64 / 2_000_000.0, digest);
}
