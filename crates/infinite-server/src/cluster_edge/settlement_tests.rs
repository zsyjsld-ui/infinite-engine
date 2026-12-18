use super::*;
use infinite_cluster::{HomeRealmSovereignVault, HomeRewardPolicy, RealmTrustTier};
use infinite_protocol::federation::{CarriedCharacterSummary, RealmId};

const ID: LeaseId = LeaseId(71);
const MODE: CrossRealmMode = CrossRealmMode::FairTemplate;
const KIND: GameArchetype = GameArchetype::MobaArena;

fn lease(epoch: u64) -> WorkloadLeaseWire {
    WorkloadLeaseWire {
        lease_id: ID.0, lease_epoch: epoch, target_node_id: 1, archetype_code: KIND.to_code(),
        expected_players: 2, cpu_millicores: 100, egress_kbps: 100, memory_mib: 8, migratable: false,
    }
}

fn room() -> (HybridEdgeNode, FederationPeerRegistry, FederationPeerRegistry, RealmPassportWire) {
    let mut home = FederationPeerRegistry::new(RealmId(2), [2; 32]);
    let mut host = FederationPeerRegistry::new(RealmId(1), [1; 32]);
    home.upsert_peer(RealmId(1), "host", [4; 32], RealmTrustTier::NormalizedMegaEvent);
    host.upsert_peer(RealmId(2), "home", [4; 32], RealmTrustTier::NormalizedMegaEvent);
    let passport = HomeRealmSovereignVault::new(RealmId(2), HomeRewardPolicy::default())
        .issue_passport(&home, 42, "visitor".into(), RealmId(1), ID.0, KIND, MODE,
            0, 1000, CarriedCharacterSummary::empty_template(), 1, 60_000).unwrap();
    let mut edge = HybridEdgeNode::new(NodeId(1), NodeCapacity::standard_2c_5m(), [5; 32], 32);
    assert!(edge.install_workload_lease(lease(1), 0));
    (edge, host, home, passport)
}

fn settle(edge: &mut HybridEdgeNode, host: &FederationPeerRegistry) -> Option<Vec<FederatedAttestationWire>> {
    edge.complete_federated_match_attestations(host, ID, 1, 100, 5000, |_| (1, 3, 60, 15))
}

fn local(kind: GameArchetype) -> ClusterPlacementTicket {
    ClusterPlacementTicket::issue(&[5; 32], ID.0, NodeId(1), 42, kind, 1, 1, 60_000)
}

#[test]
fn wrong_game_cannot_create_an_unredeemable_receipt() {
    let (mut edge, host, home, passport) = room();
    let mut wrong = passport.clone();
    wrong.archetype_code = GameArchetype::HeroDefense.to_code();
    home.sign_outbound_passport(&mut wrong).unwrap();
    let clamp = StatClampEnvelope::default();
    assert!(edge.admit_federated_passport(&host, &clamp, &wrong, 2).is_err());
    assert!(edge.admit_player_ticket(&local(GameArchetype::HeroDefense), 2).is_err());
    edge.admit_federated_passport(&host, &clamp, &passport, 3).unwrap();
    assert_eq!(settle(&mut edge, &host).unwrap()[0].archetype_code, passport.archetype_code);
}

#[test]
fn conflicting_grant_or_mode_cannot_inherit_another_guests_score() {
    let (mut edge, host, home, passport) = room();
    let clamp = StatClampEnvelope::default();
    edge.admit_federated_passport(&host, &clamp, &passport, 2).unwrap();
    for mut wrong in [
        RealmPassportWire { outbound_grant_id: 222, ..passport.clone() },
        RealmPassportWire { mode: CrossRealmMode::NormalizedBracket, ..passport.clone() },
    ] {
        home.sign_outbound_passport(&mut wrong).unwrap();
        assert!(edge.admit_federated_passport(&host, &clamp, &wrong, 3).is_err());
    }
    edge.admit_federated_passport(&host, &clamp, &passport, 4).unwrap();
    let result = settle(&mut edge, &host).unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].outbound_grant_id, passport.outbound_grant_id);
}

#[test]
fn settlement_waits_for_guest_welcome_or_cancellation() {
    for accepted in [true, false] {
        let (mut edge, host, _, passport) = room();
        let (_, claim) = edge.prepare_federated_passport(&host, &StatClampEnvelope::default(), &passport, 2).unwrap();
        assert!(settle(&mut edge, &host).is_none());
        assert!(edge.complete_match_room(ID, 1, 3, vec![]).is_none());
        assert!(edge.finish_seat(claim.unwrap(), accepted));
        let receipts = settle(&mut edge, &host).unwrap();
        assert_eq!(receipts.len(), usize::from(accepted));
        assert_eq!(settle(&mut edge, &host), Some(receipts));
    }
}

#[test]
fn local_welcome_cannot_race_retirement_or_be_swallowed_by_an_empty_guest_settlement() {
    let (mut edge, host, _, _) = room();
    let (_, claim) = edge.prepare_player_ticket(&local(KIND), 2).unwrap();
    assert!(edge.complete_match_room(ID, 1, 3, vec![]).is_none());
    assert!(edge.finish_seat(claim.unwrap(), true));
    assert!(settle(&mut edge, &host).is_none());
    assert!(edge.complete_match_room(ID, 1, 4, vec![]).is_some());
}

#[test]
fn local_completion_cannot_erase_an_outstanding_guest_reward() {
    let (mut edge, host, _, passport) = room();
    edge.admit_federated_passport(&host, &StatClampEnvelope::default(), &passport, 2).unwrap();
    assert!(edge.complete_match_room(ID, 1, 3, vec![]).is_none());
    assert_eq!(settle(&mut edge, &host).unwrap().len(), 1);
}

#[test]
fn replacing_a_room_cannot_erase_an_outstanding_guest_reward() {
    let (mut edge, host, _, passport) = room();
    edge.admit_federated_passport(&host, &StatClampEnvelope::default(), &passport, 2).unwrap();
    assert!(edge.install_workload_lease(lease(1), 3));
    assert!(!edge.install_workload_lease(lease(2), 4));
    assert_eq!(settle(&mut edge, &host).unwrap().len(), 1);
    assert!(!edge.install_workload_lease(lease(2), 5));
    assert!(edge.acknowledge_federated_settlement(ID, 1));
    assert!(edge.install_workload_lease(lease(2), 6));
}

#[test]
fn late_welcome_cannot_confirm_the_losing_grant() {
    let (mut edge, host, home, passport) = room();
    let clamp = StatClampEnvelope::default();
    let mut rival = passport.clone();
    rival.outbound_grant_id += 1;
    home.sign_outbound_passport(&mut rival).unwrap();
    let (_, late) = edge.prepare_federated_passport(&host, &clamp, &rival, 2).unwrap();
    assert!(!edge.install_workload_lease(lease(2), 3));
    let (_, repeat) = edge.prepare_federated_passport(&host, &clamp, &passport, 4).unwrap();
    edge.admit_federated_passport(&host, &clamp, &passport, 5).unwrap();
    assert!(!edge.finish_seat(late.unwrap(), true));
    assert!(edge.finish_seat(repeat.unwrap(), true));
    let result = settle(&mut edge, &host).unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].outbound_grant_id, passport.outbound_grant_id);
}
