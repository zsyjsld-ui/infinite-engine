# Windows 与 Android 原生资源互传

这里提供引擎接入库，供 Windows x64 游戏进程和 Android arm64-v8a 应用调用。它与 [网页客户端](../../../docs/CORE.md#导入包与按需加载)共用版本清单、安装包、登录配对和有序可靠的 WebRTC 数据通道 `ie-blocks-1`。iOS 和 macOS 玩家使用原有网页入口。网页只提供导入包和按需获取，无法直连时自动从资源服补块。

## 运行日志

宿主可在打开时的可信 JSON 配置中加上 `diagnostics_dir` 字符串，传入应用自己可写的私有目录。Windows 可选当前用户应用数据目录下的游戏子目录，Android 可选 `context.getFilesDir().getAbsolutePath()`。由宿主生成路径，每个正在运行的实例需要独立目录。不要接受资源清单、玩家输入或远端配对响应指定的路径。

启用后，在该目录下的 `infinite-runtime/current.jsonl` 和 `previous.jsonl` 轮转。可把复制这两个文件的操作放在宿主的反馈页，由玩家主动分享。未指定时仅记录内存窗口，Rust 可通过 `Client::diagnostics()` 取 JSON。原有 C 和 Java 调用端需要传入目录才能取文件。Rust 直接构造 `Options` 时新增 `diagnostics_dir: None` 或指定目录。旧版 JSON 可以省略该字段。

在反馈页提供「导出故障包」按钮，在工作线程调用以下任一接口，将 UTF-8 JSON 保存为本地文件，再由玩家主动分享。只要持有有效客户端，未启用磁盘日志也可以导出内存中的记录。

- Rust 使用 `Client::incident_bundle()`。
- Windows 使用 `ie_assets_incidents(id, receive, context)`。成功时同步回调一次并返回 1。回调内复制长度指定的字节，指针只在本次回调中有效，不含结尾零字节。句柄失效或回调为空时返回 0。
- Android 使用 `NativeAssets.incidentBundle()` 取得 `byte[]`。请同时更新 Java 包装类与原生库。

配置 `diagnostics_dir` 后，最近三段异常另存为 `infinite-runtime/incidents.v1`。下次成功打开时自动恢复。若 JSON 中 `loading` 为真，稍后再取一次。不要直接分享内部缓存。接入流程与限制见[故障包与自动诊断](../../../docs/CORE.md#故障包与自动诊断)。

记录依赖宿主持续调用采样和切图完成接口。5 秒窗口汇总帧间隔、游戏回执、排队峰值和互传累计字节数。只使用该库时无法记录应用在调用库之前发生的崩溃。字段和诊断步骤见[运行日志与问题复现](../../../docs/CORE.md#运行日志与问题复现)。

## 接入顺序

1. 配置[资源服与配对服务](../../../tools/fleet/README.md#在线分发策略与玩家互传)，网页发布时使用 `--delivery managed`。参与玩家要有不同的账号和相同的版本摘要。在可信宿主里从登录服务取得短时玩家凭据，组装下方 UTF-8 JSON。每个登录实例只开一个句柄，避免重复占用上传额度。
2. 在 I/O 工作线程打开库。打开时通过 HTTPS 获取并验证清单。安装包可选，路径由安装程序或本机选包界面提供。缺包和旧包可继续加载。清单缺失或不可信时打开失败，此时宿主应显示重试入口。
3. 明示直连可能向对方暴露 IP 和消耗上行流量。初始接收、上传均关闭，分别征得同意后开启。只接收可用 `true, false`。撤回同意、进入战斗、断网、退到后台时立即通知库。
4. 从游戏连接传入最新回执、帧间隔和发送队列状态。宿主未接入这些事件时保持分享关闭。地图首次可操作时报告本次等待毫秒数，资源服据此调整供给。退出、切换角色或版本时停止新读请求，等待工作线程完成后关闭。配对会话到期后用新的登录凭据重新打开。
5. 加载与关闭是阻塞操作。Rust 异步宿主在专用工作线程或 `spawn_blocking` 内创建、读取和销毁 `Client`。建议同一时间只安排一至两个前台读取，不要把场景预测或整包下载接到这个接口。

```json
{
  "manifest_url": "https://assets.example.org/assets/releases/<64位小写SHA256>.json",
  "exchange_url": "https://login.example.org/session/assets",
  "token": "<本次登录取得的短期玩家凭据>",
  "pack_path": "public.iepack",
  "stun": "stun:stun.example.org:3478"
}
```

`pack_path` 与 `stun` 均可省略。公网部署时两侧配置自有 STUN。对称 NAT、UDP 受限或浏览器禁用直连时保留 HTTPS 回源，不使用 TURN。请勿把凭据写进安装包、日志或网址。库拒绝带查询参数的入口，禁用重定向和系统代理，明文 HTTP 仅限本机回环测试。登录凭据只交给指定配对服务。资源服的块请求使用独立的短期下载票据。

## 游戏优先

| 当前状态 | 原生库行为 |
| --- | --- |
| 未授权、后台、断线、计量网络、采样中断超过 1 秒 | 停止互传，仍可按需读取本地和资源服 |
| 没有有效 RTT 或重连后不足 3 个有效样本 | 暂停分享 |
| 正常游戏 | 所有上传通道共用 2048 kbps 的应用数据上限 |
| 上传中达到 650 毫秒未获游戏采样 | 暂停上传，等待新采样，不扣减长期额度 |
| 实际上传期间 RTT 比基线增加至少 18 毫秒并持续 500 毫秒 | 暂停上传至少 5 秒 |
| RTT 比基线增加 12 毫秒、抖动达到 15 毫秒、帧间隔达到 50 毫秒或积压 1 KiB | 降到 1024 kbps |
| 输入卡住、积压 4 KiB、RTT 达到 180 毫秒或比基线增加 45 毫秒、抖动达到 35 毫秒、帧间隔达到 120 毫秒或一秒内出现 3 次慢帧 | 至少暂停 5 秒 |
| 玩家参战或受击 | 从最近一次战斗采样起至少暂停 8 秒 |
| 暂停期结束 | 先限速 4 秒，稳定后恢复 |

配对双方都支持进度回执时，使用 2 KiB 数据帧，每 8 KiB 确认一次进度，末帧除外。发送端根据已确认字节的到达速度和排队情况自动调整，单个通道未确认的数据最多 40 KiB，所有通道共享游戏保护限速。接收端回执不作为完整性证明。详见 [资源传输协议](../../../docs/CORE.md)。

仅协商到小帧时，起传前 500 毫秒的上限为 512 kbps，接下来 300 毫秒为 768 kbps。从第 800 毫秒起允许 1024 kbps，之后每 250 毫秒提高 256 kbps，最高 2048 kbps，仍受游戏保护限速。每个发送周期最多两帧，每帧前检查状态。对端不支持时保留 16 KiB 帧和原发送节奏。已交给系统的包仍可能送达。中断时对端尝试用 HTTP Range 补齐当前块，在整块校验通过前不得使用或分享。帧间隔用最近一个采样窗口的实际长帧，RTT 使用游戏确认包的往返时间，单位均为毫秒。没有新回执时把 RTT 设为 0，游戏连接失效时清除连接标志。建议每 100 至 250 毫秒采样一次，关键事件立即更新。战斗、回执和帧耗时留在本机。配对服务只收分发所需的协商数据、速率预算、当前配对结果、下载字节数及切图等待时间。

请求顺序为内存或安装包、可用玩家、资源服。当前清单中的媒体白名单与网页一致，排除可执行文件及共用块。玩家只能按摘要请求已经持有的块，不能指定本机文件或让对方代下载。单块最大 512 KiB，每次验证完整块的 SHA-256 后才交付。最多保留 32 个已下载的块，内存缓存上限约 16 MiB，不含组装、网络和解码缓冲。分段读取可跨块。有两个可用分享者时最多并行向两人取块，按服务端预算、本次连接速度和缺块记录排序。全员供给时部分请求直接使用资源服。

## Windows x64

在仓库根目录使用独立的 Rust 1.90+ 工具链。这个子目录有自己的 Cargo.lock，主工作区的服务器与浏览器构建不引入原生网络依赖。

```powershell
cargo test --locked --manifest-path crates/infinite-client/native/Cargo.toml
cargo build --release --locked --manifest-path crates/infinite-client/native/Cargo.toml
```

使用 [C ABI](include/infinite_assets.h)。按 UTF-8 字节数传参，不含结尾零。打开失败返回 0，读取失败返回 -1。调用方须保证指针在调用期间有效，输出容量真实且不与输入重叠。状态为 JSON 字节串，不添加结尾零，建议使用 512 字节缓冲。卸载 DLL 前必须关闭所有句柄。Windows 10+ 可用 [C++17 辅助类](include/infinite_assets_win32.hpp)读取前台窗口和[系统网络费用状态](https://learn.microsoft.com/en-us/uwp/api/windows.networking.connectivity.connectioncost)，链接 WindowsApp.lib 与 User32.lib。

```cpp
#include "infinite_assets_win32.hpp"
// 整个游戏实例持有一份 network，在初始化过 WinRT 的工作线程
// 每秒和网络变化时调用 network.refresh()。无有效结果时按计量网络处理。
InfiniteAssetNetwork network;

void tick(uint64_t id, bool connected, bool combat, bool stalled,
          uint32_t rtt, uint32_t jitter, uint32_t frame, uint32_t backlog) {
    uint32_t game = (connected ? IE_CONNECTED : 0) |
                    (combat ? IE_IN_COMBAT : 0) |
                    (stalled ? IE_INPUT_STALLED : 0);
    ie_assets_sample(id, network.flags(game), rtt, jitter, frame, backlog);
}
```

通过 `ie_assets_open(json, bytes)` 打开，`ie_assets_consent(id, receive, share)` 更新授权。用 `ie_assets_read(id, "/map.bin", 8, nullptr, 0)` 查询大小，按偏移调用 `ie_assets_read_range`。用 `ie_assets_map_loaded` 报告等待时间，最后调用 `ie_assets_close`。只使用 C 接口时由宿主传入前后台和网络限制标志，无法识别网络费用时设置 `IE_METERED`。

## Android ARM64

使用 Android 7.0+、JDK 11+、Android SDK、NDK 和 Python 3。以下为 Linux 主机示例。预先安装 Rust 的 `aarch64-linux-android` 目标，设置 `ANDROID_NDK_HOME` 与 `ANDROID_HOME`。打包工具检查 ARM64 和 ELF 加载段的 16 KiB 对齐，输出路径须不存在。

```sh
cd crates/infinite-client/native
bin="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin"
export CC_aarch64_linux_android="$bin/aarch64-linux-android24-clang"
export AR_aarch64_linux_android="$bin/llvm-ar"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$CC_aarch64_linux_android"
cargo build --release --locked --target aarch64-linux-android
python3 android/package.py --android-jar "$ANDROID_HOME/platforms/android-35/android.jar" \
  --library target/aarch64-linux-android/release/libinfinite_native_assets.so \
  --output target/infinite-assets.aar
```

把 AAR 加入应用依赖。清单声明联网和查看网络状态权限。Java 层监听[默认网络变化](https://developer.android.com/develop/connectivity/network-ops/reading-network-state)，只允许已验证、非计量的 Wi-Fi 或以太网参加互传。蜂窝、未知网络、回调注册失败时关闭互传。应用仍负责前后台事件与游戏遥测。

```java
// 在工作线程创建并持有，退出时在工作线程调用 assets.close()
org.infinite.assets.NativeAssets assets = new org.infinite.assets.NativeAssets(context, configJson);
assets.allowPeers(receiveConsent, uploadConsent);
assets.foreground(true); // onResume，onPause 时传 false
assets.observe(connected, combat, stalled, rttMs, jitterMs, frameMs, queuedBytes);
// 在工作线程分段读取，每次最多 8 MiB。-1 或 null 表示失败
int length = assets.length("/map.bin");
if (length >= 0) {
    byte[] first = assets.load("/map.bin", 0, Math.min(length, 524288));
}
assets.mapActivated(waitMs);
```

## 互传诊断

状态 JSON 的 `peer_bytes` 只计入校验通过的有效互传字节。其中 `resumed_bytes` 是已通过资源服分段补齐并验证的前缀，不要重复相加。`early_exits` 记录提前退出次数，`bypassed` 记录因速度或时限跳过节点后回源的次数。两者都不是校验失败。`origin_kbps` 是本机近期测得的有效回源速度，0 表示暂无样本。`upload_cap_kbps` 是本机根据近期上传压力调节的上限，当前能否上传以 `upload_kbps` 为准。状态字段会扩充，C 宿主可通过空指针查询长度，缓冲区过小时重新查询。

[节点选择、退出和恢复参数](../../../docs/CORE.md#按实际进度选择资源来源)与网页端保持一致。无需额外配置，后台分发策略和玩家授权继续生效。

## 验收

在 Windows、Linux 或 macOS 执行 `cargo build --locked`，从本目录启动 `python3 -B tests/interop.py target/debug/libinfinite_native_assets.so`。Windows 使用对应的 `.dll`，macOS 使用 `.dylib`。在同机浏览器打开打印的回环地址并保持前台，每次测试重新启动脚本。测试只使用合成资源和临时账号，约 90 秒自动结束。看到 PASS 表示两端互取独有块、上传中途停发和浏览器回源均通过。无 WebRTC 会明确报错。

发布前还应使用 Android 真机与 iPhone、Mac Safari 在不同运营商下测试。检查退后台、Wi-Fi 转蜂窝、受击、重连、版本不匹配、弱网回源及切图长帧。直连成功时双方的 `peer_bytes` 或 `peerBytes` 应增长，原生端用 `ie_assets_status` 或 `statistics()` 检查 `upload_kbps`、`sent_bytes`、`origin_bytes`。网络恢复后需等有效采样和保护期结束。

### 百人冷启动对照

从本目录运行。需要已构建的本机原生库和 Python 3.10 以上版本。每次使用全新的临时凭据、同一份合成资源和空缓存。建议先以 4 个玩家试跑，再交替运行多轮。

~~~powershell
$library = "target/release/infinite_native_assets.dll"
python -B tests/cold_start.py $library --players 100 --blocks 2 --mbps 20 --legacy
python -B tests/cold_start.py $library --players 100 --blocks 2 --mbps 20
~~~

`--legacy` 仅禁用配对双方的互补选块，两组都允许正常互传。可换成 `--mbps 200` 测速率充裕时的退出。每个原生句柄都用真实 WebRTC 和独立账号，HTTP 回源使用本机共享限速队列。等待配对最多 12 秒，未配对者也进入读取与校验。输出给出连接人数、首批各块请求数、收到互传的玩家数、校验后的有效来源字节和读取耗时。耗时从同步发起读取计至整份数据校验完成，不含登录和渲染。测试模拟允许上传的健康前台，未包含玩家暂停分享、真实设备负载和公网穿透损失。另见[资源服并发压测](../../../tools/fleet/README.md#本机集中切图压测)。

### 混合玩家与战斗打断

~~~powershell
python -B tests/cold_start.py $library --players 100 --blocks 2 --mbps 20 --mixed
python -B tests/cold_start.py $library --players 100 --blocks 2 --mbps 20 --mixed --interrupt
~~~

混合组人数为 10 的倍数。每 10 人中 2 人已挂载资源包，2 人空缓存且同意分享，2 人持续战斗，2 人仅接收，1 人关闭互传，1 人在同步读取前刚上线。持续战斗和只接收者不得上传，关闭互传者不得有双向互传流量。所有账号包括未配对者均须校验整份文件。各组单独输出读取 P95、收到互传人数及上传字节，`connected` 是读取前就绪人数，组内连接数为结束时采样。

`--interrupt` 对部分正在上传的有包玩家注入战斗信号，检查其上传预算归零，除已在途的一帧外停止发送。若本轮没有上传可打断则验收失败。模拟信号不能替代真实终端上行、帧率和公网验收。收到资源的中位速度只覆盖有新回源数据、参与互传且近期完成上报的账号。

### 本机弱网对照

先安装 Python 3.10+ 和 `websockets` 14+，准备上面的原生库。例子以 Windows PowerShell 为例，在本目录运行一次命令后，打开它打印的回环页面，在前台等待结果。每次运行使用新的临时身份与独立源，结束或超时后自动退出。其他平台替换库文件名。

```powershell
$library = "target/release/infinite_native_assets.dll"
python -B tests/weak_link.py $library
python -B tests/weak_link.py $library --on
python -B tests/weak_link.py $library --send
python -B tests/weak_link.py $library --send --on
```

默认测浏览器读取原生端持有的 256 KiB 测试地图块并切换百人场景，等待两次绘制回调。加 `--send` 改为浏览器向原生端上传后本人参战，记录接收端等到完整数据的时间。加 `--on` 打开互传。每组保持设备、显示刷新率和窗口大小一致，至少重复 3 次并交替顺序。测试使用已连接的节点，不计首次配对时间。

| 配置 | 每端上行 | 资源服单次响应 | 互传数据报 |
| --- | ---: | ---: | --- |
| 默认 | 1280 kbps | 768 kbps | 每个方向每第 125 包丢弃一次 |
| `--fast` | 4096 kbps | 1024 kbps | 不主动丢包 |

加 `--on --slow-peer` 可在两端之间再限制一段 320 kbps 的互传线路。玩家自身的游戏上行保持原配置。验收要求接收方提前退出一次、通过分段请求补齐，并核对复用字节加回源正文等于完整块长。配合 `--send` 可检查原生接收端，此时浏览器在 1400 毫秒参战，让接收端先做判断。较宽裕接收组要求完整命中且不提前退出。默认接收组也要求完整命中，除非发送方已实际降至 512 kbps 且接收方提前退出并精确补齐。用 `--on --pressure` 单独验收后一种情况。测试在原生端开始发包后将游戏抖动输入提高至至少 18 毫秒，要求实际降速、提前退出和补齐同时发生。页面会报告发送上限和是否触发该保护。

两个端点都走独立的回环队列，转发真实 WebRTC 数据报。WebSocket 测试回执与浏览器上传共用发送队列，每 50 毫秒采样，基础往返 64 毫秒，回执加入 ±6 毫秒的确定性抖动。原生端以本侧队列模拟游戏回执。默认在读取开始约 450 毫秒后触发战斗保护。页面显示首条战斗回执、战斗阶段 P95、最长帧换算的最低 FPS、最慢 1% 帧的平均耗时换算的 FPS、等待时间和资源服块正文用量。战斗回执不含游戏服技能判定。资源服用量不含页面、登录、清单和协议开销。测试仅使用回环地址，无需修改系统网络。部分浏览器会阻止回环 ICE，此时不能按直连成功记录。
