use super::super::adaptive::Recent;
use super::*;

#[test]
fn sustained_prepare_pressure_shrinks_and_a_sync_backlog_restores_groups() {
    let now = Instant::now();
    let mut t = Tuning::new(16, true);
    let ms = Duration::from_millis;
    for i in 0..6 {
        let n = t.begin(now);
        assert_eq!(n, [16, 16, 8, 8, 4, 4][i]);
        t.record(n, ms(n as u64), ms(1), true, now);
    }
    assert_eq!((t.stats.target, t.stats.reductions), (4, 2));

    // A slower disk can pay for larger batches, but only with waiting work.
    for _ in 0..12 {
        t.record(4, ms(4), ms(30), false, now);
    }
    assert_eq!(t.stats.target, 4);
    for _ in 0..2 {
        t.record(4, ms(4), ms(30), true, now);
    }
    assert_eq!(t.stats.target, 8);
    for _ in 0..16 {
        let n = t.stats.target;
        t.record(n, ms(1), ms(1), true, now);
    }
    assert_eq!((t.stats.target, t.stats.increases), (16, 2));
}

#[test]
fn avoid_paying_for_a_second_sync_when_preparation_barely_exceeds_one() {
    let now = Instant::now();
    let mut t = Tuning::new(16, true);
    for _ in 0..16 {
        t.record(
            16,
            Duration::from_millis(6),
            Duration::from_millis(4),
            true,
            now,
        );
    }
    assert_eq!(t.stats.target, 16);
    assert_eq!(t.stats.reductions, 0);
}

#[test]
fn isolated_stalls_short_frames_and_idle_gaps_do_not_latch_pressure() {
    let now = Instant::now();
    let ms = Duration::from_millis;
    for (limit, adaptive) in [(15, true), (1, true), (15, false)] {
        let mut t = Tuning::new(limit, adaptive);
        t.record(limit, ms(100), ms(1), true, now);
        t.record(limit, ms(1), ms(1), true, now);
        for _ in 0..4 {
            t.record(1, ms(20), ms(1), true, now);
        }
        assert_eq!(t.stats.target, limit);
        for _ in 0..2 {
            t.record(limit, ms(30), ms(1), true, now);
        }
        assert_eq!(
            t.stats.target,
            if adaptive { limit.div_ceil(2) } else { limit }
        );
        assert_eq!(t.begin(now + ms(1000)), limit);
        t.record(limit, ms(3), ms(2), false, now + ms(1001));
        assert_eq!(t.stats.prepare_per_map, ms(3) / limit as u32);
    }
}

#[test]
fn recent_percentiles_wrap_and_forget_old_outliers() {
    let mut recent = Recent::default();
    assert_eq!(recent.clone().percentiles().samples, 0);
    for _ in 0..50 {
        recent.push(Duration::from_secs(30));
    }
    for n in 1..=256 {
        recent.push(Duration::from_micros(n));
    }
    let p = recent.percentiles();
    assert_eq!(p.samples, 256);
    assert_eq!(
        (p.p50.as_micros(), p.p95.as_micros(), p.p99.as_micros()),
        (128, 244, 254)
    );
}

#[test]
fn cache_evicts_by_capacity_and_count_and_checks_the_full_stamp() {
    let stamp = |id| ImageStamp {
        authority: Authority {
            key: ChannelKey {
                map: MapId(id),
                channel: ChannelId::PRIMARY,
            },
            node: A,
            epoch: 1,
        },
        revision: 1,
        digest: [0; 32],
    };
    let mut ready = Images::default();
    let mut staged = Images::default();
    for id in 1..=64 {
        ready.insert(MapImage {
            stamp: stamp(id),
            bytes: vec![0],
        });
    }
    staged.insert(MapImage {
        stamp: stamp(65),
        bytes: vec![1],
    });
    ready.allow_for(&staged);
    assert!(ready.take(stamp(1)).is_none());
    assert!(ready.take(stamp(2)).is_some());
    let mut stale = stamp(3);
    stale.authority.epoch += 1;
    assert!(ready.take(stale).is_none());
    for id in 66..=69 {
        let mut bytes = Vec::with_capacity(codec::MAX_IMAGE);
        bytes.push(1);
        staged.insert(MapImage {
            stamp: stamp(id),
            bytes,
        });
    }
    ready.allow_for(&staged);
    assert!(ready.take(stamp(64)).is_none());
    assert!(staged.take(stamp(65)).is_none());
    staged.publish(&mut ready, &[]);
    assert!(ready.take(stamp(69)).is_none());
}

#[test]
fn interleaved_edits_survive_folds_retries_and_snapshot_replacement() {
    let dir = path("writer-cache");
    let (cluster, owners) = maps(&dir, 4);
    let mut writer = MapWriter::start_fixed(cluster, 0, Default::default()).unwrap();
    let client = writer.submitter();
    let mut save = |requests| -> Vec<ImageStamp> {
        queue(&mut writer, requests)
            .into_iter()
            .map(|t| outcome(t).unwrap())
            .collect()
    };
    let mut stamps = save(owners.iter().map(|&a| initial(a, &[0])).collect());
    for value in 1..=66 {
        let writes: Vec<_> = stamps.iter().map(|&s| event(s, value - 1, value)).collect();
        stamps = save(writes.clone());
        if value == 65 {
            assert_eq!(stamps, save(writes));
        }
    }
    let stats = client.batch_stats();
    assert!(!stats.adaptive);
    assert_eq!(stats.cache_hits, 65 * 4);
    stamps = save(
        stamps
            .into_iter()
            .map(|s| MapWrite::replace(s, 68, Arc::from([88])).unwrap())
            .collect(),
    );
    stamps = save(stamps.into_iter().map(|s| event(s, 88, 89)).collect());
    assert_eq!(client.batch_stats().cache_hits, 65 * 4);
    assert!(
        client
            .try_route(MapId(1), None)
            .unwrap()
            .recv()
            .unwrap()
            .is_some()
    );
    drop(writer);
    let latency = client.latency();
    assert_eq!(
        (
            latency.queue.samples,
            latency.completion.samples,
            latency.priority.samples
        ),
        (256, 256, 1)
    );
    assert!(latency.completion.p99 >= latency.queue.p99);
    let cluster = open(&dir);
    for stamp in stamps {
        let image = cluster.map_image(stamp.authority.key).unwrap();
        assert_eq!(image.stamp, stamp);
        assert_eq!(image.bytes, [89]);
    }
    drop(cluster);
    fs::remove_dir_all(dir).unwrap();
}
