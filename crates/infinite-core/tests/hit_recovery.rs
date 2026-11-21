use infinite_core::*;
use std::num::NonZeroU32;
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}

#[test]
fn restoration_caps_both_components_without_requiring_a_resource_component(){
    let mut w=World::default();let a=w.spawn(GridPosition::default()).unwrap();
    w.configure_health(a,90,n(100)).unwrap();
    assert_eq!(w.recover_living(a,HitRecovery{health:u32::MAX,resource:u32::MAX}).unwrap(),HitRecovery{health:10,resource:0});
    w.configure_resource(a,5,7).unwrap();
    assert_eq!(w.recover_living(a,HitRecovery{health:u32::MAX,resource:u32::MAX}).unwrap(),HitRecovery{health:0,resource:2});
    assert_eq!(w.recover_living(a,HitRecovery{health:1,resource:1}).unwrap(),HitRecovery::default());
}
#[test]
fn dead_or_stale_identity_never_receives_resources(){
    let mut w=World::default();let a=w.spawn(GridPosition::default()).unwrap();
    w.configure_health(a,0,n(100)).unwrap();w.configure_resource(a,1,100).unwrap();
    assert_eq!(w.recover_living(a,HitRecovery{health:100,resource:100}).unwrap(),HitRecovery::default());
    assert_eq!(w.resource(a).unwrap().current,1);
    let stale=EntityId{generation:a.generation+1,..a};
    assert_eq!(w.recover_living(stale,HitRecovery{health:100,resource:100}),Err(HealthError::InvalidEntity));
    assert_eq!(w.health(a).unwrap().current,0);
}
