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

## 共享日志的接收与关闭

`SharedStoreClient::stage` 与 `GroupCommitCoordinator::stage_for_service` 会检查单条记录、事务记录数、编码大小和后台预留内存。遇到 `StageError::Oversize` 应调整数据或容量，遇到 `StageError::Closed` 应停止向该服务提交。队列暂满时可在消费回执后重试。直接调用独立协调器的 `stage` 不会检查尚未绑定的服务限制。

`SharedJournalHub::shutdown` 会停止接收新事务和检查点，排空已接收的批次，等待后台线程结束。请在逻辑帧之外调用。临时背压可能延长等待时间，无法提交的批次会返回 `ServiceError::Submission`。调用方需要保留客户端句柄，关闭后通过 `poll_outcomes` 逐笔确认提交结果。最后一个客户端句柄释放时会丢弃未读回执，已接收的写入仍由共享日志处理。

## 暂停、退出与重新接管

`Journal::open_with_lease_recovery` 适用于单机本地文件系统。Windows 写入句柄禁止其他进程删除锁文件，Unix 通过 `fs2` 对日志目录持有独占锁。写入进程即使长时间暂停也保留所有权。进程退出后，恢复端仍需等锁标记过期并验证标记未变化，随后重新竞争独占打开。普通 `Journal::open` 不会主动回收旧标记。

升级时请先停止旧版写入进程，避免不同版本同时接管同一目录。离线构建 Unix 版本需要预缓存锁文件中的 `fs2` 依赖。跨主机共享卷、多副本仲裁和主从切换仍由部署层负责。
