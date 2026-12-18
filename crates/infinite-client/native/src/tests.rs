use super::*;
use infinite_client::asset_pack::{BLOCK, FRAME};
use serde_json::json;
use sha2::{Digest, Sha256};

fn normal() -> Sample {
    Sample {
        foreground: true,
        connected: true,
        rtt_ms: 30,
        frame_ms: 15,
        ..Default::default()
    }
}
fn warm(g: &mut Guard, t: Instant) {
    for _ in 0..3 {
        g.update(normal(), t)
    }
}
fn enabled(t: Instant) -> Guard {
    let mut g = Guard::default();
    warm(&mut g, t);
    assert_eq!(g.rate(t), 0);
    g.join = true;
    assert_eq!(g.rate(t), 0);
    g.share = true;
    assert_eq!(g.rate(t), 2048);
    g
}

#[test]
fn no_sharing_without_consent_or_current_game_samples() {
    let now = Instant::now();
    for bad in [
        Sample {
            connected: false,
            ..normal()
        },
        Sample {
            metered: true,
            ..normal()
        },
        Sample {
            foreground: false,
            ..normal()
        },
        Sample {
            rtt_ms: 0,
            ..normal()
        },
    ] {
        let mut g = enabled(now);
        g.update(bad, now);
        assert_eq!(g.rate(now), 0);
        g.update(normal(), now);
        assert_eq!(g.rate(now), 0);
        warm(&mut g, now);
        assert_eq!(g.rate(now + Duration::from_millis(1001)), 0);
    }
}

#[test]
fn combat_holds_longer_than_pressure_and_recovers_in_steps() {
    let now = Instant::now();
    let mut g = enabled(now);
    g.update(
        Sample {
            combat: true,
            ..normal()
        },
        now,
    );
    g.update(
        Sample {
            stalled: true,
            ..normal()
        },
        now,
    );
    for sec in 0..=12 {
        let t = now + Duration::from_secs(sec);
        g.update(normal(), t);
        assert_eq!(
            g.rate(t),
            match sec {
                0..=7 => 0,
                8..=11 => 1024,
                _ => 2048,
            }
        );
    }
}

#[test]
fn preempt_on_jitter_queueing_frame_spikes_and_input_delay() {
    let t = Instant::now();
    for bad in [
        Sample {
            jitter_ms: 35,
            ..normal()
        },
        Sample {
            rtt_ms: 75,
            ..normal()
        },
        Sample {
            frame_ms: 120,
            ..normal()
        },
        Sample {
            queued_bytes: 4096,
            ..normal()
        },
        Sample {
            stalled: true,
            ..normal()
        },
    ] {
        let mut g = enabled(t);
        g.update(bad, t);
        assert_eq!(g.rate(t), 0);
        let after = t + Duration::from_secs(5);
        warm(&mut g, after);
        assert_eq!(g.rate(after), 1024);
    }
    let mut g = enabled(t);
    for rate in [1024, 1024, 0] {
        g.update(
            Sample {
                frame_ms: 50,
                ..normal()
            },
            t,
        );
        assert_eq!(g.rate(t), rate);
    }
}
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn manifest(parts: &[&[u8]]) -> Vec<u8> {
    let entry = |d: &[u8]| json!({"size":d.len(),"blocks":[digest(d)]});
    serde_json::to_vec(&json!({"format":1,"files":{
        "/scene.json":entry(b"{}"), "/client.wasm":entry(b"program"),"/shared.bin":entry(b"program"),
        "/map.bin":{"size":parts.iter().map(|p|p.len()).sum::<usize>(),"blocks":parts.iter().map(|p|digest(p)).collect::<Vec<_>>()}
    }})).unwrap()
}
fn state(parts: &[&[u8]]) -> Arc<State> {
    let raw = manifest(parts);
    let version = digest(&raw);
    let catalog = catalog::Catalog::open(&raw, &version, None).unwrap();
    State::new(
        Url::parse("http://127.0.0.1:1/").unwrap(),
        version,
        reqwest::Client::new(),
        Arc::new(catalog),
    )
}
#[test]
fn reject_wrong_pin_inconsistent_blocks_and_untrusted_urls() {
    let raw = manifest(&[b"x"]);
    assert!(catalog::Catalog::open(&raw, &digest(b"bad"), None).is_err());
    let wrong = manifest(&[b"x", b"y"]);
    assert!(catalog::Catalog::open(&wrong, &digest(&wrong), None).is_err());
    for url in [
        "http://example.org",
        "file:/pack",
        "https://u@example.org/",
        "https://example.org/?query",
    ] {
        assert!(catalog::endpoint(url).is_err());
    }
}
#[test]
fn executable_and_shared_digests_never_enter_the_peer_cache() {
    let s = state(&[b"map"]);
    let key = Sha256::digest(b"program").into();
    assert!(!s.catalog.files.contains_key("/client.wasm"));
    s.catalog.store(key, b"program");
    assert!(s.catalog.local(&key).is_none());
}
#[test]
fn ranges_check_bounds_and_cross_block_boundaries() {
    let a = vec![3; BLOCK];
    let b = b"test";
    let inner = state(&[&a, b]);
    for part in [a.as_slice(), b.as_slice()] {
        inner.catalog.store(Sha256::digest(part).into(), part);
    }
    let c = Client {
        log: logging::Telemetry::new(None),
        inner,
        runtime: tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    };
    assert_eq!(
        c.read_range("/map.bin", BLOCK - 2, 4).unwrap(),
        [3, 3, b't', b'e']
    );
    assert_eq!(c.read_range("/map.bin", BLOCK + 4, 0).unwrap().len(), 0);
    assert!(c.read_range("/map.bin", BLOCK, 5).is_err());
    assert!(c.read_range("/map.bin", usize::MAX, 1).is_err());
    c.stop();
    assert!(c.read_range("/map.bin", 0, 1).is_err());
}

#[tokio::test]
async fn reliable_ordered_peers_exchange_a_verified_block_and_stop_for_combat() {
    use tokio::time::{sleep, timeout};
    use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
    let data = vec![9; FRAME + 37];
    let id = Sha256::digest(&data).into();
    let a = state(&[&data]);
    let b = state(&[&data]);
    b.catalog.store(id, &data);
    let dial = rtc::Peer::new(&a, "pair".into(), true, None).await.unwrap();
    let serve = rtc::Peer::new(&b, "pair".into(), false, None)
        .await
        .unwrap();
    let offer = dial.description(None).await.unwrap();
    let answer = serve.description(Some(offer)).await.unwrap();
    dial.pc
        .set_remote_description(RTCSessionDescription::answer(answer).unwrap())
        .await
        .unwrap();
    timeout(Duration::from_secs(10), async {
        while !dial.ready() || !serve.ready() {
            sleep(Duration::from_millis(25)).await
        }
    })
    .await
    .unwrap();
    dial.offered.store(2048, Relaxed);
    a.peers.lock().unwrap().push(dial.clone());
    a.floor.store(1024, Relaxed);
    *a.guard.lock().unwrap() = enabled(Instant::now());
    *b.guard.lock().unwrap() = enabled(Instant::now());
    assert_eq!(a.stripe(), None);
    dial.stripe.store(3, Relaxed);
    assert_eq!(a.stripe(), Some(3));
    a.guard.lock().unwrap().share = false;
    assert_eq!(a.stripe(), None);
    a.guard.lock().unwrap().share = true;
    dial.offered.store(512, Relaxed);
    assert_eq!(a.stripe(), None);
    dial.offered.store(2048, Relaxed);
    dial.slices.store(true, Relaxed);
    assert_eq!(
        a.receive(id, data.len(), false).await.unwrap(),
        rtc::Transfer::Verified(data.clone())
    );
    dial.receipts.store(true, Relaxed);
    *a.guard.lock().unwrap() = enabled(Instant::now());
    *b.guard.lock().unwrap() = enabled(Instant::now());
    assert_eq!(
        a.receive(id, data.len(), false).await.unwrap(),
        rtc::Transfer::Verified(data.clone())
    );
    b.guard.lock().unwrap().update(
        Sample {
            combat: true,
            ..normal()
        },
        Instant::now(),
    );
    assert!(a.receive(id, data.len(), false).await.is_none());
    assert_eq!(b.stats.sent.get(), 2 * data.len() as u64);
    dial.pc.close().await.unwrap();
    serve.pc.close().await.unwrap();
}

#[test]
fn paced_upload_limits_bursts_and_restarts_after_idle() {
    let mut p = guard::Pacer::default();
    let start = Instant::now();
    let mut legacy = guard::Pacer::default();
    assert_eq!(
        legacy.reserve(start, 16384, 2048, false) - start,
        Duration::from_millis(64)
    );
    let first = p.reserve(start, 2048, 2048, true);
    assert_eq!(first - start, Duration::from_millis(32));
    let second = p.reserve(start, 2048, 2048, true);
    assert_eq!(second - first, Duration::from_millis(32));
    let mut due = second;
    for _ in 0..150 {
        due = p.reserve(due, 2048, 2048, true);
    }
    let fast = p.reserve(due, 2048, 2048, true);
    assert_eq!(fast - due, Duration::from_millis(8));
    let restart = fast + Duration::from_secs(1);
    assert!(p.reserve(restart, 2048, 2048, true) - restart >= Duration::from_millis(10));
}

#[tokio::test]
async fn range_repair_authenticates_the_whole_block_and_rejects_wrong_offsets() {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };
    let target = b"abcdefgh";
    let id = Sha256::digest(target).into();
    for (prefix, status, range, body, expected) in [
        ("abcd", 206, "bytes 4-7/8", "efgh", Some(4)),
        ("abcd", 200, "", "abcdefgh", Some(0)),
        ("abcd", 206, "bytes 0-3/8", "efgh", None),
        ("abcd", 206, "bytes 4-7/8", "efg", None),
        ("abcd", 206, "bytes 4-7/8", "efgh!", None),
        ("evil", 206, "bytes 4-7/8", "efgh", None),
        ("abcd", 416, "", "", None),
    ] {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/test", socket.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = socket.accept().unwrap();
            let headers: Vec<_> = BufReader::new(&stream)
                .lines()
                .map_while(std::result::Result::ok)
                .take_while(|line| !line.is_empty())
                .collect();
            assert!(
                headers
                    .iter()
                    .any(|line| line.eq_ignore_ascii_case("Range: bytes=4-"))
            );
            write!(stream,"HTTP/1.1 {status} fixture\r\nContent-Range: {range}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
        });
        let req = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(url);
        let result = catalog::repair_block(req, prefix.as_bytes().to_vec(), target.len(), id).await;
        server.join().unwrap();
        assert_eq!(result.ok(), expected.map(|used| (target.to_vec(), used)));
    }
}

#[test]
fn origin_samples_expire_and_failing_sources_stop_steering() {
    let at = Instant::now();
    let mut r = policy::OriginRate::default();
    assert_eq!(r.reference(0, at), 0);
    assert_eq!(r.reference(8192, at), 1024);
    r.sample(8192, Duration::from_millis(1), at);
    assert_eq!(r.measured(at), 0);
    r.sample(65536, Duration::from_millis(512), at);
    r.sample(65536, Duration::from_millis(256), at);
    assert_eq!(r.reference(0, at), 1536);
    assert_eq!(r.reference(768, at), 768);
    assert_eq!(r.reference(0, at + Duration::from_secs(30)), 0);
    r.failed(at);
    assert_eq!(r.reference(768, at), 0);
    assert_eq!(r.reference(768, at + Duration::from_secs(10)), 768);
    assert!(!policy::slower(BLOCK, 700, 768));
    assert!(policy::slower(BLOCK, 320, 768));
    assert!(!policy::slower(8192, 1, 768));
}

#[test]
fn slow_transit_needs_two_distinct_windows_or_extended_silence() {
    let at = Instant::now();
    let ms = |v| at + Duration::from_millis(v);
    let mut p = policy::Progress::new(at);
    let mut paced = policy::Progress::new(at);
    for (time, count) in [(50, 1usize), (300, 9), (550, 17), (800, 25)] {
        assert!(!paced.check(ms(time), ms(time), count * 2048, BLOCK, 1024));
    }
    assert!(!paced.check(ms(1050), ms(1050), 33 * 2048, BLOCK, 1024));
    assert!(paced.check(ms(1300), ms(1300), 41 * 2048, BLOCK, 1024));
    let mut advance = |t, n| p.check(ms(t), ms(t), n * 2048usize, BLOCK, 768);
    assert!(!advance(100, 1usize));
    assert!(!advance(300, 4));
    assert!(!advance(350, 5));
    assert!(!advance(500, 20));
    assert!(!advance(700, 23));
    assert!(advance(900, 26));
    let mut p = policy::Progress::new(at);
    assert!(!p.check(ms(400), at, 0, BLOCK, 0));
    assert!(!p.check(ms(400), at, BLOCK - 2048, BLOCK, 768));
    assert!(p.check(ms(400), at, 0, BLOCK, 768));
}

#[test]
fn only_pressure_during_upload_learns_a_lower_cap_and_recovery_is_gradual() {
    let at = Instant::now();
    let mut g = enabled(at);
    let busy = Sample {
        queued_bytes: 2048,
        ..normal()
    };
    g.update(busy, at);
    assert_eq!(g.cap(), 2048);
    g.sent(at);
    g.update(busy, at);
    g.update(busy, at);
    assert_eq!(g.cap(), 1024);
    let later = at + Duration::from_secs(1);
    g.sent(later);
    g.update(busy, later);
    assert_eq!(g.rate(later), 512);
    for step in 2..=17 {
        g.update(normal(), at + Duration::from_secs(step));
    }
    assert_eq!(g.cap(), 768);
    g.update(normal(), at + Duration::from_secs(40));
    assert_eq!(g.cap(), 768);
    let mut clean = enabled(at);
    clean.sent(at);
    clean.update(
        Sample {
            combat: true,
            ..busy
        },
        at,
    );
    assert_eq!((clean.cap(), clean.rate(at)), (2048, 0));
}

#[test]
fn sustained_queue_growth_yields_only_after_a_real_upload() {
    let t = Instant::now();
    let raised = Sample {
        rtt_ms: 51,
        ..normal()
    };
    let mut g = enabled(t);
    g.update(raised, t);
    g.update(raised, t + Duration::from_millis(500));
    assert_eq!(g.cap(), 2048);
    let start = t + Duration::from_secs(1);
    g.sent(start);
    for ms in [0, 5, 50, 410, 499] {
        let now = start + Duration::from_millis(ms);
        g.update(raised, now);
        assert_eq!(g.rate(now), 1024);
    }
    let stop = start + Duration::from_millis(500);
    g.update(raised, stop);
    assert_eq!(g.rate(stop), 0);
    assert_eq!(g.cap(), 1024);
    let mut clear = enabled(t);
    clear.sent(t);
    clear.update(raised, t);
    clear.update(normal(), t + Duration::from_millis(250));
    clear.update(raised, t + Duration::from_millis(500));
    assert_eq!(clear.rate(t + Duration::from_millis(500)), 1024);
}

#[test]
fn late_game_sample_only_shortens_an_active_upload() {
    let t = Instant::now();
    let mut g = enabled(t);
    let late = t + Duration::from_millis(650);
    assert_eq!(g.rate(late), 2048);
    g.sent(t + Duration::from_millis(100));
    assert_eq!(g.rate(late - Duration::from_millis(1)), 2048);
    assert_eq!(g.rate(late), 0);
    assert_eq!(g.cap(), 2048);
    g.update(normal(), late);
    assert_eq!(g.rate(late), 2048);
}

#[test]
fn ordered_progress_bounds_unconfirmed_bytes_and_ignores_an_isolated_timer_slip() {
    let start = Instant::now();
    let mut w = guard::UploadWindow::new();
    let step = guard::RECEIPT_BYTES;
    assert!(!w.acknowledge(step, start));
    for i in 0..10 {
        let t = start + Duration::from_millis(i * 40);
        assert!(w.permits(step));
        w.record(step, t);
        if i == 0 {
            assert!(!w.permits(step + 1));
        }
        let at = t + Duration::from_millis(40);
        let total = (i as usize + 1) * step;
        assert!(!w.acknowledge(total + step, at));
        assert!(w.acknowledge(total, at));
        assert!(!w.acknowledge(total, at));
    }
    assert_eq!(w.limit, 2048);
    for i in 0..2 {
        let t = start + Duration::from_millis(1600 + i * 70);
        w.record(step, t);
        assert!(w.acknowledge((11 + i as usize) * step, t + Duration::from_millis(66)));
        if i == 0 {
            assert_eq!(w.limit, 2048)
        }
    }
    assert!(w.limit < 1024);
    assert!(!w.permits(41 * 1024));
}

#[test]
fn receipt_rate_and_local_wake_delays_bound_growth_independently() {
    let start = Instant::now();
    for late in [false, true] {
        let mut w = guard::UploadWindow::new();
        for i in 0..6 {
            let due = start + Duration::from_millis(128 * i);
            let t = due + Duration::from_millis(if late { 10 } else { 0 });
            w.woke(due, t);
            w.record(guard::RECEIPT_BYTES, t);
            assert!(w.acknowledge(
                (i as usize + 1) * guard::RECEIPT_BYTES,
                t + Duration::from_millis(40)
            ));
        }
        assert_eq!(w.limit, if late { 1250 } else { 640 });
        let t = start + Duration::from_millis(768);
        w.record(guard::RECEIPT_BYTES, t);
        assert!(w.acknowledge(7 * guard::RECEIPT_BYTES, t + Duration::from_millis(82)));
        assert!(w.limit < 512);
    }
}

#[test]
fn runtime_windows_keep_spikes_and_omit_credentials_and_paths() {
    let inner = state(&[b"test"]);
    let log = logging::Telemetry::new(None);
    let at = Instant::now();
    log.sample(Sample { frame_ms: 115, rtt_ms: 250, ..normal() }, &inner, at);
    log.sample(normal(), &inner, at + Duration::from_secs(5));
    let data: serde_json::Value = serde_json::from_str(&log.events.snapshot()).unwrap();
    let window = &data["events"][1]["data"];
    assert_eq!(window["worstGapMs"],115);
    assert_eq!(window["rttMs"],250);
    assert!(!data.to_string().contains("https"));
    assert!(!data.to_string().contains("map.bin"));
}

#[test]
fn incident_export_catches_live_loss_and_filters_background_samples() {
    let inner=state(&[b"test"]);
    let log=logging::Telemetry::new(None);
    let at=Instant::now();
    log.sample(Sample{foreground:false,frame_ms:700,rtt_ms:550,..normal()}, &inner,at);
    log.sample(normal(), &inner,at+Duration::from_secs(5));
    let raw=||serde_json::from_str::<serde_json::Value>(&log.events.incident_bundle()).unwrap();
    assert_eq!(raw()["incidents"].as_array().unwrap().len(),0);
    log.sample(Sample{connected:false,..normal()}, &inner,at+Duration::from_secs(6));
    log.sample(Sample{combat:true,stalled:true,frame_ms:400,rtt_ms:420,..normal()}, &inner,at+Duration::from_secs(10));
    let pack=raw();
    let c=&pack["incidents"][0];
    let codes=c["signals"].as_array().unwrap().iter().map(|v|v["code"].as_str().unwrap()).collect::<Vec<_>>();
    for code in ["frame_stall","input_stall","link_delay","disconnect"] {assert!(codes.contains(&code))}
    assert_eq!(c["complete"],false);
    assert!(!pack.to_string().contains("127.0.0.1"));
    assert!(!pack.to_string().contains("map.bin"));
}
