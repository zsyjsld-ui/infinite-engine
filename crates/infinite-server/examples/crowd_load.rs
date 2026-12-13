//! Synthetic shard tick, real battle replicas, no sockets or game assets.
#[path = "common/crowd.rs"]
mod crowd;

fn main() {
    use infinite_protocol::bundle::RecordPacking::{Off, V1, V2};
    let count = std::env::args().nth(1).map_or(128, |s| s.parse().unwrap());
    let egress: f64 = std::env::args().nth(2).map_or(5.0, |s| s.parse().unwrap());
    assert!(egress.is_finite() && egress > 0.0, "positive uplink in Mbps");
    assert!((8..=128).contains(&count) && count % 8 == 0, "players must be a multiple of 8 from 8 to 128");
    for (groups, varied, stalls) in [(4, false, false), (1, false, false), (1, true, false), (1, true, true)] {
        println!("varied={varied} groups={groups} stalls={stalls}");
        let original = crowd::run(count, groups, varied, stalls, Off, Some(egress)).0;
        for mode in [V1, V2] {
            let packed = crowd::run(count, groups, varied, stalls, mode, Some(egress)).0;
            assert_eq!(original, packed, "decoded subframes changed");
        }
    }
}
