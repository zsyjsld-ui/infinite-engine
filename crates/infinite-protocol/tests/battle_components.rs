use infinite_protocol::battle::{self,Command};use infinite_runtime::BattleInput;use infinite_core::{EffectId,TickTaskId};

#[test]
fn owner_capacity_wait_is_explicit_and_unknown_phase_is_rejected() {
    use infinite_runtime::BattlePhase;
    let inner = b"NM04\x81\0\0\0"; // This test exercises only the outer owner envelope.
    let owner = battle::Owner { retired: 0, received: 2, intent: 2, target: Some(infinite_core::EntityId { index: 1, generation: 0 }), phase: BattlePhase::WaitingCapacity };
    let mut encoded = battle::owner(owner, inner).unwrap();
    let battle::ServerFrame::Owner(decoded, payload) = battle::decode_server(&encoded).unwrap() else { panic!("owner frame"); };
    assert_eq!(decoded.phase, BattlePhase::WaitingCapacity);
    assert_eq!(decoded.received, 2);
    assert_eq!(payload, inner);
    let expired = battle::Owner { retired: 2, target: None, phase: BattlePhase::CapacityExpired, ..owner };
    let terminal = battle::owner(expired, inner).unwrap();
    let battle::ServerFrame::Owner(decoded, _) = battle::decode_server(&terminal).unwrap() else { panic!("owner frame"); };
    assert_eq!(decoded, expired);
    encoded[32] = 255;
    assert!(battle::decode_server(&encoded).is_err());
}
#[test]fn skill_and_effect_commands_are_bounded_identity_only_payloads(){for input in [BattleInput::Skill(3),BattleInput::CancelBuff(EffectId(TickTaskId{index:7,generation:9}))]{let command=Command{epoch:1,sequence:2,revision:3,input};let bytes=battle::command(command).unwrap();assert_eq!(bytes.len(),40);assert_eq!(battle::decode_command(&bytes).unwrap(),command);let mut malformed=bytes.clone();malformed[25]=1;assert!(battle::decode_command(&malformed).is_err());}let mut bytes=battle::command(Command{epoch:1,sequence:2,revision:3,input:BattleInput::Skill(3)}).unwrap();bytes[28..32].copy_from_slice(&65536u32.to_le_bytes());assert!(battle::decode_command(&bytes).is_err());}
