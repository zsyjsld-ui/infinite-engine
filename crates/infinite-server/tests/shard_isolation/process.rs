//! Local fault drill. Anonymous pipes stand in for a trusted management
//! transport. Player traffic uses the real loopback WebSocket listener.
use super::*;
use infinite_client::{
    battle::{BattleClient, Update},
    replica::Receipt,
};
use infinite_cluster::{
    ClusterDirector, MapScalingMode, WorldMapTopologyController,
    durable::{
        Authority, ChannelKey, DurableCluster, ImageStamp, Inventory, MapImage, RecoveryPhase,
    },
};
use std::{
    fs,
    io::{self, BufRead, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::Instant,
};

const ROLE: &str = "INFINITE_TEST_RECOVERY_ROLE";
const HISTORY: [u8; 16] = [37; 16];
const SOURCE: NodeId = NodeId(1);
const TARGET: NodeId = NodeId(2);
const KEY: ChannelKey = ChannelKey {
    map: MapId(1),
    channel: ChannelId::PRIMARY,
};
const PLAYERS: u64 = 32;
const TIMEOUT: Duration = Duration::from_secs(10);

fn config(node: NodeId) -> UnifiedEdgeConfig {
    UnifiedEdgeConfig::loopback_2c_5m(node, [7; 32])
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn bytes(s: &str) -> Vec<u8> {
    assert_eq!(s.len() % 2, 0);
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn proof(stamp: ImageStamp) -> String {
    format!(
        "{} {} {}",
        stamp.authority.epoch,
        stamp.revision,
        hex(&stamp.digest)
    )
}

fn parse_proof(node: NodeId, fields: &[&str]) -> ImageStamp {
    ImageStamp {
        authority: Authority {
            node,
            key: KEY,
            epoch: fields[0].parse().unwrap(),
        },
        revision: fields[1].parse().unwrap(),
        digest: bytes(fields[2]).try_into().unwrap(),
    }
}

fn reply(line: impl std::fmt::Display) {
    println!("DRILL {line}");
    io::stdout().flush().unwrap();
}

fn edge(node: NodeId) {
    let runtime = tokio::runtime::Handle::current();
    let host = runtime
        .block_on(UnifiedEdgeHost::start(config(node)))
        .unwrap();
    reply(host.ws_endpoint());
    let mut loads = 0;
    let mut app = Arc::new(App {
        restore_hp: if node == SOURCE { 137 } else { 0 },
        ..App::default()
    });
    let issue =
        |id| host.issue_direct_map_entry_session(id, id + 1000, KEY.map, KEY.channel, 60000);
    for line in io::stdin().lock().lines() {
        let line = line.unwrap();
        let fields: Vec<_> = line.split_whitespace().collect();
        match fields[0] {
            "mount" => {
                mount(&host, KEY.map.0, fields[1].parse().unwrap(), &app).unwrap();
                reply("mounted");
            }
            "empty" => {
                assert_eq!(host.control_inventory().unwrap(), Inventory::empty(node));
                reply("empty");
            }
            "advance" => {
                let hp = host
                    .with_world_map_shard_mut(KEY.map, KEY.channel, |s| {
                        s.runtime_mut()
                            .apply_trusted_damage(
                                infinite_runtime::ControlToken { id: 89, epoch: 1 },
                                37,
                            )
                            .unwrap();
                        let m = s.runtime().movement();
                        m.world()
                            .health(m.view(89).unwrap().entity)
                            .unwrap()
                            .current
                    })
                    .unwrap();
                reply(hp);
            }
            "live" => {
                let inventory = host.control_inventory().unwrap();
                assert!(inventory.leases.is_empty());
                assert_eq!(inventory.maps.len(), 1);
                let hp = host
                    .with_world_map_shard_mut(KEY.map, KEY.channel, |s| {
                        let m = s.runtime().movement();
                        m.world()
                            .health(m.view(89).unwrap().entity)
                            .unwrap()
                            .current
                    })
                    .unwrap();
                reply(format!("{} {hp} {loads}", inventory.maps[&KEY]));
            }
            "tickets" => {
                let base: u64 = fields[1].parse().unwrap();
                let tokens = (base..base + PLAYERS)
                    .map(|i| hex(&issue(i).unwrap().token_bytes))
                    .collect::<Vec<_>>();
                reply(tokens.join(" "));
            }
            "prepare" | "lose-prepare" => {
                let image = MapImage {
                    stamp: parse_proof(node, &fields[1..]),
                    bytes: bytes(fields[4]),
                };
                let demand = WorkloadDemand::dedicated_open_world_map(16, 0, 16);
                let prepared = host
                    .prepare_world_recovery(
                        &image,
                        demand,
                        |_| Ok(()),
                        |img| {
                            loads += 1;
                            app = Arc::new(App {
                                restore_hp: u32::from_le_bytes(
                                    img.bytes.as_slice().try_into().unwrap(),
                                ),
                                ..App::default()
                            });
                            Ok((world_spec(), Box::new(LocalApp(app.clone()))))
                        },
                    )
                    .unwrap();
                assert!(host.control_inventory().unwrap().maps.is_empty());
                assert!(issue(500).is_err());
                assert_eq!(app.calls.load(Ordering::SeqCst), 0);
                assert_eq!(loads, 1);
                if fields[0] == "prepare" {
                    reply(proof(prepared));
                }
            }
            "start" | "lose-start" => {
                let stamp = parse_proof(node, &fields[1..]);
                let started = host.activate_world_recovery(stamp).unwrap();
                assert!(!host.cancel_world_recovery(stamp));
                if fields[0] == "start" {
                    reply(proof(started));
                }
            }
            "drain" => {
                runtime.block_on(host.stop_and_drain()).unwrap();
                reply("drained");
            }
            "stop" => {
                runtime.block_on(host.shutdown());
                return;
            }
            _ => panic!("unexpected management command"),
        }
    }
    // Commands can no longer reach this process. Keep serving players until
    // the supervisor proves the process has been terminated.
    reply("detached");
    thread::sleep(Duration::from_secs(30));
}

fn child(role: &str) -> Command {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "process::lost_replies_and_host_exit",
        "--nocapture",
        "--test-threads=1",
    ])
    .env(ROLE, role);
    cmd
}

struct Host {
    child: Child,
    replies: mpsc::Receiver<String>,
    endpoint: String,
}

impl Host {
    fn new(role: &str) -> Self {
        let mut process = child(role)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = process.stdout.take().unwrap();
        let (send, replies) = mpsc::channel();
        thread::spawn(move || {
            for line in io::BufReader::new(output).lines().map_while(Result::ok) {
                if let Some((_, reply)) = line.split_once("DRILL ") {
                    if send.send(reply.to_string()).is_err() {
                        break;
                    }
                }
            }
        });
        let mut host = Self {
            child: process,
            replies,
            endpoint: String::new(),
        };
        host.endpoint = host.receive();
        assert!(host.endpoint.starts_with("ws://127.0.0.1:"));
        host
    }
    fn receive(&self) -> String {
        self.replies
            .recv_timeout(TIMEOUT)
            .expect("management response")
    }
    fn send(&mut self, line: &str) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{line}").unwrap();
    }
    fn request(&mut self, line: &str) -> String {
        self.send(line);
        self.receive()
    }
    fn tickets(&mut self, base: u64) -> Vec<Vec<u8>> {
        let tokens: Vec<_> = self
            .request(&format!("tickets {base}"))
            .split_whitespace()
            .map(bytes)
            .collect();
        assert_eq!(tokens.len(), PLAYERS as usize);
        tokens
    }
    fn live(&mut self, image: &MapImage, loads: u64) -> Inventory {
        let data: Vec<u64> = self
            .request("live")
            .split_whitespace()
            .map(|x| x.parse().unwrap())
            .collect();
        let owner = image.stamp.authority;
        let hp = u32::from_le_bytes(image.bytes.as_slice().try_into().unwrap());
        assert_eq!(data, [owner.epoch, u64::from(hp), loads]);
        let mut live = Inventory::empty(owner.node);
        live.maps.insert(KEY, data[0]);
        live
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn reopen(path: &Path) -> DurableCluster {
    DurableCluster::open(path, HISTORY, Duration::from_millis(5)).unwrap()
}

fn register(
    c: &mut DurableCluster,
    endpoint: &str,
    live: &Inventory,
    applied: &[ImageStamp],
    now: u64,
) {
    c.reconcile_node(
        live.node,
        endpoint,
        config(live.node).capacity,
        live,
        applied,
        now,
    )
    .unwrap();
}

// Exit inside the writer, without unwinding the journal or sending a reply.
fn crash_after_save() {
    let path = std::env::var_os("DRILL_DIR").unwrap();
    let mut c = reopen(Path::new(&path));
    let owner = c.authority(KEY).unwrap();
    let mut live = Inventory::empty(SOURCE);
    live.maps
        .insert(KEY, std::env::var("DRILL_EPOCH").unwrap().parse().unwrap());
    register(
        &mut c,
        &std::env::var("DRILL_ENDPOINT").unwrap(),
        &live,
        &[],
        0,
    );
    c.save_map_image(owner, 8, &200u32.to_le_bytes(), 1)
        .unwrap();
    let hp: u32 = std::env::var("DRILL_HP").unwrap().parse().unwrap();
    c.save_map_image(owner, 9, &hp.to_le_bytes(), 2).unwrap();
    std::process::exit(73);
}

type Socket = WebSocketStream<TcpStream>;

pub(super) async fn connect(
    endpoint: &str,
    token: Vec<u8>,
    accept: bool,
) -> (Socket, Option<BattleClient>) {
    let tcp = TcpStream::connect(
        endpoint
            .strip_prefix("ws://")
            .unwrap()
            .strip_suffix("/ws")
            .unwrap(),
    )
    .await
    .unwrap();
    let (mut ws, _) = client_async(endpoint, tcp).await.unwrap();
    ws.send(Message::Binary(token.into())).await.unwrap();
    let first = ws.next().await.unwrap().unwrap();
    if !accept {
        assert!(first.is_close());
        return (ws, None);
    }
    let mut client = BattleClient::new(world_spec().map);
    let Message::Binary(data) = first else {
        panic!("expected welcome")
    };
    assert!(matches!(
        client.receive(&data, 0).unwrap(),
        Update::Movement(Receipt::Welcome)
    ));
    let mut now = 0;
    while client.movement().authority().is_none() {
        let Message::Binary(data) = ws.next().await.unwrap().unwrap() else {
            panic!("expected player state")
        };
        now += 20_000;
        if let Some(ack) = client.receive_coalesced(&data, now).unwrap().1 {
            ws.send(Message::Binary(ack.into())).await.unwrap();
        }
    }
    (ws, Some(client))
}

pub(super) async fn burst(endpoint: &str, tokens: Vec<Vec<u8>>, accept: bool) -> Vec<Socket> {
    let jobs = tokens.into_iter().map(|t| async move {
        connect(endpoint, t, accept).await.0
    });
    timeout(TIMEOUT, futures_util::future::join_all(jobs))
        .await
        .expect("reconnection burst timed out")
}

#[tokio::test]
async fn lost_replies_and_host_exit() {
    if let Ok(role) = std::env::var(ROLE) {
        // Keep blocking management I/O off the socket executor.
        tokio::task::spawn_blocking(move || match role.as_str() {
            "source" => edge(SOURCE),
            "target" => edge(TARGET),
            "writer" => crash_after_save(),
            _ => panic!("bad role"),
        })
        .await
        .unwrap();
        return;
    }
    let path = std::env::temp_dir().join(format!(
        "infinite-process-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut a = Host::new("source");
    let mut b = Host::new("target");
    let mut c = DurableCluster::create(
        &path,
        HISTORY,
        ClusterDirector::new(1000),
        WorldMapTopologyController::default(),
    )
    .unwrap();
    let owner = c
        .register_map(
            KEY.map,
            "world",
            MapScalingMode::default_dynamic_channels(),
            SOURCE,
            0,
        )
        .unwrap();
    assert_eq!(a.request(&format!("mount {}", owner.epoch)), "mounted");
    let state = a.request("live");
    let mut state = state.split_whitespace();
    drop(c);
    let status = child("writer")
        .env("DRILL_DIR", &path)
        .env("DRILL_ENDPOINT", &a.endpoint)
        .env("DRILL_EPOCH", state.next().unwrap())
        .env("DRILL_HP", state.next().unwrap())
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(73));
    sleep(Duration::from_millis(40)).await;
    let mut c = reopen(&path);
    assert!(c.route(KEY.map, None, 0).is_none());
    let saved = c.map_image(KEY).unwrap();
    assert_eq!(saved.stamp.revision, 9);
    assert_eq!(saved.bytes, 137u32.to_le_bytes());
    let live = a.live(&saved, 0);
    register(&mut c, &a.endpoint, &live, &[saved.stamp], 1);
    assert_eq!(
        c.save_map_image(owner, 9, &saved.bytes, 2).unwrap(),
        saved.stamp
    );
    assert!(c.save_map_image(owner, 9, b"conflict", 2).is_err());
    let tokens = a.tickets(100);
    let stale = a.tickets(200);
    let same_node_stale = a.tickets(400);
    let probe = a.tickets(300).pop().unwrap();
    let connected = burst(&a.endpoint, tokens, true).await;
    assert_eq!(connected.len(), PLAYERS as usize);

    // Cut the management pipe, not the WebSockets. Time out just the source.
    drop(a.child.stdin.take());
    assert_eq!(a.receive(), "detached");
    assert_eq!(b.request("empty"), "empty");
    register(&mut c, &b.endpoint, &Inventory::empty(TARGET), &[], 1000);
    assert_eq!(c.expire_stale_nodes(1100), [SOURCE]);
    assert!(c.route(KEY.map, None, 1100).is_none());
    assert!(c.plan_map_recovery(owner, 1100, |_, _| true).is_err());
    assert!(c.map_recoveries().unwrap().is_empty());
    let _still_alive = timeout(TIMEOUT, connect(&a.endpoint, probe, true))
        .await
        .unwrap();

    a.child.kill().unwrap();
    assert!(!a.child.wait().unwrap().success());
    drop(connected);
    c.fence_map(owner).unwrap();
    let image = c.plan_map_recovery(owner, 1101, |_, _| true).unwrap();
    let stamp = image.stamp;
    assert_eq!(stamp.authority.node, TARGET);
    assert!(stamp.authority.epoch > owner.epoch);
    assert_eq!(image.bytes, saved.bytes);
    assert_eq!(stamp.digest, saved.stamp.digest);
    assert_eq!(
        c.map_lease(KEY).unwrap().demand,
        WorkloadDemand::dedicated_open_world_map(16, 0, 16)
    );
    let body = format!("{} {}", proof(stamp), hex(&image.bytes));
    b.send(&format!("lose-prepare {body}"));
    let ready = b.request(&format!("prepare {body}"));
    assert_eq!(ready, proof(stamp));
    c.authorize_map_activation(stamp, &b.endpoint, 1102)
        .unwrap();
    b.send(&format!("lose-start {ready}"));
    assert!(c.route(KEY.map, None, 1102).is_none());
    drop(c);

    // The director reopens with no knowledge of the last reply.
    let mut c = reopen(&path);
    assert_eq!(
        c.map_recoveries().unwrap(),
        [(stamp.authority, RecoveryPhase::Activating)]
    );
    let live = b.live(&image, 1);
    register(&mut c, &b.endpoint, &live, &[stamp], 0);
    assert!(c.route(KEY.map, None, 0).is_none());
    assert!(c.save_map_image(stamp.authority, 10, b"early", 0).is_err());
    c.authorize_map_activation(stamp, &b.endpoint, 1).unwrap();
    assert_eq!(b.request(&format!("start {ready}")), ready);
    c.confirm_map_recovery(stamp, &b.live(&image, 1), &b.endpoint, 2)
        .unwrap();
    let route = c.route(KEY.map, None, 2).unwrap();
    assert_eq!(route.authority_node, TARGET);
    assert_eq!(route.map_epoch, stamp.authority.epoch);
    assert!(c.save_map_image(owner, 10, b"late", 3).is_err());
    let fresh = b.tickets(100);
    let start = Instant::now();
    let (denied, rejoined) = tokio::join!(
        burst(&b.endpoint, stale, false),
        burst(&b.endpoint, fresh, true)
    );
    assert_eq!(
        (denied.len(), rejoined.len()),
        (PLAYERS as usize, PLAYERS as usize)
    );
    eprintln!(
        "process drill: {PLAYERS} rejoined with state, {PLAYERS} stale refused in {:?}",
        start.elapsed()
    );
    b.live(&image, 1);
    // Bring a different process back under A's node id. Re-registration
    // confers no old authority. Only B's latest committed bytes may return.
    let mut replacement = Host::new("source");
    assert_eq!(replacement.request("empty"), "empty");
    register(
        &mut c,
        &replacement.endpoint,
        &Inventory::empty(SOURCE),
        &[],
        4,
    );
    assert_eq!(c.route(KEY.map, None, 4).unwrap().authority_node, TARGET);
    assert!(c.fence_reported_map(owner, &a.endpoint).is_err());
    let hp: u32 = b.request("advance").parse().unwrap();
    assert_eq!(hp, 100);
    let newer = c
        .save_map_image(stamp.authority, 10, &hp.to_le_bytes(), 5)
        .unwrap();
    b.child.kill().unwrap();
    assert!(!b.child.wait().unwrap().success());
    drop(rejoined);
    c.fence_map(stamp.authority).unwrap();
    let next = c
        .plan_map_recovery(stamp.authority, 6, |_, _| true)
        .unwrap();
    let current = next.stamp;
    assert_eq!(current.authority.node, SOURCE);
    assert!(current.authority.epoch > stamp.authority.epoch);
    assert_eq!(current.revision, newer.revision);
    assert_eq!(current.digest, newer.digest);
    let ready = replacement.request(&format!("prepare {} {}", proof(current), hex(&next.bytes)));
    assert_eq!(ready, proof(current));
    c.authorize_map_activation(current, &replacement.endpoint, 7)
        .unwrap();
    assert_eq!(replacement.request(&format!("start {ready}")), ready);
    let live = replacement.live(&next, 1);
    c.confirm_map_recovery(current, &live, &replacement.endpoint, 8)
        .unwrap();
    assert_eq!(
        c.route(KEY.map, None, 8).unwrap().map_epoch,
        current.authority.epoch
    );
    assert!(c.save_map_image(owner, 11, b"stale", 9).is_err());
    let fresh = replacement.tickets(100);
    let start = Instant::now();
    let (denied, rejoined) = tokio::join!(
        burst(&replacement.endpoint, same_node_stale, false),
        burst(&replacement.endpoint, fresh, true)
    );
    assert_eq!(
        (denied.len(), rejoined.len()),
        (PLAYERS as usize, PLAYERS as usize)
    );
    eprintln!(
        "same node id: {PLAYERS} rejoined with state, {PLAYERS} old generation refused in {:?}",
        start.elapsed()
    );
    drop(rejoined);
    replacement.send("stop");
    assert!(replacement.child.wait().unwrap().success());
    drop(c);
    fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn both_hosts_exit_after_activation_before_the_director_confirms() {
    let path = std::env::temp_dir().join(format!(
        "map-both-{}-{}", std::process::id(), getrandom::u64().unwrap()
    ));
    let mut a = Host::new("source");
    let mut b = Host::new("target");
    let mut c = DurableCluster::create(
        &path, HISTORY, ClusterDirector::new(1000), WorldMapTopologyController::default(),
    ).unwrap();
    let owner = c.register_map(KEY.map, "world", MapScalingMode::default_dynamic_channels(), SOURCE, 0).unwrap();
    assert_eq!(a.request(&format!("mount {}", owner.epoch)), "mounted");
    let mut live = Inventory::empty(SOURCE);
    live.maps.insert(KEY, owner.epoch);
    register(&mut c, &a.endpoint, &live, &[], 1);
    register(&mut c, &b.endpoint, &Inventory::empty(TARGET), &[], 1);
    let hp: u32 = a.request("advance").parse().unwrap();
    assert_eq!(hp, 100);
    let saved = c.save_map_image(owner, 9, &hp.to_le_bytes(), 2).unwrap();
    let stale = a.tickets(100);
    // Stop the source simulation but leave both management processes alive.
    assert_eq!(a.request("drain"), "drained");
    c.fence_map(owner).unwrap();
    let pending = c.plan_map_recovery(owner, 3, |_, _| true).unwrap();
    let stamp = pending.stamp;
    let ready = b.request(&format!("prepare {} {}", proof(stamp), hex(&pending.bytes)));
    c.authorize_map_activation(stamp, &b.endpoint, 4).unwrap();
    b.send(&format!("lose-start {ready}"));
    let old_report = b.live(&pending, 1);
    // Both processes disappear in the same handoff. Lose the director too.
    a.child.kill().unwrap();
    b.child.kill().unwrap();
    assert!(!a.child.wait().unwrap().success());
    assert!(!b.child.wait().unwrap().success());
    drop(c);

    let mut c = reopen(&path);
    assert!(c.route(KEY.map, None, 0).is_none());
    assert_eq!(c.map_recoveries().unwrap(), [(stamp.authority, RecoveryPhase::Activating)]);
    assert!(c.plan_map_recovery(stamp.authority, 0, |_, _| true).is_err());
    // Only the observed process exits above allow us to fence the lost start.
    c.fence_map(stamp.authority).unwrap();
    let mut returned = Host::new("source");
    register(&mut c, &returned.endpoint, &Inventory::empty(SOURCE), &[], 1);
    let next = c.plan_map_recovery(stamp.authority, 2, |_, _| true).unwrap();
    let current = next.stamp;
    assert_eq!(current.authority.node, SOURCE);
    assert!(current.authority.epoch > stamp.authority.epoch);
    assert_eq!((current.digest, current.revision), (saved.digest, saved.revision));
    assert_eq!(next.bytes, hp.to_le_bytes());
    let ready = returned.request(&format!("prepare {} {}", proof(current), hex(&next.bytes)));
    c.authorize_map_activation(current, &returned.endpoint, 3).unwrap();
    assert_eq!(returned.request(&format!("start {ready}")), ready);
    let live = returned.live(&next, 1);
    c.confirm_map_recovery(current, &live, &returned.endpoint, 4).unwrap();
    assert!(c.confirm_map_recovery(stamp, &old_report, &b.endpoint, 5).is_err());
    for stale_owner in [owner, stamp.authority] {
        assert!(c.save_map_image(stale_owner, 10, b"late", 5).is_err());
    }
    assert_eq!(c.map_image(KEY).unwrap().stamp, current);
    assert_eq!(c.route(KEY.map, None, 5).unwrap().map_epoch, current.authority.epoch);
    let fresh = returned.tickets(100);
    let (denied, accepted) = tokio::join!(
        burst(&returned.endpoint, stale, false),
        burst(&returned.endpoint, fresh, true)
    );
    assert_eq!((denied.len(), accepted.len()), (PLAYERS as usize, PLAYERS as usize));
    drop(accepted);
    returned.send("stop");
    assert!(returned.child.wait().unwrap().success());
    drop(c);
    fs::remove_dir_all(path).unwrap();
}
