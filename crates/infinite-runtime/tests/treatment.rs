use infinite_core::*;use infinite_runtime::*;use std::num::{NonZeroU16,NonZeroU32};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}fn t(id:u64)->ControlToken{ControlToken{id,epoch:1}}
struct Policy{quote:ApplicationTreatment,allowed:bool,seen_hp:u32}
struct CreditPolicy{base:Policy,room:bool,prepared:Vec<TreatmentCommit>,committed:Vec<TreatmentCommit>}
impl InteractionPolicy for CreditPolicy{
 fn permits(&self,w:&World,i:Interaction)->bool{self.base.permits(w,i)}
 fn treatment(&mut self,w:&World,r:ApplicationTreatmentRequest)->Result<ApplicationTreatment,DamageRuleRejected>{self.base.treatment(w,r)}
 fn prepare_treatment_feedback(&mut self,w:&World,c:TreatmentCommit)->bool{assert_eq!(w.health(c.target).unwrap().current+c.amount,c.remaining);self.prepared.push(c);self.room}
 fn committed_treatment(&mut self,w:&World,c:TreatmentCommit){assert_eq!(w.health(c.target).unwrap().current,c.remaining);assert_eq!(self.prepared.last(),Some(&c));self.committed.push(c);}
}
impl InteractionPolicy for Policy{
 fn permits(&self,_:&World,_:Interaction)->bool{true}
 fn treatment(&mut self,w:&World,_:ApplicationTreatmentRequest)->Result<ApplicationTreatment,DamageRuleRejected>{self.seen_hp=w.health(self.quote.target).unwrap().current;if self.allowed{Ok(self.quote)}else{Err(DamageRuleRejected)}}
}
fn skill(id:u16,cost:u32,cooldown:u32)->BattleSkill{BattleSkill::Treatment(TreatmentSkill{id,resource_cost:cost,timing_ms:CadenceTiming{cooldown,recovery:None}})}
fn setup(resource:u32)->(BattleRuntime,Vec<EntityId>,Policy){
 let m=MovementRuntime::new(CollisionMap::new(GridPosition::default(),n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();
 let mut b=BattleRuntime::new(m,2,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:2,..ChasePolicy::default()}).unwrap();b.configure_effect_work_limit(n(32)).unwrap();let mut ids=vec![];
 for id in 1..=2{let e=b.attach(t(id),GridPosition{x:1000+id as i32*100,y:1000},0,20,n(100),TargetedAttack{skill:1,timing_ms:CadenceTiming{cooldown:1000,recovery:None},windup_ms:87,range:500,damage:n(1),require_sight:false}).unwrap();ids.push(e);b.configure_resource(t(id),resource,200).unwrap();b.enable_components(t(id),ComponentScope::Nearby).unwrap();}
 b.grant_skill(t(1),skill(7,10,200)).unwrap();let policy=Policy{quote:ApplicationTreatment{target:ids[1],amount:100,shield:Some(TreatmentShield{profile:ShieldProfile::Absorb{capacity:n(20)},duration_ms:Some(n(60000))})},allowed:true,seen_hp:0};(b,ids,policy)
}
#[test]fn application_feedback_capacity_rejects_before_hp_mp_shield_and_cooldown(){
 let(mut b,e,p)=setup(100);let mut p=CreditPolicy{base:p,room:false,prepared:vec![],committed:vec![]};
 assert!(matches!(b.submit_with_policy(t(1),1,BattleInput::Skill(7),&mut p),Err(BattleError::TimelineFull)));
 assert_eq!(b.movement().world().health(e[1]).unwrap().current,20);assert_eq!(b.movement().world().resource(e[0]).unwrap().current,100);assert!(b.movement().world().shield(e[1]).unwrap().is_none());assert!(b.treatment_feedback().is_empty());assert!(p.committed.is_empty());
 p.room=true;b.submit_with_policy(t(1),1,BattleInput::Skill(7),&mut p).unwrap();assert_eq!(p.committed.len(),1);let c=p.committed[0];
 assert_eq!((c.source,c.target,c.skill,c.command_sequence,c.amount,c.remaining),(e[0],e[1],7,1,80,100));
 assert!(matches!(b.timeline()[c.timeline_index].kind,CombatFeedbackKind::Treatment{skill:7,amount:80,remaining:100}));
 let count=p.prepared.len();assert!(b.submit_with_policy(t(1),1,BattleInput::Skill(7),&mut p).unwrap().duplicate);assert_eq!(p.prepared.len(),count);assert_eq!(p.committed.len(),1);
}
#[test]fn cadence_rejection_abandons_preparation_and_zero_restore_is_exact(){
 let(mut b,e,p)=setup(100);let mut p=CreditPolicy{base:p,room:true,prepared:vec![],committed:vec![]};
 b.submit_with_policy(t(1),1,BattleInput::Skill(7),&mut p).unwrap();
 p.base.quote.shield=None;
 assert!(matches!(b.submit_with_policy(t(1),2,BattleInput::Skill(7),&mut p),Err(BattleError::Action(AttackActionError::Cooldown))));assert_eq!(p.committed.len(),1);
 assert_eq!(p.prepared.last().unwrap().amount,0);assert_eq!(b.movement().world().resource(e[0]).unwrap().current,90);
 for _ in 0..4{b.step_with_policy(&mut p).unwrap();b.clear_feedback();}
 b.submit_with_policy(t(1),2,BattleInput::Skill(7),&mut p).unwrap();assert_eq!(p.committed.len(),2);assert_eq!(p.committed[1].amount,0);assert_eq!(p.committed[1].at_ms,200);assert_eq!(b.movement().world().resource(e[0]).unwrap().current,80);
}
#[test]fn treatment_commits_health_cost_shield_and_duplicate_exactly_once(){
 let(mut b,e,mut p)=setup(100);let first=b.submit_with_policy(t(1),1,BattleInput::Skill(7),&mut p).unwrap();assert!(!first.duplicate);
 assert!(b.submit_with_policy(t(1),1,BattleInput::Skill(7),&mut p).unwrap().duplicate);let w=b.movement().world();assert_eq!(w.health(e[1]).unwrap().current,100);assert_eq!(w.resource(e[0]).unwrap().current,90);assert_eq!(w.shield(e[1]).unwrap().unwrap().expires_at,Some(Tick(60000)));
 assert_eq!(b.treatment_feedback().len(),1);assert_eq!(b.treatment_feedback()[0].outcome.health.before.current,20);assert_eq!(b.treatment_feedback()[0].command_sequence,1);
 b.publish_components().unwrap();assert!(b.movement().world().components(e[1]).unwrap().iter().any(|r|r.key.kind==ComponentKind::Shield));
 p.quote.shield=None;assert!(matches!(b.submit_with_policy(t(1),2,BattleInput::Skill(7),&mut p),Err(BattleError::Action(AttackActionError::Cooldown))));assert_eq!(b.movement().world().resource(e[0]).unwrap().current,90);
 for _ in 0..4{b.clear_feedback();b.step_with_policy(&mut p).unwrap();}b.submit_with_policy(t(1),2,BattleInput::Skill(7),&mut p).unwrap();assert_eq!(b.movement().world().resource(e[0]).unwrap().current,80);
}
#[test]fn denied_or_unaffordable_treatment_has_no_health_shield_or_cadence_change(){
 let(mut b,e,mut p)=setup(9);p.allowed=false;assert!(matches!(b.submit_with_policy(t(1),1,BattleInput::Skill(7),&mut p),Err(BattleError::PolicyDenied)));p.allowed=true;
 assert!(matches!(b.submit_with_policy(t(1),1,BattleInput::Skill(7),&mut p),Err(BattleError::Action(AttackActionError::Resource(ResourceError::Insufficient)))));
 assert_eq!(b.movement().world().health(e[1]).unwrap().current,20);assert!(b.movement().world().shield(e[1]).unwrap().is_none());assert!(b.treatment_feedback().is_empty());
 b.restore_resource(t(1),1).unwrap();b.submit_with_policy(t(1),1,BattleInput::Skill(7),&mut p).unwrap();assert_eq!(b.movement().world().resource(e[0]).unwrap().current,0);
}
#[test]fn mana_threshold_uses_post_cost_balance_before_any_mutation(){
 let(mut b,e,mut p)=setup(105);p.quote.target=e[0];p.quote.shield=Some(TreatmentShield{profile:ShieldProfile::Mana{numerator:NonZeroU16::new(79).unwrap(),denominator:NonZeroU16::new(40).unwrap(),minimum_resource:n(100)},duration_ms:None});
 assert!(matches!(b.submit_with_policy(t(1),1,BattleInput::Skill(7),&mut p),Err(BattleError::Shield(ShieldError::InsufficientResource))));assert_eq!(b.movement().world().health(e[0]).unwrap().current,20);assert_eq!(b.movement().world().resource(e[0]).unwrap().current,105);
 b.restore_resource(t(1),5).unwrap();b.submit_with_policy(t(1),1,BattleInput::Skill(7),&mut p).unwrap();assert_eq!(b.movement().world().resource(e[0]).unwrap().current,100);assert!(b.movement().world().shield(e[0]).unwrap().is_some());
}
#[test]fn full_output_rejects_before_cost_and_recovery_accepts_same_unaccepted_sequence(){
 let(mut b,e,mut p)=setup(100);p.quote.shield=None;for id in [8,9,10]{b.grant_skill(t(1),skill(id,1,0)).unwrap();}
 for (seq,id)in[(1,8),(2,9)]{b.submit_with_policy(t(1),seq,BattleInput::Skill(id),&mut p).unwrap();}
 assert!(matches!(b.submit_with_policy(t(1),3,BattleInput::Skill(10),&mut p),Err(BattleError::TimelineFull)));assert_eq!(b.treatment_feedback().len(),2);assert_eq!(b.movement().world().resource(e[0]).unwrap().current,98);
 b.clear_feedback();b.submit_with_policy(t(1),3,BattleInput::Skill(10),&mut p).unwrap();assert_eq!(b.movement().world().resource(e[0]).unwrap().current,97);
}
#[test]fn same_boundary_death_is_settled_before_quote_and_cannot_be_healed(){
 let(mut b,e,mut p)=setup(100);b.apply_periodic(PeriodicEffect{source:e[0],target:e[1],key:88,kind:PeriodicKind::Damage,amount:n(20),first_delay:0,interval:NonZeroU16::new(1).unwrap(),pulses:NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap();
 assert!(b.submit_with_policy(t(1),1,BattleInput::Skill(7),&mut p).is_err());assert_eq!(p.seen_hp,0);assert_eq!(b.movement().world().resource(e[0]).unwrap().current,100);assert!(b.treatment_feedback().is_empty());assert!(b.movement().world().shield(e[1]).unwrap().is_none());
}
#[test]fn pending_attack_is_not_cancelled_or_partially_healed_by_instant_treatment(){
 let(mut b,e,mut p)=setup(100);b.submit_with_policy(t(1),1,BattleInput::Attack(e[1]),&mut p).unwrap();b.step_with_policy(&mut p).unwrap();
 assert!(b.view(1).unwrap().windup.is_some());assert!(matches!(b.submit_with_policy(t(1),2,BattleInput::Skill(7),&mut p),Err(BattleError::Action(AttackActionError::Busy))));assert_eq!(b.movement().world().health(e[1]).unwrap().current,20);assert_eq!(b.movement().world().resource(e[0]).unwrap().current,100);assert!(b.view(1).unwrap().windup.is_some());
}
#[test]fn treatment_damage_treatment_at_one_boundary_uses_shared_reliable_order(){
 let(mut b,e,mut p)=setup(100);p.quote.shield=None;
 b.submit_with_policy(t(1),1,BattleInput::Skill(7),&mut p).unwrap();
 b.apply_periodic(PeriodicEffect{source:e[0],target:e[1],key:55,kind:PeriodicKind::Damage,amount:n(30),first_delay:0,interval:NonZeroU16::new(1).unwrap(),pulses:NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap();
 b.grant_skill(t(1),skill(8,1,0)).unwrap();b.submit_with_policy(t(1),2,BattleInput::Skill(8),&mut p).unwrap();
 assert_eq!(b.timeline().iter().map(|e|e.kind).collect::<Vec<_>>(),[
  CombatFeedbackKind::Treatment{skill:7,amount:80,remaining:100},
  CombatFeedbackKind::Hit{damage:30,remaining:70},
  CombatFeedbackKind::Treatment{skill:8,amount:30,remaining:100},
 ]);assert!(b.timeline().iter().all(|e|e.tick==Tick(0)));
 let mut frame=CombatFrame::new_milliseconds(n(512));b.capture_combat(&mut frame).unwrap();let mut sender=CombatSyncSender::new_treatments_milliseconds(3,CombatSyncConfig::default()).unwrap();
 sender.observe(&frame,ViewRect{min:GridPosition::default(),max:GridPosition{x:4000,y:4000}}).unwrap();let bytes=sender.prepare().unwrap().unwrap().to_vec();let mut replica=CombatReplica::new_treatments_milliseconds(3);let report=replica.apply(&bytes).unwrap();assert_eq!(replica.drain_feedback().collect::<Vec<_>>(),b.timeline());assert!(replica.apply(&bytes).unwrap().duplicate);assert_eq!(replica.drain_feedback().count(),0);sender.acknowledge_packet(&report.acknowledgement()).unwrap();
 assert_eq!(b.movement().world().resource(e[0]).unwrap().current,89);assert_eq!(b.treatment_feedback().len(),2);
}
