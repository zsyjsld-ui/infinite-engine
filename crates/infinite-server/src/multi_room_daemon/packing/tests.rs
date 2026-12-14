use super::*;
use super::super::*;
use infinite_client::visibility::CombatSet;
use infinite_cluster::GameArchetype;
use infinite_protocol::bundle::{BundleError, encode_coalesced_or_single, visit_coalesced_subframes};

fn health() -> crate::EgressHealth {
    crate::EgressHealth { target_kbps: 1000, payload_kbps: 0, coordinate_stride: 1, saturated: false }
}

fn hits(stream: u64) -> Vec<u8> {
    let mut frame = vec![0; 40];
    frame[..4].copy_from_slice(b"IC\x09\x01");
    frame[4..12].copy_from_slice(&stream.to_le_bytes());
    frame[12] = 1;
    frame[38] = 20;
    frame.push(0);
    for _ in 0..20 { frame.extend_from_slice(&[2, 0, 1, 1, 2, 1, 7, 93]); }
    frame
}

// Use assorted tags, variable damage and adjacent targets. The predictable
// record layout benefits from v2 while v1 can still decode the full batch.
fn varied_hits(stream: u64) -> Vec<u8> {
    let mut frame = hits(stream);
    frame.truncate(41);
    for i in 0..20u8 {
        let source = (u16::from(i) * 47 % 113) as u8;
        let amount = (u16::from(i) * 13 % 53) as u8 + 1;
        if i == 0 { frame.extend_from_slice(&[2, 0]); } else { frame.push(6); }
        frame.extend_from_slice(&[source, 0, source + 1, 0, amount, 100 - amount]);
    }
    frame
}

#[test]
fn packing_versions_are_bound_to_one_welcome_and_preserve_event_replay() {
    let meter = Meter::default();
    meter.state.store(LINK, Relaxed);
    let frame = varied_hits(5);
    let raw = encode_coalesced_or_single(&[&frame]).unwrap();
    let v1 = bundle::packed_records_ack(7, 5).unwrap();
    let v2 = bundle::packed_records_v2_ack(7, 5).unwrap();
    let mut old = Session::default();
    let mut new = Session::default();
    for session in [&mut old, &mut new] {
        session.bind(&welcome(7));
        session.consume(&bundle::packed_records_v2_ack(7, 6).unwrap(), &meter);
        assert_eq!(session.plan(&meter, 10, &raw).version, bundle::RecordPacking::Off);
    }
    for (peer, offer, later) in [(&mut old, v1, v2), (&mut new, v2, v1)] {
        assert!(peer.consume(&offer, &meter));
        assert!(peer.consume(&later, &meter));
    }
    assert_eq!(meter.stats().negotiated_sessions, 2);
    assert_eq!(meter.v2_sessions(), 1);
    assert_eq!(old.plan(&meter, 10, &raw).version, bundle::RecordPacking::V1);
    assert_eq!(new.plan(&meter, 10, &raw).version, bundle::RecordPacking::V2);
    let wire = |p: &Session| {
        let (out, saved) = SessionGuardContext::Plaintext
            .prepare_edge_outbound_mode(raw.clone(), 10, false, p.plan(&meter, 10, &raw)).unwrap();
        assert_eq!(out.len() + saved, raw.len());
        out
    };
    let (a, b) = (wire(&old), wire(&new));
    assert!(b.len() < a.len(), "v1={} v2={}", a.len(), b.len());
    // Pin the encoder output used by the independent WASM bridge fixture.
    let mut expected = b"ITB2".to_vec();
    expected.extend_from_slice(&[0x81, 5, 0x82, 9, 1, 1, 1, 0, 0, 0, 20, 0, 0x8e, 1, 82, 0x40, 0]);
    for i in 0..20u16 {
        if i == 0 { expected.extend_from_slice(&[0x8a, 0]); } else { expected.push(0x8e); }
        let amount = (i * 13 % 53) as u8 + 1;
        expected.extend_from_slice(&[(i * 47 % 113) as u8, amount, 100 - amount]);
    }
    assert_eq!(b, expected);
    let mut replica = CombatSet::new(5);
    for (packet, count) in [(&b, 20), (&a, 0), (&raw, 0)] {
        visit_coalesced_subframes::<BundleError, _>(packet, |sub| {
            assert_eq!(sub, frame);
            let receipt = replica.apply(sub).unwrap();
            assert_eq!(receipt.events.len(), count);
            assert_eq!(&receipt.acknowledgement[12..], &1u64.to_le_bytes());
            Ok(())
        }).unwrap();
    }
    new.bind(&welcome(8));
    new.consume(&v2, &meter);
    assert_eq!(new.plan(&meter, 10, &raw).version, bundle::RecordPacking::Off);
}

fn welcome(epoch: u64) -> Vec<u8> {
    battle::welcome(&battle::Welcome {
        epoch, actor: 1, instance: 1, map: [0; 32], stream: 5,
        owner: infinite_core::EntityId { index: 0, generation: 1 }, targets: vec![],
    }).unwrap()
}

#[test]
fn only_the_current_session_can_opt_in_and_normal_acks_pass_through() {
    let meter = Meter::default();
    let mut peer = Session::default();
    let ack = bundle::packed_records_ack(7, 5).unwrap();
    let normal = bundle::CombinedAck { stream_id: 5, combat_ca_seq: Some(1), ..Default::default() }
        .encode().unwrap();
    assert!(bundle::CombinedAck::decode(&ack).is_err());
    assert!(peer.consume(&ack, &meter));
    peer.bind(&welcome(7));
    assert!(!peer.consume(&normal, &meter));
    let mut wrong_version = ack;
    wrong_version[5] = 3;
    for bad in [wrong_version, bundle::packed_records_ack(7, 6).unwrap(), bundle::packed_records_ack(6, 5).unwrap()] {
        assert!(peer.consume(&bad, &meter));
    }
    assert!(peer.consume(&ack[..21], &meter));
    assert_eq!(peer.packing, bundle::RecordPacking::Off);
    assert!(peer.consume(&ack, &meter));
    assert!(peer.consume(&ack, &meter));
    assert_eq!(peer.packing, bundle::RecordPacking::V1);
    peer.bind(&welcome(8));
    assert!(peer.consume(&ack, &meter));
    assert_eq!(peer.packing, bundle::RecordPacking::Off);
    assert_eq!(meter.stats().negotiated_sessions, 1);
}

#[test]
fn demand_includes_savings_and_cpu_pause_overrides_both_link_signals() {
    let mut controller = Controller::default();
    let meter = Meter::default();
    let mut peer = Session::default();
    peer.bind(&welcome(7));
    peer.consume(&bundle::packed_records_ack(7, 5).unwrap(), &meter);
    let packet = encode_coalesced_or_single(&[hits(5)]).unwrap();
    let enabled = |p: &Session, now| p.plan(&meter, now, &packet).version != bundle::RecordPacking::Off;
    controller.observe(&meter, 500, 45_000, health(), PackingEffort::Full);
    assert!(!enabled(&peer, 500));
    peer.slow_path(500);
    assert!(enabled(&peer, 500));
    assert!(!meter.stats().egress_pressure);
    controller.observe(&meter, 1000, 95_000, health(), PackingEffort::Full);
    assert!(meter.stats().egress_pressure);
    controller.observe(&meter, 1050, 95_000, health(), PackingEffort::Paused);
    assert!(!enabled(&peer, 1050));
    controller.observe(&meter, 1100, 95_000, health(), PackingEffort::Full);
    assert!(!enabled(&peer, 1100));
    for i in 1..=8 {
        meter.record(40_000);
        controller.observe(&meter, 1000 + 500 * i, 95_000 + 10_000 * i, health(), PackingEffort::Full);
    }
    assert!(enabled(&peer, 5000));
    assert_eq!(meter.stats().saved_body_bytes, 320_000);
    assert!(!enabled(&Session::default(), 5000));
    meter.set_enabled(false);
    assert!(!enabled(&peer, 5000));
    meter.set_enabled(true);
    controller.observe(&meter, 7500, 175_000, health(), PackingEffort::Full);
    assert!(enabled(&peer, 7500));
    controller.observe(&meter, 8000, 175_000, health(), PackingEffort::Full);
    assert!(!enabled(&peer, 8000));
    let mut burst = health();
    burst.coordinate_stride = 12;
    controller.observe(&meter, 8050, 175_000, burst, PackingEffort::Full);
    assert!(enabled(&peer, 8050));
}

#[test]
fn sealed_edge_packs_after_transform_and_preserves_combat_receipts() {
    let cfg = Arc::new(ServerGuardConfig::new([3; 32], [7; 16]));
    let nonce = [4; 16];
    let mut guard = SessionGuardContext::from_edge_handshake(Some(&cfg), 1, &nonce).unwrap();
    let mut client = infinite_guard::WireCipher::new_client(cfg.derive_edge_connection_keys(1, &nonce));
    let hello = guard.prepare_welcome(1, [0; 32], GridPosition::default(), welcome(1), 0).unwrap();
    client.open(&hello).unwrap();
    let batch = encode_coalesced_or_single(&[hits(5)]).unwrap();
    let mut reference = Vec::new();
    use bundle::RecordPacking::*;
    for (input, version, reduced) in [
        (batch.clone(), Off, false), (batch.clone(), V1, false), (batch.clone(), V2, false),
        (hits(5), V1, true), (hits(5), V2, true), (batch, V2, true),
    ] {
        let pack = version != Off;
        let plan = bundle::PackingPlan { version, reduced };
        let (sealed, saved) = guard.prepare_edge_outbound_mode(input, 50, false, plan).unwrap();
        assert_eq!(saved > 0, pack);
        let payload = client.open(&sealed).unwrap().payload;
        visit_coalesced_subframes::<BundleError, _>(&payload, |sub| {
            if !pack { reference = sub.to_vec(); }
            assert_eq!(sub, reference);
            let update = CombatSet::new(5).apply(sub).unwrap();
            assert_eq!(update.events.len(), 20);
            assert_eq!(&update.acknowledgement[12..], &1u64.to_le_bytes());
            Ok(())
        }).unwrap();
    }
}

#[cfg(feature = "webtransport")]
#[test]
fn mixed_batch_keeps_all_combat_on_the_reliable_stream_when_motion_is_lost() {
    let mut motion = vec![0; 300];
    motion[..3].copy_from_slice(b"IS\x03");
    motion[4] = 5;
    motion[12] = 1;
    let packet = encode_coalesced_or_single(&[motion, hits(5)]).unwrap();
    let mut path = crate::datagram_health::DatagramHealth::default();
    let (parts, _) = path.split(packet, 1200, 50).unwrap();
    assert!(parts.datagram.is_some());
    let mut guard = SessionGuardContext::Plaintext;
    let (packed, saved) = guard.prepare_edge_outbound_mode(parts.reliable.unwrap(), 50, false, true).unwrap();
    assert!(saved > 0);
    let mut combat = CombatSet::new(5);
    let mut events = 0;
    visit_coalesced_subframes::<BundleError, _>(&packed, |sub| {
        assert_eq!(sub, hits(5));
        let received = combat.apply(sub).unwrap();
        events += received.events.len();
        assert_eq!(&received.acknowledgement[12..], &1u64.to_le_bytes());
        Ok(())
    }).unwrap();
    assert_eq!(events, 20);
}

#[tokio::test]
async fn live_ws_uses_the_negotiated_format_only_under_pressure() {
    let secret = [9; 32];
    let node = NodeId(1);
    let host = UnifiedEdgeHost::start(UnifiedEdgeConfig::loopback_2c_5m(node, secret)).await.unwrap();
    host.register_pack_toml("review", include_str!("../../../tests/fixtures/lifecycle_map.toml")).unwrap();
    let kind = GameArchetype::HeroDefense;
    host.install_pack_room_lease(WorkloadLeaseWire {
        lease_id: 9, target_node_id: 1, archetype_code: kind.to_code(), expected_players: 1,
        cpu_millicores: 1, egress_kbps: 1, memory_mib: 1, migratable: false, lease_epoch: 1,
    }, "review", 0).unwrap();
    let tcp = TcpStream::connect(host.local_addr()).await.unwrap();
    let (mut ws, _) = tokio_tungstenite::client_async(host.ws_endpoint(), tcp).await.unwrap();
    let ticket = ClusterPlacementTicket::issue(&secret, 9, node, 8, kind, 1, 0, 60_000);
    ws.send(Message::Binary(ticket.to_wire().encode().to_vec().into())).await.unwrap();
    let Message::Binary(raw) = timeout(Duration::from_secs(2), ws.next()).await.unwrap().unwrap().unwrap()
        else { panic!("welcome") };
    let battle::ServerFrame::Welcome(w) = battle::decode_server(&raw).unwrap() else { panic!("welcome") };
    let ack = bundle::packed_records_v2_ack(w.epoch, w.stream).unwrap();
    ws.send(Message::Binary(ack.to_vec().into())).await.unwrap();
    timeout(Duration::from_secs(2), async {
        while host.packing_stats().negotiated_sessions == 0 { tokio::task::yield_now().await; }
    }).await.unwrap();

    // Freeze the live sampler while injecting deterministic egress and tick pressure.
    let turn = host.shared.simulation_turn.lock().await;
    let tx = host.shared.live_clients.lock().unwrap()[&ShardAccount::Local(8)].pkt_tx.clone();
    let frame = varied_hits(w.stream);
    let raw = encode_coalesced_or_single(&[&frame]).unwrap();
    let mut control = Controller::default();
    for (now, bytes, cpu, pack) in [(500, 0, false, false), (1000, 60_000, false, true),
        (1050, 60_000, true, false), (2100, 60_000, false, true), (4500, 60_000, false, false)]
    {
        control.observe(&host.shared.packing, now, bytes, health(), if cpu { PackingEffort::Paused } else { PackingEffort::Full });
        tx.try_send(raw.clone()).unwrap();
        let size = timeout(Duration::from_secs(2), async {
            loop {
                let Message::Binary(bytes) = ws.next().await.unwrap().unwrap() else { panic!("binary") };
                let mut found = false;
                visit_coalesced_subframes::<BundleError, _>(&bytes, |sub| {
                    found |= sub == frame;
                    Ok(())
                }).unwrap();
                if found { break bytes.len(); }
            }
        }).await.unwrap();
        assert_eq!(size < raw.len(), pack, "time {now}");
    }
    assert_eq!(host.packing_stats().packed_batches, 2);
    assert_eq!(host.packing_v2_sessions(), 1);
    drop(turn);
    drop(ws);
    host.shutdown().await;
}

#[test]
fn shared_ack_delay_with_spare_bytes_and_cpu_holds_selects_exactly_one_plan() {
    use crate::egress::EgressController;
    use bundle::RecordPacking::*;
    use PackingEffort::*;
    let mut link = EgressController::new(5000);
    let mut policy = Controller::default();
    let meter = Meter::default();
    let mut peer = Session::default();
    peer.bind(&welcome(7));
    let record = varied_hits(5);
    let plan = |peer: &Session, now| peer.plan(&meter, now, &record);
    // One slow player never heats the entire node. A slow session may opt in
    // locally. Two congested ACK windows affect other negotiated sessions.
    for turn in 1..=30 {
        link.record_motion(64, if turn <= 10 { 1 } else { 40 });
        link.sample(turn * 50, 0);
        policy.observe(&meter, turn * 50, 0, link.effective_health(), Reduced);
        assert_eq!(meter.stats().egress_pressure, turn == 30);
        if turn < 30 { assert_eq!(plan(&peer, turn * 50).version, Off); }
        if turn == 10 {
            peer.consume(&bundle::packed_records_v2_ack(7, 5).unwrap(), &meter);
            let mut local = Session::default();
            local.bind(&welcome(7));
            local.consume(&bundle::packed_records_ack(7, 5).unwrap(), &meter);
            local.slow_path(500);
            assert_eq!(plan(&local, 501), bundle::PackingPlan { version: V1, reduced: true });
        }
    }
    assert_eq!(plan(&peer, 1500), bundle::PackingPlan { version: V2, reduced: true });
    for tag in [b"IS\x03", b"IB0", b"NB0", b"NA0"] {
        let mut other = vec![0; 256];
        other[..3].copy_from_slice(tag);
        assert_eq!(peer.plan(&meter, 1500, &other).version, Off);
    }
    for (now, input, expected) in [(1600, Paused, Paused), (2599, Full, Paused),
        (2600, Full, Reduced), (3599, Full, Reduced), (3600, Full, Full)] {
        policy.observe(&meter, now, 0, link.effective_health(), input);
        assert_eq!(meter.effort(), expected);
        assert_eq!(plan(&peer, now).version == Off, expected == Paused);
        assert_eq!(plan(&peer, now).reduced, expected == Reduced);
    }
    meter.set_enabled(false);
    assert_eq!(plan(&peer, 3600).version, Off);
}
