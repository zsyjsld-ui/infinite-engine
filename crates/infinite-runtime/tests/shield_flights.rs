use infinite_core::*;use infinite_runtime::*;use std::num::{NonZeroU16,NonZeroU32};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}fn t(id:u64)->ControlToken{ControlToken{id,epoch:1}}
fn p(x:i32,y:i32)->GridPosition{GridPosition{x,y}}
fn profile()->TargetedAttack{TargetedAttack{skill:5,timing_ms:CadenceTiming{cooldown:2000,recovery:None},windup_ms:87,range:4000,damage:n(10),require_sight:true}}
fn setup()->(BattleRuntime,Vec<EntityId>){let r=MovementRuntime::new(CollisionMap::new(p(0,0),n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();let mut b=BattleRuntime::with_hit_capacity(r,8,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:8,..ChasePolicy::default()},64).unwrap();let mut ids=vec![];for (id,x)in [(1,1000),(2,1500),(3,2000)]{let e=b.attach(t(id),p(x,1000),200,100,n(100),profile()).unwrap();b.enable_components(t(id),ComponentScope::Nearby).unwrap();b.configure_resource(t(id),100,100).unwrap();ids.push(e);if id!=1{b.set_area_target(e,1,id).unwrap();}}
let attack=AttackSkill{profile:profile(),area:None,resource_cost:5,physical:None};b.grant_skill(t(1),BattleSkill::Projectile{attack,flight:ProjectileRule::single(n(1000),10,1)}).unwrap();b.submit(t(1),1,BattleInput::Skill(5)).unwrap();(b,ids)}
fn shield(b:&mut BattleRuntime,who:u64,capacity:u32,duration:u32){b.grant_skill(t(who),BattleSkill::Shield(ShieldSkill{id:4,timing_ms:CadenceTiming{cooldown:3000,recovery:None},resource_cost:5,duration_ms:Some(n(duration)),profile:ShieldProfile::Absorb{capacity:n(capacity)}})).unwrap();b.submit(t(who),if who==1{2}else{1},BattleInput::Skill(4)).unwrap();}
fn step(b:&mut BattleRuntime,count:usize){for _ in 0..count{b.clear_feedback();b.step().unwrap();}}
#[test]fn first_hit_flight_is_delayed_and_snapshot_is_spatially_owned(){let(mut b,e)=setup();b.submit(t(1),2,BattleInput::Attack(e[2])).unwrap();step(&mut b,2);assert_eq!(b.active_projectiles(),1);assert!(b.impacts().is_empty());b.publish_components().unwrap();let mut f=ComponentFrame::new(n(256));f.capture(b.movement().world()).unwrap();let rows=ComponentSelector::new(None).select(&f,ViewRect{min:p(900,900),max:p(1200,1100)}).unwrap().to_vec();assert_eq!(rows.iter().filter(|r|r.record.key.kind==ComponentKind::Projectile).count(),1);step(&mut b,10);assert_eq!(b.active_projectiles(),0);assert_eq!(b.movement().world().health(e[1]).unwrap().current,90);assert_eq!(b.movement().world().health(e[2]).unwrap().current,100);}
#[test]fn cancelling_windup_keeps_cost_and_cooldown_but_launch_cannot_be_retracted(){let(mut b,e)=setup();b.submit(t(1),2,BattleInput::Attack(e[2])).unwrap();step(&mut b,1);b.submit(t(1),3,BattleInput::CancelAttack).unwrap();step(&mut b,12);assert_eq!(b.active_projectiles(),0);assert_eq!(b.movement().world().resource(e[0]).unwrap().current,95);assert_eq!(b.movement().world().health(e[1]).unwrap().current,100);let(mut b,e)=setup();b.submit(t(1),2,BattleInput::Attack(e[2])).unwrap();step(&mut b,2);b.submit(t(1),3,BattleInput::CancelAttack).unwrap();step(&mut b,10);assert_eq!(b.movement().world().health(e[1]).unwrap().current,90);}
#[test]fn committed_flight_survives_owner_death_but_session_revocation_cancels(){let(mut b,e)=setup();b.submit(t(1),2,BattleInput::Attack(e[2])).unwrap();step(&mut b,2);b.apply_periodic(PeriodicEffect{source:e[1],target:e[0],key:9,kind:PeriodicKind::Damage,amount:n(100),first_delay:1,interval:NonZeroU16::new(1).unwrap(),pulses:NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap();step(&mut b,10);assert_eq!(b.movement().world().health(e[0]).unwrap().current,0);assert_eq!(b.movement().world().health(e[1]).unwrap().current,90);let(mut b,e)=setup();b.submit(t(1),2,BattleInput::Attack(e[2])).unwrap();step(&mut b,2);b.revoke(t(1)).unwrap();step(&mut b,10);assert_eq!(b.active_projectiles(),0);assert_eq!(b.movement().world().health(e[1]).unwrap().current,100);}
#[test]fn shield_absorbs_projectile_and_zero_hp_damage_is_ordered(){let(mut b,e)=setup();shield(&mut b,2,7,1000);b.submit(t(1),2,BattleInput::Attack(e[2])).unwrap();step(&mut b,12);assert_eq!(b.movement().world().health(e[1]).unwrap().current,97);assert!(b.movement().world().shield(e[1]).unwrap().is_none());assert_eq!(b.impacts()[0].outcome.absorbed,7);b.publish_components().unwrap();assert!(!b.movement().world().components(e[1]).unwrap().iter().any(|r|r.key.kind==ComponentKind::Shield));}
#[test]fn shield_expires_on_exact_millisecond_before_same_time_damage(){let(mut b,e)=setup();shield(&mut b,2,20,87);b.bind_skill(t(1),AttackSkill{profile:profile(),area:None,resource_cost:0,physical:None}).unwrap();b.submit(t(1),2,BattleInput::Attack(e[1])).unwrap();step(&mut b,2);assert_eq!(b.movement().world().health(e[1]).unwrap().current,90);assert_eq!(b.impacts()[0].offset_micros,37000);}
#[test]fn mana_shield_admission_checks_post_cost_and_duplicate_does_not_charge(){let(mut b,e)=setup();let s=ShieldSkill{id:6,timing_ms:CadenceTiming{cooldown:1000,recovery:None},resource_cost:95,duration_ms:Some(n(5000)),profile:ShieldProfile::Mana{numerator:NonZeroU16::new(1).unwrap(),denominator:NonZeroU16::new(2).unwrap(),minimum_resource:n(10)}};b.grant_skill(t(1),BattleSkill::Shield(s)).unwrap();assert!(b.submit(t(1),2,BattleInput::Skill(6)).is_err());assert_eq!(b.movement().world().resource(e[0]).unwrap().current,100);shield(&mut b,1,20,200);assert!(b.submit(t(1),2,BattleInput::Skill(4)).unwrap().duplicate);assert_eq!(b.movement().world().resource(e[0]).unwrap().current,95);step(&mut b,4);b.publish_components().unwrap();assert!(b.movement().world().shield(e[0]).unwrap().is_none());}
#[test]fn moving_targets_are_sampled_at_authoritative_end_boundary(){let(mut b,e)=setup();b.submit(t(1),2,BattleInput::Attack(e[2])).unwrap();step(&mut b,2);b.submit(t(2),1,BattleInput::Move(Input::Direction{x:0,y:32767})).unwrap();step(&mut b,20);assert_eq!(b.movement().world().health(e[1]).unwrap().current,100);assert_eq!(b.movement().world().health(e[2]).unwrap().current,90);}
#[test]fn shield_projection_roundtrips_and_cannot_leak_owner_skills(){let(mut b,e)=setup();shield(&mut b,2,20,1000);b.publish_components().unwrap();let mut f=ComponentFrame::new(n(256));f.capture(b.movement().world()).unwrap();let v=ViewRect{min:p(0,0),max:p(4000,4000)};let mut sender=ComponentSender::new_with_definitions(1,Some(e[0]));let mut replica=ComponentReplica::new_with_definitions(1);let packet=sender.prepare(&f,v).unwrap().unwrap().to_vec();let ack=replica.apply(&packet).unwrap().acknowledgement();assert!(replica.apply(&packet).unwrap().duplicate);assert!(replica.states().iter().any(|r|r.entity==e[1]&&r.record.key.kind==ComponentKind::Shield));assert!(!replica.states().iter().any(|r|r.entity==e[1]&&r.record.key.kind==ComponentKind::Skill));sender.acknowledge_packet(&ack).unwrap();step(&mut b,20);b.publish_components().unwrap();f.capture(b.movement().world()).unwrap();replica.apply(sender.prepare(&f,v).unwrap().unwrap()).unwrap();assert!(!replica.states().iter().any(|r|r.record.key.kind==ComponentKind::Shield));}
#[test]
fn flight_visibility_follows_its_own_position_and_delayed_ack_removes_once() {
    let (mut b, e) = setup();
    b.submit(t(1), 2, BattleInput::Attack(e[2])).unwrap();
    step(&mut b, 6);
    b.publish_components().unwrap();
    let mut frame = ComponentFrame::new(n(256));
    frame.capture(b.movement().world()).unwrap();
    let view = ViewRect { min: p(1150, 990), max: p(1300, 1100) };
    assert!(!view.contains(b.movement().world().position(e[0]).unwrap()));
    let mut sender = ComponentSender::new_with_definitions(7, None);
    let mut replica = ComponentReplica::new_with_definitions(7);
    let first = sender.prepare(&frame, view).unwrap().unwrap().to_vec();
    let ack = replica.apply(&first).unwrap().acknowledgement();
    assert_eq!(replica.states().len(), 1);
    assert_eq!(replica.states()[0].record.key.kind, ComponentKind::Projectile);
    step(&mut b, 6);
    b.publish_components().unwrap();
    frame.capture(b.movement().world()).unwrap();
    assert_eq!(sender.pending_packet().unwrap(), first);
    assert!(replica.apply(&first).unwrap().duplicate);
    sender.acknowledge_packet(&ack).unwrap();
    let removal = sender.prepare(&frame, view).unwrap().unwrap().to_vec();
    replica.apply(&removal).unwrap();
    assert!(replica.states().is_empty());
    assert!(replica.apply(&removal).unwrap().duplicate);
    assert_eq!(b.movement().world().health(e[1]).unwrap().current, 90);
}
