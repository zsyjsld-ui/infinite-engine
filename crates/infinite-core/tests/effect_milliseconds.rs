use std::num::{NonZeroU16,NonZeroU32};
use infinite_core::{World,GridPosition as P,PeriodicEffect,PeriodicKind,PeriodicRefresh,EffectError};
fn n(v:u16)->NonZeroU16{NonZeroU16::new(v).unwrap()}
#[test]fn explicit_timebase_preserves_37ms_deadlines_and_rejects_tick_mixing(){
 let mut w=World::new(NonZeroU32::new(50).unwrap());let a=w.spawn(P{x:0,y:0}).unwrap();let b=w.spawn(P{x:1,y:0}).unwrap();for id in [a,b]{w.configure_health(id,100,NonZeroU32::new(100).unwrap()).unwrap();}
 let spec=PeriodicEffect{source:a,target:b,key:1,kind:PeriodicKind::Damage,amount:NonZeroU32::new(7).unwrap(),first_delay:37,interval:n(53),pulses:n(3),refresh:PeriodicRefresh::Replace};
 assert_eq!(w.apply_periodic_milliseconds(spec,0),Err(EffectError::Timebase));w.use_millisecond_effects().unwrap();assert_eq!(w.apply_periodic(spec),Err(EffectError::Timebase));w.apply_periodic_milliseconds(spec,0).unwrap();assert_eq!(w.effect_work_through_milliseconds(36).unwrap(),0);assert_eq!(w.effect_work_through_milliseconds(143).unwrap(),3);
 let mut e=Vec::new();let mut c=Vec::new();let r=w.resolve_effects_milliseconds(143,3,&mut e,&mut c).unwrap();assert_eq!(r.processed,3);assert_eq!(e.iter().map(|v|v.scheduled_at.0).collect::<Vec<_>>(),vec![37,90,143]);assert_eq!(w.tick().0,0);assert_eq!(w.health(b).unwrap().current,79);assert!(w.next_effect_milliseconds().unwrap().is_none());
}
