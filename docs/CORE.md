# 模块与运行时边界

`World` 由单一所有者修改，实体使用槽号/代际，位置与高频状态按连续列保存。默认 50ms 整数 tick 与 `1/16` 世界像素；网络显式编码，不发送 Rust 内存布局。

- **`infinite-core`**：正方格/交错行地图、整数碰撞、动态障碍批量热重算与 8 槽位共享目标流场（`SharedGoals`）、可恢复预算寻路、移动、生命/战斗/护盾/弹道/属性/效果/AI、L1 世代空间桶、增量同步（`IS\x03` 紧凑微移步）与总工作预算。
- **`infinite-runtime`**：`MovementRuntime` 处理方向向量余数、路线规划、纪元与租约；`BattleRuntime` 统一调度技能冷却/前摇/蓄力/弹道飞行/状态控制（含硬化/减速/持续伤害）、组件同步、NPC 生命周期与活跃区域休眠。
- **`infinite-guard` & `infinite-cluster`**：`infinite-guard` 提供会话流加密（`ISG1`）与客户端模拟见证；`infinite-cluster` 提供零外部依赖的声明式 `.toml` 玩法包/地图包解析、连通预检、二维 `(CPU, 带宽)` 调度画像与大世界分片拓扑控制。
- **`infinite-server`**：`MultiWorldWorkerPool` 负责有界多核分片调度与空图零唤醒休眠；`UnifiedEdgeHost` 提供单端口 HTTP/1.1 + WebSocket 多路复用、静态文件流式服务、`.toml` 玩法包按需挂载与 `BattleApplication` 应用层插件接口。
- **`infinite-client`**：共享 Rust 移动/战斗预测状态机，可编译为 `wasm32-unknown-unknown` 并配合 `crates/infinite-client/web/` 下的 WebGL2 渲染器、调色板 LUT 染色与 `WorldInteraction` 扩展挂载应用 UI。

应用层通过 `BattleApplication`、`WorldInteraction` 及数据配置注入具体玩法规则，不在通用引擎内维护第二份权威状态或硬编码具体游戏内容。
