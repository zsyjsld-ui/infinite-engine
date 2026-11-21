use infinite_core::*;
use std::num::{NonZeroU16,NonZeroU32};
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
fn actor(w:&mut World)->EntityId{let e=w.spawn(GridPosition::default()).unwrap();w.configure_health(e,50,n(100)).unwrap();w.configure_resource(e,20,100).unwrap();e}
fn pulse(e:EntityId,kind:PeriodicKind)->PeriodicEffect{PeriodicEffect{source:e,target:e,key:1,kind,amount:n(5),first_delay:0,interval:NonZeroU16::new(2).unwrap(),pulses:NonZeroU16::new(3).unwrap(),refresh:PeriodicRefresh::Replace}}
struct Gate{allow:bool,events:Vec<(Interaction,InteractionOutcome)>}
impl InteractionPolicy for Gate{
    fn permits(&self,_:&World,_:Interaction)->bool{self.allow}
    fn committed(&mut self,_:&World,i:Interaction,o:InteractionOutcome){self.events.push((i,o));}
}
#[test]
fn all_periodic_kinds_use_scheduled_time_and_explicit_timebase(){
    for milliseconds in [false,true]{for kind in [PeriodicKind::Damage,PeriodicKind::Heal,PeriodicKind::RestoreResource,PeriodicKind::DrainResource]{
        let mut w=World::default();let e=actor(&mut w);let spec=pulse(e,kind);let mut g=Gate{allow:true,events:vec![]};let mut out=vec![];let mut combat=vec![];
        if milliseconds{w.use_millisecond_effects().unwrap();w.apply_periodic_milliseconds(spec,100).unwrap();w.resolve_effects_milliseconds_with_policy(104,3,&mut out,&mut combat,&mut g).unwrap();}
        else{w.apply_periodic(spec).unwrap();for _ in 0..4{w.advance_tick().unwrap();}w.resolve_effects_with_policy(3,&mut out,&mut combat,&mut g).unwrap();}
        assert_eq!(g.events.len(),3);for (i,(event,_)) in g.events.iter().enumerate(){assert_eq!(event.time,if milliseconds{InteractionTime::Milliseconds(100+2*i as u64)}else{InteractionTime::SimulationTick(Tick(2*i as u64))});}
    }}
}
#[test]
fn denied_periodic_consumes_one_bounded_work_item_and_never_returns_after_reallow(){
    let mut w=World::default();let e=actor(&mut w);let id=w.apply_periodic(pulse(e,PeriodicKind::Damage)).unwrap().id;
    let mut g=Gate{allow:false,events:vec![]};let mut out=vec![];let mut combat=vec![];
    let r=w.resolve_effects_with_policy(1,&mut out,&mut combat,&mut g).unwrap();assert_eq!((r.processed,r.ended,r.pulses),(1,1,0));assert!(r.blocked.is_none());
    assert_eq!(out[0].ended,Some(EffectEnd::PolicyDenied));assert!(matches!(out[0].kind,EffectEventKind::Ended(EffectEnd::PolicyDenied)));assert!(w.effect_state(id).is_err());assert_eq!(w.health(e).unwrap().current,50);assert!(combat.is_empty());
    g.allow=true;assert_eq!(w.resolve_effects_with_policy(3,&mut out,&mut combat,&mut g).unwrap().processed,0);assert!(g.events.is_empty());
}
#[test]
fn denial_never_prevents_buff_expiration_or_control_expiration(){
    let mut w=World::default();let e=actor(&mut w);w.configure_attributes(e,CombatAttributes{attack:10,defense:0,break_power:0,maximum_health:n(100),maximum_resource:100,level:NonZeroU16::new(1).unwrap()}).unwrap();
    let mut m=BuffModifiers::default();m.flat[AttributeKind::Attack as usize]=5;
    w.apply_buff(AttributeBuff{source:e,target:e,key:2,duration:NonZeroU16::new(1).unwrap(),modifiers:m}).unwrap();w.resolve_attributes(&mut vec![]);assert_eq!(w.combat_attributes(e).unwrap().attack,15);
    w.advance_tick().unwrap();let mut g=Gate{allow:false,events:vec![]};let mut out=vec![];let r=w.resolve_effects_with_policy(1,&mut out,&mut vec![],&mut g).unwrap();assert_eq!(r.ended,1);assert_eq!(out[0].ended,Some(EffectEnd::Expired));w.resolve_attributes(&mut vec![]);assert_eq!(w.combat_attributes(e).unwrap().attack,10);assert!(g.events.is_empty());
    w.use_millisecond_effects().unwrap();w.apply_control_milliseconds(e,e,ControlSpec{kind:ControlKind::Stun,duration_ms:n(25),move_bps:0},100).unwrap();
    let r=w.resolve_effects_milliseconds_with_policy(125,1,&mut out,&mut vec![],&mut g).unwrap();assert_eq!(r.ended,1);assert_eq!(out[0].ended,Some(EffectEnd::Expired));assert!(w.control_state_milliseconds(e,125).unwrap().hard_until.is_none());assert!(g.events.is_empty());
}
