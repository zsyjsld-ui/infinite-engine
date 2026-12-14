//! Synthetic shard tick, real battle replicas, no sockets or game assets.
#[path = "common/crowd.rs"]
mod crowd;

fn main() {
    use infinite_protocol::bundle::RecordPacking::{Off, V1, V2};
    let count = std::env::args().nth(1).map_or(128, |s| s.parse().unwrap());
    let egress: f64 = std::env::args().nth(2).map_or(5.0, |s| s.parse().unwrap());
    assert!(egress.is_finite() && egress > 0.0, "positive uplink in Mbps");
    let mode = std::env::args().nth(3);
    if mode.as_deref()==Some("uplink") {
        assert!((8..=128).contains(&count) && count%2==0 && (0.1..=10000.0).contains(&egress));
        crowd::uplink(count,egress);
        return;
    }
    if matches!(mode.as_deref(),Some("raid"|"interest")) {
        assert!((8..=128).contains(&count) && count % 2 == 0);
        crowd::compare(count,egress,mode.as_deref()==Some("interest"));
        return;
    }
    if std::env::args().nth(3).as_deref() == Some("split") {
        assert!((8..=128).contains(&count) && count % 4 == 0, "split requires a multiple of 4 from 8 to 128");
        let half = count / 2;
        let mut reference = None;
        for mode in [Off, V1, V2] {
            let replay = |players, groups, start| crowd::measure(players, groups, true, false, mode, None, start);
            let (a, dense) = replay(count, 1, 0);
            let (b, separate) = replay(count, 2, 0);
            let (c, left) = replay(half, 1, 0);
            let (d, right) = replay(half, 1, half);
            let hashes = [a, b, c, d];
            assert_eq!(*reference.get_or_insert(hashes), hashes, "packing changed decoded frames");
            for (i, (phase, ms)) in [("movement", 2400), ("skills", 4000)].into_iter().enumerate() {
                let rate = |n: usize| n as f64 * 8.0 / ms as f64 / 1000.0;
                println!("players={count} packing={mode:?} phase={phase} Mbps dense={:.3} separated={:.3} two_shards={:.3} target={:.3}",
                    rate(dense[i]), rate(separate[i]), rate(left[i] + right[i]), egress * 0.88);
            }
        }
        return;
    }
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
