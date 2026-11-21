use infinite_core::*;
use std::num::NonZeroU32;
#[test]fn native_actor_abi_has_explicit_kind_phase_presence_and_exact_large_group(){
    let actors=[(EntityId{index:10,generation:7},ActorState::Player{online:false}),(EntityId{index:2,generation:3},ActorState::Npc{species:NonZeroU32::new(9).unwrap(),ordinal:4,group:u64::MAX}),(EntityId{index:8,generation:1},ActorState::Summon{species:NonZeroU32::new(7).unwrap(),phase:ActorPhase::Appearing})];
    let mut bytes=vec![255;1000];infinite_client::actor_view::encode(&actors,&mut bytes);
    assert_eq!(&bytes[..4],b"BA\x01\0");assert_eq!(bytes.len(),8+3*36);
    let word=|at|u32::from_le_bytes(bytes[at..at+4].try_into().unwrap());
    assert_eq!(word(4),3);assert_eq!((word(8),word(12),word(16),word(20),word(24)),(10,7,2,2,0));
    let at=8+36;assert_eq!((word(at+8),word(at+20),word(at+24)),(1,9,4));assert_eq!(u64::from_le_bytes(bytes[at+28..at+36].try_into().unwrap()),u64::MAX);
    let at=8+72;assert_eq!((word(at+8),word(at+12),word(at+16),word(at+20)),(3,1,1,7));
    infinite_client::actor_view::encode(&[],&mut bytes);assert_eq!(bytes.len(),8);
}
