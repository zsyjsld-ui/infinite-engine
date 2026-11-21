# 持久化与崩溃恢复

`infinite-store` 提供二进制 WAL 事务日志、提交边界、校验和、后台有界交接、组提交及检查点恢复：

- **`GroupCommitCoordinator`**：合并同微批无冲突事务为单次 `fsync`，冲突键自动切批，队列满时保序回退。
- **`AutoCheckpointPolicy`**：按 `.txn` 文件数或日志体积高水位触发非阻塞后台快照与旧日志裁剪，避免长时间运行后目录膨胀。
- **`SharedJournalHub` & `DurableSovereignLedger`**（位于 `infinite-server`）：支持多世界分片共享单 WAL 组提交与跨服公证单（`NF01`）防重放核销。

~~~sh
cargo run -p infinite-store --example journal
cargo run -p infinite-store --example background
~~~

示例与测试使用本地被 Git 忽略的临时目录，`fault-injection` 特性默认关闭。正式玩家存档、密钥与迁移策略由应用层负责。
