use infinite_core::*;
use std::num::NonZeroU32;
fn n(v:u32)->NonZeroU32{NonZeroU32::new(v).unwrap()}
#[test]fn canonical_actor_variants_roundtrip_without_changing_player_or_npc_bytes(){
    let states=[ActorState::Player{online:false},ActorState::Player{online:true},ActorState::Npc{species:n(7),ordinal:5,group:u64::MAX},ActorState::Summon{species:n(8),phase:ActorPhase::Appearing},ActorState::Summon{species:n(8),phase:ActorPhase::Active}];
    for state in states{assert_eq!(ActorState::decode(&state.record()),Ok(state));}
    assert_eq!(states[1].record().fields,ComponentFields::from_words(&[2,0,0,0,0,2,1]).unwrap());
    assert_eq!(states[2].record().fields,ComponentFields::from_words(&[1,7,5,u32::MAX,u32::MAX]).unwrap());
    assert!(!states[0].selectable());assert!(!states[3].selectable());assert!(states[1].selectable());assert!(states[2].selectable());assert!(states[4].selectable());
}
#[test]fn malformed_unknown_and_mixed_actor_schemas_never_classify(){
    let record=ActorState::Player{online:true}.record();
    for words in [&[2,0,0,0,0,2,2][..],&[2,0,0,0,0,1,1],&[2,8,0,0,0,2,1],&[99,0,0,0,0,2,1],&[3,8,0,0,0,0],&[1,8,0,0,0,1],&[1,0,0,0,0],&[3,0,0,0,0,2],&[3,8,1,0,0,2]]{
        assert!(ActorState::decode(&ComponentRecord{fields:ComponentFields::from_words(words).unwrap(),..record}).is_err(),"{words:?}");
    }
    for field in 0..7{let mut truncated=record;truncated.fields.remove(field).unwrap();assert!(ActorState::decode(&truncated).is_err());}
    let mut referenced=record;referenced.fields.set_reference(6,1).unwrap();assert!(ActorState::decode(&referenced).is_err());
    assert!(ActorState::decode(&ComponentRecord{scope:ComponentScope::Owner,..record}).is_err());
    assert!(ActorState::decode(&ComponentRecord{key:ComponentKey{kind:ComponentKind::Actor,instance:1},..record}).is_err());
}
