use std::{num::NonZeroU32, time::Duration};
use futures_util::{SinkExt, StreamExt};
use infinite_cluster::{ClusterPlacementTicket, GameArchetype, NodeId};
use infinite_core::{CadenceTiming, GridPosition};
use infinite_protocol::cluster::WorkloadLeaseWire;
use infinite_runtime::{ControlToken, TargetedAttack};
use infinite_server::{multi_room_daemon::{MultiRoomEdgeConfig, MultiRoomEdgeServer}, pack_loader::PackRegistry, world_worker_pool::ManagedWorldShard};
use tokio::{net::TcpStream, sync::mpsc, time::timeout};
use tokio_tungstenite::{client_async,tungstenite::Message};

const PACK: &str = include_str!("fixtures/lifecycle_map.toml");
const SECRET: [u8;32]=[7;32];
fn lease(id:u64,epoch:u64,gateway:bool)->WorkloadLeaseWire {
    WorkloadLeaseWire{lease_id:id,target_node_id:1,archetype_code:if gateway{GameArchetype::OpenWorldGatewayShard}else{GameArchetype::HeroDefense}.to_code(),expected_players:8,cpu_millicores:100,egress_kbps:200,memory_mib:16,migratable:gateway,lease_epoch:epoch}
}
async fn node()->MultiRoomEdgeServer{
    MultiRoomEdgeServer::start(MultiRoomEdgeConfig::loopback_2c_5m(NodeId(1),SECRET)).await.unwrap()
}
async fn connect(node:&MultiRoomEdgeServer,lease:WorkloadLeaseWire,account:u64)->tokio_tungstenite::WebSocketStream<TcpStream>{
    let tcp=TcpStream::connect(node.local_addr()).await.unwrap();
    let (mut ws,_)=client_async(node.ws_endpoint(),tcp).await.unwrap();
    let ticket=ClusterPlacementTicket::issue(&SECRET,lease.lease_id,NodeId(1),account,GameArchetype::from_code(lease.archetype_code),lease.lease_epoch,node.now_ms(),60_000);
    ws.send(Message::Binary(ticket.to_wire().encode().to_vec().into())).await.unwrap();
    ws
}

#[tokio::test]
async fn lifecycle_gateway_close_releases_exact_admission(){
    let srv=node().await;
    let gw=lease(20,1,true);
    srv.install_gateway_lease(gw,None,0).unwrap();
    for _ in 0..3{
        let mut ws=connect(&srv,gw,101).await;
        ws.send(Message::Ping(vec![1].into())).await.unwrap();
        assert!(matches!(ws.next().await.unwrap().unwrap(),Message::Pong(_)));
        assert_eq!(srv.sample_heartbeat(srv.now_ms()).active_gateway_conns,1);
        ws.close(None).await.unwrap();
        timeout(Duration::from_secs(2),async{
            while srv.sample_heartbeat(srv.now_ms()).active_gateway_conns!=0{tokio::task::yield_now().await;}
        }).await.unwrap();
    }
    let mut old = connect(&srv, gw, 101).await;
    old.send(Message::Ping(vec![1].into())).await.unwrap();
    assert!(matches!(old.next().await.unwrap().unwrap(), Message::Pong(_)));
    let mut replacement = connect(&srv, gw, 101).await;
    replacement.send(Message::Ping(vec![2].into())).await.unwrap();
    assert!(matches!(replacement.next().await.unwrap().unwrap(), Message::Pong(_)));
    timeout(Duration::from_secs(2), async {
        while srv.sample_heartbeat(srv.now_ms()).active_gateway_conns != 1 {
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    replacement.send(Message::Ping(vec![3].into())).await.unwrap();
    assert!(matches!(replacement.next().await.unwrap().unwrap(), Message::Pong(_)));
    replacement.close(None).await.unwrap();
    srv.shutdown().await;
}

#[test]
fn lifecycle_expired_players_release_capacity_and_restore(){
    let mut registry=PackRegistry::new();
    registry.register_toml_str("review",PACK).unwrap();
    let (mut shard,_)=registry.instantiate_battle_shard("review",1,"room").unwrap();
    let hp=NonZeroU32::new(100).unwrap();
    let attack=TargetedAttack{skill:0,timing_ms:CadenceTiming{cooldown:500,recovery:None},windup_ms:0,range:128,damage:hp,require_sight:false};
    let join=|shard:&mut infinite_server::world_worker_pool::BattleWorldShard,epoch|{
        let (tx,_rx)=mpsc::channel(8);
        shard.attach_player(1,ControlToken{id:1,epoch},GridPosition::default(),3200,hp,attack,tx)
    };
    let (first,_,_)=join(&mut shard,1).unwrap();
    shard.detach_session(ControlToken{id:1,epoch:1}).unwrap();
    assert_eq!(join(&mut shard,2).unwrap().0,first);
    let position=GridPosition{x:900,y:900};
    shard.runtime_mut().relocate(ControlToken{id:1,epoch:2},position).unwrap();
    let token = ControlToken { id: 1, epoch: 2 };
    shard.runtime_mut().apply_trusted_damage(token, 37).unwrap();
    shard.runtime_mut().configure_resource(token, 29, 100).unwrap();
    let expected_hp = shard.runtime().movement().world().health(first).unwrap();
    shard.set_reconnect_grace(Duration::ZERO);
    shard.detach_session(ControlToken{id:1,epoch:2}).unwrap();
    shard.step_tick(1,50,1024).unwrap();
    assert!(shard.is_dormant());
    assert_eq!(shard.runtime().movement().world().len(),0);
    assert!(join(&mut shard,2).is_err());
    // The pack supports at most 192 controllers; disconnected accounts cannot exhaust it.
    for id in 2..=210 {
        let (tx, _) = mpsc::channel(1);
        let token = ControlToken { id, epoch: 1 };
        shard.attach_player(id, token, position, 3200, hp, attack, tx).unwrap();
        shard.detach_session(token).unwrap();
    }
    let resumed = join(&mut shard,3).unwrap().0;
    assert_ne!(resumed, first);
    assert_eq!(shard.runtime().movement().world().health(resumed).unwrap(), expected_hp);
    assert_eq!(shard.runtime().movement().world().resource(resumed).unwrap().current, 29);
    assert_eq!(shard.runtime().movement().world().len(), 1);
    assert_eq!(shard.runtime().movement().view(1).unwrap().position,position);
}

#[tokio::test]
async fn lease_replay_and_failed_replacement_preserve_active_room(){
    let srv=node().await;
    srv.register_pack_toml("review",PACK).unwrap();
    let initial=lease(40,1,false);
    let old=srv.install_pack_room_lease(initial,"review",0).unwrap();
    let mut player=connect(&srv,initial,77).await;
    assert!(matches!(player.next().await.unwrap().unwrap(),Message::Binary(_)));
    timeout(Duration::from_secs(2),async{while !old.snapshot().player_gold.contains_key(&77){tokio::time::sleep(Duration::from_millis(5)).await;}}).await.unwrap();
    assert!(srv.install_pack_room_lease(initial,"review",10).unwrap().snapshot().player_gold.contains_key(&77));
    assert!(srv.install_pack_room_lease(WorkloadLeaseWire{expected_players:4,..initial},"review",10).is_err());
    assert!(srv.install_pack_room_lease(lease(40,0,false),"review",10).is_err());
    assert!(srv.install_pack_room_lease(lease(40,2,false),"missing",10).is_err());
    assert!(srv.room_snapshot(40).unwrap().player_gold.contains_key(&77));
    assert!(srv.install_pack_room_lease(lease(40,2,false),"review",10).unwrap().snapshot().player_gold.is_empty());
    assert!(srv.install_pack_room_lease(initial,"review",10).is_err());
    let gw=lease(41,1,true);
    srv.install_gateway_lease(gw,Some("review"),0).unwrap();
    srv.install_gateway_lease(gw,Some("review"),1).unwrap();
    assert!(srv.install_gateway_lease(gw,None,1).is_err());
    srv.shutdown().await;
}

#[tokio::test]
async fn overlapping_external_ids_keep_rooms_gateways_and_map_channels_independent() {
    use infinite_client::battle::RedirectNotice;
    use infinite_cluster::{ChannelId, LeaseId, MapEntryRoute, MapId, NodeCapacity, WorkloadDemand};
    use infinite_server::cluster_edge::{HostedWorldMapShard, HybridEdgeNode};

    let srv = node().await;
    srv.register_pack_toml("review", PACK).unwrap();
    let room = lease(970_201, 1, false);
    let gateway = lease(470_201, 1, true);
    let rpg = srv.install_pack_room_lease(room, "review", 0).unwrap();
    srv.install_gateway_lease(gateway, Some("review"), 0).unwrap();
    let mount = |map, channel, epoch| srv.mount_open_world_pack_shard(HostedWorldMapShard {
        map_id: MapId(map), channel_id: ChannelId(channel), map_epoch: epoch,
        demand: WorkloadDemand::dedicated_open_world_map(80, 20, 80),
    }, "review");
    let first = mount(701, 101, 3).unwrap();
    let second = mount(702, 1, 3).unwrap();
    let issuer = HybridEdgeNode::new(NodeId(1), NodeCapacity::standard_2c_5m(), SECRET, 0);
    let map_hello = |map, channel, account| {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
        let route = MapEntryRoute {
            map_id: MapId(map), channel_id: ChannelId(channel), map_epoch: 3,
            authority_node: NodeId(1), ingress_gateway_node: NodeId(1),
            ws_endpoint: srv.ws_endpoint().to_owned(), via_vpc_overflow_relay: false,
        };
        RedirectNotice::MapCutover(issuer.issue_map_cutover_redirect(
            account, 19, &route, now.as_millis() as u64, 60_000,
        )).build_resume_hello(account, 19).encode().to_vec()
    };
    let mut room_ws = connect(&srv, room, 11).await;
    let mut gateway_ws = connect(&srv, gateway, 12).await;
    for ws in [&mut room_ws, &mut gateway_ws] {
        assert!(matches!(timeout(Duration::from_secs(2), ws.next()).await.unwrap(), Some(Ok(Message::Binary(_)))));
    }
    let mut map_clients = Vec::new();
    for (map, channel, account) in [(701, 101, 13), (702, 1, 14)] {
        let tcp = TcpStream::connect(srv.local_addr()).await.unwrap();
        let (mut ws, _) = client_async(srv.ws_endpoint(), tcp).await.unwrap();
        ws.send(Message::Binary(map_hello(map, channel, account).into())).await.unwrap();
        assert!(matches!(timeout(Duration::from_secs(2), ws.next()).await.unwrap(), Some(Ok(Message::Binary(_)))));
        map_clients.push(ws);
    }
    // Admission sends Welcome before the worker publishes the next application snapshot.
    timeout(Duration::from_secs(2), async {
        while [&rpg, &first, &second].iter().any(|room| room.snapshot().player_gold.is_empty()) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await.unwrap();
    assert_eq!(rpg.snapshot().player_gold.keys().copied().collect::<Vec<_>>(), vec![11]);
    assert_eq!(first.snapshot().player_gold.keys().copied().collect::<Vec<_>>(), vec![13]);
    assert_eq!(second.snapshot().player_gold.keys().copied().collect::<Vec<_>>(), vec![14]);
    assert!(srv.complete_local_room(LeaseId(room.lease_id), room.lease_epoch, srv.now_ms(), vec![]).is_some());
    assert!(mount(702, 1, 2).is_err());
    assert!(!srv.unmount_open_world_pack_shard(MapId(701), ChannelId(101), 2));
    assert!(srv.unmount_open_world_pack_shard(MapId(701), ChannelId(101), 3));
    // A new gateway generation retires only its old routes, leaving the second map live.
    srv.install_gateway_lease(lease(gateway.lease_id, 2, true), None, srv.now_ms()).unwrap();
    for ws in [&mut room_ws, &mut gateway_ws, &mut map_clients[0]] {
        timeout(Duration::from_secs(2), async {
            while let Some(Ok(frame)) = ws.next().await {
                if matches!(frame, Message::Close(_)) { break; }
            }
        }).await.unwrap();
    }
    assert!(mount(701, 101, 2).is_err());
    assert!(mount(701, 101, 3).is_err());
    assert!(mount(701, 101, 4).is_ok());
    assert!(!srv.unmount_open_world_pack_shard(MapId(701), ChannelId(101), 3));
    assert!(srv.unmount_open_world_pack_shard(MapId(701), ChannelId(101), 4));
    let ws = &mut map_clients[1];
    ws.send(Message::Ping(vec![42].into())).await.unwrap();
    timeout(Duration::from_secs(2), async {
        while let Some(Ok(frame)) = ws.next().await {
            if let Message::Pong(payload) = frame {
                assert_eq!(payload.as_ref(), &[42]);
                return;
            }
        }
        panic!("surviving map disconnected");
    }).await.unwrap();
    assert!(srv.unmount_open_world_pack_shard(MapId(702), ChannelId(1), 3));
    srv.shutdown().await;
}

#[tokio::test]
async fn settlement_retries_are_scoped_to_the_original_generation() {
    use infinite_cluster::LeaseId;
    let srv = node().await;
    srv.register_pack_toml("review", PACK).unwrap();
    let id = LeaseId(80);
    srv.install_pack_room_lease(lease(id.0, 1, false), "review", 0).unwrap();
    assert!(srv.complete_local_room(id, 2, 15, vec![]).is_none());
    let rewards = vec![infinite_cluster::PlayerSettlementReward {
        account_id: 100, currency_delta: 25, experience_delta: 10, rating_delta: 0,
    }];
    let receipt = srv.complete_local_room(id, 1, 20, rewards.clone()).unwrap();
    assert_eq!(receipt.rewards, rewards);
    assert_eq!(srv.complete_local_room(id, 1, 25, vec![]), Some(receipt.clone()));
    srv.install_pack_room_lease(lease(id.0, 2, false), "review", 100).unwrap();
    assert_eq!(srv.complete_local_room(id, 1, 120, vec![]), Some(receipt));
    assert!(srv.room_snapshot(id.0).is_some());
    assert!(srv.acknowledge_local_settlement(id, 1));
    assert!(srv.complete_local_room(id, 1, 121, vec![]).is_none());
    assert!(srv.room_snapshot(id.0).is_some());
    assert_eq!(srv.complete_local_room(id, 2, 140, vec![]).unwrap().lease_epoch, 2);
    assert!(srv.acknowledge_local_settlement(id, 2));
    srv.shutdown().await;
}

#[tokio::test]
async fn shutdown_wakes_idle_players_and_incomplete_handshakes() {
    let mut config = MultiRoomEdgeConfig::loopback_2c_5m(NodeId(1), SECRET);
    config.vpc_bind_addr = Some("127.0.0.1:0".parse().unwrap());
    config.tick_interval_ms = 60_000;
    let srv = MultiRoomEdgeServer::start(config).await.unwrap();
    let gateway = lease(90, 1, true);
    srv.install_gateway_lease(gateway, None, 0).unwrap();

    let pending_http = TcpStream::connect(srv.local_addr()).await.unwrap();
    let pending_vpc = TcpStream::connect(srv.vpc_addr().unwrap()).await.unwrap();
    let tcp = TcpStream::connect(srv.local_addr()).await.unwrap();
    let (mut pending_hello, _) = client_async(srv.ws_endpoint(), tcp).await.unwrap();
    let mut idle = connect(&srv, gateway, 100).await;
    idle.send(Message::Ping(vec![1].into())).await.unwrap();
    assert!(matches!(idle.next().await, Some(Ok(Message::Pong(_)))));
    timeout(Duration::from_secs(1), srv.shutdown()).await.expect("shutdown waited for network input");

    timeout(Duration::from_millis(700), async {
        assert!(matches!(idle.next().await, Some(Ok(Message::Close(_)))));
        assert!(matches!(pending_hello.next().await, None | Some(Err(_)) | Some(Ok(Message::Close(_)))));
        for tcp in [pending_http, pending_vpc] {
            loop {
                tcp.readable().await.unwrap();
                match tcp.try_read(&mut [0; 1]) {
                    Ok(0) => break,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => break,
                    result => panic!("expected socket closure, got {result:?}"),
                }
            }
        }
    }).await.expect("a client socket remained open after shutdown");
}

fn movement_room(coalesce: bool) -> (Box<infinite_server::world_worker_pool::BattleWorldShard>, ControlToken, mpsc::Receiver<Vec<u8>>) {
    let mut registry = PackRegistry::new();
    registry.register_toml_str("review", PACK).unwrap();
    let (mut room, _) = registry.instantiate_battle_shard("review", 1, "movement").unwrap();
    let token = ControlToken { id: 7, epoch: 1 };
    let hp = NonZeroU32::new(100).unwrap();
    let attack = TargetedAttack { skill:0, timing_ms:CadenceTiming{cooldown:500,recovery:None},
        windup_ms:0, range:128, damage:hp, require_sight:false };
    let (tx, rx) = mpsc::channel(64);
    room.set_worker_coalesce(coalesce);
    room.attach_player(7, token, GridPosition::default(), 3200, hp, attack, tx).unwrap();
    (room, token, rx)
}

fn east(token: ControlToken, sequence: u64, revision: u32) -> Vec<u8> {
    use infinite_protocol::battle::{command, Command};
    command(Command { epoch: token.epoch, sequence, revision,
        input: infinite_runtime::BattleInput::Move(infinite_runtime::Input::Direction { x:32767,y:0 }) }).unwrap()
}

#[test]
fn shard_movement_queued_before_relocation_cannot_move_the_new_position() {
    let (mut room, token, _rx) = movement_room(true);
    let old = room.runtime().movement().view(token.id).unwrap().motion_revision;
    let inbound = room.session_inbound_sender();
    inbound.try_send((token, east(token,1,old))).unwrap();
    let destination = GridPosition { x:1000, y:1100 };
    let current = room.runtime_mut().relocate(token,destination).unwrap();
    room.step_tick(1,50,65536).unwrap();
    let after = room.runtime().movement().view(token.id).unwrap();
    assert_eq!((after.position,after.received_seq),(destination,0));
    inbound.try_send((token, east(token,2,current))).unwrap();
    room.step_tick(2,100,65536).unwrap();
    assert!(room.runtime().movement().view(token.id).unwrap().position.x > destination.x);
}

#[test]
fn shard_movement_denied_after_death_reports_the_rejected_sequence() {
    use infinite_protocol::{battle, bundle::{visit_coalesced_subframes,BundleError}};
    for coalesce in [false,true] {
        let (mut room, token, mut rx) = movement_room(coalesce);
        let revision = room.runtime().movement().view(token.id).unwrap().motion_revision;
        room.runtime_mut().apply_trusted_damage(token,u32::MAX).unwrap();
        room.process_client_packet(token.id,&east(token,1,revision),50).unwrap();
        room.step_tick(1,50,65536).unwrap();
        let mut replies = Vec::new();
        while let Ok(packet) = rx.try_recv() {
            visit_coalesced_subframes::<BundleError,_>(&packet, |frame| {
                if let Ok(battle::ServerFrame::Rejected {epoch,sequence,reason}) = battle::decode_server(frame) {
                    replies.push((epoch,sequence,reason));
                }
                Ok(())
            }).unwrap();
        }
        assert_eq!(replies,[(token.epoch,1,1)], "coalesced={coalesce}");
        assert_eq!(room.player_count(),1);
    }
}

#[tokio::test]
async fn expired_visibility_subscription_closes_only_its_socket_and_allows_rejoin() {
    let server=node().await;
    server.register_pack_toml("review",PACK).unwrap();
    let room=lease(75,1,false);
    server.install_pack_room_lease(room,"review",0).unwrap();
    let mut idle=connect(&server,room,91).await;
    assert!(matches!(idle.next().await,Some(Ok(Message::Binary(_)))));
    let mut healthy=connect(&server,room,92).await;
    let map=infinite_cluster::GamePackManifest::parse_toml(PACK).unwrap().build_map_asset().unwrap();
    let mut client=infinite_client::battle::BattleClient::new(map);
    let start=std::time::Instant::now();
    // Both sockets are readable. Only the healthy peer acknowledges snapshots.
    timeout(Duration::from_secs(8),async {
        loop {
            tokio::select! {
                msg=idle.next()=>match msg {
                    Some(Ok(Message::Close(_))) => break,
                    Some(Ok(Message::Binary(_))) => {},
                    other => panic!("expected a clean close, got {other:?}"),
                },
                msg=healthy.next()=>{
                    let Some(Ok(Message::Binary(frame)))=msg else { panic!("healthy peer lost its session"); };
                    let (_,ack)=client.receive_coalesced(&frame,start.elapsed().as_micros() as u64).unwrap();
                    if let Some(ack)=ack { healthy.send(Message::Binary(ack.into())).await.unwrap(); }
                },
            }
        }
    }).await.expect("expired subscription must wake its socket");
    healthy.send(Message::Ping(vec![42].into())).await.unwrap();
    timeout(Duration::from_secs(2),async {
        loop {
            match healthy.next().await {
                Some(Ok(Message::Pong(bytes))) if bytes.as_ref()==[42] => break,
                Some(Ok(Message::Binary(_))) => {},
                other => panic!("healthy session interrupted: {other:?}"),
            }
        }
    }).await.unwrap();
    let mut fresh=connect(&server,room,91).await;
    assert!(matches!(fresh.next().await,Some(Ok(Message::Binary(_)))));
    server.shutdown().await;
}

#[tokio::test]
async fn map_resume_requires_a_live_map_or_relay_route() {
    use infinite_client::battle::RedirectNotice;
    use infinite_cluster::{ChannelId, MapEntryRoute, MapId, NodeCapacity};
    use infinite_server::cluster_edge::HybridEdgeNode;
    let srv = node().await;
    srv.register_pack_toml("review", PACK).unwrap();
    let issuer = HybridEdgeNode::new(NodeId(1), NodeCapacity::standard_2c_5m(), SECRET, 0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    for (lease_id, backing) in [(81, None), (82, Some("review"))] {
        srv.install_gateway_lease(lease(lease_id, 1, true), backing, 0).unwrap();
        for authority in [NodeId(1), NodeId(2)] {
            let route = MapEntryRoute { map_id: MapId(70), channel_id: ChannelId(1), map_epoch: 1,
                authority_node: authority, ingress_gateway_node: NodeId(1),
                ws_endpoint: srv.ws_endpoint().into(), via_vpc_overflow_relay: authority != NodeId(1) };
            let notice = issuer.issue_map_cutover_redirect(7, lease_id, &route, now, 60_000);
            let hello = RedirectNotice::MapCutover(notice).build_resume_hello(7, lease_id);
            let (mut ws, _) = client_async(srv.ws_endpoint(), TcpStream::connect(srv.local_addr()).await.unwrap()).await.unwrap();
            ws.send(Message::Binary(hello.encode().to_vec().into())).await.unwrap();
            assert!(matches!(timeout(Duration::from_secs(1), ws.next()).await, Ok(Some(Ok(Message::Close(_))))));
            assert_eq!(srv.sample_heartbeat(srv.now_ms()).active_gateway_conns, 0);
        }
    }
    srv.shutdown().await;
}

#[test]
fn future_movement_revision_retires_the_session() {
    let (mut room, token, _rx) = movement_room(true);
    let revision = room.runtime().movement().view(token.id).unwrap().motion_revision;
    room.session_inbound_sender().try_send((token, east(token, 1, revision + 1))).unwrap();
    room.step_tick(1, 50, 65536).unwrap();
    assert_eq!(room.player_count(), 0);
    assert!(!room.detach_session(token).unwrap());
}
