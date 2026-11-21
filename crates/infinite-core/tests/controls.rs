use infinite_core::*;use std::num::{NonZeroU16,NonZeroU32};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn actor(w:&mut World)->EntityId{let e=w.spawn(GridPosition::default()).unwrap();w.configure_health(e,100,n(100)).unwrap();e}
fn spec(kind:ControlKind,ms:u32,bps:u16)->ControlSpec{ControlSpec{kind,duration_ms:n(ms),move_bps:bps}}
fn setup()->(World,EntityId,EntityId){let mut w=World::default();w.use_millisecond_effects().unwrap();let a=actor(&mut w);let b=actor(&mut w);(w,a,b)}
#[test]fn hard_control_families_share_one_deadline_and_slow_survives_expiry(){let(mut w,a,b)=setup();let first=w.apply_control_milliseconds(a,b,spec(ControlKind::Freeze,100,0),0).unwrap();let second=w.apply_control_milliseconds(a,b,spec(ControlKind::Stun,150,0),25).unwrap();assert_eq!(first.id,second.id);w.apply_control_milliseconds(a,b,spec(ControlKind::Slow,300,5000),0).unwrap();assert_eq!(w.active_effects(),2);assert_eq!(w.control_state_milliseconds(b,174).unwrap().move_bps,0);assert_eq!(w.control_state_milliseconds(b,175).unwrap().move_bps,5000);let mut out=vec![];w.resolve_effects_milliseconds(175,1,&mut out,&mut vec![]).unwrap();assert_eq!(out[0].id,first.id);assert_eq!(w.control_state_milliseconds(b,300).unwrap(),ControlState::default());}
#[test]fn control_and_periodic_tasks_keep_shared_acceptance_order(){let(mut w,a,b)=setup();let control=w.apply_control_milliseconds(a,b,spec(ControlKind::Stun,125,0),0).unwrap();let periodic=w.apply_periodic_milliseconds(PeriodicEffect{source:a,target:b,key:0,kind:PeriodicKind::Damage,amount:n(1),first_delay:125,interval:NonZeroU16::new(250).unwrap(),pulses:NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace},0).unwrap();let mut out=vec![];w.resolve_effects_milliseconds(125,2,&mut out,&mut vec![]).unwrap();assert_eq!(out.iter().map(|e|e.id).collect::<Vec<_>>(),vec![control.id,periodic.id]);assert_eq!(w.health(b).unwrap().current,99);}
#[test]fn source_departure_does_not_dispel_control_and_recycled_target_is_clean(){let(mut w,a,b)=setup();w.apply_control_milliseconds(a,b,spec(ControlKind::Freeze,125,0),0).unwrap();w.despawn(a).unwrap();assert_eq!(w.control_state_milliseconds(b,124).unwrap().move_bps,0);let mut out=vec![];w.resolve_effects_milliseconds(125,2,&mut out,&mut vec![]).unwrap();assert!(matches!(out[0].kind,EffectEventKind::ControlEnded{kind:ControlKind::Freeze,reason:EffectEnd::Expired}));let a=actor(&mut w);w.apply_control_milliseconds(a,b,spec(ControlKind::Stun,200,0),125).unwrap();w.despawn(b).unwrap();let fresh=actor(&mut w);assert_eq!(w.control_state_milliseconds(fresh,130).unwrap(),ControlState::default());assert_eq!(w.active_effects(),0);}

#[test]
fn short_refreshed_controls_retain_type_source_identity_and_exact_end_time(){
 let(mut w,a,b)=setup();let c=actor(&mut w);
 let hard=w.apply_control_milliseconds(a,b,spec(ControlKind::Freeze,17,0),0).unwrap();
 let slow=w.apply_control_milliseconds(a,b,spec(ControlKind::Slow,30,4000),0).unwrap();
 let refreshed=w.apply_control_milliseconds(c,b,spec(ControlKind::Stun,20,0),10).unwrap();
 assert_eq!(hard.id,refreshed.id);assert_eq!(refreshed.expires_at,Tick(30));
 let mut out=vec![];w.resolve_effects_milliseconds(50,2,&mut out,&mut vec![]).unwrap();
 assert_eq!(out.len(),2);
 assert_eq!((out[0].id,out[0].source,out[0].target,out[0].scheduled_at),(hard.id,c,b,Tick(30)));
 assert_eq!(out[0].kind,EffectEventKind::ControlEnded{kind:ControlKind::Stun,reason:EffectEnd::Expired});
 assert_eq!((out[1].id,out[1].source,out[1].scheduled_at),(slow.id,a,Tick(30)));
 assert_eq!(out[1].kind,EffectEventKind::ControlEnded{kind:ControlKind::Slow,reason:EffectEnd::Expired});
 assert!(out.iter().all(|e|e.ended==Some(EffectEnd::Expired)));
 assert_eq!(w.control_state_milliseconds(b,50).unwrap(),ControlState::default());
 assert!(w.effect_state(hard.id).is_err());
}
#[test]
fn manual_control_end_is_typed_and_recycled_slot_cannot_end_new_control(){
 let(mut w,a,b)=setup();let applied=w.apply_control_milliseconds(a,b,spec(ControlKind::Paralysis,100,0),0).unwrap();
 let end=w.cancel_effect_milliseconds(applied.id,7).unwrap();
 assert_eq!((end.id,end.scheduled_at,end.ended),(applied.id,Tick(7),Some(EffectEnd::Manual)));
 assert_eq!(end.kind,EffectEventKind::ControlEnded{kind:ControlKind::Paralysis,reason:EffectEnd::Manual});
 let fresh=w.apply_control_milliseconds(a,b,spec(ControlKind::Freeze,9,0),7).unwrap();
 assert_ne!(fresh.id,applied.id);assert!(w.cancel_effect_milliseconds(applied.id,8).is_err());
 let mut out=vec![];w.resolve_effects_milliseconds(50,2,&mut out,&mut vec![]).unwrap();
 assert_eq!(out.len(),1);assert_eq!(out[0].id,fresh.id);assert_eq!(out[0].scheduled_at,Tick(16));
 assert_eq!(out[0].kind,EffectEventKind::ControlEnded{kind:ControlKind::Freeze,reason:EffectEnd::Expired});
}
#[test]fn control_namespace_does_not_collide_with_damage_status_or_owner_cancel(){let(mut w,a,b)=setup();let c=w.apply_control_milliseconds(a,b,spec(ControlKind::Paralysis,300,0),0).unwrap();let d=w.apply_hit_status_milliseconds(a,b,HitStatus{key:0,damage:n(3),interval_ms:NonZeroU16::new(250).unwrap(),duration_ms:n(500)},0).unwrap();assert_ne!(c.id,d.id);let mut owned=vec![];w.hit_statuses_from(a,&mut owned);assert_eq!(owned,vec![d.id]);w.cancel_effect_milliseconds(c.id,10).unwrap();assert_eq!(w.control_state_milliseconds(b,10).unwrap(),ControlState::default());assert!(w.effect_state(d.id).is_ok());}
#[test]fn invalid_or_overflow_control_is_atomic_and_death_clears_controls(){let(mut w,a,b)=setup();for (s,at) in [(spec(ControlKind::Slow,1,0),0),(spec(ControlKind::Freeze,1,1),0),(spec(ControlKind::Freeze,2,0),u64::MAX)]{assert!(w.apply_control_milliseconds(a,b,s,at).is_err());assert_eq!(w.active_effects(),0);}w.apply_control_milliseconds(a,b,spec(ControlKind::Stun,300,0),0).unwrap();let before=w.health(b).unwrap();let mut results=[Err(HealthError::Unconfigured)];w.apply_health_commands(&[HealthCommand::Damage{entity:b,amount:100}],&mut results,&mut [HealthChange{entity:b,before,after:before}]).unwrap();assert!(results[0].is_ok());assert_eq!(w.clear_depleted_hit_statuses(b).unwrap(),1);assert_eq!(w.control_state_milliseconds(b,1).unwrap(),ControlState::default());}
#[test]fn mixed_due_cohorts_keep_acceptance_order_under_bounded_draining(){let(mut w,a,_)=setup();let mut expected=vec![];for _ in 0..256{let e=actor(&mut w);w.apply_control_milliseconds(a,e,spec(ControlKind::Slow,300,5000),0).unwrap();let id=w.apply_control_milliseconds(a,e,spec(ControlKind::Stun,100,0),0).unwrap().id;expected.push((e,id));}let mut out=vec![];let mut observed=vec![];for _ in 0..2{let report=w.resolve_effects_milliseconds(100,128,&mut out,&mut vec![]).unwrap();assert_eq!(report.processed,128);observed.extend(out.iter().map(|e|(e.target,e.id)));}assert_eq!(observed,expected);assert_eq!(w.active_effects(),256);for(e,_)in &expected{assert_eq!(w.control_state_milliseconds(*e,100).unwrap().move_bps,5000);}for _ in 0..2{w.resolve_effects_milliseconds(300,128,&mut out,&mut vec![]).unwrap();}assert_eq!(w.active_effects(),0);}

#[test]
fn shorter_control_hit_preserves_existing_longer_control_source_and_kind(){
 let(mut w,a,b)=setup();let c=actor(&mut w);
 let long=w.apply_control_milliseconds(a,b,spec(ControlKind::Freeze,300,0),0).unwrap();
 let short=w.apply_control_milliseconds(c,b,spec(ControlKind::Stun,50,0),10).unwrap();
 assert_eq!(long.id,short.id);assert_eq!(short.expires_at,Tick(300));
 let state=w.effect_state(long.id).unwrap();
 assert_eq!(state.source,a);
 assert_eq!(state.kind,EffectStateKind::Control{kind:ControlKind::Freeze,move_bps:0});
 let mut out=vec![];w.resolve_effects_milliseconds(300,4,&mut out,&mut vec![]).unwrap();
 assert_eq!(out.len(),1);assert_eq!(out[0].source,a);
 assert_eq!(out[0].kind,EffectEventKind::ControlEnded{kind:ControlKind::Freeze,reason:EffectEnd::Expired});
}
