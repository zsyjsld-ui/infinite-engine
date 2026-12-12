//! A disposable edge and real local clients. No game packages, saved state,
//! external addresses or production credentials are used for the workload.
use super::percentile;
use futures_util::{SinkExt, StreamExt};
use infinite_client::battle::BattleClient;
use infinite_cluster::{ChannelId, MapId, NodeCapacity, NodeId, WorkloadDemand};
use infinite_core::{CollisionMap, EntityId, GridPosition};
use infinite_protocol::asset::MapAsset;
use infinite_runtime::{BattleInput, BattleRuntime, Input};
use infinite_server::{
    CapacityReport, TickHealth, UnifiedEdgeConfig, UnifiedEdgeHost, WorldShardSpec,
    battle_application::{BattleApplication, OwnerProjection},
    cluster_edge::HostedWorldMapShard,
};
use std::{
    num::{NonZeroU32, NonZeroUsize},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{net::TcpStream, task::JoinSet, time::{interval, sleep_until, timeout, MissedTickBehavior}};
use tokio_tungstenite::{client_async, tungstenite::Message};

const MAPS: usize = 4;
type Times = Arc<Mutex<Vec<Instant>>>;

fn point(account: u64) -> GridPosition {
    let slot = (account - 1) as i32 / MAPS as i32;
    GridPosition { x: 5000 + (slot % 8) * 500, y: 5000 + (slot / 8) * 500 }
}

struct Scene(Option<Times>);

impl BattleApplication for Scene {
    fn preferred_spawn_position(&self, account: u64) -> Option<GridPosition> {
        Some(point(account))
    }
    fn can_spawn(&self, _: usize) -> bool { true }
    fn born(&mut self, _: &[EntityId]) -> Result<(), String> { Ok(()) }
    fn joined(&mut self, _: u64, _: EntityId) -> Result<(), String> { Ok(()) }
    fn projections(&self) -> &[OwnerProjection] { &[] }
    fn observe(&mut self, _: &BattleRuntime) -> Result<(), String> {
        if let Some(times) = &self.0 {
            times.lock().unwrap().push(Instant::now());
        }
        Ok(())
    }
}

fn asset() -> MapAsset {
    let n = |v| NonZeroU32::new(v).unwrap();
    MapAsset {
        map: CollisionMap::new(GridPosition::default(), n(48), n(48), n(256)).unwrap(),
        hash: [0x31; 32],
    }
}

pub struct Trial {
    pub workers: usize,
    pub tick: TickHealth,
    pub assessment: CapacityReport,
    pub frame_p99_us: u64,
    pub ack_p95_us: u64,
    pub commands: usize,
}

fn network_error(e: impl std::fmt::Display) -> String {
    format!("回环客户端通信失败，{e}")
}

async fn player(
    addr: std::net::SocketAddr,
    account: u64,
    ticket: Vec<u8>,
    start: Instant,
    mut stop: tokio::sync::watch::Receiver<()>,
) -> Result<Vec<u64>, String> {
    let tcp = TcpStream::connect(addr).await.map_err(network_error)?;
    tcp.set_nodelay(true).map_err(network_error)?;
    let (mut ws, _) = client_async(format!("ws://{addr}/ws"), tcp).await.map_err(network_error)?;
    ws.send(Message::Binary(ticket.into())).await.map_err(network_error)?;
    let mut client = BattleClient::new(asset());
    let mut seq = 0;
    let mut welcomed = false;
    let mut pending: Option<Instant> = None;
    let mut latencies = Vec::new();
    let mut cadence = interval(Duration::from_millis(500));
    cadence.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = cadence.tick(), if pending.is_none() && client.movement().authority().is_some() => {
                seq += 1;
                let mut goal = point(account);
                goal.x += if (seq + account) % 2 == 0 { 1300 } else { -1300 };
                let cmd = client.command(seq, BattleInput::Move(Input::Goal(goal)))
                    .map_err(|e| format!("无法生成移动输入 {e:?}"))?;
                client.commit(&cmd, start.elapsed().as_micros() as u64)
                    .map_err(|e| format!("本地移动预测失败 {e:?}"))?;
                pending = Some(Instant::now());
                ws.send(Message::Binary(cmd.into())).await.map_err(network_error)?;
            }
            msg = ws.next() => {
                let Some(Ok(Message::Binary(data))) = msg else {
                    return Err("模拟会话提前关闭".into());
                };
                let now = start.elapsed().as_micros() as u64;
                let ack = if !welcomed {
                    welcomed = true;
                    client.receive(&data, now).map_err(|e| format!("进入场景失败 {e:?}"))?;
                    None
                } else {
                    client.receive_coalesced(&data, now)
                        .map_err(|e| format!("状态同步失败 {e:?}"))?.1
                };
                if client.movement().authority().is_some_and(|s| s.processed_seq == seq) {
                    if let Some(sent) = pending.take() {
                        if sent.duration_since(start) >= Duration::from_secs(1) {
                            latencies.push(sent.elapsed().as_micros() as u64);
                        }
                    }
                }
                if let Some(ack) = ack {
                    ws.send(Message::Binary(ack.into())).await.map_err(network_error)?;
                }
            }
        }
    }
    if latencies.is_empty() {
        return Err("未收到移动确认，无法评估".into());
    }
    Ok(latencies)
}

async fn exercise(
    host: &UnifiedEdgeHost,
    players: usize,
    seconds: u64,
    workers: usize,
) -> Result<Trial, String> {
    let times = Arc::new(Mutex::new(Vec::new()));
    for i in 0..MAPS {
        let count = players.div_ceil(MAPS) as u16;
        host.mount_application_world_shard(
            HostedWorldMapShard {
                map_id: MapId(i as u32 + 1),
                channel_id: ChannelId::PRIMARY,
                map_epoch: 1,
                demand: WorkloadDemand::dedicated_open_world_map(count, 0, count),
            },
            WorldShardSpec::new(asset()),
            Box::new(Scene((i == 0).then(|| times.clone()))),
        )?;
    }
    let start = Instant::now();
    let end = start + Duration::from_secs(seconds);
    let mut tasks = JoinSet::new();
    let (stop, _) = tokio::sync::watch::channel(());
    for i in 0..players {
        let id = i as u64 + 1;
        let grant = host.issue_direct_map_entry_session(
            id, id + 1000, MapId((i % MAPS) as u32 + 1), ChannelId::PRIMARY, 60_000,
        )?;
        tasks.spawn(player(host.local_addr(), id, grant.token_bytes, start, stop.subscribe()));
    }
    tokio::select! {
        _ = sleep_until(end.into()) => {}
        Some(task) = tasks.join_next() => {
            task.map_err(|_| "客户端任务异常")??;
            return Err("模拟会话提前结束".into());
        }
    }
    // Capture the loaded host before releasing any clients. A single turn
    // during teardown would otherwise depress the final window's population.
    let assessment = host.capacity_report().ok_or("持续样本不足，请延长体检时间或检查主机调度")?;
    if assessment.estimate.players as usize != players {
        return Err(format!("最近窗口只有 {} 人，预期 {players} 人，请延长测量或降低人数", assessment.estimate.players));
    }
    let tick = host.tick_health();
    let mut frames: Vec<_> = times.lock().unwrap().windows(2)
        .filter(|pair| pair[0] >= start + Duration::from_secs(1))
        .map(|pair| pair[1].duration_since(pair[0]).as_micros() as u64).collect();
    stop.send_replace(());
    let mut delays = Vec::new();
    while let Some(task) = tasks.join_next().await {
        delays.extend(task.map_err(|_| "客户端任务异常")??);
    }
    if frames.len() < 20 || !host.shard_failures().is_empty() {
        return Err("分片执行异常或有效帧不足".into());
    }
    Ok(Trial {
        workers,
        tick,
        assessment,
        frame_p99_us: percentile(&mut frames, 99).unwrap(),
        ack_p95_us: percentile(&mut delays, 95).unwrap(),
        commands: delays.len(),
    })
}

pub async fn run(capacity: NodeCapacity, workers: usize, players: usize, seconds: u64) -> Result<Trial, String> {
    let mut random = [0u8; 32];
    getrandom::fill(&mut random).map_err(|_| "无法创建临时会话")?;
    let mut cfg = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), random);
    cfg.worker_threads = NonZeroUsize::new(workers).unwrap();
    cfg.capacity = capacity;
    let host = UnifiedEdgeHost::start(cfg).await?;
    host.set_capacity_logging(false);
    host.set_bandwidth_logging(false);
    let outcome = timeout(Duration::from_secs(seconds + 5), exercise(&host, players, seconds, workers)).await;
    host.shutdown().await;
    outcome.map_err(|_| "模拟运行超时")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn final_window_contains_every_client_before_teardown() {
        let t = run(NodeCapacity::default(), 2, 16, 7).await.unwrap();
        assert_eq!(t.assessment.estimate.players, 16);
        assert!(t.commands >= 16);
        assert!(t.frame_p99_us > 0);
    }
}
