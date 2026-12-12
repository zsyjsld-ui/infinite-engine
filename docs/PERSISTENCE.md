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

## 跨服回执的持久化与重投

客场负责记录一场比赛的全部回执，主场负责核销每名玩家的出访凭证。两个服务之间允许重复投递。只有主场确认已入账，客场才能删除对应的待发记录。

### 客场接入

1. 为每个客场节点准备独立的持久目录。首次部署用 `FederatedOutbox::create` 在已有父目录下创建新目录。正常启动用 `FederatedOutbox::open` 打开原目录，传入相同的 16 字节历史标识、节点编号、客场区服编号和锁过期时间。打开失败时先处理挂载或锁的问题，禁止自动另建空日志。
2. 把日志交给 `MultiRoomEdgeServer::start_with_federated_outbox`。服务器在接收连接前恢复待发房间、签名进度、已确认代次与回执编号。使用 `try_configure_federation` 装入对应区服的信任配置。普通 `start` 继续使用内存。日志不保存签名密钥。
3. 完赛时调用 `try_complete_federated_room`。同一租约和代次再次调用将沿用原始分数、完成时间和编号。缺少签名时，已冻结的房间仍出现在 `pending_federated_settlements` 中。收到错误时暂停投递并告警。首次提交成功之前的进程故障仍需从应用的比赛记录恢复。
4. 在启动完成后和后续定时任务中调用 `replay_federated_settlements`。应用负责传输、超时和退避。回调只有在全房间所有主场都确认落账时才能返回 `true`，此时引擎会提交删除。部分成功时返回 `false`，下一轮会重发整组。也可以逐房间调用 `try_acknowledge_federated_settlement`。出现 `Published` 或写入器停止时应关闭并重新打开原日志，按恢复结果处理。

这些控制接口执行阻塞式磁盘操作，建议使用独立工作线程。回调和写盘期间不持有模拟工作池锁。每个房间最多预留 32,768 名玩家，每 512 份回执分块，在一次事务内提交。日志保留达到 256 个事务文件或 8 MiB 后，下一次写入前会执行检查点。回执编号高 32 位为节点编号，低 32 位为本节点递增序号，耗尽时停止分配。请保持节点编号与日志一一对应。

### 主场核销与版本兼容

用 `DurableSovereignLedger::stage_redeem_attestation` 提交首次核销，等待持久提交成功后再回复。若确认消息丢失，使用 `confirms_redemption` 验证原回执及已提交记录。仅凭凭证不存在或已核销的错误无法判断本次投递是否成功。主场保留核销记录和相应验签密钥的时间应覆盖客场最大重试周期。

表 202 的新记录在旧版 28 字节末尾追加 32 字节的回执认证码。新版可读取两种长度，旧版程序无法读取 60 字节的新记录。升级前先备份并同步更新所有读写该表的进程。历史记录仍能防止重复入账，缺少认证码或已经裁剪的记录需要人工核对后再确认。网络上的 `NF01` 格式保持不变。

[双端重启与丢失确认测试](../crates/infinite-server/tests/multi_room_edge_daemon_g13.rs) 演示了完整调用顺序。[回执日志测试](../crates/infinite-server/src/settlement_outbox.rs) 覆盖子进程直接退出、分块不完整、写入容量耗尽及检查点恢复。恢复范围限于已经提交的跨服结算。本地比赛回执、进行中房间和跨主机复制由应用管理。
