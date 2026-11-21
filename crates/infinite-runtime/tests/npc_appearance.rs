use infinite_core::*;use infinite_runtime::*;use std::num::NonZeroU32;
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn t(id:u64)->ControlToken{ControlToken{id,epoch:1}}
fn p(x:i32)->GridPosition{GridPosition{x,y:256}}
fn attack()->TargetedAttack{TargetedAttack{skill:1,timing_ms:CadenceTiming{cooldown:1000,recovery:None},windup_ms:0,range:1000,damage:n(20),require_sight:false}}
fn profile()->TemporaryNpcProfile{TemporaryNpcProfile{maximum_health:n(20),corpse_ticks:3,senses:AiSenses{aggro_radius:1,leash_radius:3,bonus_radius:1,attack_range:1,attack_break_range:1},attack:TargetedAttack{range:1,damage:n(1),..attack()},speed:0}}
fn setup(capacity:usize)->BattleRuntime{let movement=MovementRuntime::new(CollisionMap::new(p(0),n(64),n(64),n(256)).unwrap(),Config{max_controllers:capacity,commands_per_tick:capacity,..Config::default()}).unwrap();let mut b=BattleRuntime::with_hit_capacity(movement,capacity,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:capacity,..ChasePolicy::default()},128).unwrap();b.enable_autonomy(AutonomyConfig::default()).unwrap();b.enable_npc_lifecycle(16).unwrap();b.attach(t(1),p(100),0,100,n(100),attack()).unwrap();b}
#[test]fn player_and_summon_lifecycle_have_distinct_typed_identity(){
 let mut b=setup(3);let owner=b.movement().view(1).unwrap().entity;b.set_player_presence(t(1),true).unwrap();
 let actor=|b:&BattleRuntime,e|b.movement().world().components(e).unwrap().iter().find_map(|r|ActorState::decode(r).ok()).unwrap();
 assert_eq!(actor(&b,owner),ActorState::Player{online:true});
 let ticket=b.reserve_npc_appearance(t(2),p(300),7,profile()).unwrap();let summon=b.realize_npc_appearance(ticket).unwrap();
 assert_eq!(actor(&b,summon),ActorState::Summon{species:n(7),phase:ActorPhase::Appearing});assert!(b.movement().world().health(summon).is_err());
 b.activate_npc_appearance(t(2)).unwrap();assert_eq!(actor(&b,summon),ActorState::Summon{species:n(7),phase:ActorPhase::Active});
 b.set_player_presence(t(1),false).unwrap();assert_eq!(actor(&b,owner),ActorState::Player{online:false});assert!(b.set_player_presence(t(2),true).is_err());
}
#[test]
fn future_target_tickets_transfer_and_release_independently(){
    let mut b=setup(4);b.configure_effect_work_limit(n(32)).unwrap();
    let a=b.reserve_npc_appearance_with_target(t(2),p(200),7,profile(),1,2).unwrap();
    let cancelled=b.reserve_npc_appearance_with_target(t(3),p(250),7,profile(),1,3).unwrap();
    let target=b.attach(t(4),p(400),0,100,n(100),attack()).unwrap();
    let attack=AttackSkill{profile:TargetedAttack{windup_ms:1000,..attack()},area:None,resource_cost:0,physical:None};
    b.grant_skill(t(1),BattleSkill::Projectile{attack,flight:ProjectileRule::single(n(1000),1,1)}).unwrap();
    b.bind_hit_status(t(1),1,HitStatus{key:1,damage:n(1),interval_ms:std::num::NonZeroU16::new(250).unwrap(),duration_ms:n(1000)}).unwrap();
    b.submit(t(1),1,BattleInput::Skill(1)).unwrap();b.submit(t(1),2,BattleInput::Attack(target)).unwrap();b.step().unwrap();b.clear_feedback();
    b.set_area_target(target,1,4).unwrap();let first=b.realize_npc_appearance(a).unwrap();
    assert_eq!(b.movement().world().effect_slot_reservation_counts(),(2,2));assert!(matches!(b.movement().world().health(first),Err(HealthError::Unconfigured)));
    b.release_npc_appearance(cancelled).unwrap();assert!(b.release_npc_appearance(cancelled).is_err());
    let replacement=b.reserve_npc_appearance_with_target(t(5),p(300),7,profile(),1,5).unwrap();
    let second=b.realize_npc_appearance(replacement).unwrap();assert_eq!(b.movement().world().effect_slot_reservation_counts(),(3,3));
    assert_eq!(b.activate_npc_appearance(t(2)).unwrap(),first);assert_eq!(b.activate_npc_appearance(t(5)).unwrap(),second);
    assert_eq!(b.pending_npc_appearances(),0);b.submit(t(1),3,BattleInput::CancelAttack).unwrap();b.clear_feedback();b.step().unwrap();
    assert_eq!(b.movement().world().effect_slot_reservation_counts(),(0,0));
}
#[test]fn hidden_reservation_blocks_competing_births_without_creating_an_entity(){
    let mut b=setup(2);let ticket=b.reserve_npc_appearance(t(2),p(300),7,profile()).unwrap();
    assert_eq!(b.pending_npc_appearances(),1);assert_eq!(b.npc_birth_room(),0);
    assert_eq!(b.pending_npc_positions().collect::<Vec<_>>(),vec![p(300)]);
    assert_eq!(b.movement().world().len(),1);assert!(b.movement().view(2).is_err());
    assert!(b.attach(t(3),p(500),0,20,n(20),attack()).is_err());
    let mut frame=CombatFrame::new_milliseconds(n(512));b.capture_combat(&mut frame).unwrap();
    let mut sender=CombatSyncSender::new_milliseconds(7,CombatSyncConfig::default()).unwrap();
    sender.observe(&frame,ViewRect{min:p(0),max:p(1000)}).unwrap();
    let mut replica=CombatReplica::new_milliseconds(7);replica.apply(sender.prepare().unwrap().unwrap()).unwrap();assert_eq!(replica.states().len(),1);
    for _ in 0..100{b.step().unwrap();}let entity=b.realize_npc_appearance(ticket).unwrap();
    assert_eq!(b.pending_npc_appearances(),0);assert_eq!(b.npc_birth_room(),0);assert!(b.is_npc_appearance(entity));
    assert!(b.realize_npc_appearance(ticket).is_err());assert_eq!(b.activate_npc_appearance(t(2)).unwrap(),entity);
}
#[test]fn reservation_protects_identity_from_players_and_natural_groups(){
    let mut b=setup(4);b.resize_npc_population(2).unwrap();let ticket=b.reserve_npc_appearance(t(2),p(300),7,profile()).unwrap();
    assert!(b.attach(t(2),p(500),0,20,n(20),attack()).is_err());
    assert!(b.spawn_npc_appearance(t(2),p(500),7,profile()).is_err());
    let profile=NpcGroupProfile{life:SpawnTemplate{maximum_health:n(20),corpse_ticks:3,respawn_ticks:5,ai:None},senses:profile().senses,attack:profile().attack,speed:0};
    let mut output=vec![];let mut budget=SpawnBudget::new(3,2).unwrap();
    for ids in [vec![t(2)],vec![t(3),t(4),t(5)]]{let positions=vec![p(500);ids.len()];assert!(b.spawn_npc_group(1,None,profile,&ids,&positions,&mut budget,&mut output).is_err());assert_eq!(budget.remaining_members(),3);assert!(output.is_empty());}
    b.spawn_npc_group(1,None,profile,&[t(3),t(4)],&[p(500),p(600)],&mut budget,&mut output).unwrap();
    assert_eq!(b.npc_birth_room(),0);let e=b.realize_npc_appearance(ticket).unwrap();b.activate_npc_appearance(t(2)).unwrap();assert_eq!(b.movement().world().len(),4);assert!(b.movement().world().health(e).is_ok());
}
#[test]fn released_ticket_cannot_consume_new_reservation_with_same_identity(){
    let mut b=setup(2);let first=b.reserve_npc_appearance(t(2),p(300),7,profile()).unwrap();b.release_npc_appearance(first).unwrap();
    assert_eq!(b.npc_birth_room(),1);let second=b.reserve_npc_appearance(t(2),p(400),7,profile()).unwrap();assert_ne!(first,second);
    assert!(b.release_npc_appearance(first).is_err());assert!(b.realize_npc_appearance(first).is_err());assert_eq!(b.pending_npc_appearances(),1);
    let e=b.realize_npc_appearance(second).unwrap();assert_eq!(b.movement().world().position(e).unwrap(),p(400));
}
#[test]fn invalid_hidden_birth_never_consumes_capacity(){
    let mut b=setup(2);assert!(b.reserve_npc_appearance(t(2),p(-1),7,profile()).is_err());assert!(b.reserve_npc_appearance(t(1),p(300),7,profile()).is_err());
    assert!(b.reserve_npc_appearance(t(2),p(300),0,profile()).is_err());assert_eq!(b.pending_npc_appearances(),0);assert_eq!(b.npc_birth_room(),1);
}
#[test]fn visible_appearance_cannot_receive_direct_attacks_or_act(){let mut b=setup(4);let e=b.spawn_npc_appearance(t(2),p(300),7,profile()).unwrap();assert!(b.is_npc_appearance(e));assert!(matches!(b.movement().world().health(e),Err(HealthError::Unconfigured)));assert!(b.submit(t(1),1,BattleInput::Attack(e)).is_err());assert!(b.submit(t(2),1,BattleInput::Move(Input::Direction{x:32767,y:0})).is_err());assert!(b.bind(t(2),attack()).is_err());for _ in 0..4{b.step().unwrap();}assert_eq!(b.movement().world().position(e).unwrap(),p(300));assert!(b.timeline().is_empty());let mut frame=CombatFrame::new_milliseconds(n(512));b.capture_combat(&mut frame).unwrap();let mut sender=CombatSyncSender::new_milliseconds(7,CombatSyncConfig::default()).unwrap();sender.observe(&frame,ViewRect{min:p(0),max:p(1000)}).unwrap();let packet=sender.prepare().unwrap().unwrap();let mut replica=CombatReplica::new_milliseconds(7);let applied=replica.apply(packet).unwrap();assert!(replica.states().iter().any(|v|v.entity==e&&v.health.is_none()));sender.acknowledge_packet(&applied.acknowledgement()).unwrap();b.activate_npc_appearance(t(2)).unwrap();b.step().unwrap();b.capture_combat(&mut frame).unwrap();sender.observe(&frame,ViewRect{min:p(0),max:p(1000)}).unwrap();replica.apply(sender.prepare().unwrap().unwrap()).unwrap();assert_eq!(replica.states().iter().find(|v|v.entity==e).unwrap().health.unwrap().current,20);}
#[test]fn activation_reuses_identity_and_dies_without_natural_slot_or_respawn(){let mut b=setup(4);let e=b.spawn_npc_appearance(t(2),p(300),7,profile()).unwrap();assert_eq!(b.activate_npc_appearance(t(2)).unwrap(),e);assert!(!b.is_npc_appearance(e));assert_eq!(b.movement().world().health(e).unwrap().current,20);assert_eq!(b.npc_population().alive,0);assert!(b.activate_npc_appearance(t(2)).is_err());b.submit(t(1),1,BattleInput::Attack(e)).unwrap();b.step().unwrap();assert_eq!(b.movement().world().health(e).unwrap().current,0);for _ in 0..5{b.clear_feedback();b.step().unwrap();}assert!(b.movement().world().position(e).is_err());assert!(b.movement().control_for(e).is_none());assert_eq!(b.movement().world().len(),1);assert_eq!(b.npc_population().alive,0);}
#[test]fn appearance_reserves_fighter_capacity_until_activation_or_removal(){let mut b=setup(2);let e=b.spawn_npc_appearance(t(2),p(300),7,profile()).unwrap();assert_eq!(b.npc_birth_room(),0);assert!(b.attach(t(3),p(500),0,20,n(20),attack()).is_err());assert!(b.activate_npc_appearance(ControlToken{epoch:2,..t(2)}).is_err());assert!(b.is_npc_appearance(e));b.activate_npc_appearance(t(2)).unwrap();assert_eq!(b.npc_birth_room(),0);let mut b=setup(2);b.spawn_npc_appearance(t(2),p(300),7,profile()).unwrap();b.remove_npc_appearance(t(2)).unwrap();assert_eq!(b.npc_birth_room(),1);assert!(b.attach(t(3),p(500),0,20,n(20),attack()).is_ok());}
#[test]fn area_and_first_hit_projectile_ignore_unconfigured_appearance(){for projectile in [false,true]{let mut b=setup(8);let ghost=b.spawn_npc_appearance(t(2),p(200),7,profile()).unwrap();let live=b.attach(t(3),p(400),0,100,n(100),attack()).unwrap();b.set_area_target(ghost,1,0).unwrap();b.set_area_target(live,1,1).unwrap();let skill=AttackSkill{profile:attack(),area:if projectile{None}else{Some(AreaRule{shape:AreaShape::Circle,target_mask:1,scale_per_mille:[1000;4],overlap_direction:p(1)})},resource_cost:0,physical:None};if projectile{b.bind_projectile_skill(t(1),skill,ProjectileRule::single(n(8000),1,1)).unwrap();}else{b.bind_skill(t(1),skill).unwrap();}b.submit(t(1),1,BattleInput::Attack(live)).unwrap();for _ in 0..3{b.step().unwrap();}assert_eq!(b.movement().world().health(live).unwrap().current,80);assert!(matches!(b.movement().world().health(ghost),Err(HealthError::Unconfigured)));assert!(!b.timeline().iter().any(|e|e.target==ghost));}}
#[test]fn rejected_appearance_configuration_leaves_no_world_or_controller(){let mut b=setup(4);let bad=TemporaryNpcProfile{senses:AiSenses{leash_radius:0,..profile().senses},..profile()};assert!(b.spawn_npc_appearance(t(2),p(300),7,bad).is_err());assert_eq!(b.movement().world().len(),1);assert!(b.movement().view(2).is_err());assert!(b.spawn_npc_appearance(t(2),p(-1),7,profile()).is_err());assert_eq!(b.movement().world().len(),1);}
