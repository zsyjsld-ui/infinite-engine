use super::{DatagramHealth, Transition, tests::{ack, send}};
use std::collections::BTreeMap;

#[derive(Default)]
struct ResultLog {
    slow: Vec<u64>,
    recovered: Vec<u64>,
    streamed: usize,
    observations: Vec<u64>,
}

fn run(end: u64, rtt: impl Fn(u64, bool) -> Option<u64>) -> ResultLog {
    let mut path = DatagramHealth::default();
    let mut log = ResultLog::default();
    let mut replies = BTreeMap::<u64, Vec<(u64, bool)>>::new();
    for now in (0..end).step_by(10) {
        if let Some(batch) = replies.remove(&now) {
            for (seq, datagram) in batch {
                match path.observe(&ack(seq), datagram, now) {
                    Transition::Slower => log.slow.push(now),
                    Transition::Recovered => log.recovered.push(now),
                    Transition::None => {}
                }
            }
        }
        if now % 50 != 0 { continue; }
        let seq = now / 50 + 1;
        let datagram = send(&mut path, seq, now);
        if !datagram { log.streamed += 1; }
        if let Some(delay) = rtt(now, datagram) {
            assert!(delay > 0 && delay % 10 == 0);
            replies.entry(now + delay).or_default().push((seq, datagram));
            log.observations.push(delay);
        }
    }
    log
}

#[test]
fn shaped_datagrams_switch_without_total_loss_then_confirm_recovery() {
    let log = run(15_000, |ms, udp| Some(if udp && ms < 6000 { 360 } else { 80 }));
    assert_eq!(log.slow.len(), 1);
    assert!((1000..=2500).contains(&log.slow[0]));
    assert_eq!(log.recovered.len(), 1);
    assert!(log.recovered[0] > log.slow[0] + 8250);
    assert!(log.recovered[0] < 11_000);
    assert!(log.observations[50..].iter().all(|&age| age == 80));
    eprintln!("shaped slow_ms={:?} recovered_ms={:?} stream_batches={} first_6s_mean_ms={}",
        log.slow, log.recovered, log.streamed, log.observations[..120].iter().sum::<u64>() / 120);
}

#[test]
fn slow_stream_common_congestion_and_brief_spikes_do_not_force_fallback() {
    for stream in [260, 500] {
        let log = run(12_000, |_, udp| Some(if udp { 260 } else { stream }));
        assert!(log.slow.is_empty());
        assert!(log.streamed > 0 && log.streamed < 16);
    }
    let log = run(8_000, |ms, udp| Some(if udp && (800..1100).contains(&ms) { 400 } else { 80 }));
    assert!(log.slow.is_empty());
    let log = run(12_000, |ms, udp| {
        if udp && (ms / 50) % 10 == 0 { None } else { Some(90) }
    });
    assert_eq!(log.streamed, 0);
}

#[test]
fn dropped_datagrams_use_stream_until_live_probes_succeed() {
    let log = run(12_000, |ms, udp| if udp && ms < 6000 { None } else { Some(100) });
    assert!(log.slow.is_empty());
    assert_eq!(log.recovered, [9650]);
    assert_eq!(log.observations.len(), 216);
}

#[test]
fn partial_loss_prefers_a_timely_stream_but_not_a_backlogged_one() {
    for reliable_ms in [80, 500] {
        let log = run(14_000, |ms, udp| {
            if !udp { Some(reliable_ms) }
            else if ms < 5500 && (ms / 50) % 5 < 3 { None }
            else { Some(80) }
        });
        eprintln!("partial_loss stream_ms={reliable_ms} stream_batches={} recovered_ms={:?}",
            log.streamed, log.recovered);
        if reliable_ms == 80 {
            assert_eq!(log.recovered.len(), 1);
            assert!(log.streamed >= 150);
        } else {
            assert!(log.streamed < 12);
            assert!(log.recovered.is_empty());
        }
    }
}

#[test]
fn retransmissions_and_unmatched_receipts_do_not_restore_a_failed_path() {
    let mut path = DatagramHealth::default();
    assert!(send(&mut path, 1, 0));
    path.failed(50);
    assert!(send(&mut path, 1, 8050));
    for seq in [1, 2, u64::MAX] {
        path.observe(&ack(seq), true, 8070);
        assert!(!path.confirming);
    }
    assert!(!send(&mut path, 3, 9250));
    assert!(!send(&mut path, 4, 25_249));
    assert!(send(&mut path, 5, 25_250));
}

#[test]
fn compact_owner_and_motion_in_one_batch_are_one_observation() {
    use infinite_protocol::{battle, bundle, state_delta::StateEncoder, wire};
    let mut path = DatagramHealth::default();
    let owner = battle::Owner { received: 1, retired: 1, intent: 1, target: None,
        phase: infinite_runtime::BattlePhase::Idle };
    let mut state = vec![0; wire::STATE_HEADER];
    state[..8].copy_from_slice(b"NM04\x81\0\0\0");
    state[8..16].copy_from_slice(&7u64.to_le_bytes());
    let first = battle::owner(owner, &state).unwrap();
    assert!(path.split(first, 1100, 0).unwrap().0.datagram.is_none());
    path.observe(&battle::acknowledge(7, 0, 1), false, 30);
    let mut encoder = StateEncoder::default();
    encoder.commit_sent(state.clone().into()).unwrap();
    encoder.acknowledge(7, 0).unwrap();
    state[16..24].copy_from_slice(&1u64.to_le_bytes());
    let compact = battle::owner_compact(owner, &encoder.encode_compact(&state).unwrap()).unwrap();
    let motion = super::tests::motion(2);
    let batch = bundle::encode_coalesced_or_single(&[&compact[..], &motion]).unwrap();
    let sent = path.split(batch, 1100, 50).unwrap().0;
    assert!(sent.datagram.is_some() && sent.reliable.is_none());
    path.observe(&battle::acknowledge(8, 1, 1), true, 80);
    assert_eq!(path.progress, 0);
    path.observe(&battle::acknowledge(7, 1, 1), true, 100);
    path.observe(&ack(2), true, 120);
    assert_eq!(path.progress, 1);
}
