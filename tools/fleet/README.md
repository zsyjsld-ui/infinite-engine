# 用资源服管理一个跨云游戏组

适用于 [Linux 自动安装](../../docs/CORE.md#通过资源服自动部署新机) 的独立分线示例。使用三台固定投票机，可另外增加只承担游戏的宿主。每台一核、2 GiB、5 Mbps 时，启动器按可用 CPU 核数设置预算，单核内存预算封顶 2048 MiB，再取 Linux 可见物理内存和根 cgroup v2 限制中的较小值。部署前仍需用实际游戏和峰值人数压测。

## 固定入口

| 进程 | 本机监听 | 对外提供 |
| --- | --- | --- |
| 资源服 `resources` | 127.0.0.1:8920 | HTTPS 代理仅转发 `/assets/` |
| 资源服 `launch --portal` | 127.0.0.1:8921 | 服主通过 SSH 本地转发使用 |
| 资源服 `login.py` | 127.0.0.1:8922 | 同源 HTTPS 转发登录和维护查询，按需启用下文两条接入接口 |
| 每台游戏服 `launch` | 管理台 127.0.0.1:8910，启用登录后游戏端口在加密组网地址的 19100–19103 | 本机 TLS 代理只开放各分线 WSS |

资源服加入同一加密网络。游戏服允许管理入口访问配对 TCP 8911，允许登录进程访问上述四个游戏端口，并仅允许可信部署机通过 SSH 使用升级助手。资源服不占存档席位。按[统一入口授权](../../docs/CORE.md#管理主控自动接管)完成一次性绑定。示例命令各自独立运行，路径请按实际部署调整。

```sh
resources /srv/public 200 8920
launch --portal --port 8921 --data /srv/owner/portal
```

服主电脑运行 `ssh -N -L 127.0.0.1:18921:127.0.0.1:8921 owner@resource.example.org`，打开 `http://127.0.0.1:18921/`。网页保留原三席管理权限。通过 SSH 在资源服运行下面的命令可管理全组版本，额外游戏机也纳入检查。首次配对、撤销和增减成员仍按原授权流程操作。[OpenSSH 本地转发说明](https://man.openbsd.org/ssh.1)

## 一份私有清单

管理脚本和配置放在公开目录外，限制目录权限为 0700。资源下载、登录、管理使用独立系统账号。登录进程仅获得单独复制的 `login.json`，不授予 SSH 或管理密钥。资源服安装 Python 3.10+ 和 OpenSSH 客户端，将本目录放到 `/opt/infinite-fleet`。在私有工作目录创建 `fleet.json`，组号看“开服组网”，每个节点编号对应可信 SSH 别名、加密组网 IP 和玩家可达的 WSS 域名。

```json
{
  "group": "0123456789ab",
  "origin": "https://assets.example.org",
  "public": "/srv/public",
  "nodes": {"1":"game01","2":"game02","3":"game03"},
  "routes": {
    "1":["fd7a:115c:a1e0:1::1","wss://game01.example.org"],
    "2":["fd7a:115c:a1e0:2::1","wss://game02.example.org"],
    "3":["fd7a:115c:a1e0:3::1","wss://game03.example.org"]
  }
}
```

1. 运行 `python3 /opt/infinite-fleet/fleet.py prepare`，在清单旁生成私有的 `login.json` 和每机一份的 `node-N.json`。用受信通道把每台机器自己的文件和 `agent.py` 送到该机。只给该机自己的配置。不要把清单、授权、升级助手或状态文件放入静态资源目录。
2. 在游戏机上由管理员把助手安装为 root 所有的 `/opt/infinite-worker/agent.py`，运行 `python3 -I /opt/infinite-worker/agent.py --install < node-N.json`。助手核对已安装服务的编号、地址与分线模式，写入独立凭据和 [systemd 配置](https://man7.org/linux/man-pages/man5/systemd.exec.5.html)，重新加载配置，保留运行进程。下次启动时生效。首次启用需完成一次支持登录的版本切换，或逐台安全重启并确认恢复。原演示密钥在启用后不再用于登录。
3. 配置独立部署用 SSH 身份，预先核对所有主机指纹。助手需要在游戏机上切换程序并控制指定服务。可以给专用部署公钥配置下方的 [强制命令](https://man.openbsd.org/sshd.8)，按主机策略限制来源，使用 [systemd-run](https://man7.org/linux/man-pages/man1/systemd-run.1.html) 在游戏进程之外执行。每个别名只指向对应的游戏机，不转发 SSH 代理。部署身份能替换游戏程序，应像发布密钥一样严格保管。
4. 将私有 `login.json` 安全复制给独立登录进程，运行 `python3 -I /opt/infinite-fleet/login.py /srv/login/login.json`。增加机器时使用已确认版本入组，更新清单、再次执行 `prepare`，分发新机配置并重启登录进程。已有机器的密钥保持不变。撤机时还需撤销相应 SSH、组网和登录授权，移除旧配置。不要复用已泄露的入口密钥。

```text
restrict,command="/usr/bin/systemd-run --quiet --wait --collect --pipe /usr/bin/python3 -I /opt/infinite-worker/agent.py" ssh-ed25519 <deployment-public-key>
```

## 发布与回退

在资源服私有工作目录中使用同一套清单和日志。建议在 SSH 的持久终端会话中运行，避免控制程序随终端退出。每组只运行一份控制器。

```sh
python3 /opt/infinite-fleet/fleet.py status
python3 /opt/infinite-fleet/fleet.py publish v2 /srv/build/launch
python3 /opt/infinite-fleet/fleet.py list
python3 /opt/infinite-fleet/fleet.py rollout v2
```

- `publish` 接收可信构建的 Linux x86-64 ELF，将程序存到 `/assets/releases/<sha256>/launch`，输出新机初始化所需的 HTTPS 地址和摘要。同名不同内容会被拒绝。核对可信构建摘要后再执行 `rollout`。摘要经 SSH 独立传递。静态资源内容不能直接触发更新。
- 只滚动部署协议、存档、命令行与旧版**双向兼容**的版本。助手不判断业务迁移是否可逆。程序升级不包含配置、游戏数据、登录进程、资源服自身或管理入口升级。
- 先检查同组、同版本、完整成员、三副本响应、唯一主用和管理接管状态。最多三台并行预下载，全部校验完才停第一台。优先额外宿主，再按主控、在线人数和主用分线数排序。参考 [Kubernetes 滚动更新](https://kubernetes.io/docs/concepts/workloads/controllers/deployment/) 限制一次下线一台。原服务必须使用自动安装器的安全停机设置。等待节点连续三次健康、全组两轮稳定后再继续。升级期间不要改组。涉及的在线玩家可能短暂断线，需要重连。
- 新版启动或观察期失败，节点先恢复旧程序，控制器再按倒序处理已切换机器。停机未确认、第二台不可用或 SSH 中断时保留日志，禁止强杀、删除停机标记或覆盖存档。解决故障后运行 `python3 /opt/infinite-fleet/fleet.py recover` 继续撤销未完成批次。已完成批次可用 `rollback` 再次滚动回到上一版。不会在观察期后因任意一次宕机自动降级。保留 `versions.json` 和各机 `versions/` 缓存。

## 从网页管理游戏服版本

Linux 资源服可选配版本管理进程。先按上文完成受限 SSH、统一入口绑定与版本清单。用管理入口的系统账号运行，确保它能读取独立部署身份并写入公开目录下的 `releases/`。下载进程只需读权限。不要把此身份给登录服务。

```sh
cd /srv/owner
python3 /opt/infinite-fleet/web.py --config /srv/owner/fleet.json --portal /srv/owner/portal
```

`--portal` 与管理入口的 `--data` 指向同一个私有目录。只通过本机 Unix 套接字通信。没有版本服务时页面自动隐藏版本操作。启用后，**管理台密钥持有人可以替换全组游戏程序**，仅授予可信发布人员。管理台仍只允许经 SSH 隧道访问。

1. 用 SSH 把可信构建的 Linux x86-64 服务端放入清单旁的私有 `inbox/`，文件名即版本号，例如 `v2.4.1`。先在目录外完成复制和校验，再移入。待发布列表最多展示 16 个，已发布列表最多展示最近 96 个。
2. 打开“开服组网 → 服务端版本”，展开“发布新版本”，核对版本号和完整 SHA-256 后发布。网页不接收二进制上传、外部地址、任意路径或命令。发布完成时游戏服仍运行原版。
3. 确认全组就绪，选择目标并点“全组滚动升级”。确认弹窗后由资源服继续执行，可以关闭浏览器。若状态已变化，重新刷新核对。进度显示当前切换的机器。列表约每 20 秒重新检查，切换过程中由控制器更新。
4. 失败时观察自动恢复结果。若仍有中断批次，修复失联节点后点“恢复未完成批次”。完成过升级后可选“回退至上一版”。回退只更换程序，保留在线存档。CLI 与网页共用清单、批次记录和操作锁。

## 登录和玩家直连

引擎示例使用四条合成分线。账号服务验证玩家身份并查出角色所属存档槽后，调用 `login.issue(login.key(config["secret"]), account, slot)` 签发最长 300 秒的授权。只给可信账号服务提供签名所需的单个密钥。新角色的分线选择与持久绑定由游戏完成。不要允许浏览器自报账号或分线。

同源客户端可通过账号服务设置 `__Host-infinite` Cookie，使用 `Secure; HttpOnly; SameSite=Strict; Path=/; Max-Age=300`，不设置 Domain。到期前由账号服务续签。原生客户端可用 Bearer。按 [Cookie 前缀约定](https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Headers/Set-Cookie) 配置 HTTPS，资源代理去掉 Cookie 和 Authorization，登录请求不可缓存，日志不要记录票据或凭据。

登录进程只为已验证身份查询分线。并发重连复用两秒内的路由结果。只有一个主用响应时才向它申请真正的游戏票据，核对代次，保留限流与维护提示。客户端随后直连游戏机。每台游戏机配置独立 TLS，以下为 [Nginx WebSocket 代理](https://nginx.org/en/docs/http/websocket.html) 的第一条分线示例，其他三条依次映射至 19101、19102、19103，使用该机自己的组网地址。公网不转发节点的登录、管理和存档接口。

```nginx
location = /line/1/ws {
    proxy_pass http://[fd7a:115c:a1e0:1::1]:19100/ws;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_set_header Cookie "";
    proxy_set_header Authorization "";
}
```

资源服失联时，已直连的玩家可继续游戏。单一登录入口会影响新登录与断线重连，统一管理入口和新版本分发也会暂停。可在另一故障域部署独立登录副本与受信入口，实现冗余。游戏服的存档多数派和故障接管独立工作。

在 Linux 上执行 `python3 -B tools/fleet/test_fleet.py -v` 可离线验证控制器与登录策略。

## 可选的玩家网络感知

默认保留单路直连。在 `fleet.json` 顶层增加以下字段，重新运行 `prepare` 并更新登录进程的私有副本。若只有一条路，保留 `"probe":true` 即可比较不同分线的首选入口。资源服版本进程也需重新读取配置。

```json
{
  "probe": true,
  "alternates": {"1":["wss://backup01.example.org"]}
}
```

每台游戏服最多两个备用域名，**必须由运营方控制，且路径指向同一台游戏服的同一条分线**。备用代理需要能够处理游戏票据。不要填写第三方测速站或其他区服。若不同域名走完全相同的网络路径，无法期待绕开拥塞。每个游戏入口在相同 HTTPS 主机和端口增加一个空响应，按实际玩家网页域名替换示例，并在客户端的连接策略中允许这些域名。

```nginx
location = /entry-ping {
    add_header Access-Control-Allow-Origin "https://play.example.org" always;
    add_header Cache-Control "no-store" always;
    return 204;
}
```

玩家网页与资源服登录入口同源。HTTPS 代理只精确开放下列路径，保留对应 Cookie 或 Authorization，禁止缓存。不要把整个 8922 端口或 `/internal/` 暴露给公网。

| 请求 | 用途 |
| --- | --- |
| GET `/session`、GET `/session/maintenance` | 角色登录、维护状态 |
| GET `/session/choices` | 新角色建议，可选 |
| POST `/session/quality` | 接入质量摘要，可选。请求体只接受不超过 120 字节的 JSON |

- **新角色**。参考 [GameLift 的玩家延迟策略](https://docs.aws.amazon.com/gameliftservers/latest/developerguide/queues-design-latency.html)，账号服务可用 `login.issue_choices(secret, [1, 2, 3])` 签发默认 60 秒的独立比较权限。网页调用 `await sessions.recommend(permission)`，得到建议的 `slot`、分数和探测毫秒数，暂无候选时返回 `null`。最多比较 4 条允许的分线，排除没有唯一主用、维护、停止接入或连接已满的分线。先比较各主入口，同时对计算负载、出口占比和持续压力加权。旧版游戏服的未知指标按中等负载处理。比较权限不能登录。游戏端必须再检查资格和余量，完成持久绑定后才签发原有登录授权。
- **已有角色**。浏览器的 `SessionPool.fresh()` 在同源授权返回后自动比较主用的各条路径。每个入口并行启动一组 3 次无凭据 HTTPS 请求，每次限时 300 ms。全成功时用后两次计算平均值和波动，减少建连的影响。成功测量复用 45 秒，有失败时只复用 5 秒。切换需要至少约 20 ms 的优势。WebSocket 首次握手异常的路径在本机降权 30 秒。全部测量失败优先使用原始入口，重连仍须取得新票据。不会在战斗中因探测分数反复迁移，也不更改地图、分线或代次。
- **数据报**。默认示例为 WSS。若自定义宿主已启用 WebTransport、具备对外 UDP 映射，并能在票据中返回对应的证书指纹，可在清单顶层增加 `"webtransport":{"1":{"2":"https://game01.example.org:8443/wt"}}`。外层键是节点编号，内层键是分线编号。只在首选入口使用这组配置，由客户端现有的自适应传输处理 UDP 不通、超时和回落。备用入口用 WSS。此配置不会创建 UDP 监听器。
- **服主诊断**。登录进程按账号每 30 秒最多接受一次报告，最多保留 4096 条用于近期汇总。版本服务每 10 秒从回环口读取同组摘要。运行总览显示近两分钟有报告的节点、人数、耗时中位数、波动及未响应比例。报告不含游戏票据或线路地址，只用于展示。超时、TLS、跨域配置错误都可能产生未响应。参考 [Steam 的线路测量说明](https://partner.steamgames.com/doc/api/ISteamNetworkingUtils)，接入估计与游戏实际路径可能不同。请结合出口压力和副本路径判断，不能把 HTTP 失败率当成 UDP 丢包率。
