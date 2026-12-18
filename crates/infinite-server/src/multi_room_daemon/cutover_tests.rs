//! Exercise the interval between attaching a player and publishing the new
//! transport after its welcome write, without relying on socket timing.
use super::*;
use crate::{WorldShardSpec, battle_application::NoApplication};
use infinite_cluster::WorkloadDemand;
use infinite_core::CollisionMap;
use infinite_protocol::asset::MapAsset;
use std::num::NonZeroU32;

const PLAYER: ShardAccount = ShardAccount::Local(71);
const SOURCE: MapId = MapId(21);

mod transaction;

async fn start() -> (UnifiedEdgeHost, u64, MapEntryRoute) {
    start_apps(Box::new(NoApplication), Box::new(NoApplication)).await
}

async fn start_apps(
    source: Box<dyn crate::battle_application::BattleApplication>,
    target: Box<dyn crate::battle_application::BattleApplication>,
) -> (UnifiedEdgeHost, u64, MapEntryRoute) {
    let cfg = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [9; 32]);
    let host = UnifiedEdgeHost::start(cfg).await.unwrap();
    let n = |v| NonZeroU32::new(v).unwrap();
    for (map_id, app) in [(SOURCE, source), (MapId(22), target)] {
        host.mount_application_world_shard(
            HostedWorldMapShard {
                map_id, channel_id: ChannelId::PRIMARY, map_epoch: 1,
                demand: WorkloadDemand::dedicated_open_world_map(30, 20, 80),
            },
            WorldShardSpec::new(MapAsset {
                map: CollisionMap::new(GridPosition::default(), n(16), n(16), n(256)).unwrap(),
                hash: [11; 32],
            }),
            app,
        ).unwrap();
    }
    let source = host.world_map_shard_id(SOURCE, ChannelId::PRIMARY).unwrap();
    let route = MapEntryRoute {
        map_id: MapId(22), channel_id: ChannelId::PRIMARY, map_epoch: 1,
        authority_node: NodeId(1), ingress_gateway_node: NodeId(1),
        ws_endpoint: host.ws_endpoint().to_owned(), via_vpc_overflow_relay: false,
    };
    (host, source, route)
}

fn publish(host: &UnifiedEdgeHost, shard: u64, join: &ShardJoinInfo, tx: mpsc::Sender<Vec<u8>>) {
    host.shared.register_live(PLAYER, LiveClientLink {
        guest_stats: None,
        local_shard: Some((shard, join.internal_account_id, join.session_epoch)),
        order: join.session_epoch,
        _lifetime: oneshot::channel().0,
        _cutover_hold: None,
        pkt_tx: tx,
    });
}

fn players(host: &UnifiedEdgeHost) -> usize {
    host.with_world_map_shard_mut(SOURCE, ChannelId::PRIMARY, |s| s.player_count()).unwrap()
}

#[tokio::test]
async fn cutover_failure_preserves_source_and_allows_retry() {
    let (host, shard, route) = start().await;
    let turn = host.shared.simulation_turn.lock().await;
    let (tx, mut rx) = mpsc::channel(1);
    let join = host.shared.attach_to_shard(shard, PLAYER, None, tx.clone(), false, None).unwrap();
    publish(&host, shard, &join, tx.clone());
    tx.try_send(vec![42]).unwrap();
    let redirect = |to| host.push_scoped_map_cutover(PLAYER, 10, to, host.now_ms(), 10_000);
    assert!(redirect(&route).is_none());
    assert_eq!(players(&host), 1, "a full writer must not retire the source");
    assert_eq!(rx.try_recv().unwrap(), [42]);
    let invalid = MapEntryRoute { ws_endpoint: "a".repeat(infinite_protocol::cluster::MAX_REDIRECT_ENDPOINT_BYTES + 1), ..route.clone() };
    assert!(redirect(&invalid).is_none());
    assert_eq!(players(&host), 1, "encoding failed");
    let wire = redirect(&route).unwrap();
    assert_eq!(rx.try_recv().unwrap(), wire.encode().unwrap());
    assert_eq!(players(&host), 0);
    assert!(redirect(&route).is_none(), "one handoff per retiring session");
    assert!(rx.try_recv().is_err());
    drop(turn);
    host.shutdown().await;
}

#[tokio::test]
async fn cutover_cannot_retire_replacement_waiting_for_welcome() {
    let (host, shard, route) = start().await;
    let turn = host.shared.simulation_turn.lock().await;
    let (old_tx, mut old_rx) = mpsc::channel(8);
    let old = host.shared.attach_to_shard(shard, PLAYER, None, old_tx.clone(), false, None).unwrap();
    publish(&host, shard, &old, old_tx);
    let (tx, mut rx) = mpsc::channel(8);
    let replacement = host.shared.attach_to_shard(shard, PLAYER, None, tx.clone(), true, None).unwrap();
    assert!(replacement.session_epoch > old.session_epoch);
    let redirect = || host.push_scoped_map_cutover(PLAYER, 10, &route, host.now_ms(), 10_000);
    assert!(redirect().is_none(), "stale registry entry must not redirect the new player");
    assert_eq!(players(&host), 1);
    assert!(old_rx.try_recv().is_err());
    assert!(rx.try_recv().is_err());
    publish(&host, shard, &replacement, tx);
    drop(turn);
    host.shared.detach_from_shard(shard, old.internal_account_id, old.session_epoch).await;
    let turn = host.shared.simulation_turn.lock().await;
    assert_eq!(players(&host), 1, "late disconnect must not evict the replacement");
    // The worker may have queued ordinary battle updates when detach took
    // the simulation lock. No control frame may precede the real cutover.
    while let Ok(update) = rx.try_recv() {
        assert!(!update.starts_with(b"NC01"), "unexpected early redirect");
    }
    let wire = redirect().unwrap();
    assert_eq!(rx.try_recv().unwrap(), wire.encode().unwrap());
    assert!(rx.try_recv().is_err());
    assert_eq!(players(&host), 0);
    drop(turn);
    host.shutdown().await;
}

#[tokio::test]
async fn closed_writer_cannot_consume_the_source() {
    let (host, shard, route) = start().await;
    let turn = host.shared.simulation_turn.lock().await;
    let (tx, rx) = mpsc::channel(1);
    let join = host.shared.attach_to_shard(shard, PLAYER, None, tx.clone(), false, None).unwrap();
    publish(&host, shard, &join, tx);
    drop(rx);
    assert!(host.push_scoped_map_cutover(PLAYER, 10, &route, host.now_ms(), 10_000).is_none());
    assert_eq!(players(&host), 1);
    drop(turn);
    host.shutdown().await;
}

#[tokio::test]
async fn changing_ingress_keeps_the_session_available_for_a_later_map_change() {
    let (host, shard, route) = start().await;
    let turn = host.shared.simulation_turn.lock().await;
    let (tx, mut rx) = mpsc::channel(1);
    let mut join = host.shared.attach_to_shard(shard, PLAYER, None, tx.clone(), false, None).unwrap();
    publish(&host, shard, &join, tx);
    let relay = MapEntryRoute {
        map_id: SOURCE, ingress_gateway_node: NodeId(2), via_vpc_overflow_relay: true,
        ..route.clone()
    };
    for (lease, to, remaining) in [(10, &relay, 1), (11, &route, 0)] {
        let wire = host.push_scoped_map_cutover(PLAYER, lease, to, host.now_ms(), 10_000).unwrap();
        assert_eq!(rx.try_recv().unwrap(), wire.encode().unwrap());
        assert_eq!(players(&host), remaining);
        assert!(matches!(join.transport_closed.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
    }
    drop(turn);
    host.shutdown().await;
}

#[tokio::test]
async fn previous_host_packets_cannot_initialize_the_replacement_replica() {
    use infinite_client::battle::BattleClient;
    use infinite_protocol::bundle::{BundleError, visit_coalesced_subframes};

    // Capture real worker packets, then hold them above the transport until
    // another host has mounted the same map and admitted the same account.
    async fn capture(damage: u32) -> (Vec<u8>, Vec<Vec<u8>>) {
        let (host, shard, _) = start().await;
        let turn = host.shared.simulation_turn.lock().await;
        let (tx, mut rx) = mpsc::channel(128);
        let join = host.shared.attach_to_shard(shard, PLAYER, None, tx, false, None).unwrap();
        let token = ControlToken { id: join.internal_account_id, epoch: join.session_epoch };
        host.with_world_map_shard_mut(SOURCE, ChannelId::PRIMARY, |s| {
            s.runtime_mut().apply_trusted_damage(token, damage).unwrap();
        }).unwrap();
        drop(turn);
        let mut packets = Vec::new();
        timeout(Duration::from_secs(3), async {
            while packets.len() < 3 {
                let packet = rx.recv().await.unwrap();
                visit_coalesced_subframes::<BundleError, _>(&packet, |frame| {
                    if [b"NB", b"IC", b"IP"].iter().any(|prefix| frame.starts_with(*prefix))
                        && !packets.iter().any(|p: &Vec<u8>| p[..2] == frame[..2]) {
                        packets.push(frame.to_vec());
                    }
                    Ok(())
                }).unwrap();
            }
        }).await.unwrap();
        host.shutdown().await;
        (join.welcome, packets)
    }

    let n = |v| NonZeroU32::new(v).unwrap();
    let mut client = BattleClient::new(MapAsset {
        map: CollisionMap::new(GridPosition::default(), n(16), n(16), n(256)).unwrap(),
        hash: [11; 32],
    });
    let (welcome, delayed) = capture(30).await;
    client.receive(&welcome, 0).unwrap();
    for packet in &delayed { client.receive(packet, 1).unwrap(); }
    let hp = |c: &BattleClient| c.vital(c.owner().unwrap()).unwrap().health.unwrap().current;
    assert_eq!(hp(&client), 70);
    client.disconnect().unwrap();
    let (welcome, current) = capture(7).await;
    client.receive(&welcome, 2).unwrap();
    let accepted: Vec<_> = delayed.iter().filter(|p| client.receive(p, 3).is_ok())
        .map(|p| std::str::from_utf8(&p[..2]).unwrap()).collect();
    assert!(accepted.is_empty(), "accepted packets from previous host: {accepted:?}");
    assert!(client.movement().authority().is_none());
    assert!(client.vitals().is_empty() && client.components().is_empty());
    for packet in &current { client.receive(packet, 4).unwrap(); }
    assert_eq!(hp(&client), 93);
    assert!(!client.components().is_empty());

    // The same packets may also race behind the new host's first full state.
    let snapshot = |c: &BattleClient| {
        let a = c.movement().authority().unwrap();
        (a.epoch, a.tick, a.position, c.vitals().to_vec(), c.components().to_vec())
    };
    let expected = snapshot(&client);
    for packet in delayed {
        assert!(client.receive(&packet, 5).is_err());
        assert_eq!(snapshot(&client), expected);
    }
}
