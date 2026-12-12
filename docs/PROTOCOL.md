# 网络协议与地图格式

引擎协议的定宽整数字段采用小端序。WebSocket 二进制帧或 WebTransport 流与数据报承载显式编解码的协议包。建议直接使用 `infinite-protocol` 的编解码函数。

## 核心通道概览

- **移动通道（`NM02` / `NM04`）**：携带会话纪元、输入序号、方向向量/点击目标/租约心跳，服务端返回权威位置、路线游标与基于 ACK 历史的变长差分帧。
- **战斗与私有增量通道（`NB01` / `NA01` / `IB01`）**：`NB01` 承载非打断主动施法、蓄力与紧凑自状态；`NA01` 承载应用层定长/变长业务请求与回执；`IB01` 提供可靠私有状态增量流。
- **视野复制、合包与动态地形（`IS\x03` / `ITB2` / `IACK` / `IM\x01`）**：`IS\x03` 支持 24-bit 紧凑微移步与双环 LOD；`ITB2` 在同帧内合并多通道载荷共享流头；`IACK` 聚合确认；`IM\x01` 广播动态建塔/破坏地形差分供客户端预测热更新。
- **边缘守护与集群切线（`ISG1` / `NC01` / `NF01` / `IVPC`）**：`ISG1` 承载边缘流加密与操作码置换；`NC01`/`NF01` 处理跨节点无缝切图票据与公证结算单；`IVPC` 为内网多路复用中继帧。

详细帧布局与严格校验约束见 `crates/infinite-protocol/src/`。

## 版本与移动同步

- `NB01` 的 40 字节移动指令在偏移 `25..27`（右端不含）写入 `stamp16`，值为估算服务端毫秒数模 60,000 再加一。零表示无时间戳。`KeepAlive` 不带时间戳。服务端按 50 ms 的模拟步长核算移动额度，初始 95 ms，空闲时逐步积累至 950 ms。重连更新控制纪元时保留剩余额度。
- `NM04` 的 116 字节状态头在 `64..68` 保存移动修订号，在 `68..72` 保存 `catchup_backlog_us`，上限 2,500,000 µs。旧接收端可能拒绝非零保留字段。建议同批部署服务端、WASM 和 JS。
- `BattleWorldShard` 开启移动追赶和最多 16 包的可靠视野窗口。直接使用 `MovementRuntime` 时可通过 `set_catchup_enabled` 配置。自定义接收端使用 `Replica::new_windowed` 接收连续增量与累计确认。
- 数据报模式在首个视野包发出前启用。初始完整快照走可靠流，随后的增量引用已确认的基线或可靠快照。即使最新位置恰好回到基线，仍需发送一次更新来撤销未确认的位移。确认长期中断时，发送端在 32 份基线的保留窗口耗尽前用可靠快照重新建立基线。

## 可选的 WebTransport 网关

启用 Cargo 功能 `infinite-server/webtransport` 后，设置 `MultiRoomEdgeConfig.webtransport_bind_addr = Some(udp_addr)`，再启动 `MultiRoomEdgeServer`。默认配置不绑定 UDP。可通过 `webtransport_addr()`、`webtransport_endpoint()`、`webtransport_cert_hash_sha256()` 取得地址、端点和指纹。通配监听地址需由宿主转换成客户端可达的 URL。

网关每次启动都会生成新的 P-256 自签证书，约 10 天后到期。宿主需通过受信任的准入通道分发当前的 32 字节指纹。此实现没有证书自动轮换。跨节点中继保留可靠的下行增量，切换端点时由宿主重新获取连接信息和一次性票据。

| 传输方式 | 载荷与顺序 |
|---|---|
| WebSocket 或 QUIC 双向流 | 准入、完整视野快照、战斗事件、应用请求和切换通知。双向流给每帧加 4 字节小端长度前缀。启用守护时使用顺序信封 `ISG1`。 |
| QUIC 数据报 | 移动输入、自身状态、非重置视野增量和对应 ACK。守护信封 `ISD1` 有独立计数器和 64 包重放窗口。过大的下行帧转入可靠流。 |

浏览器可从 `crates/infinite-client/web/battle-client.mjs` 导入 `NativeBattleClient` 和 `connectWebTransportSocket`。以下片段假设宿主已加载地图、创建 `client`、配置会话，并取得当前的 `url`、`pin` 和 `ticket`。时间单位为微秒。

~~~js
const socket = connectWebTransportSocket(url, pin);
if (!socket) throw new Error('WebTransport unavailable');
client.setDatagramMode(true);
let clockTimer;
socket.addEventListener('close', () => clearInterval(clockTimer));
socket.addEventListener('open', () => socket.send(client.hello(ticket)));
socket.addEventListener('message', ({ data, isDatagram }) => {
  const now = Math.round(performance.now() * 1000);
  const update = client.receive(new Uint8Array(data), now, { isDatagram });
  if (update?.ack) {
    if (update.ackUnreliable) socket.sendUnreliable(update.ack);
    else socket.send(update.ack);
  }
  if (client.ready && !clockTimer) {
    const ping = () => socket.send(client.ping(Math.round(performance.now() * 1000)));
    ping();
    clockTimer = setInterval(ping, 500);
  }
});
~~~

宿主负责处理 `error` 和 `close`，并在回退到 WebSocket 前重新申请一次性票据、重置会话和关闭数据报模式。正常渲染循环持续调用 `client.sample(nowUs)` 更新已确认序号。移动尾包会自动重试，连续的战斗命令按可靠流次序发送。异常标签供宿主审查，账号存储和处置策略由宿主决定。

## `IMAP` 地图格式

`IMAP` 文件包含 32 字节头与逐格 1-bit 阻挡位图（低位优先）：魔数 `IMAP`、版本号（`v1` / `v1.3`）、网格几何模式、宽高、列宽/行高及原点坐标，最多支持 `1,048,576` 格；实际几何合法性由 `MapAsset::decode` 验证。
