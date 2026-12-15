# 用资源服管理一个跨云游戏组

适用于 [Linux 自动安装](../../docs/CORE.md#通过资源服自动部署新机) 的独立分线示例。可从一台游戏机逐步扩容，也可直接部署三台独立投票机。三份投票副本分散后，再加入的机器只承担游戏。每台一核、2 GiB、5 Mbps 时，启动器按可用 CPU 核数设置预算，单核内存预算封顶 2048 MiB，再取 Linux 可见物理内存和根 cgroup v2 限制中的较小值。部署前仍需用实际游戏和峰值人数压测。

## 固定入口

| 进程 | 本机监听 | 对外提供 |
| --- | --- | --- |
| 资源服 `resources` | 127.0.0.1:8920 | HTTPS 代理仅转发 `/assets/` |
| 资源服 `launch --portal` | 127.0.0.1:8921 | 服主通过 SSH 本地转发使用 |
| 资源服 `login.py` | 127.0.0.1:8922 | 同源 HTTPS 转发登录和维护查询，按需启用下文两条接入接口 |
| 每台游戏服 `launch` | 管理台 127.0.0.1:8910，启用登录后游戏端口在加密组网地址的 19100–19103 | 本机 TLS 代理只开放各分线 WSS |

资源服加入同一加密网络。游戏服允许管理入口访问配对 TCP 8911，允许登录进程访问上述四个游戏端口，并仅允许可信部署机通过 SSH 使用升级助手。资源服不占存档席位。三机投票组按[统一入口授权](../../docs/CORE.md#管理主控自动接管)完成一次性绑定。示例命令各自独立运行，路径请按实际部署调整。

```sh
resources /srv/public 200 8920
launch --portal --port 8921 --data /srv/owner/portal
```

服主电脑运行 `ssh -N -L 127.0.0.1:18921:127.0.0.1:8921 owner@resource.example.org`，打开 `http://127.0.0.1:18921/`。网页保留原三席管理权限。通过 SSH 在资源服运行下面的命令可管理全组版本，额外游戏机也纳入检查。首次配对、撤销和增减成员仍按原授权流程操作。[OpenSSH 本地转发说明](https://man.openbsd.org/ssh.1)

## 一台资源服加一台游戏服

适用于新建独立分线组。先用资源服提供下载、登录分配、备份和管理，第一台游戏服运行全部分线。随后按需增加游戏宿主，最多增加 8 台。示例只有四条可独立调度的分线，更多机器可以待命，无法把同一场战斗拆给多台机器。原有整区和三机组请保留原数据目录与启动方式。

| 游戏服数量 | 当前保护范围 | 服主应检查 |
| --- | --- | --- |
| 一台或两台 | 三票都在首机。第二台可以承担空闲分线，首机故障仍会停服 | 资源服异地备份是否已校验 |
| 三台以上，迁移中 | 逐份迁移，暂时可能只有两票响应 | 保持各机在线，不要重装或移动目录 |
| 三台分散完成 | 三份副本各占一台。剩余两票互通、有足够容量时可接管分线 | 独立故障域、三票响应、每条分线都有唯一主用 |

资源服不计入上表。三台游戏服使用不同的组网地址，只能证明地址不同。请向云厂商核实物理宿主和存储是否独立。

### 第一次开服

1. 准备上表的加密组网、TLS 代理、SSH 和 Python 工具。不同云的机器用各自的组网地址。示例使用 IPv4，使用 IPv6 时在 `--voter` 里用方括号，清单里填写不带方括号的规范地址。只在游戏机的加密组网内允许相互访问 TCP 8911 和每台机器的副本端口。四条分线使用 TCP 9100–9103，首机还需保留 TCP 9108–9111、9116–9119。资源服只需访问管理 SSH、登录端口和部署助手。所有管理台只监听回环。
2. 在资源服建私有工作目录 `/srv/owner` 和子目录 `portal`，权限 0700。单独创建公开资源目录 `/srv/public`。将本目录放在 `/opt/infinite-fleet`。在私有工作目录创建 `fleet.json`，首次省略组号。`starter` 是持有存档的游戏机编号。

~~~json
{
  "starter": 1,
  "origin": "https://assets.example.org",
  "public": "/srv/public",
  "nodes": {"1": "game01"},
  "routes": {"1": ["10.10.0.1", "wss://game01.example.org"]}
}
~~~

3. 在 `/srv/owner` 执行 `python3 /opt/infinite-fleet/fleet.py init`。只向首机安全传送 `node-1.json`。可用[跨云安装器](../../docs/CORE.md#通过资源服自动部署新机)仅生成 01 的独立分线脚本，完成系统安装后先按下文“[一份私有清单](#一份私有清单)”第 2、3 步安装助手和凭据，安全重启使凭据生效，再开区。也可用下列命令单独启动，密钥文件只含专用配置中 `key` 的 64 个十六进制字符，权限 0600。独立启动支持开服、登录、备份和扩容。网页版本切换还需要安装器的 systemd 服务与受限 SSH 助手。

~~~sh
launch --partitioned --node 1 --data /var/lib/infinite-worker --port 8910 \
  --voter 10.10.0.1:9100 --pair-port 8911 --game-mbps 5 \
  --entry-key /opt/infinite-worker/entry.key
~~~

4. 在资源服用独立的受信 SSH 身份保持下列本地转发。`game01-console` 只需转发到游戏机的 127.0.0.1:8910，与执行版本助手的 SSH 别名分开。将首机的 `admin.key` 通过私密通道写入 `/srv/owner/portal/starter.link`，单行内容为 `18910/首机管理密钥`，权限 0600。不要把密钥写入命令行、日志或网页。用全新的入口目录，不能与已绑定的三机入口混用。

~~~sh
ssh -NT -o StrictHostKeyChecking=yes -o ExitOnForwardFailure=yes \
  -o ServerAliveInterval=15 -L 127.0.0.1:18910:127.0.0.1:8910 game01-console
~~~

5. 启动上表的 `resources` 和 `launch --portal`。服主电脑只需 SSH 到资源服，用资源服自己的 `portal.key` 登录。这里不需要三机入口码。在“开服组网”选择“单机开服”，核对配置后一键开区。等四条分线都已接管，在资源服运行以下命令。首次 `prepare --portal` 从首机确认组号并写回清单，保留 `init` 创建的专用密钥。随后只用 `prepare`。

~~~sh
cd /srv/owner
python3 /opt/infinite-fleet/fleet.py prepare --portal /srv/owner/portal
python3 /opt/infinite-fleet/vault.py capture /srv/owner/portal
python3 /opt/infinite-fleet/web.py --config /srv/owner/fleet.json --portal /srv/owner/portal
~~~

6. 按下文第 4 步把 `login.json` 交给独立登录进程。`web.py` 常驻时会自动备份，即使版本助手暂不可用也会尝试。首次开放登录前应检查首页“异地备份”已校验、所有分线可直连、账号服务能正确签发票据。请只代理下文列明的公开接口，整个 `/internal/` 仅供本机使用。单机网页升级或回退要求五分钟内有完整备份，重启期间会停服。已有扩容宿主时，渐进扩容组暂不支持自动切换首机版本。请保留投票节点，勿为升级解除配对。命令行升级前请手动确认备份。

### 运行中增加游戏服

1. 先部署同一版本、相同独立分线配置、唯一节点号和新的持久目录。新机只登记，**不能点击单机开服**。为其设置私网权限和独立的 WSS 域名，检查所有分线的 TLS 路由。
2. 保留原 `starter`、`group`、首机地址等信息，向 `nodes` 和 `routes` 分别追加 `"2":"game02"` 与 `"2":["10.10.0.2","wss://game02.example.org"]`。执行 `fleet.py prepare`，仅向新机分发 `node-2.json`。安装专用密钥并让新机带密钥启动。将新的 `login.json` 以私有权限原子替换登录进程的配置副本。登录进程约每三秒检查一次，只有原组、原节点、地址和密钥都不变的纯新增配置才会自动加载。修改或删除旧条目需检查后重启登录进程。
3. 在新机本地管理台生成五分钟有效的 `IEH1` 运行组加入码。在资源服“开服组网 → 加入运行中的服务器组”粘贴并确认。登录进程和新机通过一次性挑战核对组号、编号、地址及密钥。未加载新配置或密钥不匹配会拒绝加入。此检查无法验证公网 TLS、DNS 和玩家的实际线路。
4. 查看“分线调度”。连续三次观察到同一个安全方案才迁移空闲分线，交接前会复核在线和排队连接，其余分线保持运行。交接期间该分线的新登录可能需要短暂重试。全部分线都有人、跨云路径不稳或迁移无收益时，新机待命。原组号、投票席位和存档历史保留。重启 `web.py` 后版本清单会纳入新增机器，登录和游戏服务无需为此重启。

### 三台游戏服自动分散存档

完成上述加入操作后，在资源服“开服组网”查看各机的副本编号。无需另建组或手工复制存档。请提前校验异地备份，所有宿主均使用支持此功能的相同版本，保留首机原来的 `starter` 及管理隧道。

- **等待检查**　至少三台运行中的游戏服使用不同组网地址。调度器检查各宿主负载、线路和协议，连续三轮选出相同目标，且每条分线的三票状态一致后固定迁移计划。等候期间可检查是否有旧版本、维护中的机器、磁盘压力或组网不通。
- **迁移中**　一次移动一票。预复制期间旧票继续工作，所有宿主核对新副本各分线端口，随后封存旧票并校验新机最终记录。此时仍须两票确认写入。迁移会占用部分游戏服带宽。进度停滞时检查上述端口、磁盘空间和机器负载，恢复原机原目录后自动重试。禁止清空或回滚路由记录、复制旧数据目录另起投票进程或跳过封存检查。
- **已分散**　确认页面出现三个不同的副本编号、三份响应和各分线主用。允许退出游戏接管，但必须保留投票进程和目录。投票机不能当普通扩容宿主移除。第四台及以后仍可接手空闲分线。
- **首机失联**　若另两台已持有有效副本，先检查分线接管和登录。首机仍提供渐进组的管理连接与备份读取，失联会暂停这些功能。恢复原机后检查副本追平和新备份时间。未完成分散时优先修复原机，勿在仍有可用多数的情况下导入备份。暂不支持自动替换永久损毁的投票机。

### 恢复异地备份

资源服通过专用隧道逐条读取存档，每条要求首机可导出的状态获得两票确认。分散后首机校验本地镜像，并核对另一票的有效任期、日志位置和摘要。按 64 KiB 分块验 SHA-256，只下载缺失或损坏的块。默认持续传输净载荷约 256 kbit/s，另有索引、SSH 等开销。备份成功后等 60 秒再拉取，失败后等 15 秒重试。未完成的批次不会替换上次完整备份。私有 `backups/<组号>` 保留最近 24 个有变化的批次，不变时刷新最近一次校验时间。

各条分线分别取已持久化的状态。备份时间显示本次采集开始时刻。崩溃后可能损失上次成功采集以后的写入，以及当时还没提交的变更。存档提交间隔、采集耗时、线路和重试都会影响恢复点。独立分线不提供跨分线同一时刻的业务快照。请另行保护账号数据、入口配置、密钥、版本清单和自有业务数据。资源服与首机应在不同故障域，建议对私有备份另做离线留存和定期恢复演练。

~~~sh
cd /srv/owner
python3 /opt/infinite-fleet/vault.py list
python3 /opt/infinite-fleet/vault.py export /srv/owner/rescue/recover --generation 0
~~~

1. 管理隧道断开时，先检查 SSH 与首机。只要版本管理进程可用，首页仍可只读查看资源服的最近记录。只有确认原机不能恢复并**永久隔离旧组**后才启用恢复副本。停止所有旧宿主，隔离旧投票端口、控制通道和玩家入口，防止出现两个能写的世界。
2. 暂停自动备份后列出批次，0 为最近一次。只导出到不存在的私有目录。将导出的整个 `recover` 目录安全复制到新首机的 `<数据目录>/node-1/recover`，按实际节点号替换 1。目标须为从未开服的空白环境，保证服务账号有读权限，使用相同版本和相同分线清单。
3. 在全新的管理目录、入口目录和服务数据目录按第一次开服步骤操作。初始化会先逐条验证全部文件的哈希、原历史、日志标记和快照格式，再用新密钥重建三份投票副本。任一文件损坏就停止。若中途发生磁盘故障，请保留失败目录，修复后从另一空白目录重试。正常重启沿用已建立的历史，不会再次导入。
4. 新部署使用新的组号和登录授权。核对角色和分线，重新关联账号服务、登录、WSS 与备份，验证可恢复后再开放入口。旧扩容机器须以新身份重新登记，旧版本批次和旧管理授权不能直接复用。

## 一份私有清单

管理脚本和配置放在公开目录外，限制目录权限为 0700。资源下载、登录、管理使用独立系统账号。登录进程仅获得单独复制的 `login.json`，不授予 SSH 或管理密钥。资源服安装 Python 3.10+ 和 OpenSSH 客户端，将本目录放到 `/opt/infinite-fleet`。在私有工作目录创建 `fleet.json`，以下为三机投票组示例。组号看“开服组网”，每个节点编号对应可信 SSH 别名、加密组网 IP 和玩家可达的 WSS 域名。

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

登录进程只为已验证身份查询分线。并发重连复用两秒内的路由结果。只有一个主用响应时才向它申请真正的游戏票据，核对代次，保留限流与维护提示。客户端随后直连游戏机。每台游戏机配置独立 TLS，公网不转发节点的登录、管理和存档接口。

### 公网入口限流

登录进程在验证授权后、查询分线前执行下表。每个进程单独计数，三个入口各用独立额度。账号按已验证的 ID 归并，换票和切换角色槽沿用原有记录。

| 入口 | 每秒请求数 | 最大并发 | 同一账号 |
|---|---:|---:|---|
| `/session` | 256 | 24 | 4 秒内 4 次，同时 1 次 |
| `/session/maintenance` | 256 | 4 | 4 秒内 4 次，同时 1 次 |
| `/session/choices` | 16 | 4 | 选线授权不包含账号，使用入口总额度 |

超限返回 HTTP 429、`Retry-After` 和 `X-Reconnect-Ms`，不签票。进程内的可信新角色分配仍可工作。在线增加游戏机时保留计数，重启进程后重新开始。只允许本机访问 `/internal/quality`，其中 `limited` 为各入口累计限流次数，`sources` 为来源保护状态与计数。配套的资源服 `web.py` 每 10 秒按组号核对并提取计数，服主登录管理台后可在「运行总览 → 网络防护」查看。无需启用玩家线路探测。内网查询失败或组号不符时隐藏登录入口数据。

**可选的登录入口临时封禁**。默认忽略所有来源请求头。仅在登录进程只允许本机可信代理转入、代理能取得真实来源且所有公开登录路径都覆盖写入下例的 `X-Infinite-Source` 后，才在 `fleet.json` 中设置 `"proxySource": true`。执行 `prepare`、私下更新 `login.json` 并重启登录进程。关闭时显式设为 `false` 并重复上述步骤。切勿对公网开放 8922、`/internal/` 或允许其他应用绕过代理写入这个头。启用后要求恰好一个有效 IP，缺失、重复或带转发链均返回 400。登录服务不解析 `X-Forwarded-For`。

同一 IPv4 或 IPv6 /64 在首次异常起 30 秒内，因非空且签名无效的凭据收到至少 8 次 401、首尾至少相隔 2 秒时，暂停该来源的公开登录请求 60 秒。其间返回 429 和剩余等待时间，重试不续期。缺少凭据、签名正确但过期或用途不符均不计入。最多保留 4096 条观察或封禁记录，表满后保留原有记录并累计未记录次数。共享出口下其他玩家登录也可能受影响。启用前先核实代理没有把多名玩家都标成同一台中转机。

游戏宿主按[连接入口保护](../../docs/PROTOCOL.md#连接入口保护)处理直连。使用私网反向代理时，在公网代理补上每个来源的[请求限速](https://nginx.org/en/docs/http/ngx_http_limit_req_module.html)和[并发限制](https://nginx.org/en/docs/http/ngx_http_limit_conn_module.html)。以下为 Nginx 示例，先按共享出口下正常玩家的登录峰值校准。只用真实连接来源计数。上游另有负载均衡器时，仅为可信的上游地址配置 [realip](https://nginx.org/en/docs/http/ngx_http_realip_module.html)，不要直接使用玩家提交的转发头。

先确认 Nginx 带有 `http_limit_req` 和 `http_limit_conn` 模块。部分精简版缺少这些模块。将所用共享区放入各自的 `http` 块，配置完成后用 `nginx -t` 验证。

```nginx
limit_req_zone  $binary_remote_addr zone=player_login:10m rate=16r/s;
limit_conn_zone $binary_remote_addr zone=login_inflight:10m;
limit_req_zone  $binary_remote_addr zone=player_ws:10m rate=16r/s;
```

资源服 HTTPS 入口可在 `server` 块中使用下例。仅开放列出的接口，并根据实际需要删去可选路径。保留登录进程返回的重试提示。

```nginx
location ~ ^/session(?:/(?:maintenance|choices|quality))?$ {
    limit_req zone=player_login burst=32 nodelay;
    limit_req_status 429;
    limit_conn login_inflight 12;
    limit_conn_status 429;
    client_max_body_size 1k;
    proxy_cache off;
    proxy_intercept_errors off;
    proxy_set_header X-Infinite-Source $remote_addr;
    proxy_pass http://127.0.0.1:8922;
}
```

游戏机使用 [Nginx WebSocket 代理](https://nginx.org/en/docs/http/websocket.html)。下面是第一条分线，其他三条依次映射至 19101、19102、19103，使用该机自己的组网地址。各分线共用 `player_ws`。

```nginx
location = /line/1/ws {
    limit_req zone=player_ws burst=32 nodelay;
    limit_req_status 429;
    proxy_pass http://[fd7a:115c:a1e0:1::1]:19100/ws;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_set_header Cookie "";
    proxy_set_header Authorization "";
}
```

资源服失联时，已直连的玩家可继续游戏。单一登录入口会影响新登录与断线重连，统一管理入口和新版本分发也会暂停。可在另一故障域部署独立登录副本与受信入口，实现冗余。三机投票组的存档多数派和故障接管独立工作。渐进扩容组在资源服离线时暂停异地备份。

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

- **自动分流**。仅在新角色尚无存档归属时，可信账号服务可用 `broker.select_slot([1, 2, 3, 4])` 从已授权、可互换的分线中挑选。此处 `broker` 是已按登录清单创建的 `login.Broker` 实例。优先选择正常接入、无压力、负载低的主用。计算与出口取较高占比，每 5 个百分点一档。同档先按机器轮转，再按该机分线轮转。一台机器承载三条分线时，也只占一次机器轮转机会。单机仅有放慢接入的分线时可以选用。全部维护、仅限近期重连、无唯一主用或已满时返回 `None`，等待后重试。该建议不预留名额。请在账号服务中原子检查并保存角色归属后，再按实际归属签发登录授权。已有角色只向原分线当前主用申请票据。临时限流时遵守 429 重试提示。
- **新角色**。参考 [GameLift 的玩家延迟策略](https://docs.aws.amazon.com/gameliftservers/latest/developerguide/queues-design-latency.html)，账号服务可用 `login.issue_choices(secret, [1, 2, 3])` 签发默认 60 秒的独立比较权限。网页调用 `await sessions.recommend(permission)`，得到建议的 `slot`、分数和探测毫秒数，暂无候选时返回 `null`。最多比较 4 条允许的分线，排除没有唯一主用、维护、停止接入或连接已满的分线。浏览器优先排除探测全失败的入口，再优先选择不在放慢接入的分线，结合网络质量、计算负载、出口占比和持续压力评分。同分沿用资源服轮转顺序。详见[整机接入保护](../../docs/CORE.md#整机接入保护与断线诊断)。旧版游戏服的未知指标按中等负载处理。比较权限不能登录。游戏端必须再检查资格和余量，完成持久绑定后才签发原有登录授权。
- **已有角色**。浏览器的 `SessionPool.fresh()` 在同源授权返回后自动比较主用的各条路径。每个入口并行启动一组 3 次无凭据 HTTPS 请求，每次限时 300 ms。全成功时用后两次计算平均值和波动，减少建连的影响。成功测量复用 45 秒，有失败时只复用 5 秒。切换需要至少约 20 ms 的优势。WebSocket 首次握手异常的路径在本机降权 30 秒。全部测量失败优先使用原始入口，重连仍须取得新票据。不会在战斗中因探测分数反复迁移，也不更改地图、分线或代次。
- **数据报**。默认示例为 WSS。若自定义宿主已启用 WebTransport、具备对外 UDP 映射，并能在票据中返回对应的证书指纹，可在清单顶层增加 `"webtransport":{"1":{"2":"https://game01.example.org:8443/wt"}}`。外层键是节点编号，内层键是分线编号。只在首选入口使用这组配置，由客户端现有的自适应传输处理 UDP 不通、超时和回落。备用入口用 WSS。此配置不会创建 UDP 监听器。
- **服主诊断**。登录进程按账号每 30 秒最多接受一次报告，最多保留 4096 条用于近期汇总。版本服务每 10 秒从回环口读取同组摘要。运行总览显示近两分钟有报告的节点、人数、耗时中位数、波动及未响应比例。报告不含游戏票据或线路地址，只用于展示。超时、TLS、跨域配置错误都可能产生未响应。参考 [Steam 的线路测量说明](https://partner.steamgames.com/doc/api/ISteamNetworkingUtils)，接入估计与游戏实际路径可能不同。请结合出口压力和副本路径判断，不能把 HTTP 失败率当成 UDP 丢包率。
