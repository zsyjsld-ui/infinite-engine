//! Runtime cost of a selected area after a lethal/nonlethal reflection.
//! Setup, full outcome validation and wire measurement are outside step timing.
use infinite_core::*;use infinite_runtime::*;use std::{num::NonZeroU32,time::Instant};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn t(id:u64)->ControlToken{ControlToken{id,epoch:1}}
struct Rules{percent:u32}
impl InteractionPolicy for Rules{
 fn permits(&self,w:&World,i:Interaction)->bool{w.health(i.source).is_ok_and(|h|!h.is_depleted())&&w.health(i.target).is_ok_and(|h|!h.is_depleted())}
 fn may_reflect(&self)->bool{self.percent!=0}
 fn reflected_damage(&self,_:&World,_:Interaction,d:DamageOutcome)->u32{(d.health.before.current-d.health.after.current)*self.percent/100}
}
fn main(){
 let lethal=std::env::args().nth(1).as_deref()==Some("lethal");let mut rules=Rules{percent:if lethal{200}else{0}};let mut samples=vec![];let(mut elapsed,mut bytes,mut cancels,mut digest)=(0u128,0u64,0u64,0u64);
 for iteration in 0..3200{
  let movement=MovementRuntime::new(CollisionMap::new(GridPosition::default(),n(32),n(32),n(256)).unwrap(),Config::default()).unwrap();
  let mut b=BattleRuntime::with_hit_capacity(movement,17,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:17,..ChasePolicy::default()},64).unwrap();
  let profile=TargetedAttack{skill:1,timing_ms:CadenceTiming{cooldown:1000,recovery:None},windup_ms:37,range:3000,damage:n(60),require_sight:false};let mut ids=vec![];
  for id in 1..=17{let e=b.attach(t(id),GridPosition{x:1000+id as i32*80,y:1000},0,100,n(100),profile).unwrap();if id>1{b.set_area_target(e,1,id).unwrap();}ids.push(e);}
  let attack=AttackSkill{profile,area:Some(AreaRule{shape:AreaShape::Circle,target_mask:1,scale_per_mille:[1000;4],overlap_direction:GridPosition{x:1,y:0}}),resource_cost:0,physical:None};b.grant_skill(t(1),BattleSkill::Attack(attack)).unwrap();b.bind_skill(t(1),attack).unwrap();b.submit_with_policy(t(1),1,BattleInput::Attack(ids[1]),&mut rules).unwrap();b.clear_feedback();
  let start=Instant::now();b.step_with_policy(&mut rules).unwrap();let duration=start.elapsed().as_nanos();
  assert_eq!(b.impacts().len(),if lethal{1}else{16});for(i,&e)in ids.iter().enumerate(){let expected=if i==0{if lethal{0}else{100}}else if i==1||!lethal{40}else{100};assert_eq!(b.movement().world().health(e).unwrap().current,expected);}
  if lethal{assert_eq!(b.view(1).unwrap().phase,BattlePhase::Dead);assert!(b.view(1).unwrap().target.is_none());}
  let bad=b.timeline().iter().filter(|e|e.attacker==ids[0]&&matches!(e.kind,CombatFeedbackKind::WindupCancelled{..})).count();
  let mut f=CombatFrame::new_milliseconds(n(512));b.capture_combat(&mut f).unwrap();let mut s=CombatSyncSender::new_reactions_milliseconds(1,CombatSyncConfig::default()).unwrap();s.observe(&f,ViewRect{min:GridPosition::default(),max:GridPosition{x:8000,y:8000}}).unwrap();let packet=s.prepare().unwrap().unwrap();let mut replica=CombatReplica::new_reactions_milliseconds(1);replica.apply(packet).unwrap();assert_eq!(replica.drain_feedback().collect::<Vec<_>>(),b.timeline());
  if iteration>=200{elapsed+=duration;bytes+=packet.len()as u64+20;cancels+=bad as u64;for &e in &ids{digest+=u64::from(b.movement().world().health(e).unwrap().current);}if (iteration-199)%100==0{samples.push((elapsed,bytes,cancels));(elapsed,bytes,cancels)=(0,0,0);}}
 }
 print!("{{\"lethal\":{lethal},\"warmup_casts\":200,\"casts_per_sample\":100,\"targets\":16,\"digest\":{digest},\"samples\":[");for(i,(ns,bytes,cancels))in samples.iter().enumerate(){if i>0{print!(",");}print!("{{\"step_ns\":{ns},\"bytes_with_ack\":{bytes},\"cancels\":{cancels}}}");}println!("]}}");
}
