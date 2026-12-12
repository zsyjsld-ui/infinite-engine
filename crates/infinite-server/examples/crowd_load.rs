//! Synthetic shard tick, real battle replicas, no sockets or game assets.
#[path = "common/crowd.rs"]
mod crowd;

fn main() {
    let count = std::env::args().nth(1).map_or(128, |s| s.parse().unwrap());
    let egress: f64 = std::env::args().nth(2).map_or(5.0, |s| s.parse().unwrap());
    assert!(egress.is_finite() && egress > 0.0, "positive uplink in Mbps");
    assert!((8..=128).contains(&count) && count % 8 == 0, "players must be a multiple of 8 from 8 to 128");
    for (groups, varied, stalls) in [(4, false, false), (1, false, false), (1, true, true)] {
        let original = crowd::run(count, groups, varied, stalls, false, Some(egress)).0;
        let packed = crowd::run(count, groups, varied, stalls, true, Some(egress)).0;
        assert_eq!(original, packed, "decoded subframes changed");
    }
}
