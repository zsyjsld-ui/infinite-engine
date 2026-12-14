# 用资源服管理一个跨云游戏组

适用于 [Linux 自动安装](../../docs/CORE.md#通过资源服自动部署新机) 的独立分线示例。使用三台固定投票机，可另外增加只承担游戏的宿主。每台一核、2 GiB、5 Mbps 时，启动器按可用 CPU 核数设置预算，单核内存预算封顶 2048 MiB，再取 Linux 可见物理内存和根 cgroup v2 限制中的较小值。部署前仍需用实际游戏和峰值人数压测。

## 固定入口

| 进程 | 本机监听 | 对外提供 |
| --- | --- | --- |
| 资源服 `resources` | 127.0.0.1:8920 | HTTPS 代理仅转发 `/assets/` |
| 资源服 `launch --portal` | 127.0.0.1:8921 | 服主通过 SSH 本地转发使用 |
| 资源服 `login.py` | 127.0.0.1:8922 | 同源 HTTPS 仅转发 `/session`、`/session/maintenance` |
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
