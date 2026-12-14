# 无限引擎 · Infinite Engine

面向复古 2.5D 联网游戏的 Rust 权威引擎与 WASM/WebGL2 客户端框架。MIT 许可证，当前 **0.2.0-dev.1** 开发快照。

仓库包含通用引擎核心 crate、协议编解码、持久化存储、集群调度与声明式玩法包加载器、加密传输守护层、多线程边缘宿主与 WASM/WebGL2 网页运行时。具体游戏业务、地图、美术素材、正式账号与部署配置由上层应用提供。

| Crate | 职责 |
|---|---|
| `infinite-core` | 整数实体、正方/交错网格碰撞、动态阻挡与共享流场寻路、移动、战斗/属性/效果/护盾/弹道/AI、L1 空间桶查询、滑动窗口增量同步（`IS\x03`）与发送预算 |
| `infinite-runtime` | 单一权威 `World` 的移动调度、按空闲时间补偿延迟、历史位置回溯（`MovementRuntime`）与完整战斗/施法/蓄力/组件/区域生命周期运行时（`BattleRuntime`） |
| `infinite-protocol` | `IMAP` 地图校验、移动与战斗线缆（`NM02`/`NM04`/`NB01`/`NA01`/`IB01`/`ITB2`/`IACK`/`IM01`）、ACK 差分与集群票据（`NC01`/`NF01`/`IVPC`） |
| `infinite-guard` | 会话流与数据报信封（`ISG1` / `ISD1`）、实体标识映射、模拟见证、诱饵与异常信号 |
| `infinite-cluster` | 声明式 `.toml` 玩法包/RPG 地图清单解析与预检、二维 `(CPU, 带宽)` 互补调度、大世界地图拓扑控制与跨服公证单 |
| `infinite-server` | 有界多核世界工作池（`MultiWorldWorkerPool`）、单端口 HTTP + WebSocket 多路复用边缘宿主（`UnifiedEdgeHost`）、可选的 WebTransport 网关、空图休眠、`PackRegistry`、[关键状态即时提交与防重](docs/PERSISTENCE.md#关键状态的即时提交)、[跨服可靠投递](docs/PERSISTENCE.md#跨服务器关键操作)、[三副本与自动接管](docs/PERSISTENCE.md#三副本与自动接管)、[地图迁移与多入口重连](docs/PERSISTENCE.md#整机故障后的地图与入口接管)、[集中重连保护](docs/PERSISTENCE.md#接管后的集中重连保护)及持久主权账本 |
| `infinite-store` | 二进制 WAL 事务日志、`GroupCommitCoordinator` 合并组提交、高水位自动后台检查点（`AutoCheckpointPolicy`）、租约锁与崩溃恢复 |
| `infinite-client` | 共享 Rust 客户端预测/对账核心、WASM 导出（`wasm32-unknown-unknown`）与 `web/` 零拷贝 WebGL2 渲染、调色板 LUT、触摸/键鼠交互及 `WorldInteraction` 扩展接口 |

## 构建与测试

需要 Rust / Cargo **1.85 或更高版本**（edition 2024）。完整验证还需要 Node.js 22+ 和 Rust 的 `wasm32-unknown-unknown` 编译目标。

~~~sh
# 依次检查默认配置、WebTransport、Rust 工作区、Release WASM 和网页客户端测试
node tools/verify.mjs
~~~

也可以按需运行单项检查。

~~~sh
# 检查全部 8 个工作区 crate 与示例
cargo check --workspace --all-targets --locked

# 运行各核心 crate 单元测试与集成测试
cargo test --workspace --lib --locked
cargo test -p infinite-core -p infinite-store -p infinite-runtime -p infinite-protocol -p infinite-guard -p infinite-cluster --locked

# 检查浏览器 WASM 客户端构建（需安装 wasm32-unknown-unknown target）
cargo check -p infinite-client --target wasm32-unknown-unknown --locked

# 运行独立合成示例
cargo run -p infinite-core --example movement
cargo run -p infinite-core --example queued_navigation
~~~

部分示例与集成测试会在本地创建被 Git 忽略的 `.local/` 临时目录，不写入仓库。

## 开服组网向导

~~~sh
cargo run --locked -p infinite-server --example launch -- --bots 12
~~~

已编译的 Windows 启动器可直接双击。打开终端显示的本机网址，粘贴下一行的管理密钥，选择“单机开服”或“三节点组网”。核对购买的出口带宽、CPU 和线程预算，检查通过后点“一键部署”。页面会显示主用节点、候选节点、游戏监听地址和存档副本。示例带两张合成地图，上方命令额外启动 12 个模拟玩家。

首次启动默认提供三个本机节点，仅供演练。单机和本机三节点都无法防护整机故障。配置、密钥与存档保存在当前目录的 `.infinite-owner`，请私密保管。在该目录新建空文件 `STOP` 即可申请安全停机。从相同目录再次启动会恢复已启用的组。参见[跨机器配对、整组停机和接入自己的应用](docs/CORE.md#开服组网向导)。

### 用一次性码添加服务器

在每台服务器运行 `./launch --setup`（Windows 用 `launch.exe --setup`），输入不同的编号和各自的私网 IP。登录新节点管理台，在“开服组网”生成配对码，复制到主控并核对地址后添加。每个码可用一次，5 分钟内有效。首次组网由主控添加另外两台机器，重启后恢复配对。首次问答使用独立的 `.infinite-fleet` 数据目录。请先按[组网说明](docs/CORE.md#一次性配对码)配置受保护的互通私网，管理网页只在回环地址开放。

三台配对服务器完成部署后，可选用[管理主控自动接管](docs/CORE.md#管理主控自动接管)。在两台成员机分别允许接管，再从配对发起节点启用。主控故障时，可使用任一存活节点自己的管理地址和密钥登录。两台互通即可接管，只剩一台时仍能查看，暂停修改。

### 运行中加机器与维护

三台已配对部署的服务器可[在线加入与退出接管](docs/CORE.md#在线加入与退出接管)。新机生成“运行组加入码”，在原配对发起节点粘贴并确认，即可加入接管池。候选可直接退出，主用先“开始维护”再“保存并退出”。等待退出确认后，可以重新加入或移除新增宿主。存档和管理投票成员保持不变。新增候选用于故障接管，单区仍由一台主用承载，部署时需要配置玩家可达的游戏入口。

### 分线均衡与新机自动安装

在全新三节点组上使用 `launch --setup --partitioned`，可以按[独立分线](docs/CORE.md#分线独立接管与自动均衡)分配工作。新宿主加入后，调度器优先迁移空闲分线。有玩家在线的分线保留到维护或故障接管。原整区存档继续沿用原模式。

已有高带宽资源服时，先发布可信的 Linux 单文件程序，再到配对发起节点的“开服组网”下载[新机初始化脚本](docs/CORE.md#通过资源服自动部署新机)。将脚本作为受保护的云主机用户数据，机器首次启动后自行下载校验、安装服务并申请入组。脚本包含单次授权，请勿公开。

### 用一个地址管理全组

启用接管后，在能通过私网连接三台服务器配对端口的服主电脑或独立管理机运行 `./launch --portal`。打开 `http://127.0.0.1:8920/`，使用入口自己的密钥登录。在当前管理主控的“开服组网”生成一次性入口码，粘贴到统一入口完成绑定。此后主控离线或直连中断时，入口自动选择可用节点，原页面无需切换网址或重新登录。详见[统一管理入口与自动切换](docs/CORE.md#统一管理入口与自动切换)。

## 服主管理台

~~~sh
cargo run --locked -p infinite-server --example owner
~~~

打开终端输出的本机网址，在页面输入下一行的临时管理密钥。示例使用两台候选宿主、三份存档副本和 24 个本机模拟玩家，可查看活跃玩家、出口流量、存档压力与重连队列，试用运行开关、导入体检结果和保存前核对。默认运行一小时，结束后丢弃演练配置。实际宿主使用[服主管理台接入说明](docs/CORE.md#服主管理台)，单独启用回环端口。管理页面随服务端编译，无需额外前端服务。

登录后先看总览顶部的健康判断和一条处理建议。点「查看节点」定位故障，点「全部告警」检查其他节点。[健康状态说明](docs/CORE.md#如何判断服务器健康状态)列出了需要立即处理、可以等待引擎自动恢复和暂时无法判断的情况。

在运行总览点活跃人数下方的余量，输入 50、100 或计划的总人数，查看当前节点先碰到哪项限制。点「快捷管理」可临时放慢登录、恢复自动调节、开启告警，或按已购资源填写部署配置。[人数试算与快捷管理](docs/CORE.md#人数试算与快捷管理)说明适用条件和生效时间。

## 部署前体检

~~~sh
cargo run --release --locked -p infinite-server --example deploy_check
~~~

默认仅在本机运行。工具使用合成地图和 64 个临时客户端，对比单线程与多线程表现，检查调度、TCP 和 UDP，生成含中文说明的 TOML 建议配置。可在命令末尾加 `-- --mbps 5` 指定购买带宽。已编译的可执行文件可单独复制到兼容服务器。详见[配置导入和跨机配对](docs/CORE.md#一键部署体检)。

同一命令还会对比分散和集中同屏战斗的带宽需求。压缩后仍超出预算时，工具会再测一组更少的人数。运行中的宿主会自动识别反复停顿，暂缓建议新增玩家。可用 [`host.capacity_report()`](docs/CORE.md#宿主承载人数估算) 查看近期错过的步数和耗时最高的分片。

## 网络接入

默认服务使用 WebSocket。需要 HTTP/3 时，可为 `infinite-server` 启用实验性 `webtransport` 功能，再在宿主中设置 UDP 监听地址。此功能使用预发布的 `rustls-rustcrypto` 和项目内的 QUIC 适配层，尚未经过独立安全审计。

~~~sh
cargo test --locked -p infinite-server --features webtransport --lib
~~~

共享主机上，`UnifiedEdgeHost` 在配置的工作线程内自动划分[独立调度组](docs/CORE.md#模拟线程与网络任务)，让其他组的地图在慢图停顿时继续推进。各组根据调度延迟和每轮耗时限制补帧，持续受压时减少外围移动更新。集群可通过现有心跳避开受压节点。参考战斗客户端在宿主同时提供 WebTransport 和 WebSocket 时，支持[按会话自动选择移动通道](docs/PROTOCOL.md#弱网自动回退)。服务器比较移动确认耗时和丢失情况，在数据报与可靠流间切换。整条 QUIC 链路失联，或持续迟缓且有近期更快的备用线路记录时，客户端会用新票据改走 TCP。接入条件与监控指标见[共享主机与多节点部署](docs/PROTOCOL.md#共享主机与多节点部署)。

使用独立资源机时，可按[资源服与游戏服分离示例](docs/CORE.md#独立资源服与游戏服)让公开文件走资源域名。同机区服可[自动分配游戏出口并协调后台传输](docs/CORE.md#同机游戏进程协调)。可直接[比较同屏与分区带宽](docs/CORE.md#比较同屏与分区带宽)。

[团战同步](docs/CORE.md#按玩家战斗关系分配带宽)按每名玩家的当前目标和近期交手对象分配带宽。密集交战承压时，客户端仍能收到自己的逐击反馈，无关战斗的普通掉血改为定期更新。应用可指定重点保护的队友，并为[首领](docs/CORE.md#团战与首领伤害同步)选择每秒 2 次或 1 次公开血量更新。

WebSocket 和 WebTransport 均支持在密集交战时按确认延迟合并公开移动更新。服务器根据整机出口余量[优先同步当前目标和近期来袭者](docs/CORE.md#按交战关系调度移动)，带宽不足时自动暂停额外更新。可[回放百人混战与双区共用出口](docs/CORE.md#混战与移动快照积压)，核对丢包和调度停顿期间的个人反馈延迟。

[客户端移动预测与远端插值](docs/CORE.md#客户端移动预测与远端插值)自动适应各角色的位置更新频率和到包抖动。本人操作继续本地预测，远端角色按各自的快照节奏播放，断流时最多外推 120 毫秒。无需新增网络包或服主配置。

网页客户端支持[资源版本与增量更新](docs/CORE.md#客户端资源版本与增量更新)。用发布工具生成带版本的入口页，模型、地图与 WASM 按块校验和复用，切图可按需读取。

[服务端命中补偿](docs/CORE.md#服务端命中延迟补偿)使用已有状态确认估计往返耗时，按判定时刻插值目标位置。玩家和自主怪物的回看上限分别为 150 和 180 毫秒。

[同步细节自动切换](docs/CORE.md#按出口余量切换同步细节)根据节点出口份额、活跃人数和排队情况选择省带宽、均衡或高细节档。压力上升时先减少外围角色的更新，连续观察到余量后再恢复。服主无需逐区调整。

宿主默认启用[出口调速和带宽不足提示](docs/CORE.md#整机出口自适应)。单机可直接填写标称 Mbps。多台服务器确实共用同一条出口时，配置一次带宽和成员，在[心跳循环](docs/PERSISTENCE.md#共享出口配置)中自动分配在线额度。

多人边缘服支持[按连接协商无损压缩](docs/PROTOCOL.md#可选的-itb2-记录压缩)。更新浏览器桥接代码和 WASM 后，宿主会根据出口压力、确认延迟与计算余量[自动调整压缩工作量](docs/CORE.md#按计算余量和出口压力调整压缩)。旧客户端可继续连接。战斗和组件支持 v2 无损记录压缩。使用 `host.packing_effort()` 查看当前计算限制，`host.packing_stats()` 查看协商和节省量，`host.packing_v2_sessions()` 查看 v2 累计协商次数。

`host.capacity_assessment()` 可查询[近期负载下的建议人数](docs/CORE.md#宿主承载人数估算)。控制端用 `cluster.channel_advice(map_id, now_ms)` 查看[开线时机和扩容缺口](docs/PERSISTENCE.md#按负载开线)。

移动时间戳和快照头使用了旧版保留字段。升级时请配套更新服务端、WASM 和 JS。接入示例、兼容性与证书生命周期见[协议说明](docs/PROTOCOL.md)。

## 启动独立合成参考服务

Node.js 22+ 内置模块仅用于生成原创几何地图与随机合成凭据，不参与模拟：

~~~sh
node tools/create-demo.mjs
~~~

按输出命令启动 `infinite-server`；服务仅绑定 `127.0.0.1` 随机端口，写入输出提示的 `stop` 文件可优雅退出。

## 文档

- [模块与运行时边界](docs/CORE.md)
- [网络协议与地图格式](docs/PROTOCOL.md)
- [持久化与崩溃恢复](docs/PERSISTENCE.md)
- [MIT 许可证](LICENSE)

第三方依赖遵循各自许可证，仓库未复制其源码。本快照为开源核心开发版本，正式游戏业务认证、TLS 部署、美术素材与线上容量须由应用层集成验证。
