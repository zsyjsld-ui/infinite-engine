use super::*;
use crate::{ClusterAutoscaleAdvice, ClusterBottleneck, NodeCapacity, WorkloadDemand};
use crate::scheduler::{ScheduleRejectReason, tests::heartbeat};

const A: NodeId = NodeId(1);
const B: NodeId = NodeId(2);
const C: NodeId = NodeId(3);

fn register(d: &mut ClusterDirector, node: NodeId) {
    d.register_node(node, "ws://local", NodeCapacity::default(), 0);
}

fn pair() -> ClusterDirector {
    let mut d = ClusterDirector::new(10_000);
    assert!(d.set_shared_egress(1, 4400, &[A, B]));
    register(&mut d, A);
    register(&mut d, B);
    d
}

fn report(d: &mut ClusterDirector, node: NodeId, stamp: u64, kbps: u32) {
    let mut hb = heartbeat(node, stamp);
    hb.measured_egress_kbps = kbps;
    assert!(d.ingest_heartbeat(hb));
}

#[test]
fn preferred_sibling_cannot_spend_the_same_bandwidth_twice() {
    let mut d = pair();
    report(&mut d, A, 1, 2000);
    report(&mut d, B, 1, 1000);
    let map = WorkloadDemand::dedicated_open_world_map(40, 0, 40);
    let first = d.schedule_workload_preferring(map, Some(A), None, 2).unwrap();
    assert_eq!(first.target_node, A);
    assert_eq!(d.shared_egress(B).unwrap().remaining_kbps(), 375);
    let refused = d.schedule_workload_preferring(map, Some(B), None, 3);
    assert!(matches!(refused, Err(ScheduleRejectReason::InsufficientClusterCapacity {
        bottleneck_egress: true, ..
    })), "{refused:?}");
    register(&mut d, C);
    let other = d.schedule_workload_preferring(map, Some(B), None, 4).unwrap();
    assert_eq!(other.target_node, C);
    d.release_lease(first.lease_id).unwrap();
    assert_eq!(d.shared_egress(A).unwrap().remaining_kbps(), 1400);
}

#[test]
fn shared_capacity_is_counted_once_in_scale_out_advice() {
    let mut d = pair();
    report(&mut d, A, 1, 1850);
    report(&mut d, B, 1, 1850);
    assert_eq!(d.summarize_utilization().total_safe_egress_kbps, 4400);
    assert!(matches!(d.evaluate_autoscaling(1), ClusterAutoscaleAdvice::ScaleOut {
        bottleneck: ClusterBottleneck::Bandwidth, ..
    }));
    assert_eq!(d.channel_soft_limit(B, 80, 1), 60);
    report(&mut d, A, 2, 2550);
    assert_eq!(d.channel_soft_limit(B, 80, 2), 40);
    assert_eq!(d.ingress_pressure(B), Some(true));
}

#[test]
fn configuration_is_atomic_and_registration_does_not_erase_membership() {
    let mut d = pair();
    register(&mut d, C);
    assert!(d.set_shared_egress(2, 6000, &[C]));
    report(&mut d, A, 1, 1200);
    let before = d.shared_egress(B).unwrap();
    assert!(!d.set_shared_egress(0, 100, &[A]));
    assert!(!d.set_shared_egress(1, 0, &[A, B]));
    assert!(!d.set_shared_egress(1, 100, &[]));
    assert!(!d.set_shared_egress(1, 100, &[A, A]));
    assert!(!d.set_shared_egress(1, 100, &[A, C]));
    assert_eq!(d.shared_egress(A), Some(before));
    assert_eq!(d.shared_egress(C).unwrap().group_id, 2);
    assert!(d.set_shared_egress(1, 1000, &[A]));
    assert_eq!(d.shared_egress(A).unwrap().remaining_kbps(), 0);
    assert!(d.shared_egress(B).is_none());
    register(&mut d, A);
    assert_eq!(d.shared_egress(A).unwrap().remaining_kbps(), 1000);
    assert!(d.remove_shared_egress(1));
    assert!(d.shared_egress(A).is_none());
    assert_eq!(d.summarize_utilization().total_safe_egress_kbps, 13200);
}

#[test]
fn exact_fit_growth_release_and_offline_samples_refresh_shared_usage() {
    let mut d = pair();
    report(&mut d, A, 1, 3400);
    let gw = WorkloadDemand::open_world_gateway_slice(40);
    let lease = d.schedule_workload_preferring(gw, Some(B), None, 2).unwrap();
    assert_eq!(d.shared_egress(A).unwrap().used_kbps, 4400);
    assert!(d.update_lease_demand(lease.lease_id, WorkloadDemand::open_world_gateway_slice(50)));
    assert_eq!(d.shared_egress(A).unwrap().used_kbps, 4650);
    assert!(d.schedule_workload(gw, 3).is_err());
    report(&mut d, B, 4, 1200);
    assert_eq!(d.shared_egress(B).unwrap().used_kbps, 4650);
    assert!(!d.ingest_heartbeat(heartbeat(B, 3)));
    assert_eq!(d.expire_stale_nodes(10_002), [A]);
    assert_eq!(d.summarize_utilization().used_egress_kbps, 4650);
    assert_eq!(d.shared_egress(B).unwrap().used_kbps, 4650);
    assert!(d.schedule_workload(gw, 10_002).is_err());
    assert!(d.remove_terminated_node(A));
    assert_eq!(d.shared_egress(B).unwrap().used_kbps, 1250);
    d.release_lease(lease.lease_id).unwrap();
    assert_eq!(d.shared_egress(B).unwrap().used_kbps, 1200);
    report(&mut d, B, 10_003, 0);
    assert_eq!(d.shared_egress(B).unwrap().used_kbps, 0);
}

#[test]
fn displacement_cannot_create_capacity_on_the_same_link() {
    let mut d = pair();
    for t in 1..=7 {
        d.schedule_workload_preferring(
            WorkloadDemand::open_world_gateway_slice(25), Some(A), None, t,
        ).unwrap();
    }
    let match_demand = WorkloadDemand::moba_arena(10);
    assert!(d.schedule_workload(match_demand, 10).is_err());
    assert_eq!(d.node_snapshot(A).unwrap().active_gateway_slices, 7);
    assert_eq!(d.node_snapshot(B).unwrap().active_gateway_slices, 0);
    let moved = d.begin_draining_node(A, 11);
    assert_eq!(moved.len(), 7);
    assert_eq!(d.shared_egress(B).unwrap().used_kbps, 4375);
    assert!(d.schedule_workload(match_demand, 12).is_err());
}

#[test]
fn gateway_displacement_checks_all_planned_transfers_before_mutation() {
    let mut d = pair();
    register(&mut d, C);
    // Source C needs to send two gateways to A/B to make room. One
    // fits their shared 1000 kbps, two do not. Neither may move on failure.
    assert!(d.set_shared_egress(1, 1000, &[A, B]));
    for t in 1..=7 {
        d.schedule_workload_preferring(
            WorkloadDemand::open_world_gateway_slice(25), Some(C), None, t,
        ).unwrap();
    }
    let map = WorkloadDemand::dedicated_open_world_map(40, 0, 40);
    assert!(d.schedule_workload(map, 8).is_err());
    assert_eq!(d.node_snapshot(C).unwrap().active_gateway_slices, 7);
    assert_eq!(d.shared_egress(A).unwrap().used_kbps, 0);
    assert!(d.set_shared_egress(1, 1250, &[A, B]));
    let placement = d.schedule_workload_preferring(map, Some(C), None, 9).unwrap();
    // With more capacity, direct placement on the shared link is possible.
    assert_ne!(placement.target_node, C);
    assert!(placement.displaced_gateways.is_empty());
}

#[test]
fn offline_gateway_recovery_avoids_a_full_shared_link() {
    let mut d = pair();
    register(&mut d, C);
    let gw = WorkloadDemand::open_world_gateway_slice(25);
    let old = d.schedule_workload_preferring(gw, Some(C), None, 1).unwrap();
    report(&mut d, A, 1, 2000);
    report(&mut d, B, 1, 2000);
    let mut down = heartbeat(C, 2);
    down.lifecycle_code = crate::NodeLifecycle::Offline as u8;
    assert!(d.ingest_heartbeat(down));
    assert!(d.recover_offline_gateways(1, 2, |_| panic!("over budget")).is_empty());
    report(&mut d, B, 3, 1775);
    assert_eq!(d.recover_offline_gateways(1, 3, |_| true).len(), 1);
    assert_ne!(d.current_lease(old.lease_id).unwrap().node_id, C);
    assert_eq!(d.shared_egress(A).unwrap().used_kbps, 4400);
}

#[test]
fn admission_does_not_reuse_measured_traffic_until_the_source_reports_again() {
    let mut d = pair();
    register(&mut d, C);
    let gw = WorkloadDemand::open_world_gateway_slice(40);
    d.schedule_workload_preferring(gw, Some(A), None, 1).unwrap();
    report(&mut d, A, 2, 3200);
    report(&mut d, B, 2, 1100);
    let moves = d.begin_draining_node(A, 3);
    assert_eq!(moves.len(), 1);
    assert_eq!(moves[0].to_node, C);
    assert_eq!(d.shared_egress(B).unwrap().used_kbps, 4300);
    report(&mut d, A, 4, 2200);
    assert_eq!(d.shared_egress(B).unwrap().used_kbps, 3300);
}

#[test]
fn scale_in_preserves_a_link_still_served_by_another_member() {
    let mut d = pair();
    assert!(matches!(
        d.evaluate_autoscaling(1),
        ClusterAutoscaleAdvice::ScaleInCandidate { .. }
    ));
    assert!(d.set_shared_egress(1, 20_000, &[A, B]));
    assert_eq!(d.summarize_utilization().total_safe_egress_kbps, 8800);
    report(&mut d, A, 1, 4400);
    let gw = WorkloadDemand::open_world_gateway_slice(10);
    assert_eq!(d.schedule_workload_preferring(gw, Some(A), None, 2).unwrap().target_node, B);
}

#[test]
fn shared_egress_mbps_lends_idle_capacity_and_honors_cold_members() {
    let mut d = pair();
    assert!(d.set_shared_egress_mbps(1, 5, &[B, A]));
    assert!(!d.set_shared_egress_mbps(1, 0, &[A]));
    assert!(!d.set_shared_egress_mbps(1, u32::MAX, &[A]));
    assert!(d.egress_shares(1).is_empty());
    report(&mut d, A, 10, 3800);
    let cold = d.egress_shares(1);
    assert_eq!(cold.len(), 1);
    assert_eq!(cold[0].target_kbps, 2200);
    report(&mut d, B, 11, 100);
    let plan = d.egress_shares(1);
    assert_eq!(plan[0].node_id, B);
    assert_eq!(plan[0].target_kbps, 1100);
    assert_eq!(plan[1].target_kbps, 3300);
    assert_eq!(plan[1].report_ms, 10);
    assert_eq!(plan[1].group_measured_kbps, 3900);
    assert_eq!(plan[1].group_safe_kbps, 4400);
    assert_eq!(d.shared_egress(A).unwrap().remaining_kbps(), 500);
    report(&mut d, B, 12, 3000);
    assert!(d.egress_shares(1).iter().all(|s| s.target_kbps == 2200));
    report(&mut d, A, 13, 100);
    report(&mut d, B, 14, 0);
    assert!(d.egress_shares(1).iter().all(|s| s.target_kbps == 2200));
    assert!(d.remove_shared_egress(1));
    assert!(d.egress_shares(1).is_empty());
}

#[test]
fn shared_egress_fractional_and_large_budgets_never_assign_the_same_kbps_twice() {
    let mut d = pair();
    register(&mut d, C);
    for (i, (budget, rates)) in [
        (1001, [0, 0, 0]),
        (1001, [300, 100, 900]),
        (u32::MAX, [u32::MAX, u32::MAX, 0]),
    ].into_iter().enumerate() {
        assert!(d.set_shared_egress(1, budget, &[A, B, C]));
        for (id, kbps) in [A, B, C].into_iter().zip(rates) {
            report(&mut d, id, i as u64 + 1, kbps);
        }
        let plan = d.egress_shares(1);
        assert_eq!(plan.len(), 3);
        assert!(plan.iter().all(|s| s.target_kbps >= (budget / 3).div_ceil(2)));
        assert!(plan.iter().map(|s| u64::from(s.target_kbps)).sum::<u64>() <= u64::from(budget));
    }
    let custom = NodeCapacity { safe_egress_watermark_bps: 8000, ..Default::default() };
    assert_eq!(custom.with_egress_mbps(10).unwrap().safe_egress_ceiling_kbps(), 8000);
}

#[test]
fn stale_members_keep_their_floor_without_replaying_old_measurements() {
    let mut d = pair();
    let send = |d: &mut ClusterDirector, id, uptime, receive, kbps| {
        let mut hb = heartbeat(id, uptime);
        hb.measured_egress_kbps = kbps;
        assert!(d.ingest_heartbeat_at(hb, receive));
    };
    send(&mut d, A, 20, 10_000, 3800);
    send(&mut d, B, 999_000, 10_001, 100);
    assert_eq!(d.egress_shares(1)[1].target_kbps, 3300);
    send(&mut d, A, 4020, 14_000, 3800);
    let plan = d.egress_shares(1);
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].target_kbps, 2200);
    assert_eq!(plan[0].group_measured_kbps, 3800);
    // Admission still counts B's 100 kbps.
    let status = d.shared_egress(A).unwrap();
    assert_eq!(status.shortfall_kbps(500), 0);
    assert_eq!(status.shortfall_kbps(800), 300);
    send(&mut d, B, 1_003_000, 14_001, 100);
    assert_eq!(d.egress_shares(1)[1].target_kbps, 3300);
}
