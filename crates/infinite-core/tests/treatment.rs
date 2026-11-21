use infinite_core::*;use std::num::NonZeroU32;
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
#[test]fn expired_time_capacity_failure_keeps_health_and_resource_unchanged(){
 let mut w=World::default();let e=w.spawn(GridPosition::default()).unwrap();w.configure_health(e,20,n(100)).unwrap();w.configure_resource(e,100,100).unwrap();w.use_millisecond_shields(u64::MAX-10).unwrap();
 let spec=Treatment{source:e,target:e,amount:100,resource_cost:10,shield:Some(TreatmentShield{profile:ShieldProfile::Absorb{capacity:n(20)},duration_ms:Some(n(20))})};
 assert_eq!(w.apply_treatment(spec),Err(TreatmentError::Shield(ShieldError::TimeOverflow)));assert_eq!(w.health(e).unwrap().current,20);assert_eq!(w.resource(e).unwrap().current,100);assert!(w.shield(e).unwrap().is_none());
}
#[test]fn existing_shield_refresh_is_atomic_and_zero_cost_needs_no_resource_component(){
 let mut w=World::default();let e=w.spawn(GridPosition::default()).unwrap();w.configure_health(e,20,n(100)).unwrap();w.use_millisecond_shields(0).unwrap();let plain=Treatment{source:e,target:e,amount:10,resource_cost:0,shield:None};
 assert_eq!(w.apply_treatment(plain).unwrap().health.after.current,30);
 let shield=TreatmentShield{profile:ShieldProfile::Absorb{capacity:n(20)},duration_ms:Some(n(1000))};w.apply_treatment(Treatment{shield:Some(shield),..plain}).unwrap();
 let refreshed=w.apply_treatment(Treatment{shield:Some(TreatmentShield{profile:ShieldProfile::Absorb{capacity:n(15)},duration_ms:Some(n(2500))}),..plain}).unwrap();
 assert_eq!(refreshed.health.after.current,50);
 assert_eq!(refreshed.shield.unwrap().profile,ShieldProfile::Absorb{capacity:n(20)});
 assert_eq!(refreshed.shield.unwrap().expires_at,Some(Tick(2500)));
 let upgraded=w.apply_treatment(Treatment{shield:Some(TreatmentShield{profile:ShieldProfile::Absorb{capacity:n(35)},duration_ms:Some(n(1500))}),..plain}).unwrap();
 assert_eq!(upgraded.health.after.current,60);
 assert_eq!(upgraded.shield.unwrap().profile,ShieldProfile::Absorb{capacity:n(35)});
 assert_eq!(upgraded.shield.unwrap().expires_at,Some(Tick(2500)));
}
