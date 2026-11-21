use infinite_core::*;use infinite_runtime::*;use std::num::{NonZeroU16,NonZeroU32};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}fn p(x:i32,y:i32)->GridPosition{GridPosition{x,y}}fn t(id:u64)->ControlToken{ControlToken{id,epoch:1}}
fn attack(range:u32)->TargetedAttack{TargetedAttack{skill:1,timing_ms:CadenceTiming{cooldown:500,recovery:None},windup_ms:100,range,damage:n(5),require_sight:true}}
fn senses()->AiSenses{AiSenses{aggro_radius:100,leash_radius:300,bonus_radius:200,attack_range:20,attack_break_range:40}}
fn setup(visits:usize,player_x:i32)->(BattleRuntime,EntityId,EntityId){let r=MovementRuntime::new(CollisionMap::new(p(0,0),n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();let mut b=BattleRuntime::with_hit_capacity(r,16,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:16,..ChasePolicy::default()},128).unwrap();b.enable_autonomy(AutonomyConfig{visits_per_step:visits,..AutonomyConfig::default()}).unwrap();let m=b.attach(t(1),p(1000,1000),320,100,n(100),attack(20)).unwrap();let a=b.attach(t(2),p(player_x,1000),6400,100,n(100),attack(2000)).unwrap();b.register_monster(t(1),senses()).unwrap();b.set_perception_target(t(2),true).unwrap();(b,m,a)}
fn steps(b:&mut BattleRuntime,count:usize){for _ in 0..count{b.clear_feedback();b.step().unwrap();}}
#[test]fn initial_target_is_retained_before_nearer_candidate_without_fabricated_threat(){
 let(mut b,m,a)=setup(16,1200);let nearer=b.attach(t(3),p(1050,1000),0,100,n(100),attack(2000)).unwrap();b.set_perception_target(t(3),true).unwrap();
 b.seed_monster_target(t(1),a,true).unwrap();assert!(b.seed_monster_target(t(1),nearer,true).is_err());assert_eq!(b.movement().world().ai_state(m).unwrap(),AiState::default());
 b.step().unwrap();assert_eq!(b.view(1).unwrap().target,Some(a));let state=b.movement().world().ai_state(m).unwrap();assert_eq!(state.target,Some(a));assert!(state.entered_aggro);assert!(b.movement().world().ai_threats(m).unwrap().is_empty());assert!(b.autonomy_events().iter().any(|e|e.actor==m&&e.before.target.is_none()&&e.after.target==Some(a)));assert!(b.seed_monster_target(t(1),nearer,true).is_err());
}
#[test]fn initial_target_is_validated_for_leash_and_lost_target_before_any_attack(){
 let(mut b,m,a)=setup(16,2000);b.seed_monster_target(t(1),a,true).unwrap();b.step().unwrap();assert!(b.view(1).unwrap().target.is_none());assert!(b.movement().world().ai_state(m).unwrap().target.is_none());assert!(b.timeline().is_empty());
 let(mut b,m,a)=setup(16,1200);let other=b.attach(t(3),p(1080,1000),0,100,n(100),attack(2000)).unwrap();let far=b.attach(t(4),p(1600,1000),0,100,n(100),attack(2000)).unwrap();b.set_perception_target(t(3),true).unwrap();b.set_perception_target(t(4),true).unwrap();b.set_perception_target(t(2),false).unwrap();b.seed_monster_target(t(1),a,true).unwrap();b.step().unwrap();assert_eq!(b.view(1).unwrap().target,Some(other));assert!(b.movement().world().ai_state(m).unwrap().entered_aggro);assert!(b.movement().world().ai_threats(m).unwrap().is_empty());
 b.set_perception_target(t(3),false).unwrap();steps(&mut b,1);assert_eq!(b.view(1).unwrap().target,None);assert_ne!(b.view(1).unwrap().target,Some(far));
}
#[test]fn autonomous_attack_uses_one_runtime_clock_and_no_core_combat_intent(){let(mut b,m,a)=setup(16,1010);steps(&mut b,4);assert_eq!(b.movement().tick().0,4);assert_eq!(b.movement().world().health(a).unwrap().current,95);assert!(b.movement().world().attack_state(m).unwrap().intent.is_none());assert!(b.movement().world().attack_state(m).unwrap().chase.is_none());assert_eq!(b.movement().world().active_combatants(),0);assert_eq!(b.view(1).unwrap().target,Some(a));}
#[test]fn entering_then_leaving_leash_stops_without_healing_or_return(){let(mut b,m,_)=setup(16,1050);steps(&mut b,1);b.submit(t(2),1,BattleInput::Move(Input::Direction{x:32767,y:0})).unwrap();steps(&mut b,3);assert!(b.movement().world().ai_state(m).unwrap().target.is_none());assert!(b.view(1).unwrap().target.is_none());let position=b.movement().world().position(m).unwrap();steps(&mut b,2);assert_eq!(position,b.movement().world().position(m).unwrap());assert_eq!(b.movement().world().health(m).unwrap().current,100);}
#[test]fn actual_damage_wakes_far_monster_and_shielded_damage_does_not(){for shield in [false,true]{let(mut b,m,a)=setup(16,2000);if shield{b.grant_shield(t(1),ShieldProfile::Absorb{capacity:n(10)},None).unwrap();}b.bind(t(2),TargetedAttack{windup_ms:0,..attack(2000)}).unwrap();b.submit(t(2),1,BattleInput::Attack(m)).unwrap();steps(&mut b,2);assert_eq!(b.movement().world().ai_state(m).unwrap().target,if shield{None}else{Some(a)});assert_eq!(b.movement().world().ai_threats(m).unwrap().iter().map(|v|v.damage).sum::<u64>(),if shield{0}else{5});assert!(!b.movement().world().ai_state(m).unwrap().entered_aggro);}}
#[test]fn ineligible_or_revoked_target_cancels_windup_immediately(){for revoke in [false,true]{let(mut b,_,a)=setup(16,1010);steps(&mut b,1);assert!(b.view(1).unwrap().windup.is_some());if revoke{b.revoke(t(2)).unwrap();}else{b.set_perception_target(t(2),false).unwrap();}assert!(b.view(1).unwrap().windup.is_none());steps(&mut b,3);assert_eq!(b.movement().world().health(a).unwrap().current,100);assert!(b.view(1).unwrap().target.is_none());}}
#[test]fn one_visit_budget_rotates_without_starving_registered_monsters(){let(mut b,_,a)=setup(1,1010);for id in 3..=8{b.attach(t(id),p(1000,1000),0,100,n(100),attack(20)).unwrap();b.register_monster(t(id),senses()).unwrap();}steps(&mut b,12);for id in [1,3,4,5,6,7,8]{assert_eq!(b.view(id).unwrap().target,Some(a));}assert!(b.autonomy_report().unwrap().visited<=1);}
#[test]fn periodic_damage_enters_threat_once_even_when_feedback_is_cleared_twice(){let(mut b,m,a)=setup(16,2000);b.apply_periodic(PeriodicEffect{source:a,target:m,key:77,kind:PeriodicKind::Damage,amount:n(7),first_delay:0,interval:NonZeroU16::new(1000).unwrap(),pulses:NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap();steps(&mut b,1);b.clear_feedback();b.clear_feedback();steps(&mut b,2);assert_eq!(b.movement().world().ai_threats(m).unwrap()[0].damage,7);assert_eq!(b.view(1).unwrap().target,Some(a));assert!(b.threat_rejections().is_empty());}
#[test]fn idle_monster_sleeps_and_target_movement_wakes_it(){let(mut b,m,_)=setup(16,1600);steps(&mut b,2);assert_eq!(b.autonomy_report().unwrap().sleeping,1);b.submit(t(2),1,BattleInput::Move(Input::Direction{x:-32767,y:0})).unwrap();steps(&mut b,2);b.submit(t(2),2,BattleInput::Move(Input::Stop)).unwrap();steps(&mut b,3);assert!(b.movement().world().ai_state(m).unwrap().target.is_some());assert_eq!(b.autonomy_report().unwrap().sleeping,0);}

#[test]fn injury_switch_cancels_later_same_interval_windup(){
    let(mut b,m,a)=setup(16,1010);b.bind(t(1),TargetedAttack{windup_ms:40,..attack(20)}).unwrap();
    let other=b.attach(t(3),p(1020,1000),0,100,n(100),TargetedAttack{windup_ms:20,damage:n(10),..attack(1000)}).unwrap();
    b.set_perception_target(t(3),true).unwrap();b.submit(t(3),1,BattleInput::Attack(m)).unwrap();b.step().unwrap();
    assert_eq!(b.view(1).unwrap().target,Some(other));assert_eq!(b.movement().world().health(a).unwrap().current,100);
    let cancel=b.timeline().iter().find(|e|e.attacker==m&&matches!(e.kind,CombatFeedbackKind::WindupCancelled{..})).unwrap();assert_eq!(cancel.tick,Tick(20));
    assert_eq!(b.movement().world().ai_threats(m).unwrap()[0].damage,10);
}
#[test]fn same_target_injury_does_not_restart_or_stun_attack(){
    let(mut b,m,a)=setup(16,1010);b.bind(t(1),TargetedAttack{windup_ms:40,..attack(20)}).unwrap();
    b.bind(t(2),TargetedAttack{windup_ms:20,..attack(2000)}).unwrap();b.submit(t(2),1,BattleInput::Attack(m)).unwrap();b.step().unwrap();
    assert_eq!(b.movement().world().health(a).unwrap().current,95);
    assert!(b.timeline().iter().any(|e|e.attacker==m&&e.tick==Tick(40)&&matches!(e.kind,CombatFeedbackKind::Hit{..})));
    assert!(!b.timeline().iter().any(|e|e.attacker==m&&matches!(e.kind,CombatFeedbackKind::WindupCancelled{..})));
}
#[test]fn timed_damage_switch_precedes_later_windup(){
    let(mut b,m,a)=setup(16,1010);b.bind(t(1),TargetedAttack{windup_ms:40,..attack(20)}).unwrap();
    let other=b.attach(t(3),p(2000,1000),0,100,n(100),attack(20)).unwrap();b.set_perception_target(t(3),true).unwrap();
    b.apply_periodic(PeriodicEffect{source:other,target:m,key:99,kind:PeriodicKind::Damage,amount:n(7),first_delay:20,interval:NonZeroU16::new(1000).unwrap(),pulses:NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap();b.step().unwrap();
    assert_eq!(b.view(1).unwrap().target,Some(other));assert_eq!(b.movement().world().health(a).unwrap().current,100);
    assert!(b.timeline().iter().any(|e|e.attacker==m&&e.tick==Tick(20)&&matches!(e.kind,CombatFeedbackKind::WindupCancelled{..})));
    steps(&mut b,2);assert_eq!(b.movement().world().ai_threats(m).unwrap()[0].damage,7);
}

#[test]
fn safe_zone_policy_and_area_target_unavailable_recover_monster_without_aborting_step(){
    struct SafeZonePolicy{protected:Option<EntityId>}
    impl InteractionPolicy for SafeZonePolicy{
        fn permits(&self,w:&World,i:Interaction)->bool{
            Some(i.target)!=self.protected
                && w.health(i.source).is_ok_and(|h|!h.is_depleted())
                && w.health(i.target).is_ok_and(|h|!h.is_depleted())
        }
    }
    let(mut b,m,safe_p)=setup(16,1005);
    let legal_p=b.attach(t(3),p(1015,1000),0,100,n(100),attack(2000)).unwrap();
    b.set_perception_target(t(3),true).unwrap();
    let mut policy=SafeZonePolicy{protected:Some(safe_p)};
    // Safe-zone player is nearer, but pre-filtering acquires legal_p instead of locking onto safe_p.
    b.step_with_policy(&mut policy).unwrap();
    assert_eq!(b.view(1).unwrap().target,Some(legal_p));
    // Now protect legal_p too: monster must clear both BattleRuntime target and World.ai target without getting stuck.
    policy.protected=Some(legal_p);
    b.clear_feedback();
    b.step_with_policy(&mut policy).unwrap();
    b.clear_feedback();
    b.step_with_policy(&mut policy).unwrap();
    // Safe_p is now unprotected -> monster recovers immediately to safe_p!
    assert_eq!(b.view(1).unwrap().target,Some(safe_p));
    assert_eq!(b.movement().world().ai_state(m).unwrap().target,Some(safe_p));

    // AreaRule monster whose target lacks area_target mask must NOT abort the whole map's step.
    let m2=b.attach(t(4),p(1000,1000),320,100,n(100),TargetedAttack{windup_ms:0,..attack(20)}).unwrap();
    b.register_monster(t(4),senses()).unwrap();
    b.set_area_rule(t(4),Some(AreaRule{shape:AreaShape::Circle,target_mask:2,scale_per_mille:[1000;4],overlap_direction:p(1,0)})).unwrap();
    policy.protected=None;
    for _ in 0..12{b.clear_feedback();b.step_with_policy(&mut policy).unwrap();}
    assert!(b.movement().world().health(safe_p).unwrap().current<100,"healthy monster m must keep hitting even when m2 lacks area_target");
    assert_eq!(b.view(4).unwrap().target,None);
    assert_eq!(b.movement().world().ai_state(m2).unwrap().target,None);
}
