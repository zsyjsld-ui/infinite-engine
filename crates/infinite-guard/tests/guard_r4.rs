use std::time::Instant;
use infinite_core::{EntityId, GridPosition};
use infinite_guard::{
    AccountGuardScorer, DecoyKind, EntityIdScrambler, GuardDisposition, GuardSignal,
    GuardSignalKind, GuardTelemetryRing, HandshakeTicket, HoneypotDecoyBook, OpcodeTable,
    SecurityError, SessionKeyMaterial, WireCipher, WireSecurityEndpoint, WitnessWindow,
};

#[test]
fn opcode_shuffling_and_wire_cipher_authenticate_encrypt_and_block_replays() {
    let master_key = [0x42u8; 32];
    let salt_a = [0x11u8; 16];
    let salt_b = [0x22u8; 16];
    let nonce = [0x99u8; 16];

    // 1. OpcodeTable is a true bijection over 0..=255 and changes completely when salt changes.
    let table_a = OpcodeTable::from_build_salt(&salt_a);
    let table_b = OpcodeTable::from_build_salt(&salt_b);
    let mut seen = [false; 256];
    let mut diffs = 0usize;
    for raw in 0..=255u8 {
        let w_a = table_a.encode(raw);
        let w_b = table_b.encode(raw);
        assert_eq!(table_a.decode(w_a), raw);
        assert_eq!(table_b.decode(w_b), raw);
        assert!(!seen[w_a as usize]);
        seen[w_a as usize] = true;
        if w_a != w_b {
            diffs += 1;
        }
    }
    assert!(diffs > 240);

    // 2. Handshake ticket HMAC verification & expiry.
    let ticket = HandshakeTicket::issue(&master_key, 7, 3, 1, 50_000, nonce);
    assert_eq!(ticket.verify(&master_key, 10_000), Ok(()));
    assert_eq!(
        ticket.verify(&master_key, 50_000),
        Err(SecurityError::TicketExpired)
    );
    let mut forged = ticket;
    forged.account = 8;
    assert_eq!(
        forged.verify(&master_key, 10_000),
        Err(SecurityError::TicketInvalid)
    );

    // 3. Duplex WireCipher roundtrip, witness piggybacking, tamper detection, and replay rejection.
    let keys = SessionKeyMaterial::derive(&master_key, salt_a, 7, 1, &nonce);
    let bootstrap = keys.to_bootstrap_bytes();
    let client_keys = SessionKeyMaterial::from_bootstrap_bytes(&bootstrap).unwrap();

    let mut client_ep = WireSecurityEndpoint::Sealed(WireCipher::new_client(client_keys));
    let mut server_ep = WireSecurityEndpoint::Sealed(WireCipher::new_server(keys));

    let raw_cmd = b"NA01\x01\x00\x00\x00payload-test-12345678";
    let sealed = client_ep.seal(raw_cmd, 0xCAFE_BABE).unwrap();
    // Static magic "NA01" must NOT appear in ciphertext!
    assert!(!sealed.windows(4).any(|w| w == b"NA01"));

    let opened = server_ep.open(&sealed).unwrap();
    assert_eq!(opened.sequence, 1);
    assert_eq!(opened.witness, 0xCAFE_BABE);
    assert_eq!(opened.payload, raw_cmd);

    // Replay of exact same frame must be rejected!
    assert_eq!(
        server_ep.open(&sealed).unwrap_err(),
        SecurityError::ReplayOrOutOfOrder
    );

    // Bit-flip tamper on a fresh frame must fail authentication before decryption!
    let mut tampered = client_ep.seal(raw_cmd, 0x1234_5678).unwrap();
    let last = tampered.len() - 1;
    tampered[last] ^= 0x01;
    assert_eq!(
        server_ep.open(&tampered).unwrap_err(),
        SecurityError::AuthenticationFailed
    );

    // Direction reflection attack (sending client packet back to client) must fail!
    let client_pkt3 = client_ep.seal(raw_cmd, 1).unwrap();
    assert_eq!(
        client_ep.open(&client_pkt3).unwrap_err(),
        SecurityError::WrongDirection
    );
}

#[test]
fn feistel_entity_scrambler_bijection_honeypot_witness_and_reaction_sandbox() {
    let keys_1 = SessionKeyMaterial::derive(&[0x55; 32], [0xAA; 16], 1, 1, &[0x01; 16]);
    let keys_2 = SessionKeyMaterial::derive(&[0x55; 32], [0xAA; 16], 2, 1, &[0x02; 16]);
    let scrambler_1 = EntityIdScrambler::from_session_keys(&keys_1);
    let scrambler_2 = EntityIdScrambler::from_session_keys(&keys_2);

    // Sentinel (0, 0) preserved.
    let zero = EntityId {
        index: 0,
        generation: 0,
    };
    assert_eq!(scrambler_1.scramble(zero), zero);
    assert_eq!(scrambler_1.unscramble(zero), zero);

    // Same world boss entity scrambles to completely different handles for Account #1 vs Account #2!
    let boss = EntityId {
        index: 17,
        generation: 3,
    };
    let w1 = scrambler_1.scramble(boss);
    let w2 = scrambler_2.scramble(boss);
    assert_ne!(w1, boss);
    assert_ne!(w2, boss);
    assert_ne!(w1, w2);
    assert_eq!(scrambler_1.unscramble(w1), boss);
    assert_eq!(scrambler_2.unscramble(w2), boss);

    // Verify 4,096 consecutive entities invert 100% losslessly and fast.
    let t0 = Instant::now();
    for idx in 1..=4096u32 {
        let e = EntityId {
            index: idx,
            generation: (idx % 7) + 1,
        };
        let s = scrambler_1.scramble(e);
        assert_ne!(s, zero);
        assert_eq!(scrambler_1.unscramble(s), e);
    }
    let _elapsed_ns = t0.elapsed().as_nanos();

    // Honeypot decoy + scrambler: bot sees scrambled handle `wire_decoy`, sends attack on `wire_decoy`,
    // server unscrambles -> hits `HoneypotDecoyBook` -> instant `ShadowSandbox`!
    let mut decoys = HoneypotDecoyBook::new(1_000_000, 77, 8).unwrap();
    let decoy = decoys.spawn_decoy(
        DecoyKind::InvisibleMonster,
        GridPosition { x: 1200, y: 1400 },
        5_000,
    );
    let wire_decoy = scrambler_1.scramble(decoy.entity);
    let unscrambled_real = scrambler_1.unscramble(w1);
    assert_eq!(decoys.inspect_target(unscrambled_real), None); // legitimate target -> safe!
    let unscrambled_trap = scrambler_1.unscramble(wire_decoy);
    assert_eq!(decoys.inspect_target(unscrambled_trap), Some(decoy));

    // Witness window tolerates 3-tick RTT lag while rejecting forged witness!
    let mut win = WitnessWindow::new([0x33; 32], 1, 6);
    assert!(win.verify(0, true));
    let w_t10 = win.record_sent_boundary(10, GridPosition { x: 100, y: 200 }, 4, 1);
    let _w_t11 = win.record_sent_boundary(11, GridPosition { x: 120, y: 200 }, 4, 1);
    let _w_t12 = win.record_sent_boundary(12, GridPosition { x: 140, y: 200 }, 5, 1);
    assert!(win.verify(w_t10, false)); // 2 ticks behind due to RTT -> valid!
    assert!(!win.verify(0xDEAD_BEEF, false)); // headless bot garbage -> rejected!

    // Sidecar telemetry ring & causal reaction scorer:
    let mut ring = GuardTelemetryRing::new(16).unwrap();
    let mut human_scorer = AccountGuardScorer::default();
    for &ms in &[240u32, 310, 195, 420, 275, 510, 230, 360] {
        assert!(ring.push(GuardSignal {
            account: 1,
            at_ms: 1000,
            kind: GuardSignalKind::CausalReactionMs(ms),
        }));
    }
    while let Some(sig) = ring.pop() {
        assert_eq!(human_scorer.ingest(sig.kind), GuardDisposition::Allow);
    }

    // Fixed 25ms macro bot -> automatically escalated to `ShadowSandbox`!
    let mut bot_scorer = AccountGuardScorer::default();
    let mut last_disp = GuardDisposition::Allow;
    for _ in 0..8 {
        last_disp = bot_scorer.ingest(GuardSignalKind::CausalReactionMs(25));
    }
    assert_eq!(last_disp, GuardDisposition::ShadowSandbox);

    // Single honeypot hit -> immediate `ShadowSandbox`, second hit -> `RevokeSession`!
    let mut mem_bot = AccountGuardScorer::default();
    assert_eq!(
        mem_bot.ingest(GuardSignalKind::HoneypotTriggered(DecoyKind::InvisibleMonster)),
        GuardDisposition::ShadowSandbox
    );
    assert_eq!(
        mem_bot.ingest(GuardSignalKind::HoneypotTriggered(DecoyKind::OccludedGroundLoot)),
        GuardDisposition::RevokeSession
    );
}
