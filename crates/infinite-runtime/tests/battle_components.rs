use std::num::{NonZeroU16,NonZeroU32};
use infinite_core::*;use infinite_runtime::*;
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn t(id:u64)->ControlToken{ControlToken{id,epoch:1}}
fn setup()->(BattleRuntime,EntityId,EntityId){let r=MovementRuntime::new(CollisionMap::new(GridPosition{x:0,y:0},n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();let mut b=BattleRuntime::new(r,2,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:2,..ChasePolicy::default()}).unwrap();let p=TargetedAttack{skill:1,timing_ms:CadenceTiming{cooldown:1000,recovery:None},windup_ms:600,range:1000,damage:n(10),require_sight:false};let mut ids=Vec::new();for id in 1..=2{ids.push(b.attach(t(id),GridPosition{x:1000+id as i32*100,y:1000},0,100,n(100),p).unwrap());b.configure_attributes(t(id),CombatAttributes{attack:10,defense:0,break_power:0,maximum_health:n(100),maximum_resource:100,level:NonZeroU16::new(1).unwrap()}).unwrap();b.enable_components(t(id),ComponentScope::Nearby).unwrap();}b.resolve_attributes();b.configure_resource(t(1),100,100).unwrap();let attack=AttackSkill{profile:p,area:None,resource_cost:5,physical:None};b.grant_skill(t(1),BattleSkill::Attack(attack)).unwrap();b.grant_skill(t(1),BattleSkill::Attack(AttackSkill{profile:TargetedAttack{skill:2,..p},..attack})).unwrap();b.bind_skill(t(1),attack).unwrap();let mut modifiers=BuffModifiers::default();modifiers.flat[AttributeKind::Attack as usize]=10;b.grant_skill(t(1),BattleSkill::Buff(BuffSkill{id:3,timing_ms:CadenceTiming{cooldown:1000,recovery:None},resource_cost:15,duration_ms:n(120000),modifiers})).unwrap();(b,ids[0],ids[1])}
#[test]fn buff_command_is_idempotent_long_lived_and_cancellation_keeps_cost_and_cooldown(){let(mut b,owner,_)=setup();let input=BattleInput::Skill(3);b.submit(t(1),1,input).unwrap();assert!(b.submit(t(1),1,input).unwrap().duplicate);b.publish_components().unwrap();assert_eq!(b.movement().world().resource(owner).unwrap().current,85);assert_eq!(b.movement().world().combat_attributes(owner).unwrap().attack,20);let effect=b.movement().world().components(owner).unwrap().iter().find(|r|r.key.kind==ComponentKind::Effect).unwrap();assert_eq!(effect.fields.get(4),Some(120000));let id=EffectId(TickTaskId{index:effect.key.instance,generation:effect.fields.get(1).unwrap()});b.submit(t(1),2,BattleInput::CancelBuff(id)).unwrap();assert!(b.submit(t(1),2,BattleInput::CancelBuff(id)).unwrap().duplicate);assert_eq!(b.movement().world().resource(owner).unwrap().current,85);assert_eq!(b.movement().world().combat_attributes(owner).unwrap().attack,10);assert!(b.submit(t(1),3,input).is_err());b.publish_components().unwrap();assert!(!b.movement().world().components(owner).unwrap().iter().any(|r|r.key.kind==ComponentKind::Effect));}
#[test]fn skill_switch_cancels_windup_without_refunding_or_clearing_cooldowns(){let(mut b,owner,target)=setup();b.submit(t(1),1,BattleInput::Attack(target)).unwrap();b.step().unwrap();assert!(b.view(1).unwrap().windup.is_some());assert!(b.submit(t(1),2,BattleInput::Skill(3)).is_err());assert_eq!(b.movement().world().resource(owner).unwrap().current,95);let receipt=b.submit(t(1),2,BattleInput::Skill(2)).unwrap();assert!(receipt.cancelled_cast.is_some());b.submit(t(1),3,BattleInput::Skill(1)).unwrap();b.submit(t(1),4,BattleInput::Attack(target)).unwrap();b.clear_feedback();b.step().unwrap();assert!(b.view(1).unwrap().windup.is_none());assert_eq!(b.movement().world().resource(owner).unwrap().current,95);assert!(b.submit(t(1),5,BattleInput::Skill(999)).is_err());}
#[test]fn owner_private_resources_and_skills_nearby_buffs_and_ack_baselines(){let(mut b,owner,other)=setup();b.submit(t(1),1,BattleInput::Skill(3)).unwrap();b.step().unwrap();b.publish_components().unwrap();let mut frame=ComponentFrame::new(n(256));frame.capture(b.movement().world()).unwrap();let view=ViewRect{min:GridPosition{x:0,y:0},max:GridPosition{x:5000,y:5000}};let mut owner_sender=ComponentSender::new_with_definitions(1,Some(owner));let mut owner_replica=ComponentReplica::new_with_definitions(1);let first=owner_sender.prepare(&frame,view).unwrap().unwrap().to_vec();let ack=owner_replica.apply(&first).unwrap().acknowledgement();assert!(owner_replica.apply(&first).unwrap().duplicate);let mut stranger=ComponentSelector::new(Some(other));let visible=stranger.select(&frame,view).unwrap();assert!(visible.iter().any(|v|v.entity==owner&&v.record.key.kind==ComponentKind::Effect));assert!(!visible.iter().any(|v|v.entity==owner&&v.record.scope==ComponentScope::Owner));let outside=ViewRect{min:GridPosition{x:20000,y:20000},max:GridPosition{x:21000,y:21000}};assert!(!stranger.select(&frame,outside).unwrap().iter().any(|v|v.entity==owner));b.restore_resource(t(1),10).unwrap();b.clear_feedback();b.step().unwrap();b.publish_components().unwrap();frame.capture(b.movement().world()).unwrap();assert_eq!(owner_sender.pending_packet().unwrap(),first);owner_sender.acknowledge_packet(&ack).unwrap();let delta=owner_sender.prepare(&frame,view).unwrap().unwrap().to_vec();let mut malformed=delta.clone();malformed.pop();let before=owner_replica.states().to_vec();assert!(owner_replica.apply(&malformed).is_err());assert_eq!(owner_replica.states(),before);owner_sender.acknowledge_packet(&owner_replica.apply(&delta).unwrap().acknowledgement()).unwrap();assert_eq!(owner_replica.states(),ComponentSelector::new(Some(owner)).select(&frame,view).unwrap());b.clear_feedback();b.step().unwrap();assert_eq!(b.publish_components().unwrap(),0);frame.capture(b.movement().world()).unwrap();assert!(owner_sender.prepare(&frame,view).unwrap().is_none());}
#[test]fn cannot_cancel_someone_elses_buff_or_reset_it_by_reconnecting(){let(mut b,owner,_)=setup();b.submit(t(1),1,BattleInput::Skill(3)).unwrap();let state=b.movement().world().next_effect_milliseconds().unwrap().unwrap();assert!(b.submit(t(2),1,BattleInput::CancelBuff(state.id)).is_err());let renewed=ControlToken{id:1,epoch:2};b.renew(renewed).unwrap();assert!(b.submit(renewed,1,BattleInput::Skill(3)).is_err());assert_eq!(b.movement().world().resource(owner).unwrap().current,85);assert_eq!(b.movement().world().effect_state(state.id).unwrap().expires_at.0,120000);}
#[test]fn instant_buff_observes_zero_delay_state_before_charging(){let(mut b,owner,_)=setup();b.apply_periodic(PeriodicEffect{source:owner,target:owner,key:98,kind:PeriodicKind::DrainResource,amount:n(100),first_delay:0,interval:NonZeroU16::new(50).unwrap(),pulses:NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap();b.apply_periodic(PeriodicEffect{source:owner,target:owner,key:99,kind:PeriodicKind::RestoreResource,amount:n(15),first_delay:0,interval:NonZeroU16::new(50).unwrap(),pulses:NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap();b.submit(t(1),1,BattleInput::Skill(3)).unwrap();assert_eq!(b.movement().world().resource(owner).unwrap().current,0);assert_eq!(b.effect_events()[0].scheduled_at.0,0);assert_eq!(b.movement().tick().0,0);}
#[test]fn dirty_projection_retains_state_changes_across_feedback_clear_and_expiry(){let(mut b,owner,_)=setup();b.publish_components().unwrap();b.apply_buff(AttributeBuff{source:owner,target:owner,key:7,duration:NonZeroU16::new(37).unwrap(),modifiers:BuffModifiers::default()}).unwrap();assert!(b.publish_components().unwrap()>0);b.step().unwrap();b.clear_feedback();assert!(b.publish_components().unwrap()>0);assert!(!b.movement().world().components(owner).unwrap().iter().any(|r|r.key.kind==ComponentKind::Effect));assert_eq!(b.publish_components().unwrap(),0);}

#[test]fn selecting_skill_preserves_unrelated_manual_movement(){let(mut b,_,_)=setup();b.submit(t(1),1,BattleInput::Move(Input::Direction{x:32767,y:0})).unwrap();b.submit(t(1),2,BattleInput::Skill(2)).unwrap();assert_eq!(b.view(1).unwrap().retired_sequence,0);b.step().unwrap();assert_eq!(b.movement().view(1).unwrap().input,Input::Direction{x:32767,y:0});}
#[test]fn buff_kind_conflict_rejects_before_resource_or_cooldown(){let(mut b,owner,_)=setup();let id=b.apply_periodic(PeriodicEffect{source:owner,target:owner,key:3,kind:PeriodicKind::Heal,amount:n(1),first_delay:1000,interval:NonZeroU16::new(1000).unwrap(),pulses:NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap().id;assert!(b.submit(t(1),1,BattleInput::Skill(3)).is_err());assert_eq!(b.movement().world().resource(owner).unwrap().current,100);b.cancel_effect(id).unwrap();b.submit(t(1),1,BattleInput::Skill(3)).unwrap();assert_eq!(b.movement().world().resource(owner).unwrap().current,85);}

fn project_owner(b: &mut BattleRuntime, owner: EntityId, stream: u64) -> Vec<u8> {
    b.publish_components().unwrap();
    let mut frame = ComponentFrame::new(n(256));
    frame.capture(b.movement().world()).unwrap();
    let view = ViewRect { min: GridPosition::default(), max: GridPosition { x: 5000, y: 5000 } };
    let mut sender = ComponentSender::new_with_definitions(stream, Some(owner));
    sender.prepare(&frame, view).unwrap().unwrap().to_vec()
}

fn advance_clock(b: &mut BattleRuntime, ticks: usize) {
    for _ in 0..ticks {
        b.step().unwrap();
        b.clear_feedback();
    }
}

#[test]
fn live_renewal_preserves_damage_position_cooldown_and_buff_but_rejects_stale_writes() {
    let (mut b, owner, _) = setup();
    let old = t(1);
    let fresh = ControlToken { epoch: 2, ..old };
    let cast = BattleInput::Skill(3);
    b.submit(old, 1, cast).unwrap();
    let previous = project_owner(&mut b, owner, 11);
    let position = GridPosition { x: 1850, y: 2000 };
    b.relocate(old, position).unwrap();
    b.apply_trusted_damage(old, 11).unwrap();
    b.restore_resource(old, 5).unwrap();
    advance_clock(&mut b, 6);
    b.revoke(old).unwrap();
    b.renew(fresh).unwrap();
    let effect = b.movement().world().next_effect_milliseconds().unwrap().unwrap();
    assert!(b.submit(old, 2, BattleInput::CancelBuff(effect.id)).is_err());
    assert!(b.relocate(old, GridPosition { x: 50, y: 50 }).is_err());
    assert!(b.apply_trusted_damage(old, 9).is_err());
    assert!(b.submit(fresh, 1, cast).is_err());
    let image = b.snapshot_player(fresh).unwrap();
    assert_eq!((image.health.current, image.position), (89, position));
    let mut replica = ComponentReplica::new_with_definitions(12);
    replica.apply(&project_owner(&mut b, owner, 12)).unwrap();
    assert!(replica.apply(&previous).is_err());
    let field = |kind, instance, slot| replica.states().iter().find(|v|
        v.entity == owner && v.record.key == ComponentKey { kind, instance }
    ).unwrap().record.fields.get(slot);
    assert_eq!(field(ComponentKind::Attributes, 1, 1), Some(90));
    assert_eq!(field(ComponentKind::Skill, 3, 7), Some(1000));
    assert_eq!(field(ComponentKind::Effect, effect.id.0.index, 4), Some(120_000));
}

#[test]
fn restarted_player_uses_remaining_cooldown_for_both_owner_replica_and_next_cast() {
    let (mut b, _, _) = setup();
    let cast = BattleInput::Skill(3);
    b.submit(t(1), 1, cast).unwrap();
    b.apply_trusted_damage(t(1), 11).unwrap();
    advance_clock(&mut b, 6);
    b.revoke(t(1)).unwrap();
    let bytes = b.retire_player(t(1)).unwrap().encode_snapshot();
    let saved = OfflinePlayer::decode_snapshot(&bytes, 300).unwrap();

    let (mut restored, _, _) = setup();
    restored.despawn_attached(t(1)).unwrap();
    let token = ControlToken { id: 1, epoch: 2 };
    let profile = TargetedAttack { skill: 1, timing_ms: CadenceTiming { cooldown: 1000, recovery: None },
        windup_ms: 600, range: 1000, damage: n(10), require_sight: false };
    let owner = restored.attach(token, saved.position, 0, saved.health.current, saved.health.maximum, profile).unwrap();
    restored.restore_player(token, &saved).unwrap();
    let mut replica = ComponentReplica::new_with_definitions(12);
    replica.apply(&project_owner(&mut restored, owner, 12)).unwrap();
    let skill = replica.states().iter().find(|v| v.entity == owner
        && v.record.key == ComponentKey { kind: ComponentKind::Skill, instance: 3 }).unwrap();
    assert_eq!(skill.record.fields.get(7), Some(700));
    assert_eq!(restored.snapshot_player(token).unwrap().health.current, 89);
    advance_clock(&mut restored, 13);
    assert!(restored.submit(token, 1, cast).is_err());
    assert_eq!(restored.movement().world().resource(owner).unwrap().current, 85);
    advance_clock(&mut restored, 1);
    restored.submit(token, 2, cast).unwrap();
    assert!(restored.submit(token, 2, cast).unwrap().duplicate);
    assert_eq!(restored.movement().world().resource(owner).unwrap().current, 70);
}
