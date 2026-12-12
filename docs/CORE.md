# 模块与运行时边界

`World` 由单一所有者修改，实体使用槽号/代际，位置与高频状态按连续列保存。默认 50ms 整数 tick 与 `1/16` 世界像素；网络显式编码，不发送 Rust 内存布局。

- **`infinite-core`**：正方格/交错行地图、整数碰撞、动态障碍批量热重算与 8 槽位共享目标流场（`SharedGoals`）、可恢复预算寻路、移动、生命/战斗/护盾/弹道/属性/效果/AI、L1 世代空间桶、增量同步（`IS\x03` 紧凑微移步）与总工作预算。
- **`infinite-runtime`**：`MovementRuntime` 处理方向向量余数、路线规划、纪元与租约；`BattleRuntime` 统一调度技能冷却/前摇/蓄力/弹道飞行/状态控制（含硬化/减速/持续伤害）、组件同步、NPC 生命周期与活跃区域休眠。
- **`infinite-guard` & `infinite-cluster`**：`infinite-guard` 提供会话流加密（`ISG1`）与客户端模拟见证；`infinite-cluster` 提供零外部依赖的声明式 `.toml` 玩法包/地图包解析、连通预检、二维 `(CPU, 带宽)` 调度画像与大世界分片拓扑控制。
- **`infinite-server`**：`MultiWorldWorkerPool` 负责有界多核分片调度与空图零唤醒休眠；`UnifiedEdgeHost` 提供单端口 HTTP/1.1 + WebSocket 多路复用、静态文件流式服务、`.toml` 玩法包按需挂载与 `BattleApplication` 应用层插件接口。
- **`infinite-client`**：共享 Rust 移动/战斗预测状态机，可编译为 `wasm32-unknown-unknown` 并配合 `crates/infinite-client/web/` 下的 WebGL2 渲染器、调色板 LUT 染色与 `WorldInteraction` 扩展挂载应用 UI。

应用层通过 `BattleApplication`、`WorldInteraction` 及数据配置注入具体玩法规则，不在通用引擎内维护第二份权威状态或硬编码具体游戏内容。

## 密集场景的工作预算

活跃 AI 耗尽访问名额且存在待唤醒目标时，下一次非零预算的调用会优先尝试一项唤醒任务。该任务仍计入访问和查询预算。目标快照仅在同一世界且目标版本不变时复用，应用层的目标筛选仍逐次执行。

动态障碍重算遵守 `NavigationConfig::queue_capacity`。受影响的自主移动单位在队列已满时会停下并返回 `MovementStatus::Blocked`，应用可稍后重新申请路线。大型队列按起点和目标统计搜索进度，处理顺序仍由原队列决定。

`SpatialFrame::capture_adaptive` 会根据上次采集以来的移动日志写入数选择增量或全量更新。实体增删、切换世界或日志缺失时执行全量采集。战斗帧每次都会重新读取生命和攻击前摇，静止单位同样能同步这些变化。

## 集群心跳与结算积压

独立机器的时钟起点可能不同。调度器收到心跳后用 `ingest_heartbeat_at` 记录本机接收时间，并给调度、迁移和 `expire_stale_nodes` 传入同一个单调时钟的毫秒值。放置和迁移会跳过超时节点，包括手动指定的优先节点。仍需定期执行过期扫描并处理返回的节点列表。重新注册会清空旧采样，已有租约需核对后再释放。调度器会把心跳中的预留出口带宽和采样后的新增资源需求计入容量。

`HybridEdgeNode` 和 `UnifiedEdgeHost` 默认允许在玩房间与待确认结算合计占用 1,024 个房间名额。通过 `set_settlement_room_limit` 调整上限，通过 `settlement_backlog` 分别查看在玩、本地待确认和跨服待确认的数量。达到上限时暂停接受新比赛并在心跳中上报满额 CPU 预留。已在运行的房间可以正常结束，既有回执可以重取。确认持久化后调用相应的 `acknowledge_*` 方法释放名额。

该上限按房间计数，单个房间的玩家数与奖励数据量需由应用控制。边缘节点尚未确认的回执保留在内存里。需要跨进程恢复时，宿主应将结算数据写入持久化存储并按租约及代次核对。
