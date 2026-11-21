use infinite_core::*;
use infinite_runtime::*;
use std::{cell::Cell,num::{NonZeroU16,NonZeroU32}};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn t(id:u64)->ControlToken{ControlToken{id,epoch:1}}
fn p(x:i32)->GridPosition{GridPosition{x,y:1000}}
fn profile()->TargetedAttack{TargetedAttack{skill:7,timing_ms:CadenceTiming{cooldown:4000,recovery:None},windup_ms:87,range:3000,damage:n(100),require_sight:true}}
fn setup(hp:u32)->(BattleRuntime,Vec<EntityId>){
 let r=MovementRuntime::new(CollisionMap::new(p(0),n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();
 let mut b=BattleRuntime::with_hit_capacity(r,4,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:4,..ChasePolicy::default()},64).unwrap();let mut ids=vec![];
 for(i,x)in [1000,1500,2000,2100].into_iter().enumerate(){let token=t(i as u64+1);let e=b.attach(token,p(x),3200,hp,n(hp),profile()).unwrap();b.configure_resource(token,100,100).unwrap();b.enable_components(token,ComponentScope::Nearby).unwrap();if i>0{b.set_area_target(e,1,i as u64).unwrap();}ids.push(e);}(b,ids)
}
#[derive(Default)]struct Rules{reject:bool,half_before:Option<u64>,reflect_percent:u32,calls:Cell<u32>,commits:usize,committed_log:Vec<(EntityId,EntityId,bool)>}
impl InteractionPolicy for Rules{
 fn permits(&self,w:&World,i:Interaction)->bool{w.health(i.source).is_ok_and(|h|!h.is_depleted())&&w.health(i.target).is_ok_and(|h|!h.is_depleted())}
 fn may_reflect(&self)->bool{self.reflect_percent!=0}
 fn prepare_damage(&self,_:&World,i:Interaction,amount:NonZeroU32)->Result<NonZeroU32,DamageRuleRejected>{if self.reject{return Err(DamageRuleRejected);}let half=matches!(i.time,InteractionTime::Milliseconds(at) if self.half_before.is_some_and(|until|at<until));Ok(n(if half{(amount.get()/2).max(1)}else{amount.get()}))}
 fn reflected_damage(&self,_:&World,i:Interaction,h:DamageOutcome)->u32{assert!(!matches!(i.kind,InteractionKind::Periodic{..}));self.calls.set(self.calls.get()+1);(h.health.before.current-h.health.after.current)*self.reflect_percent/100}
 fn committed(&mut self,_:&World,i:Interaction,o:InteractionOutcome){self.commits+=1;let depleted=matches!(o,InteractionOutcome::Damage(d) if d.health.depleted());self.committed_log.push((i.source,i.target,depleted));}
}
fn hp(b:&BattleRuntime,e:EntityId)->u32{b.movement().world().health(e).unwrap().current}
fn step(b:&mut BattleRuntime,r:&mut Rules,count:usize){for _ in 0..count{b.clear_feedback();b.step_with_policy(r).unwrap();}}

#[test]fn lethal_exchange_emits_both_hits_before_cancellation_and_retires_both_intents(){
 let(mut b,e)=setup(100);let mut r=Rules{reflect_percent:100,..Rules::default()};
 b.submit_with_policy(t(1),1,BattleInput::Attack(e[1]),&mut r).unwrap();b.submit_with_policy(t(2),1,BattleInput::Attack(e[0]),&mut r).unwrap();step(&mut b,&mut r,2);
 let events=b.timeline();assert!(matches!(events[0].kind,CombatFeedbackKind::Hit{damage:100,remaining:0}));assert_eq!((events[0].attacker,events[0].target),(e[0],e[1]));assert!(matches!(events[1].kind,CombatFeedbackKind::ReflectedHit{damage:100,remaining:0}));assert_eq!((events[1].attacker,events[1].target),(e[1],e[0]));
 assert!(events[2..].iter().any(|e|matches!(e.kind,CombatFeedbackKind::WindupCancelled{..})));assert_eq!(b.impacts().len(),1);assert!(b.impacts()[0].reflected.is_some());assert_eq!((r.calls.get(),r.commits),(1,2));
 assert_eq!(r.committed_log,vec![(e[0],e[1],true),(e[1],e[0],true)]);
 for id in [1,2]{let v=b.view(id).unwrap();assert_eq!(v.phase,BattlePhase::Dead);assert!(v.target.is_none());}let positions=[b.movement().view(1).unwrap().position,b.movement().view(2).unwrap().position];step(&mut b,&mut r,3);assert!(b.impacts().is_empty());assert_eq!([b.movement().view(1).unwrap().position,b.movement().view(2).unwrap().position],positions);
}
#[test]fn source_reflection_death_prevents_remaining_area_hits_and_hit_control(){
 let(mut b,e)=setup(100);let mut r=Rules{reflect_percent:200,..Rules::default()};let attack=AttackSkill{profile:TargetedAttack{damage:n(60),..profile()},area:Some(AreaRule{shape:AreaShape::Circle,target_mask:1,scale_per_mille:[1000;4],overlap_direction:GridPosition{x:1,y:0}}),resource_cost:0,physical:None};
 b.grant_skill(t(1),BattleSkill::Attack(attack)).unwrap();b.bind_skill(t(1),attack).unwrap();b.bind_hit_control(t(1),7,HitControl{spec:ControlSpec{kind:ControlKind::Stun,duration_ms:n(1000),move_bps:0},interruption:ControlInterruption::Pending}).unwrap();b.submit_with_policy(t(1),1,BattleInput::Attack(e[1]),&mut r).unwrap();step(&mut b,&mut r,2);
 assert_eq!(r.commits,2);assert_eq!(r.committed_log,vec![(e[0],e[1],false),(e[1],e[0],true)]);assert_eq!(hp(&b,e[0]),0);assert_eq!(hp(&b,e[1]),40);assert_eq!(hp(&b,e[2]),100);assert_eq!(hp(&b,e[3]),100);assert!(b.hit_control_feedback().is_empty());assert_eq!(b.view(1).unwrap().phase,BattlePhase::Dead);
 // This cast already released. The source's death ends it once; untouched
 // area candidates must not each masquerade as another cancelled windup.
 assert!(!b.timeline().iter().any(|event|event.attacker==e[0]&&matches!(event.kind,CombatFeedbackKind::WindupCancelled{..})),"released cast emitted cancellations: {:?}",b.timeline());
}
#[test]fn source_reflection_death_prevents_later_player_projectile_members(){
 for mode in [ProjectileMode::Pierce,ProjectileMode::Explosion{radius:n(800)}]{
  let(mut b,e)=setup(100);let mut r=Rules{reflect_percent:200,..Rules::default()};b.bind_projectile_skill(t(1),AttackSkill{profile:TargetedAttack{damage:n(60),..profile()},area:None,resource_cost:0,physical:None},ProjectileRule{mode,volley:ProjectileVolley::burst(3,100,2).unwrap(),..ProjectileRule::single(n(1000),10,1)}).unwrap();b.submit_with_policy(t(1),1,BattleInput::Attack(e[2]),&mut r).unwrap();
  for _ in 0..35{step(&mut b,&mut r,1);}assert_eq!((r.calls.get(),r.commits),(1,2));assert_eq!(hp(&b,e[0]),0);assert_eq!(e[1..].iter().filter(|&&id|hp(&b,id)<100).count(),1);
 }
}
#[test]fn surviving_and_fully_absorbed_reactions_keep_remaining_area_targets(){
 for shielded in [false,true]{
  let(mut b,e)=setup(100);let mut r=Rules{reflect_percent:if shielded{100}else{25},..Rules::default()};
  if shielded{b.grant_shield(t(1),ShieldProfile::Absorb{capacity:n(200)},None).unwrap();}
  let attack=AttackSkill{profile:TargetedAttack{damage:n(40),..profile()},area:Some(AreaRule{shape:AreaShape::Circle,target_mask:1,scale_per_mille:[1000;4],overlap_direction:GridPosition{x:1,y:0}}),resource_cost:0,physical:None};b.grant_skill(t(1),BattleSkill::Attack(attack)).unwrap();b.bind_skill(t(1),attack).unwrap();b.submit_with_policy(t(1),1,BattleInput::Attack(e[1]),&mut r).unwrap();step(&mut b,&mut r,2);
  assert_eq!(r.commits,6);assert_eq!(b.impacts().len(),3);assert_eq!(hp(&b,e[0]),if shielded{100}else{70});assert!(e[1..].iter().all(|&e|hp(&b,e)==60));assert_eq!(b.timeline().iter().filter(|e|matches!(e.kind,CombatFeedbackKind::ReflectedHit{..})).count(),3);assert!(!b.timeline().iter().any(|e|matches!(e.kind,CombatFeedbackKind::WindupCancelled{..})));
 }
}
#[test]fn each_periodic_pulse_uses_its_deadline_and_raw_amount_without_reflection(){
 let(mut b,e)=setup(200);let mut r=Rules{half_before:Some(50),reflect_percent:100,..Rules::default()};b.apply_periodic(PeriodicEffect{source:e[0],target:e[1],key:10,kind:PeriodicKind::Damage,amount:n(20),first_delay:20,interval:NonZeroU16::new(50).unwrap(),pulses:NonZeroU16::new(3).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap();step(&mut b,&mut r,3);assert_eq!(hp(&b,e[1]),150);assert_eq!(hp(&b,e[0]),200);assert_eq!((r.calls.get(),r.commits),(0,3));
}
#[test]fn rejected_damage_plan_never_consumes_shields_or_commits_and_denied_dot_ends(){
 let(mut b,e)=setup(200);let mut r=Rules{reject:true,reflect_percent:100,..Rules::default()};b.grant_shield(t(2),ShieldProfile::Absorb{capacity:n(70)},None).unwrap();b.submit_with_policy(t(1),1,BattleInput::Attack(e[1]),&mut r).unwrap();step(&mut b,&mut r,2);assert_eq!(hp(&b,e[1]),200);assert_eq!((r.calls.get(),r.commits),(0,0));assert!(b.impacts().is_empty());assert!(matches!(b.movement().world().shield(e[1]).unwrap().unwrap().profile,ShieldProfile::Absorb{capacity} if capacity.get()==70));
 let dot=b.apply_periodic(PeriodicEffect{source:e[0],target:e[1],key:10,kind:PeriodicKind::Damage,amount:n(20),first_delay:1,interval:NonZeroU16::new(50).unwrap(),pulses:NonZeroU16::new(3).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap();step(&mut b,&mut r,1);assert!(b.movement().world().effect_state(dot.id).is_err());assert_eq!(hp(&b,e[1]),200);assert_eq!(r.commits,0);
}
#[test]fn reflection_mana_changes_are_published_even_when_reflected_hp_damage_is_zero(){
 let(mut b,e)=setup(200);let mut r=Rules{reflect_percent:100,..Rules::default()};b.grant_shield(t(1),ShieldProfile::Mana{numerator:NonZeroU16::new(1).unwrap(),denominator:NonZeroU16::new(2).unwrap(),minimum_resource:n(1)},None).unwrap();b.publish_components().unwrap();b.submit_with_policy(t(1),1,BattleInput::Attack(e[1]),&mut r).unwrap();step(&mut b,&mut r,2);assert_eq!(hp(&b,e[0]),200);assert_eq!(b.movement().world().resource(e[0]).unwrap().current,50);assert!(matches!(b.timeline()[1].kind,CombatFeedbackKind::ReflectedHit{damage:0,remaining:200}));assert!(b.publish_components().unwrap()>0);
 let fields=b.movement().world().components(e[0]).unwrap().iter().find(|c|c.key.kind==ComponentKind::Attributes&&c.key.instance==1).unwrap().fields;assert_eq!(fields,ComponentFields::from_words(&[1,50,100]).unwrap());
}
#[test]fn full_exchange_log_rejects_before_either_health_changes_and_reflection_stops_subframe_motion(){
 let mut m=MovementRuntime::new(CollisionMap::new(GridPosition::default(),n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();let a=m.attach(t(1),p(1000),3200).unwrap();let b=m.attach(t(2),p(1300),3200).unwrap();for token in [t(1),t(2)]{m.configure_health(token,100,n(100)).unwrap();}let mut r=Rules{reflect_percent:100,..Rules::default()};let mut log=ImpactLog::new(1).unwrap();let hit=Impact{attacker:t(1),target:b,range:2000,damage:n(100),require_sight:false};m.submit(t(1),1,Input::Direction{x:32767,y:0}).unwrap();m.submit(t(2),1,Input::Direction{x:32767,y:0}).unwrap();
 m.step_with(|frame|{frame.advance_to(37_000).unwrap();frame.apply_impact_with_policy(hit,7,&mut log,&mut r).unwrap();assert!(matches!(frame.apply_impact_with_policy(hit,7,&mut log,&mut r),Err(ImpactError::Full)));}).unwrap();assert_eq!((m.world().health(a).unwrap().current,m.world().health(b).unwrap().current),(0,0));assert_eq!((m.view(1).unwrap().position.x,m.view(2).unwrap().position.x),(1118,1418));assert_eq!(r.calls.get(),1);assert_eq!(log.events().len(),1);
}
#[test]fn undrained_reaction_history_stops_before_transport_capture_limit_and_resumes_after_drain(){
 let m=MovementRuntime::new(CollisionMap::new(GridPosition::default(),n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();let mut b=BattleRuntime::with_hit_capacity(m,2,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:2,..ChasePolicy::default()},MAX_IMPACT_EVENTS).unwrap();let profile=TargetedAttack{windup_ms:0,damage:n(1),timing_ms:CadenceTiming{cooldown:50,recovery:None},..profile()};let a=b.attach(t(1),p(1000),0,100000,n(100000),profile).unwrap();let target=b.attach(t(2),p(1300),0,100000,n(100000),profile).unwrap();let mut r=Rules{reflect_percent:100,..Rules::default()};b.submit_with_policy(t(1),1,BattleInput::Attack(target),&mut r).unwrap();let mut blocked=false;
 for _ in 0..MAX_PENDING_COMBAT_EVENTS{
  let tick=b.movement().tick();let before=[hp(&b,a),hp(&b,target)];
  match b.step_with_policy(&mut r){Ok(_)=>{},Err(BattleError::TimelineFull)=>{assert_eq!(b.movement().tick(),tick);assert_eq!([hp(&b,a),hp(&b,target)],before);blocked=true;break;},Err(e)=>panic!("unexpected capacity error: {e:?}")}
 }
 assert!(blocked);assert!(b.timeline().len()<=MAX_PENDING_COMBAT_EVENTS,"runtime generated an uncapturable history: {}",b.timeline().len());let mut frame=CombatFrame::new_milliseconds(n(256));b.capture_combat(&mut frame).unwrap();let before=[hp(&b,a),hp(&b,target)];b.clear_feedback();b.step_with_policy(&mut r).unwrap();assert_eq!([hp(&b,a),hp(&b,target)],[before[0]-1,before[1]-1]);b.capture_combat(&mut frame).unwrap();
}

#[test]fn trusted_damage_consumes_shield_emits_feedback_cleans_corpse_and_commits_policy(){
 let(mut b,e)=setup(100);let mut r=Rules::default();
 // Follower 3 is out of range (chasing e[1]); Follower 4 is in range (in Windup against e[1], emitting 2 death-cancel events).
 b.bind(t(3),TargetedAttack{range:100,windup_ms:200,..profile()}).unwrap();
 b.bind(t(4),TargetedAttack{range:3000,windup_ms:200,..profile()}).unwrap();
 b.submit_with_policy(t(3),1,BattleInput::Attack(e[1]),&mut r).unwrap();
 b.submit_with_policy(t(4),1,BattleInput::Attack(e[1]),&mut r).unwrap();
 step(&mut b,&mut r,2);
 assert_eq!(b.movement().view(3).unwrap().phase,Phase::Running);
 assert!(b.view(4).unwrap().windup.is_some());
 b.clear_feedback();
 r.committed_log.clear();

 b.grant_shield(t(2),ShieldProfile::Absorb{capacity:n(30)},None).unwrap();
 b.apply_control(e[0],t(2),ControlSpec{kind:ControlKind::Stun,duration_ms:n(1000),move_bps:0},ControlInterruption::Pending).unwrap();
 let first=b.apply_trusted_damage_with_policy(Some(e[0]),t(2),7,20,&mut r).unwrap();
 assert_eq!((first.absorbed,hp(&b,e[1])),(20,100));
 assert!(b.timeline().iter().any(|ev|ev.attacker==e[0]&&ev.target==e[1]&&matches!(ev.kind,CombatFeedbackKind::Hit{damage:0,remaining:100})));
 let lethal=b.apply_trusted_damage_with_policy(Some(e[0]),t(2),7,150,&mut r).unwrap();
 assert!(lethal.health.depleted());
 assert_eq!(b.view(2).unwrap().phase,BattlePhase::Dead);
 // Both follower 4 (windup cancelled -> 2 timeline events) AND earlier follower 3 (chasing) must be revoked and halted!
 assert!(b.view(4).unwrap().windup.is_none());
 assert_eq!(b.view(4).unwrap().phase,BattlePhase::TargetLost);
 assert_eq!(b.view(3).unwrap().phase,BattlePhase::TargetLost);
 assert_eq!(b.movement().view(3).unwrap().phase,Phase::Cancelled);
 let stopped_x=b.movement().view(3).unwrap().position.x;
 step(&mut b,&mut r,1);
 assert_eq!(b.movement().view(3).unwrap().position.x,stopped_x,"earlier chasing follower must not keep moving after later follower's windup cancel");
 assert_eq!(b.movement().world().control_state_milliseconds(e[1],0).unwrap(),ControlState::default());
 assert_eq!(r.committed_log,vec![(e[0],e[1],false),(e[0],e[1],true)]);
}
