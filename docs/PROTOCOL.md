# 网络协议与地图格式

引擎协议的定宽整数字段采用小端序。WebSocket 二进制帧或 WebTransport 流与数据报承载显式编解码的协议包。建议直接使用 `infinite-protocol` 的编解码函数。

## 核心通道概览

- **移动通道（`NM02` / `NM04`）**：携带会话纪元、输入序号、方向向量/点击目标/租约心跳，服务端返回权威位置、路线游标与基于 ACK 历史的变长差分帧。
- **战斗与私有增量通道（`NB01` / `NA01` / `IB01`）**：`NB01` 承载非打断主动施法、蓄力与紧凑自状态；`NA01` 承载应用层定长/变长业务请求与回执；`IB01` 提供可靠私有状态增量流。
- **视野复制、合包与动态地形（`IS\x03` / `ITB2` / `IACK` / `IM\x01`）**：`IS\x03` 支持 24-bit 紧凑微移步与双环 LOD；`ITB2` 在同帧内合并多通道载荷共享流头；`IACK` 聚合确认；`IM\x01` 广播动态建塔/破坏地形差分供客户端预测热更新。
  - 每个 `IM\x01` 分片最多包含 16,384 次修改。同一地形版本可以分多片有序送达，接收端须逐片处理。单片内同一格被多次修改时以最后一次为准。发送方按行、列顺序发送不同格子的最终状态可省去接收端排序。
- **边缘守护与集群切线（`ISG1` / `NC01` / `NF01` / `IVPC`）**：`ISG1` 承载边缘流加密与操作码置换；`NC01`/`NF01` 处理跨节点无缝切图票据与公证结算单；`IVPC` 为内网多路复用中继帧。

详细帧布局与严格校验约束见 `crates/infinite-protocol/src/`。

## 可选的 ITB2 记录压缩

`UnifiedEdgeHost` 默认按连接协商，在发往客户端的最后一跳自动选择压缩。浏览器同时更新 `battle-client.mjs` 和 WASM 后，按原流程发送 `packet.ack` 即可。旧客户端、旧 WASM 以及未声明能力的连接继续使用原格式。内置 VPC 中继在公网出口独立处理声明和压缩，权威节点无需了解中继下游的客户端版本。

**接入与兼容性**

- 多人边缘服通过票据、跨服通行证或重定向接入。收到并验证单独的 `NB01` Welcome 后，原生 Rust 客户端将 `BattleClient::edge_packed_records_ack()` 返回的字节按普通可靠帧封装发送一次。重连或切线后重新声明。使用 32 字节令牌的独立宿主不发送这条消息。
- 声明共 22 字节，依次是 `IACK`、独立标志 `0x20`、版本 `0x01`、小端 `u64` 会话纪元和小端 `u64` 视野流 ID。禁止与数据确认位合并。旧版多人分片忽略该独立标志。新版边缘服仅接受当前可靠连接上与 Welcome 完全匹配的声明，重复声明不重复计数。声明不推进任何数据序号。客户端始终兼容两种编码，服务端可以逐包切换。
- 若在边缘服之后还有自行解析 ITB2 的旧代理，请在接入客户端前调用 `host.set_adaptive_packing(false)`。原有 `BattleApplication::supports_packed_records(account, token)` 默认返回 `false`，建议保留默认值。显式返回 `true` 并设置 `set_worker_coalesce(true)` 会在工作线程提前压缩，绕过自动策略，须自行确认整条链路的兼容性。

**何时压缩**

- 节点每 500 ms 估计一次未压缩需求，将已节省的正文计回。需求达到当前出口目标的 80%、出口饱和或移动更新降频时开始尝试压缩。至少保持 3 秒，压力解除且需求降至目标的 60% 以下时恢复。出口目标跟随共享额度变化。
- 单个连接有至少 4 个包排队、一次可靠批次处理与发送耗时达到 50 ms，或 QUIC 数据报发送失败、因确认不足回退到可靠流时，该连接单独尝试压缩 3 秒。WebTransport 先分离通道，再编码。战斗事件仍走可靠流。
- 调度迟到半个周期或上一轮耗时达到周期的 85% 时暂停自动压缩。模拟保护期间耗时门槛降至 40%。连续 1 秒没有触发暂停后才可恢复。强制压缩的工作线程不受此开关影响。
- `host.packing_stats()` 提供自动开关、累计协商连接数、实际压缩批次数、节省的正文字节、节点出口压力与 CPU 暂停状态。节省量在编码时计数，不含重传、封装和工作线程已压缩的记录。应结合 `host.egress_health()` 与带宽告警判断真实出口余量。

启用后只处理 ITB2 标签 1 到 4 的移动、战斗和组件子帧。每个子帧单独选择编码，保留顺序、完整数值与原确认语义。私有增量、命令回执与自身状态不使用此压缩。长度在 128 到 16,384 字节的正文才尝试压缩，无法缩小时保留原正文。

子帧标签最高位表示压缩。原正文长度字段仍表示还原后的长度。其后一个小端 `u16` 的低 15 位给出编码数据字节数，最高位选择固定前缀码或按字节间距预测的连续记录。前缀码低位在先，尾部补零。预测只引用本子帧已还原的内容。解码同时限制正文和展开后的合包大小。完整编码与边界测试见 [packed.rs](../crates/infinite-protocol/src/bundle/packed.rs)。

## 版本与移动同步

- `NB01` 的 40 字节移动指令在偏移 `25..27`（右端不含）写入 `stamp16`，值为估算服务端毫秒数模 60,000 再加一。零表示无时间戳。`KeepAlive` 不带时间戳。服务端按 50 ms 的模拟步长核算移动额度，初始 95 ms，空闲时逐步积累至 950 ms。重连更新控制纪元时保留剩余额度。
- `NM04` 的 116 字节状态头在 `64..68` 保存移动修订号，在 `68..72` 保存 `catchup_backlog_us`，上限 2,500,000 µs。旧接收端可能拒绝非零保留字段。建议同批部署服务端、WASM 和 JS。
- `BattleWorldShard` 开启移动追赶和最多 16 包的可靠视野窗口。直接使用 `MovementRuntime` 时可通过 `set_catchup_enabled` 配置。自定义接收端使用 `Replica::new_windowed` 接收连续增量与累计确认。
- 数据报模式在首个视野包发出前启用。初始完整快照走可靠流，随后的增量引用已确认的基线或可靠快照。即使最新位置恰好回到基线，仍需发送一次更新来撤销未确认的位移。确认长期中断时，发送端在 32 份基线的保留窗口耗尽前用可靠快照重新建立基线。数据报模式下，`IS` v2 和 v3 接收端将同一流中序号为正且严格早于当前序号的迟到重置包视为重复包，返回最新累计确认。不同流的包、与当前序号内容冲突的重置包仍会被拒绝。

## 共享主机与多节点部署

`MultiRoomEdgeServer`（`UnifiedEdgeHost`）在本机测量定时器迟到量和整轮工作耗时。默认 50 ms 一步，迟到至少半步或工作耗时达到周期的 85% 会累计压力。连续三轮异常即可进入保护。负载下降、累计压力清零且至少 5 秒没有异常后恢复。该指标无法区分虚拟机调度延迟、锁等待和模拟计算过重。

- **单节点** 每次唤醒最多推进两步。只有上一轮和本轮首步都用时不足周期的 40%，距离下一截止时间也足够远时，才尝试多补一步。过久的停顿会丢弃额外的补帧请求，模拟可能暂时慢于墙钟。网络时间戳仍跟随节点单调时钟。保护期间停止补帧，启用双环 LOD 的战斗分片将外围纯坐标更新间隔加倍，默认从 4 步变为 8 步。近处移动、进出视野、瞬移、战斗事件与结算继续按原规则处理。
- **多节点** 宿主为每个节点注册一致的 `NodeCapacity`，定期将 `host.sample_heartbeat(host.now_ms())` 编码并经受信任的控制链路送到调度器。建议从每秒一次开始。调度器用自己的单调时钟调用 `director.ingest_heartbeat_at(hb, received_ms)` 和 `director.expire_stale_nodes(now_ms)`。节点时钟仅用于对该节点的心跳排序，重启后须重新注册。不同节点共用同一时间基准时可沿用 `ingest_heartbeat`。
- **放置与路由** 保护期间，46 字节 `NC01` 心跳将 CPU 预留提高到整机容量。调度器取本地租约与上报预留的较大值，暂停新增负载，下一份健康心跳可解除限制。没有足够容量时返回调度失败，宿主可排队重试。已有地图自动选线和中继优先选择健康节点，保留可用且未满的指定队伍线路。唯一权威地图仍由原节点模拟。已建立的连接不会因压力信号被强制迁移。
- **安全退服** 接入心跳的节点退服时，宿主将 `DrainDirectiveWire` 送达节点并继续发送心跳。调度器须等本地租约清空，且节点上报 `ReadyToTerminate`、房间数和网关连接数均为零，才会标记为可关闭。房间结束后仍需确认待处理的结算。单独一条活跃心跳不能重新启用已退服或过期的节点，重新接入需显式注册。
- **观测** `host.tick_health()` 提供当前保护状态、累计错过的截止时间数、补回步数、保护次数、最近迟到毫秒数和工作微秒数。心跳中的 CPU 估算来自各分片耗时之和，可能包含等待时间。排查时可以对照主机 CPU 限流、调度等待及出口带宽指标。

## 可选的 WebTransport 网关

启用 Cargo 功能 `infinite-server/webtransport` 后，设置 `MultiRoomEdgeConfig.webtransport_bind_addr = Some(udp_addr)`，再启动 `MultiRoomEdgeServer`。默认配置不绑定 UDP。可通过 `webtransport_addr()`、`webtransport_endpoint()`、`webtransport_cert_hash_sha256()` 取得地址、端点和指纹。通配监听地址需由宿主转换成客户端可达的 URL。

网关每次启动都会生成新的 P-256 自签证书，约 10 天后到期。宿主需通过受信任的准入通道分发当前的 32 字节指纹。此实现没有证书自动轮换。跨节点中继保留可靠的下行增量，切换端点时由宿主重新获取连接信息和一次性票据。

| 传输方式 | 载荷与顺序 |
|---|---|
| WebSocket 或 QUIC 双向流 | 准入、每次建立会话后的首份自身状态、完整视野快照、战斗事件、应用请求和切换通知。双向流给每帧加 4 字节小端长度前缀。启用守护时使用顺序信封 `ISG1`。 |
| QUIC 数据报 | 移动输入、常规后续自身状态、非重置视野增量和对应 ACK。守护信封 `ISD1` 有独立计数器和 64 包重放窗口。过大的下行帧转入可靠流。 |

每次 WebTransport 接入或重连时，首份自身状态与欢迎消息使用同一可靠流，即使与移动增量合包也会拆分发送。后续自身状态与上一次的发送决策间隔达到 150 ms 时，该批消息整体走可靠流，避免再丢一份状态或为同一批移动额外发送一个包。下一批若恢复正常间隔，仍按数据报路径健康状况选择传输方式。首份自身状态和因间隔过长而走可靠流的批次不计入数据报探测或回退次数。WebSocket 始终通过可靠连接传输全部消息。

### 弱网自动回退

参考应用的战斗场景读取 `/session` 的 `ws`、`token` 和可选 `wireBootstrap`。要启用自动回退，宿主还需在同一响应提供 `wt`（HTTPS 端点）及 `wtCertHashSha256`（32 字节证书指纹的标准 Base64）。公网应使用 HTTPS 和 WSS。仅提供 WS、指纹格式无效或浏览器缺少 WebTransport 时直接使用 WebSocket。定向切图仍使用票据指定的 WS 端点。

| 观察到的情况 | 自动处理 |
|---|---|
| 单个会话发出至少 3 批移动数据报，首批发出后至少 1.2 秒没有新的移动确认，或 3 秒窗口内至少发送 24 批且确认进展少于 20% | 后续移动批次在封包前转入 QUIC 可靠流。8 秒后尝试一批正常数据，探测失败则加倍等待，最长 60 秒。仅统计数据报上的进展。该比率不能直接换算为线路丢包率。 |
| 移动输入持续更新但约 1 秒无确认，或尾包重试失败 | 客户端先用可靠流发送移动，8 秒后允许重新尝试数据报。不同通道独立封包，保留输入顺序。 |
| WT 握手等待 3 秒、打开后等待首个权威状态 5 秒，或就绪后连续 4 秒没有可靠流时钟响应 | 关闭本次会话，加入 150–499 ms 的随机延迟，再向宿主申请新票据并通过 WebSocket 重连。原 WT 端点按来源冷却 60 秒，后续新会话可再试。后台标签页及系统休眠后重置等待窗口。 |

可靠 QUIC 流仍使用 UDP。整条 UDP 路径不可用时需要可达的 TCP 端点和能重新签发票据的宿主，切换期间会短暂停顿。服务端 `host.motion_stream_fallbacks()` 统计因数据报反馈异常而转到流的批次数，参考应用的 `infiniteDiagnostics()` 提供 `transport` 和 `metrics.webSocketFallbacks`。

自定义宿主可参考 `web/app.mjs`，跨重连保留一个 `AdaptiveTransport` 实例。每次取得新凭据后用 `policy.open(session)` 创建连接，在握手前调用 `client.setDatagramMode(Boolean(socket.isWebTransport))`，成功解码后调用 `policy.observe(socket, update, client.ready, isDatagram)`，并每 500 ms 用可靠流发送时钟请求。关闭时停止定时器并执行 `client.disconnect()`，若 `socket.retryViaWebSocket` 为真，重新申请会话再调用 `open`。切勿重放旧票据或已封装的输入。

### 直接使用底层连接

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

## 移动指令的弱网重发

浏览器通过 WebTransport 发送移动指令后，若最新一条移动仍未收到确认，会在三次数据报重试后通过可靠流补发。定时器按期运行时约需 310 到 365 毫秒。已排入可靠流的指令在确认前会约束后续指令的发送顺序。长往返时延可能增加可靠流的副本数量。连续静默和传输层拒发仍可触发 8 秒的可靠流优先期。更早到来的新方向或停止指令仍会覆盖尚未补发的旧移动。
