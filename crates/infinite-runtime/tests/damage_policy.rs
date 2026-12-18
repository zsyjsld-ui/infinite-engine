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

fn once(b: &mut BattleRuntime, id: u64, target: EntityId) {
    let command = CastCommand::AttackOnce { target };
    assert!(!b.submit_cast(t(id), 1, command).unwrap().duplicate);
    assert!(b.submit_cast(t(id), 1, command).unwrap().duplicate);
}

#[test]
fn death_before_release_retires_a_single_cast_even_after_immediate_revival() {
    for victim in [1, 2] {
        let (mut b, e) = setup(200);
        once(&mut b, 1, e[1]);
        b.step().unwrap();
        b.clear_feedback();
        b.apply_trusted_damage(t(victim), 200).unwrap();
        b.revive(t(victim), n(200)).unwrap();
        b.step().unwrap();
        assert_eq!(hp(&b, e[1]), 200, "old cast survived death of {victim}");
        assert!(b.impacts().is_empty());
        assert_eq!(b.timeline().iter().filter(|event| event.tick == Tick(50)
            && matches!(event.kind, CombatFeedbackKind::WindupCancelled { .. })).count(), 1);
        assert!(b.view(1).unwrap().windup.is_none());
    }
}

#[test]
fn periodic_kill_retires_explicit_casters_and_targets_at_the_pulse() {
    let (mut b, e) = setup(200);
    once(&mut b, 1, e[1]);
    once(&mut b, 2, e[2]);
    b.apply_periodic(PeriodicEffect {
        source: e[3], target: e[1], key: 4, kind: PeriodicKind::Damage,
        amount: n(200), first_delay: 37, interval: NonZeroU16::new(10).unwrap(),
        pulses: NonZeroU16::new(3).unwrap(), refresh: PeriodicRefresh::Replace,
    }).unwrap();
    b.step().unwrap();
    assert_eq!(hp(&b, e[1]), 0);
    b.revive(t(2), n(200)).unwrap();
    b.step().unwrap();
    assert_eq!((hp(&b, e[1]), hp(&b, e[2])), (200, 200));
    assert_eq!(b.timeline().iter().filter(|event| event.tick == Tick(37)
        && matches!(event.kind, CombatFeedbackKind::WindupCancelled { .. })).count(), 2);
    assert_eq!(b.effect_events().len(), 1);
}

#[test]
fn three_simultaneous_attackers_commit_only_the_two_hits_needed_to_kill() {
    for order in [[1, 2, 3], [3, 1, 2]] {
        let (mut b, e) = setup(150);
        let mut r = Rules::default();
        for id in order { once(&mut b, id, e[3]); }
        step(&mut b, &mut r, 2);
        assert_eq!(hp(&b, e[3]), 0);
        assert_eq!(r.committed_log, vec![
            (e[order[0] as usize - 1], e[3], false),
            (e[order[1] as usize - 1], e[3], true),
        ]);
        assert_eq!(b.impacts().len(), 2);
        let damage: Vec<_> = b.timeline().iter().filter_map(|event| match event.kind {
            CombatFeedbackKind::Hit { damage, .. } => Some(damage),
            _ => None,
        }).collect();
        assert_eq!(damage, [100, 50]);
        assert_eq!(b.timeline().iter().filter(|event| event.attacker == e[order[2] as usize - 1]
            && matches!(event.kind, CombatFeedbackKind::WindupCancelled { .. })).count(), 1);
        b.revive(t(4), n(150)).unwrap();
        step(&mut b, &mut r, 2);
        assert_eq!((r.commits, hp(&b, e[3])), (2, 150));
    }
}

fn weave(b: &mut BattleRuntime, target: EntityId, cost: u32) -> Result<BattleReceipt, BattleError> {
    b.grant_skill(t(1), BattleSkill::Attack(AttackSkill {
        profile: TargetedAttack { skill: 8, ..profile() }, area: None,
        resource_cost: cost, physical: None,
    })).unwrap();
    b.submit_cast(t(1), 2, CastCommand::CastEntity { skill_id: 8, flags: 0, target })
}

#[test]
fn losing_auto_target_does_not_cancel_paid_skill_on_another_entity() {
    for despawn in [false, true] {
        let (mut b, e) = setup(200);
        b.submit(t(1), 1, BattleInput::Attack(e[1])).unwrap();
        b.step().unwrap();
        weave(&mut b, e[2], 10).unwrap();
        assert_eq!(b.movement().world().resource(e[0]).unwrap().current, 90);
        if despawn { b.despawn_attached(t(2)).unwrap(); }
        else { b.apply_trusted_damage(t(2), 200).unwrap(); }
        assert!(b.view(1).unwrap().target.is_none());
        assert!(b.view(1).unwrap().windup.is_some());
        step(&mut b, &mut Rules::default(), 2);
        assert_eq!(hp(&b, e[2]), 100);
    }
}

#[test]
fn rejected_skill_leaves_the_previously_admitted_auto_hit_intact() {
    for unavailable in [false, true] {
        let (mut b, e) = setup(200);
        b.submit(t(1), 1, BattleInput::Attack(e[1])).unwrap();
        b.step().unwrap();
        let pending = b.view(1).unwrap().windup.unwrap();
        if unavailable { b.despawn_attached(t(3)).unwrap(); }
        assert!(weave(&mut b, e[2], if unavailable { 10 } else { 101 }).is_err());
        assert_eq!(b.view(1).unwrap().windup, Some(pending));
        b.step().unwrap();
        assert_eq!(hp(&b, e[1]), 100);
        assert_eq!(b.movement().world().resource(e[0]).unwrap().current, 100);
    }
}

#[test]
fn reflected_death_ends_poison_before_reviving_the_attacker() {
    let (mut b, e) = setup(200);
    let skill = AttackSkill { profile: profile(), area: None, physical: None, resource_cost: 0 };
    b.grant_skill(t(3), BattleSkill::Attack(skill)).unwrap();
    b.bind_hit_status(t(3), 7, HitStatus { key: 7, damage: n(3),
        interval_ms: NonZeroU16::new(250).unwrap(), duration_ms: n(750) }).unwrap();
    once(&mut b, 3, e[0]);
    step(&mut b, &mut Rules::default(), 2);
    assert_eq!(hp(&b, e[0]), 100);
    assert!(b.hit_status_feedback()[0].result.is_ok());
    once(&mut b, 1, e[1]);
    let mut r = Rules { reflect_percent: 100, ..Default::default() };
    step(&mut b, &mut r, 2);
    assert_eq!(hp(&b, e[0]), 0);
    b.revive(t(1), n(200)).unwrap();
    step(&mut b, &mut r, 12);
    assert_eq!(hp(&b, e[0]), 200);
}

#[test]
fn revival_before_next_pulse_expires_damage_and_keeps_independent_restoration() {
    let (mut b, e) = setup(200);
    b.configure_effect_work_limit(n(128)).unwrap();
    let dot = PeriodicEffect {
        source: e[1], target: e[0], key: 51, kind: PeriodicKind::Damage, amount: n(20),
        first_delay: 100, interval: NonZeroU16::new(50).unwrap(),
        pulses: NonZeroU16::new(3).unwrap(), refresh: PeriodicRefresh::Replace,
    };
    b.apply_periodic(dot).unwrap();
    b.spend_resource(t(1), 40).unwrap();
    b.apply_periodic(PeriodicEffect { key: 52, kind: PeriodicKind::RestoreResource,
        pulses: NonZeroU16::new(1).unwrap(), ..dot }).unwrap();
    assert!(b.revive(t(1), n(200)).is_err());
    assert_eq!(b.movement().world().active_effects(), 2);
    b.apply_trusted_damage(t(1), 200).unwrap();
    assert!(b.revive(t(1), n(201)).is_err());
    assert_eq!(b.movement().world().active_effects(), 2);
    b.revive(t(1), n(200)).unwrap();
    step(&mut b, &mut Rules::default(), 5);
    assert_eq!(hp(&b, e[0]), 200);
    assert_eq!(b.movement().world().resource(e[0]).unwrap().current, 80);
    assert_eq!(b.movement().world().effect_work_reservation().unwrap().reserved, 0);
}

#[test]
fn revoked_auto_permission_does_not_interrupt_a_different_authorized_cast() {
    struct BlockTarget(EntityId);
    impl InteractionPolicy for BlockTarget {
        fn permits(&self, _: &World, i: Interaction) -> bool { i.target != self.0 }
    }
    let (mut b, e) = setup(200);
    b.submit(t(1), 1, BattleInput::Attack(e[1])).unwrap();
    b.step().unwrap();
    weave(&mut b, e[2], 10).unwrap();
    for _ in 0..2 { b.step_with_policy(&mut BlockTarget(e[1])).unwrap(); }
    assert_eq!(b.view(1).unwrap().target, None);
    assert_eq!((hp(&b, e[1]), hp(&b, e[2])), (200, 100));
}

#[test]
fn full_queue_replacement_preserves_other_casts_and_emits_one_cancellation() {
    let (mut b, e) = setup(500);
    for id in 1..=4 {
        b.submit(t(id), 1, BattleInput::Attack(e[id as usize % 4])).unwrap();
    }
    b.step().unwrap();
    let old = b.view(1).unwrap().windup.unwrap();
    let receipt = weave(&mut b, e[2], 10).unwrap();
    assert_eq!(receipt.cancelled_cast, Some(old));
    b.step().unwrap();
    b.step().unwrap();
    assert_eq!(b.impacts().len(), 4);
    assert_eq!(e.iter().map(|&id| hp(&b, id)).collect::<Vec<_>>(), [400, 500, 300, 400]);
    assert_eq!(b.timeline().iter().filter(|event|
        matches!(event.kind, CombatFeedbackKind::WindupCancelled { .. })).count(), 1);
    assert_eq!(b.movement().world().resource(e[0]).unwrap().current, 90);
}

#[test]
fn interrupted_cast_does_not_replay_or_cancel_the_next_locked_cast() {
    let (mut b, e) = setup(200);
    weave(&mut b, e[1], 10).unwrap();
    b.apply_control(e[3], t(1), ControlSpec { kind: ControlKind::Stun,
        duration_ms: n(50), move_bps: 0 }, ControlInterruption::Pending).unwrap();
    b.step().unwrap();
    let command = CastCommand::CastEntity { skill_id: 8, flags: 0, target: e[1] };
    assert!(b.submit_cast(t(1), 2, command).unwrap().duplicate);
    assert!(matches!(b.submit_cast(t(1), 3, command),
        Err(BattleError::Action(AttackActionError::Cooldown))));
    b.submit_cast(t(1), 4, CastCommand::AttackOnce { target: e[2] }).unwrap();
    b.despawn_attached(t(2)).unwrap();
    let replacement = b.attach(t(5), p(1500), 3200, 200, n(200), profile()).unwrap();
    assert_eq!(e[1].index, replacement.index);
    assert_ne!(e[1].generation, replacement.generation);
    step(&mut b, &mut Rules::default(), 2);
    assert_eq!((hp(&b, replacement), hp(&b, e[2])), (200, 100));
    assert_eq!(b.movement().world().resource(e[0]).unwrap().current, 90);
}

#[test]
fn hundred_attackers_with_equal_deadlines_conserve_damage_in_both_effect_paths() {
    for dense in [false, true] {
        let movement = MovementRuntime::new(
            CollisionMap::new(p(0), n(64), n(64), n(256)).unwrap(), Config::default(),
        ).unwrap();
        let mut b = BattleRuntime::with_hit_capacity(
            movement, 101, CadenceGrace { maximum: 0, divisor: n(10) },
            ChasePolicy { route_updates_per_step: 8, ..Default::default() }, 128,
        ).unwrap();
        let target = b.attach(t(101), p(2000), 0, 6350, n(6350), profile()).unwrap();
        let mut actors = Vec::new();
        for id in 1..=100 {
            let actor = b.attach(t(id), p(1000 + id as i32), 0, 100, n(100), profile()).unwrap();
            actors.push(actor);
            if id % 2 == 0 { once(&mut b, id, target); }
            else { b.submit(t(id), 1, BattleInput::Attack(target)).unwrap(); }
        }
        let pulse = PeriodicEffect {
            source: actors[0], target, key: 1, kind: PeriodicKind::Damage, amount: n(50),
            first_delay: 87, interval: NonZeroU16::new(50).unwrap(),
            pulses: NonZeroU16::new(1).unwrap(), refresh: PeriodicRefresh::Replace,
        };
        b.apply_periodic(pulse).unwrap();
        if dense {
            // Cross the batch threshold without changing damage on the focus target.
            for &actor in &actors {
                for key in [2, 3] {
                    b.apply_periodic(PeriodicEffect { key, target: actor, amount: n(1), ..pulse }).unwrap();
                }
            }
        }
        let mut rules = Rules::default();
        step(&mut b, &mut rules, 2);
        assert_eq!(hp(&b, target), 0);
        assert_eq!(b.impacts().len(), 63);
        let commits: Vec<_> = rules.committed_log.iter().filter(|entry| entry.1 == target).collect();
        assert_eq!(commits.len(), 64);
        assert_eq!(commits.iter().filter(|entry| entry.2).count(), 1);
        let mut hits = Vec::new();
        let mut cancelled = 0;
        for event in b.timeline().iter().filter(|ev| ev.target == target) {
            assert_eq!(event.tick, Tick(87));
            match event.kind {
                CombatFeedbackKind::Hit { damage, .. } => hits.push(damage),
                CombatFeedbackKind::WindupCancelled { .. } => cancelled += 1,
                _ => {}
            }
        }
        assert_eq!((hits[0], hits.iter().sum::<u32>(), cancelled), (50, 6350, 37));
        for id in 1..=100 {
            let view = b.view(id).unwrap();
            assert!(view.windup.is_none() && view.target.is_none());
        }
        b.capture_combat(&mut CombatFrame::new_milliseconds(n(256))).unwrap();
        b.revive(t(101), n(6350)).unwrap();
        step(&mut b, &mut rules, 2);
        assert_eq!(hp(&b, target), 6350);
    }
}
