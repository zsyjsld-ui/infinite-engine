use infinite_core::*;use infinite_runtime::*;use std::num::{NonZeroU16,NonZeroU32};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}fn t(id:u64)->ControlToken{ControlToken{id,epoch:1}}
fn p(windup:u32)->TargetedAttack{TargetedAttack{skill:1,timing_ms:CadenceTiming{cooldown:1000,recovery:None},windup_ms:windup,range:256,damage:n(10),require_sight:false}}
fn skill(profile:TargetedAttack)->AttackSkill{AttackSkill{profile,area:None,resource_cost:0,physical:None}}
fn rule(kind:ControlKind,ms:u32,policy:ControlInterruption)->HitControl{HitControl{spec:ControlSpec{kind,duration_ms:n(ms),move_bps:if kind==ControlKind::Slow{5000}else{0}},interruption:policy}}
fn setup(profile:TargetedAttack)->(BattleRuntime,Vec<EntityId>){let r=MovementRuntime::new(CollisionMap::new(GridPosition::default(),n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();let mut b=BattleRuntime::with_hit_capacity(r,8,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:8,..ChasePolicy::default()},64).unwrap();let mut ids=vec![];for id in 1..=3{let e=b.attach(t(id),GridPosition{x:1000+(id as i32-1)*100,y:1000},3200,100,n(100),profile).unwrap();b.enable_components(t(id),ComponentScope::Nearby).unwrap();b.set_area_target(e,1,id).unwrap();ids.push(e);}(b,ids)}
fn bind(b:&mut BattleRuntime,profile:TargetedAttack,r:HitControl){b.grant_skill(t(1),BattleSkill::Attack(skill(profile))).unwrap();b.bind_hit_control(t(1),profile.skill,r).unwrap();b.bind_skill(t(1),skill(profile)).unwrap();}

#[test]
fn monster_slow_merges_only_live_strength_at_the_impact_boundary() {
    // At 50ms the expired strong slow must end before the weaker hit arrives.
    // With a 100ms deadline it is still live and must merge through 150ms.
    for strong_duration in [50, 100] {
        let (mut b, entities) = setup(p(50));
        b.configure_effect_work_limit(n(4096)).unwrap();
        b.enable_autonomy(AutonomyConfig::default()).unwrap();
        b.bind(t(2), TargetedAttack { range: 1, ..p(50) }).unwrap();
        b.register_monster(t(2), AiSenses {
            aggro_radius: 1, leash_radius: 3, bonus_radius: 1,
            attack_range: 1, attack_break_range: 1,
        }).unwrap();
        let first = b.apply_control(entities[0], t(2), ControlSpec {
            kind: ControlKind::Slow, duration_ms: n(strong_duration), move_bps: 2500,
        }, ControlInterruption::Pending).unwrap();
        bind(&mut b, p(50), HitControl {
            spec: ControlSpec { kind: ControlKind::Slow, duration_ms: n(100), move_bps: 7500 },
            interruption: ControlInterruption::Pending,
        });
        b.submit(t(1), 1, BattleInput::Attack(entities[1])).unwrap();
        b.step().unwrap();
        let applied = b.hit_control_feedback()[0].result.unwrap().id;
        let overlaps = strong_duration > 50;
        assert_eq!(applied == first.id, overlaps);
        let expected_bps = if overlaps { 2500 } else { 7500 };
        assert_eq!(b.movement().view(2).unwrap().speed, (3200u32 * u32::from(expected_bps) / 10000) as u16);
        assert_eq!(b.movement().world().health(entities[1]).unwrap().current, 90);
        assert!(b.timeline().iter().any(|event| matches!(event.kind,
            CombatFeedbackKind::ControlApplied { effect, move_bps, expires_at: Tick(150), .. }
            if effect == applied && move_bps == expected_bps)));
        if !overlaps {
            let ended = b.timeline().iter().position(|event| matches!(event.kind,
                CombatFeedbackKind::ControlEnded { effect, reason: EffectEnd::Expired, .. }
                if effect == first.id)).unwrap();
            let hit = b.timeline().iter().position(|event| matches!(event.kind,
                CombatFeedbackKind::Hit { .. })).unwrap();
            assert_eq!(b.timeline()[ended].tick, Tick(50));
            assert_eq!(b.timeline()[hit].tick, Tick(50));
            assert!(ended < hit);
        }
        b.clear_feedback(); b.step().unwrap(); // 100ms: extended effect remains.
        assert_eq!(b.movement().view(2).unwrap().speed, (3200u32 * u32::from(expected_bps) / 10000) as u16);
        b.clear_feedback(); b.step().unwrap(); // 150ms: no historical strength.
        assert_eq!(b.movement().view(2).unwrap().speed, 3200);
        assert!(b.movement().world().effect_state(applied).is_err());
        let fresh = b.apply_control(entities[0], t(2), ControlSpec {
            kind: ControlKind::Slow, duration_ms: n(100), move_bps: 7500,
        }, ControlInterruption::Pending).unwrap();
        assert_ne!(fresh.id, applied);
        assert_eq!(b.movement().view(2).unwrap().speed, 2400);
    }
}
#[test]fn accepted_short_hit_control_has_reliable_start_and_end_after_damage(){
 let(mut b,e)=setup(p(17));b.configure_effect_work_limit(n(4096)).unwrap();bind(&mut b,p(17),rule(ControlKind::Slow,10,ControlInterruption::Pending));b.submit(t(1),1,BattleInput::Attack(e[1])).unwrap();b.step().unwrap();
 assert_eq!(b.timeline().iter().map(|e|e.tick.0).collect::<Vec<_>>(),[0,17,17,27]);
 assert!(matches!(b.timeline()[1].kind,CombatFeedbackKind::Hit{..}));let id=b.hit_control_feedback()[0].result.unwrap().id;
 assert!(matches!(b.timeline()[2].kind,CombatFeedbackKind::ControlApplied{effect,move_bps:5000,expires_at:Tick(27),..}if effect==id));assert!(matches!(b.timeline()[3].kind,CombatFeedbackKind::ControlEnded{effect,reason:EffectEnd::Expired,..}if effect==id));assert!(b.movement().world().effect_state(id).is_err());
 let mut frame=CombatFrame::new_milliseconds(n(512));b.capture_combat(&mut frame).unwrap();let mut sender=CombatSyncSender::new_controls_milliseconds(1,CombatSyncConfig::default()).unwrap();sender.observe(&frame,ViewRect{min:GridPosition::default(),max:GridPosition{x:4000,y:4000}}).unwrap();let mut replica=CombatReplica::new_controls_milliseconds(1);replica.apply(sender.prepare().unwrap().unwrap()).unwrap();assert_eq!(replica.drain_feedback().collect::<Vec<_>>(),b.timeline());
}
#[test]fn mid_interval_control_stops_at_hit_position_and_cancels_later_windup(){let(mut b,e)=setup(p(17));bind(&mut b,p(17),rule(ControlKind::Stun,100,ControlInterruption::Pending));b.submit(t(2),1,BattleInput::Move(Input::Direction{x:32767,y:0})).unwrap();b.submit(t(1),1,BattleInput::Attack(e[1])).unwrap();b.step().unwrap();assert_eq!(b.movement().view(2).unwrap().position.x,1154);assert_eq!(b.hit_control_feedback()[0].at_ms,17);assert_eq!(b.movement().view(2).unwrap().speed,0);
let(mut b,e)=setup(p(17));bind(&mut b,p(17),rule(ControlKind::Stun,100,ControlInterruption::Pending));b.bind(t(2),p(37)).unwrap();b.submit(t(2),1,BattleInput::Attack(e[0])).unwrap();b.submit(t(1),1,BattleInput::Attack(e[1])).unwrap();b.step().unwrap();let timeline=b.timeline();let hit=timeline.iter().position(|e|matches!(e.kind,CombatFeedbackKind::Hit{..})).unwrap();assert_eq!(timeline[hit].tick,Tick(17));assert!(matches!(timeline[hit+1].kind,CombatFeedbackKind::WindupCancelled{..}));assert_eq!(timeline[hit+1].attacker,e[1]);assert_eq!(b.movement().world().health(e[0]).unwrap().current,100);}
#[test]fn short_hit_slow_expires_inside_same_frame_without_double_motion(){let(mut b,e)=setup(p(17));bind(&mut b,p(17),rule(ControlKind::Slow,10,ControlInterruption::Pending));b.submit(t(2),1,BattleInput::Move(Input::Direction{x:32767,y:0})).unwrap();b.submit(t(1),1,BattleInput::Attack(e[1])).unwrap();b.step().unwrap();assert_eq!(b.movement().view(2).unwrap().position.x,1244);assert_eq!(b.movement().view(2).unwrap().speed,3200);assert_eq!(b.effect_events().last().unwrap().scheduled_at,Tick(27));assert!(b.hit_control_feedback()[0].result.is_ok());}
#[test]fn full_absorption_and_lethal_hits_do_not_attach_control(){for lethal in [false,true]{let profile=TargetedAttack{damage:n(if lethal{100}else{10}),..p(17)};let(mut b,e)=setup(profile);bind(&mut b,profile,rule(ControlKind::Freeze,100,ControlInterruption::Pending));if !lethal{b.grant_shield(t(2),ShieldProfile::Absorb{capacity:n(10)},None).unwrap();}b.submit(t(1),1,BattleInput::Attack(e[1])).unwrap();b.step().unwrap();assert!(b.hit_control_feedback().is_empty());assert_eq!(b.movement().world().control_state_milliseconds(e[1],50).unwrap(),ControlState::default());}}
#[test]fn attachment_capacity_failure_keeps_hit_and_reports_error(){let(mut b,e)=setup(p(17));bind(&mut b,p(17),rule(ControlKind::Stun,100,ControlInterruption::Pending));for key in 0..64{b.apply_periodic(PeriodicEffect{source:e[0],target:e[1],key,kind:PeriodicKind::Heal,amount:n(1),first_delay:1000,interval:NonZeroU16::new(1000).unwrap(),pulses:NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap();}b.submit(t(1),1,BattleInput::Attack(e[1])).unwrap();b.step().unwrap();assert_eq!(b.movement().world().health(e[1]).unwrap().current,90);assert!(matches!(b.hit_control_feedback()[0].result,Err(ControlFailure::Effect(EffectError::PerEntityLimit))));assert_eq!(b.movement().view(2).unwrap().speed,3200);}
#[test]fn hostile_policy_cancels_owned_dot_while_pending_policy_keeps_it(){for policy in [ControlInterruption::Pending,ControlInterruption::OwnedAttacks]{let(mut b,e)=setup(p(17));bind(&mut b,p(17),rule(ControlKind::Freeze,100,policy));let other=TargetedAttack{skill:2,damage:n(1),..p(0)};b.grant_skill(t(2),BattleSkill::Attack(skill(other))).unwrap();b.bind_hit_status(t(2),2,HitStatus{key:11,damage:n(3),interval_ms:NonZeroU16::new(250).unwrap(),duration_ms:n(500)}).unwrap();b.bind_skill(t(2),skill(other)).unwrap();b.submit(t(2),1,BattleInput::Attack(e[0])).unwrap();b.submit(t(1),1,BattleInput::Attack(e[1])).unwrap();b.step().unwrap();if policy==ControlInterruption::OwnedAttacks{assert!(b.effect_events().iter().any(|e|e.scheduled_at==Tick(17)&&e.ended==Some(EffectEnd::Manual)));}for _ in 0..4{b.clear_feedback();b.step().unwrap();}assert_eq!(b.movement().world().health(e[0]).unwrap().current,if policy==ControlInterruption::OwnedAttacks{99}else{96});}}
#[test]fn hostile_policy_retracts_emitted_flight_only_when_requested(){for policy in [ControlInterruption::Pending,ControlInterruption::OwnedAttacks]{let(mut b,e)=setup(p(17));bind(&mut b,p(17),rule(ControlKind::Freeze,200,policy));let other=TargetedAttack{skill:2,..p(0)};b.bind_projectile_skill(t(2),skill(other),ProjectileRule::single(n(1000),1,1)).unwrap();b.submit(t(2),1,BattleInput::Attack(e[0])).unwrap();b.submit(t(1),1,BattleInput::Attack(e[1])).unwrap();b.step().unwrap();assert_eq!(b.active_projectiles(),usize::from(policy==ControlInterruption::Pending));for _ in 0..3{b.clear_feedback();b.step().unwrap();}assert_eq!(b.movement().world().health(e[0]).unwrap().current,if policy==ControlInterruption::OwnedAttacks{100}else{90});}}
#[test]fn area_controls_share_one_snapshot_and_all_targets_are_interrupted(){let(mut b,e)=setup(p(17));let attack=AttackSkill{area:Some(AreaRule{shape:AreaShape::Circle,target_mask:1,scale_per_mille:[1000;4],overlap_direction:GridPosition{x:1,y:0}}),..skill(p(17))};b.grant_skill(t(1),BattleSkill::Attack(attack)).unwrap();b.bind_hit_control(t(1),1,rule(ControlKind::Paralysis,200,ControlInterruption::Pending)).unwrap();b.bind_skill(t(1),attack).unwrap();b.submit(t(1),1,BattleInput::Attack(e[1])).unwrap();b.step().unwrap();assert_eq!(b.hit_control_feedback().len(),2);for target in &e[1..]{assert!(b.hit_control_feedback().iter().any(|f|f.target==*target&&f.at_ms==17&&f.result.is_ok()));assert_eq!(b.movement().world().control_state_milliseconds(*target,50).unwrap().move_bps,0);}}
#[test]fn projectile_modes_preserve_control_snapshot_after_skill_selection(){for mode in 0..3{let(mut b,e)=setup(p(17));let mut flight=ProjectileRule::single(n(1000),1,1);flight.mode=if mode==2{ProjectileMode::Explosion{radius:n(150)}}else{ProjectileMode::Pierce};if mode==1{flight.volley=ProjectileVolley::burst(3,50,2).unwrap();}let attack=skill(p(17));b.grant_skill(t(1),BattleSkill::Projectile{attack,flight}).unwrap();b.bind_hit_control(t(1),1,rule(ControlKind::Freeze,200,ControlInterruption::Pending)).unwrap();b.bind_projectile_skill(t(1),attack,flight).unwrap();b.grant_skill(t(1),BattleSkill::Attack(skill(TargetedAttack{skill:2,..p(0)}))).unwrap();b.submit(t(1),1,BattleInput::Attack(e[2])).unwrap();b.step().unwrap();b.submit(t(1),2,BattleInput::Skill(2)).unwrap();let mut notices=vec![];for _ in 0..8{b.clear_feedback();b.step().unwrap();notices.extend_from_slice(b.hit_control_feedback());}assert_eq!(notices.len(),if mode==1{4}else{2});assert!(notices.iter().all(|f|f.rule.spec.kind==ControlKind::Freeze&&f.result.is_ok()));}}
#[test]fn sub_frame_control_does_not_lose_an_unchanged_ai_chase(){let(mut b,e)=setup(p(17));bind(&mut b,p(17),rule(ControlKind::Stun,10,ControlInterruption::Pending));b.enable_autonomy(AutonomyConfig::default()).unwrap();b.bind(t(2),TargetedAttack{range:10,..p(137)}).unwrap();b.register_monster(t(2),AiSenses{aggro_radius:300,leash_radius:900,bonus_radius:300,attack_range:10,attack_break_range:20}).unwrap();b.set_perception_target(t(1),true).unwrap();b.submit(t(1),1,BattleInput::Attack(e[1])).unwrap();b.step().unwrap();let stopped=b.movement().view(2).unwrap().position.x;assert!(stopped>1010);b.submit(t(1),2,BattleInput::CancelAttack).unwrap();b.clear_feedback();b.step().unwrap();assert!(b.movement().view(2).unwrap().position.x<stopped);assert_eq!(b.view(2).unwrap().target,Some(e[0]));for _ in 0..5{b.clear_feedback();b.step().unwrap();}assert!(b.movement().world().health(e[0]).unwrap().current<100);}
