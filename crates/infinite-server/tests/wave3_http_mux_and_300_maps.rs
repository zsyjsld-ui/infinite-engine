use std::{
    num::NonZeroU32,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use infinite_cluster::{
    ChannelId, GameArchetype, MapId, NodeId, WorkloadDemand,
};
use infinite_core::{EntityId, GridPosition};
use infinite_guard::WireCipher;
use infinite_protocol::{
    asset::MapAsset,
    security::SessionKeyMaterial,
};
use infinite_runtime::BattleRuntime;
use infinite_server::{
    EdgeHttpRequest, EdgeHttpResponse, UnifiedEdgeConfig, UnifiedEdgeHost, WorldShardSpec,
    battle_application::{BattleApplication, OwnerProjection},
    cluster_edge::HostedWorldMapShard,
    guard_session::ServerGuardConfig,
    sync_http_handler,
};
use tokio::{
    net::TcpStream,
    time::timeout,
};
use tokio_tungstenite::{
    client_async,
    tungstenite::Message,
};

struct MinimalApp;

impl BattleApplication for MinimalApp {
    fn can_spawn(&self, _: usize) -> bool {
        true
    }
    fn born(&mut self, _: &[EntityId]) -> Result<(), String> {
        Ok(())
    }
    fn joined(&mut self, _: u64, _: EntityId) -> Result<(), String> {
        Ok(())
    }
    fn observe(&mut self, _: &BattleRuntime) -> Result<(), String> {
        Ok(())
    }
    fn projections(&self) -> &[OwnerProjection] {
        &[]
    }
}

fn build_imap_v13(width: u32, height: u32) -> MapAsset {
    let cells = (width as usize) * (height as usize);
    let mut b = vec![0u8; 32 + (cells + 7) / 8];
    b[..8].copy_from_slice(b"IMAP\x01\x00\x03\x00");
    b[8..12].copy_from_slice(&width.to_le_bytes());
    b[12..16].copy_from_slice(&height.to_le_bytes());
    b[16..20].copy_from_slice(&768u32.to_le_bytes());
    b[20..24].copy_from_slice(&192u32.to_le_bytes());
    MapAsset::decode(&b).expect("valid IMAP v1.3")
}

async fn send_raw_http(stream: &TcpStream, req_bytes: &[u8]) -> (u16, String, Vec<u8>) {
    let mut off = 0;
    while off < req_bytes.len() {
        stream.writable().await.unwrap();
        match stream.try_write(&req_bytes[off..]) {
            Ok(n) => off += n,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => panic!("write error: {e}"),
        }
    }

    let mut buf = Vec::new();
    let hdr_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        stream.readable().await.unwrap();
        let mut tmp = [0u8; 8192];
        match stream.try_read(&mut tmp) {
            Ok(0) => panic!("unexpected EOF reading HTTP header"),
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => panic!("read error: {e}"),
        }
    };
    let head = String::from_utf8(buf[..hdr_end - 4].to_vec()).unwrap();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let content_len: usize = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse().unwrap())
        })
        .unwrap_or(0);
    buf.drain(..hdr_end);
    while buf.len() < content_len {
        stream.readable().await.unwrap();
        let mut tmp = [0u8; 16384];
        match stream.try_read(&mut tmp) {
            Ok(0) => panic!("unexpected EOF reading HTTP body"),
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => panic!("read error: {e}"),
        }
    }
    let body = buf.drain(..content_len).collect();
    (status, head, body)
}

#[tokio::test]
async fn single_port_http_and_ws_multiplex_serves_api_keepalive_streaming_files_range_and_direct_isg1_map_session() {
    let static_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../.local/g15-test-tmp")
        .join(format!(
            "edge-http-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
    std::fs::create_dir_all(static_dir.join("realm-assets")).unwrap();
    std::fs::write(static_dir.join("index.html"), b"<!doctype html><title>Infinite Engine</title>").unwrap();
    let big_asset: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(static_dir.join("realm-assets/atlas0.bin"), &big_asset).unwrap();

    let cluster_secret = [0x51u8; 32];
    let guard = Arc::new(ServerGuardConfig::new([0x99u8; 32], [0x37u8; 16]));
    let mut cfg = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), cluster_secret);
    cfg.guard_config = Some(Arc::clone(&guard));
    let host = Arc::new(UnifiedEdgeHost::start(cfg).await.unwrap());

    let mut spec = WorldShardSpec::new(build_imap_v13(64, 64));
    spec.default_spawn = GridPosition { x: 2000, y: 2000 };
    spec.default_player_max_health = NonZeroU32::new(500).unwrap();
    host.mount_application_world_shard(
        HostedWorldMapShard {
            map_id: MapId(1),
            channel_id: ChannelId::PRIMARY,
            map_epoch: 1,
            demand: WorkloadDemand {
                archetype: GameArchetype::OpenWorldGatewayShard,
                expected_players: 64,
                cpu_millicores: 200,
                egress_kbps: 1000,
                ingress_kbps: 128,
                memory_mib: 32,
                migratable: false,
            },
        },
        spec,
        Box::new(MinimalApp),
    )
    .unwrap();

    let host_for_http = Arc::clone(&host);
    let root_for_http = static_dir.clone();
    host.set_http_handler(Some(sync_http_handler(move |req: EdgeHttpRequest| {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/health") => EdgeHttpResponse::json(200, r#"{"ok":true}"#),
            ("POST", "/api/login") => {
                let body_str = req.body_utf8().unwrap_or("");
                let token = req.bearer_token().unwrap_or("none");
                EdgeHttpResponse::json(
                    200,
                    format!(r#"{{"echo_len":{},"bearer":"{}"}}"#, body_str.len(), token),
                )
            }
            ("GET", "/session") => {
                let acc: u64 = req
                    .query_param("account")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(1001);
                let grant = host_for_http
                    .issue_direct_map_entry_session(acc, 9000 + acc, MapId(1), ChannelId::PRIMARY, 60_000)
                    .unwrap();
                let mut bin = Vec::with_capacity(79 + 112);
                bin.extend_from_slice(&grant.token_bytes);
                bin.extend_from_slice(&grant.bootstrap_keys.unwrap());
                EdgeHttpResponse::bytes(200, "application/octet-stream", bin)
            }
            ("GET" | "HEAD", p) => EdgeHttpResponse::serve_static_file_for_request(
                &req,
                &root_for_http,
                p,
                Some("public, max-age=3600"),
            ),
            _ => EdgeHttpResponse::not_found(),
        }
    })));

    let addr = host.local_addr();

    // 1. Test HTTP/1.1 Keep-Alive over a SINGLE TCP socket: GET /, POST /api/login, streaming 100KB /realm-assets, HTTP Range, path traversal block!
    let http_sock = TcpStream::connect(addr).await.unwrap();
    let (st1, h1, b1) = send_raw_http(
        &http_sock,
        b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    )
    .await;
    assert_eq!(st1, 200);
    assert!(h1.to_ascii_lowercase().contains("text/html"));
    assert_eq!(b1, b"<!doctype html><title>Infinite Engine</title>");

    let login_payload = br#"{"user":"alice","pass":"secret123"}"#;
    let req2 = format!(
        "POST /api/login HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok_xyz\r\nContent-Length: {}\r\n\r\n",
        login_payload.len()
    );
    let mut raw2 = req2.into_bytes();
    raw2.extend_from_slice(login_payload);
    let (st2, _, b2) = send_raw_http(&http_sock, &raw2).await;
    assert_eq!(st2, 200);
    assert_eq!(
        std::str::from_utf8(&b2).unwrap(),
        format!(r#"{{"echo_len":{},"bearer":"tok_xyz"}}"#, login_payload.len())
    );

    // Zero-copy 32 KiB-chunked streaming of 100 KB static file on the SAME keep-alive connection:
    let (st3, _, b3) = send_raw_http(
        &http_sock,
        b"GET /realm-assets/atlas0.bin HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    )
    .await;
    assert_eq!(st3, 200);
    assert_eq!(b3, big_asset);

    // HTTP `Range: bytes=1000-1999` (`206 Partial Content`):
    let (st4, _, b4) = send_raw_http(
        &http_sock,
        b"GET /realm-assets/atlas0.bin HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=1000-1999\r\n\r\n",
    )
    .await;
    assert_eq!(st4, 206);
    assert_eq!(b4, &big_asset[1000..=1999]);

    // Path traversal blocked with 403 Forbidden:
    let (st5, _, _) = send_raw_http(
        &http_sock,
        b"GET /..%2fCargo.toml HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    )
    .await;
    assert_eq!(st5, 403);

    // 2. Fetch `/session?account=3301` over HTTP and connect directly to `MapId(1)` (`square_in`) over WebSocket ON THE EXACT SAME PORT!
    let (st_sess, _, sess_bin) = send_raw_http(
        &http_sock,
        b"GET /session?account=3301 HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(st_sess, 200);
    assert!(sess_bin.len() > 112);
    let split = sess_bin.len() - 112;
    let token_bytes = &sess_bin[..split];
    let bootstrap_bytes = &sess_bin[split..];

    let base_keys = SessionKeyMaterial::from_bootstrap_bytes(bootstrap_bytes).unwrap();
    let infinite_protocol::cluster::ClusterWireFrame::ClientRedirectResume(rw) =
        infinite_protocol::cluster::decode_cluster_frame(token_bytes).unwrap()
    else {
        panic!("expected ClientRedirectResumeWire");
    };
    let nonce: [u8; 16] = rw.resume_ticket_mac[0..16].try_into().unwrap();
    let mut cipher = WireCipher::new_client(base_keys.derive_subsession(&nonce));

    let ws_tcp = TcpStream::connect(addr).await.unwrap();
    let (mut ws, _) = client_async(format!("{}/ws", host.ws_endpoint()), ws_tcp)
        .await
        .unwrap();
    ws.send(Message::Binary(token_bytes.to_vec().into()))
        .await
        .unwrap();

    let Message::Binary(enc_welcome) = timeout(Duration::from_secs(2), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    else {
        panic!("expected ISG1 binary welcome");
    };
    let opened = cipher.open(&enc_welcome).unwrap();
    let mut bc = infinite_client::battle::BattleClient::new(build_imap_v13(64, 64));
    bc.receive_coalesced(&opened.payload, 10_000).unwrap();
    assert!(bc.owner().is_some(), "WebSocket upgrade on shared HTTP+WS port must land directly in MapId(1)");

    let _ = ws.close(None).await;
    drop(http_sock);
    if let Ok(owned_host) = Arc::try_unwrap(host) {
        owned_host.shutdown().await;
    }
    let _ = std::fs::remove_dir_all(&static_dir);
}

fn build_deferred_imap_v13_bytes(map_id: u32) -> (u32, u32, Vec<u8>) {
    let (w, h) = match map_id % 3 {
        0 => (128u32, 256u32), // 32,768 cells
        1 => (96u32, 192u32),  // 18,432 cells
        _ => (64u32, 128u32),  // 8,192 cells
    };
    let cells = (w as usize) * (h as usize);
    let mut b = vec![0u8; 32 + (cells + 7) / 8];
    b[..8].copy_from_slice(b"IMAP\x01\x00\x03\x00");
    b[8..12].copy_from_slice(&w.to_le_bytes());
    b[12..16].copy_from_slice(&h.to_le_bytes());
    b[16..20].copy_from_slice(&768u32.to_le_bytes());
    b[20..24].copy_from_slice(&192u32.to_le_bytes());
    // Deterministic border/pillar obstacles away from default spawn `(2000, 2000)`.
    let stride = 97usize + (map_id as usize % 31);
    for cell in (stride..cells.saturating_sub(64)).step_by(stride) {
        let gx = (cell as u32) % w;
        let gy = (cell as u32) / w;
        if gx > 12 && gy > 24 {
            b[32 + cell / 8] |= 1 << (cell % 8);
        }
    }
    (w, h, b)
}

#[tokio::test]
async fn three_hundred_resident_imap_v13_shards_mount_fast_consume_minimal_idle_ram_and_cutover_with_299_dormant() {
    use infinite_server::world_worker_pool::{BattleWorldShard, MultiWorldWorkerPool};

    // Pre-generate raw `IMAP v1.3` binaries on disk/memory for 300 distinct world maps (`MapId(1)..=MapId(300)`).
    let raw_maps: Vec<(u32, u32, u32, Vec<u8>)> = (1u32..=300)
        .map(|id| {
            let (w, h, bytes) = build_deferred_imap_v13_bytes(id);
            (id, w, h, bytes)
        })
        .collect();

    // Part A: Deterministic worker-pool verification across 300 resident shards (`0` wakeups when empty!).
    let t_pool_boot = std::time::Instant::now();
    let mut pool = MultiWorldWorkerPool::new(std::num::NonZeroUsize::new(2).unwrap());
    for (id, _, _, bytes) in &raw_maps {
        let asset = MapAsset::decode_deferred_navigation(bytes).unwrap();
        let mut spec = WorldShardSpec::resident_open_world(asset);
        spec.default_spawn = GridPosition { x: 2000, y: 2000 };
        let shard = BattleWorldShard::from_spec(
            u64::from(*id),
            format!("map-{id}"),
            spec,
            Box::new(MinimalApp),
        )
        .unwrap();
        pool.insert_shard(Box::new(shard), 65_536).unwrap();
    }
    let pool_mount_ms = t_pool_boot.elapsed().as_secs_f64() * 1000.0;
    let pool_retained_bytes = pool.total_retained_memory_bytes_estimate();
    assert_eq!(pool.shard_count(), 300);
    assert_eq!(pool.dormant_shard_count(), 300);
    assert!(
        pool_retained_bytes < 16 * 1024 * 1024,
        "300 idle resident IMAP v1.3 shards must retain < 16 MiB, got {pool_retained_bytes} B"
    );

    let mut total_step_ns = 0u64;
    for tick in 1..=30u64 {
        let rep = pool.step_all_once(tick * 50).unwrap();
        assert_eq!(
            rep.active_shards_stepped, 0,
            "all 300 empty shards must stay at 0 wakeups on tick {tick}"
        );
        assert_eq!(rep.dormant_shards_skipped, 300);
        total_step_ns += rep.wall_elapsed_ns;
    }
    let avg_idle_tick_us = (total_step_ns as f64 / 30.0) / 1000.0;
    eprintln!(
        "[300-map resident bench] mount_300_ms={pool_mount_ms:.2}ms retained_bytes={}B ({:.2} KiB/map) avg_idle_tick={avg_idle_tick_us:.2}us",
        pool_retained_bytes,
        (pool_retained_bytes as f64) / 300.0 / 1024.0
    );
    pool.shutdown();

    // Part B: Full `UnifiedEdgeHost` batch-mounting all 300 maps + direct `/session` entry + same-node fast cutover!
    let cluster_secret = [0x63u8; 32];
    let guard = Arc::new(ServerGuardConfig::new([0xA7u8; 32], [0x29u8; 16]));
    let mut cfg = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), cluster_secret);
    cfg.tick_interval_ms = 25;
    cfg.guard_config = Some(Arc::clone(&guard));
    let host = UnifiedEdgeHost::start(cfg).await.unwrap();

    let t_host_mount = std::time::Instant::now();
    let batch_entries = raw_maps.iter().map(|(id, _, _, bytes)| {
        let asset = MapAsset::decode_deferred_navigation(bytes).unwrap();
        let mut spec = WorldShardSpec::resident_open_world(asset);
        spec.default_spawn = GridPosition { x: 2000, y: 2000 };
        spec.default_player_max_health = NonZeroU32::new(400).unwrap();
        let meta = HostedWorldMapShard {
            map_id: MapId(*id),
            channel_id: ChannelId::PRIMARY,
            map_epoch: 1,
            demand: WorkloadDemand {
                archetype: GameArchetype::OpenWorldGatewayShard,
                expected_players: 16,
                cpu_millicores: 10,
                egress_kbps: 64,
                ingress_kbps: 16,
                memory_mib: 1,
                migratable: false,
            },
        };
        (meta, spec, Box::new(MinimalApp) as Box<dyn BattleApplication>)
    });
    let shard_ids = host.mount_resident_world_shards(batch_entries).unwrap();
    let host_mount_ms = t_host_mount.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(shard_ids.len(), 300);
    assert_eq!(host.mounted_world_map_count(), 300);

    let (tot0, dorm0, mem0) = host.pool_memory_and_dormancy_stats();
    assert_eq!((tot0, dorm0), (300, 300));
    assert!(mem0 < 16 * 1024 * 1024);
    eprintln!(
        "[UnifiedEdgeHost 300-map mount] batch_mount_ms={host_mount_ms:.2}ms dormant={dorm0}/{tot0} retained={} KiB",
        mem0 / 1024
    );

    // Let background tick loop advance several ticks while all 300 maps are empty:
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 1. Direct entry onto `MapId(1)` (`square_in`) via `issue_direct_map_entry_session`:
    let acc_id = 8801u64;
    let grant = host
        .issue_direct_map_entry_session(acc_id, 7001, MapId(1), ChannelId::PRIMARY, 60_000)
        .unwrap();
    let base_keys = SessionKeyMaterial::from_bootstrap_bytes(&grant.bootstrap_keys.unwrap()).unwrap();
    let infinite_protocol::cluster::ClusterWireFrame::ClientRedirectResume(rw1) =
        infinite_protocol::cluster::decode_cluster_frame(&grant.token_bytes).unwrap()
    else {
        panic!("expected ClientRedirectResumeWire");
    };
    let mut cipher1 =
        WireCipher::new_client(base_keys.derive_subsession(&rw1.resume_ticket_mac[0..16].try_into().unwrap()));

    let ws_tcp1 = TcpStream::connect(host.local_addr()).await.unwrap();
    let (mut ws1, _) = client_async(format!("{}/ws", host.ws_endpoint()), ws_tcp1)
        .await
        .unwrap();
    ws1.send(Message::Binary(grant.token_bytes.into()))
        .await
        .unwrap();

    let map1_asset = MapAsset::decode_deferred_navigation(&raw_maps[0].3).unwrap();
    let mut bc = infinite_client::battle::BattleClient::new(map1_asset);
    let Message::Binary(w1_enc) = timeout(Duration::from_secs(2), ws1.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    else {
        panic!("expected Welcome on MapId(1)");
    };
    let w1_open = cipher1.open(&w1_enc).unwrap();
    bc.receive_coalesced(&w1_open.payload, 10_000).unwrap();
    assert!(bc.owner().is_some());

    // Exactly 1 map (`MapId(1)`) is active; the other 299 maps remain 100% dormant!
    let (tot1, dorm1, _) = host.pool_memory_and_dormancy_stats();
    assert_eq!((tot1, dorm1), (300, 299));

    // 2. Trigger same-node cross-map portal cutover from `MapId(1)` -> `MapId(182)` (`penglai_05`):
    let cutover = host
        .push_local_map_cutover(acc_id, 7002, MapId(182), ChannelId::PRIMARY, 15_000)
        .expect("push_local_map_cutover must issue signed NC01 redirect");
    assert_eq!(cutover.map_id, 182);

    // Source shard `MapId(1)` immediately retired player at `0s` and went back to dormant sleep!
    let map1_players = host
        .with_world_map_shard_mut(MapId(1), ChannelId::PRIMARY, |bs| {
            (bs.player_count(), bs.runtime().movement().world().len())
        })
        .unwrap();
    assert_eq!(map1_players, (0, 0));

    // Read redirect frame on `ws1` -> `BattleClient::prepare_seamless_handover` -> dial `MapId(182)`:
    let mut got_handover = None;
    for step in 0..8 {
        let Message::Binary(frame) = timeout(Duration::from_secs(2), ws1.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        else {
            continue;
        };
        let opened = cipher1.open(&frame).unwrap();
        let _ = bc.receive_coalesced(&opened.payload, 20_000 + step * 25_000).unwrap();
        if let Some(h) = bc.prepare_seamless_handover().unwrap() {
            got_handover = Some(h);
            break;
        }
    }
    let handover = got_handover.expect("client must receive NC01 MapCutoverRedirectWire");
    let _ = ws1.close(None).await;

    let resume2 = handover.build_resume_hello(acc_id, 7002);
    let mut cipher2 = WireCipher::new_client(
        base_keys.derive_subsession(&resume2.resume_ticket_mac[0..16].try_into().unwrap()),
    );
    let ws_tcp2 = TcpStream::connect(host.local_addr()).await.unwrap();
    let (mut ws2, _) = client_async(handover.ws_endpoint(), ws_tcp2).await.unwrap();
    ws2.send(Message::Binary(resume2.encode().to_vec().into()))
        .await
        .unwrap();

    let map182_asset = MapAsset::decode_deferred_navigation(&raw_maps[181].3).unwrap();
    let mut bc2 = infinite_client::battle::BattleClient::new(map182_asset);
    let Message::Binary(w2_enc) = timeout(Duration::from_secs(2), ws2.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    else {
        panic!("expected Welcome on MapId(182)");
    };
    let w2_open = cipher2.open(&w2_enc).unwrap();
    bc2.receive_coalesced(&w2_open.payload, 100_000).unwrap();
    assert!(bc2.owner().is_some(), "seamless cutover must land in MapId(182)");

    // Verify `MapId(182)` caught up its idle world clock via `sync_to_pool_tick` (> 0) AND 299/300 maps are dormant!
    let map182_tick = host
        .with_world_map_shard_mut(MapId(182), ChannelId::PRIMARY, |bs| {
            bs.runtime().movement().tick().0
        })
        .unwrap();
    assert!(
        map182_tick >= 2,
        "newly entered dormant shard MapId(182) must catch up world clock to elapsed pool ticks, got {map182_tick}"
    );
    let (tot2, dorm2, _) = host.pool_memory_and_dormancy_stats();
    assert_eq!((tot2, dorm2), (300, 299));

    let _ = ws2.close(None).await;
    host.shutdown().await;
}

#[tokio::test]
async fn direct_session_cross_map_switch_retires_old_map_at_0s_and_http_mux_handles_partial_peek_large_cookie_and_plus_paths() {
    use tokio_tungstenite::tungstenite::handshake::client::{Request, generate_key};

    let static_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../.local/g15-test-tmp")
        .join(format!(
            "edge-http-regress-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
    std::fs::create_dir_all(static_dir.join("realm-assets")).unwrap();
    std::fs::write(static_dir.join("realm-assets/icon+v2+hd.bin"), b"PLUS_PATH_OK").unwrap();

    let cluster_secret = [0x71u8; 32];
    let mut cfg = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), cluster_secret);
    cfg.tick_interval_ms = 25;
    let host = Arc::new(UnifiedEdgeHost::start(cfg).await.unwrap());

    for map_id in [1u32, 5u32] {
        let mut spec = WorldShardSpec::resident_open_world(build_imap_v13(64, 64));
        spec.default_spawn = GridPosition { x: 2000, y: 2000 };
        host.mount_application_world_shard(
            HostedWorldMapShard {
                map_id: MapId(map_id),
                channel_id: ChannelId::PRIMARY,
                map_epoch: 1,
                demand: WorkloadDemand {
                    archetype: GameArchetype::OpenWorldGatewayShard,
                    expected_players: 16,
                    cpu_millicores: 20,
                    egress_kbps: 64,
                    ingress_kbps: 16,
                    memory_mib: 2,
                    migratable: false,
                },
            },
            spec,
            Box::new(MinimalApp),
        )
        .unwrap();
    }

    let root_for_http = static_dir.clone();
    host.set_http_handler(Some(sync_http_handler(move |req: EdgeHttpRequest| {
        if req.path == "/api/check" {
            let sid = req.cookie("sid").unwrap_or("missing");
            let q = req.query_param("q").unwrap_or_default();
            let p = req.path.clone();
            return EdgeHttpResponse::json(
                200,
                format!(r#"{{"sid":"{sid}","q":"{q}","path":"{p}"}}"#),
            );
        }
        if req.path == "/health" {
            return EdgeHttpResponse::json(200, r#"{"ok":true}"#);
        }
        EdgeHttpResponse::serve_static_file_for_request(&req, &root_for_http, &req.path, None)
    })));

    let addr = host.local_addr();

    // 1. Cookie segment without `=` + trailing `;`, Query `+` -> space, Path `+` -> literal `+`:
    let sock = TcpStream::connect(addr).await.unwrap();
    let (st_chk, _, b_chk) = send_raw_http(
        &sock,
        b"GET /api/check?q=hello+world HTTP/1.1\r\nHost: 127.0.0.1\r\nCookie: flag_only; sid=tok_777; trailing;\r\n\r\n",
    )
    .await;
    assert_eq!(st_chk, 200);
    assert_eq!(
        std::str::from_utf8(&b_chk).unwrap(),
        r#"{"sid":"tok_777","q":"hello world","path":"/api/check"}"#
    );

    let (st_plus, _, b_plus) = send_raw_http(
        &sock,
        b"GET /realm-assets/icon+v2+hd.bin HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(st_plus, 200, "literal '+' in URL path must NOT be converted to space");
    assert_eq!(b_plus, b"PLUS_PATH_OK");
    drop(sock);

    // 2. Segmented / slow partial HTTP header (`peek` sleeps instead of busy-spinning):
    let slow_sock = TcpStream::connect(addr).await.unwrap();
    slow_sock.writable().await.unwrap();
    slow_sock.try_write(b"GET /health ").unwrap();
    tokio::time::sleep(Duration::from_millis(35)).await;
    let (st_slow, _, b_slow) = send_raw_http(
        &slow_sock,
        b"HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(st_slow, 200);
    assert_eq!(b_slow, br#"{"ok":true}"#);
    drop(slow_sock);

    // 3. WebSocket `Upgrade` carrying a `6,000`-byte Cookie header (> 4 KiB!) + same-map vs cross-map `/session` switch!
    let acc_id = 9911u64;
    let grant1a = host
        .issue_direct_map_entry_session(acc_id, 8101, MapId(1), ChannelId::PRIMARY, 60_000)
        .unwrap();
    let big_cookie = format!("pad={}; sid=ok", "x".repeat(6000));
    let host_port = format!("127.0.0.1:{}", addr.port());
    let ws_req = Request::builder()
        .method("GET")
        .uri(format!("{}/ws", host.ws_endpoint()))
        .header("Host", &host_port)
        .header("Cookie", &big_cookie)
        .header("Connection", "Upgrade, keep-alive")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", generate_key())
        .body(())
        .unwrap();
    let tcp1a = TcpStream::connect(addr).await.unwrap();
    let (mut ws1a, _) = client_async(ws_req, tcp1a).await.expect("WS upgrade with 6KB Cookie must succeed");
    ws1a.send(Message::Binary(grant1a.token_bytes.into()))
        .await
        .unwrap();
    let Message::Binary(w1a) = timeout(Duration::from_secs(2), ws1a.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    else {
        panic!("expected Welcome 1a");
    };
    let mut bc1a = infinite_client::battle::BattleClient::new(build_imap_v13(64, 64));
    bc1a.receive_coalesced(&w1a, 10_000).unwrap();
    let owner_1a = bc1a.owner().unwrap();
    let _ = ws1a.close(None).await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Same-map reconnect (`MapId(1)` -> `MapId(1)`) within `reconnect_grace` preserves `EntityId`:
    let grant1b = host
        .issue_direct_map_entry_session(acc_id, 8102, MapId(1), ChannelId::PRIMARY, 60_000)
        .unwrap();
    let tcp1b = TcpStream::connect(addr).await.unwrap();
    let (mut ws1b, _) = client_async(format!("{}/ws", host.ws_endpoint()), tcp1b)
        .await
        .unwrap();
    ws1b.send(Message::Binary(grant1b.token_bytes.into()))
        .await
        .unwrap();
    let Message::Binary(w1b) = timeout(Duration::from_secs(2), ws1b.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    else {
        panic!("expected Welcome 1b");
    };
    let mut bc1b = infinite_client::battle::BattleClient::new(build_imap_v13(64, 64));
    bc1b.receive_coalesced(&w1b, 20_000).unwrap();
    assert_eq!(bc1b.owner(), Some(owner_1a), "same-map reconnect within grace must preserve EntityId");

    // Cross-map direct `/session` switch (`MapId(1)` -> `MapId(5)`) WITHOUT `push_local_map_cutover`
    // MUST atomically retire `MapId(1)` at `0s` (zero dual-live characters & immediate `MapId(1)` dormancy)!
    let grant5 = host
        .issue_direct_map_entry_session(acc_id, 8103, MapId(5), ChannelId::PRIMARY, 60_000)
        .unwrap();
    let tcp5 = TcpStream::connect(addr).await.unwrap();
    let (mut ws5, _) = client_async(format!("{}/ws", host.ws_endpoint()), tcp5)
        .await
        .unwrap();
    ws5.send(Message::Binary(grant5.token_bytes.into()))
        .await
        .unwrap();
    let Message::Binary(w5) = timeout(Duration::from_secs(2), ws5.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    else {
        panic!("expected Welcome on MapId(5)");
    };
    let mut bc5 = infinite_client::battle::BattleClient::new(build_imap_v13(64, 64));
    bc5.receive_coalesced(&w5, 30_000).unwrap();
    assert!(bc5.owner().is_some());

    let map1_state = host
        .with_world_map_shard_mut(MapId(1), ChannelId::PRIMARY, |bs| {
            (bs.player_count(), bs.runtime().movement().world().len())
        })
        .unwrap();
    assert_eq!(
        map1_state,
        (0, 0),
        "direct /session switch to MapId(5) must immediately retire player entity on MapId(1) at 0s"
    );
    let (tot, dorm, _) = host.pool_memory_and_dormancy_stats();
    assert_eq!((tot, dorm), (2, 1), "MapId(1) must return to dormant sleep immediately");

    let _ = ws1b.close(None).await;
    let _ = ws5.close(None).await;
    if let Ok(owned_host) = Arc::try_unwrap(host) {
        owned_host.shutdown().await;
    }
    let _ = std::fs::remove_dir_all(&static_dir);
}
