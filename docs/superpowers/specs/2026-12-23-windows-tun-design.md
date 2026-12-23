# Windows TUN 支持设计分析

日期：2026-12-23
状态：分析稿（未实现）

> **2026-12-23 验证补充**：S0 spike 已在本机（Windows 11 26100，x86_64 MSVC，
> rustc 1.98）完成，结果见文末「S0 验证结果」——编译面结论比本文原始预估更乐观。
>
> **2026-12-23 S1 落地**：`tun_routes_windows.rs`、`tun_auth_windows.rs`、
> `tun_embed::has_cap_net_admin`（Windows=管理员令牌）、`tun_env` IPv6 告警分支。
> 实现修正：① 适配器描述映射走注册表 `NetCfgInstanceId` ↔
> `ConvertInterfaceLuidToGuid` 精确映射（别名↔描述关键词关联不可行——Wintun 的
> FriendlyName 与 DriverDesc 完全不同词）；② `ConvertInterface*` 系列在
> windows-sys 0.61 位于 `NetworkManagement::IpHelper` 模块而非 Ndis。
>
> **2026-12-23 S2 落地（v1 决策修正）**：`tun_setup`/`tun_release` 去 gate、
> `tun_embed` Windows start/stop（进程内数据面，与 Linux 同一套 tun2proxy 调用）、
> `tun_env` wintun.dll 检测、`tun_routes_spec::detect_default` Windows 分支。
> 防环核心已实现：`egress` 重构为跨平台——DNS 报文纯逻辑共享，Windows 出站用
> `IP_UNICAST_IF` 绑定物理出口，内部解析改为绑定接口直连 UDP 查询系统 DNS
> （`GetAdaptersAddresses` 枚举），gate 自检的 `dns_lookup_plain` 不绑定（经
> TUN 得 fake-IP）。
> **§4 v1 决策修正**：放弃「按需 UAC tun-worker 辅助进程」作为第一形态，改为
> 「数据面进程内运行 + 要求以管理员启动 daemon」（UAC 由用户启动时授予；tun2proxy
> 的 Windows 后端在本进程内创建 wintun 适配器，句柄生命周期即 fail-open 边界，
> 与 Linux 设备绑定路由语义等价）。worker/服务模型推迟到 v2（S4+）。
> 门禁：workspace check/clippy/test 全绿（daemon_ipc e2e 除外——DSH 沙箱禁止
> 命名管道与注册表写入，`\\.\pipe\...` 创建报 os error 5，属环境边界非代码问题）。
> 剩余：S4（真机管理员端到端 + 打包）。
>
> **2026-12-23 S3 落地**：① DNS 接管（`tun_dns_windows`：TUN 适配器 DNS →
> fake-IP 池内占位地址 + 启停 flush 缓存；只改 TUN 适配器，不碰物理适配器，
> 适配器销毁即还原，收敛「还原失败断网」风险面；接管失败即回滚 TUN）。
> ② 回环上游豁免（`ExemptWatcherWindows`：引擎代解析上游域名（绑定物理口的
> 旁路视角）→ 对「上游服务器 + 系统 DNS」装 `/32 via 原网关` bypass 路由，
> 周期重解析变化才重装；解析失败进 UNPROTECTED 禁转发，看门狗兜底）。
> 全链路至此完整：权限 → 冲突预检 → 路由接管 → 出站防环 → 上游豁免 →
> DNS 接管 → 数据面 → 自检闸门。门禁：workspace clippy -D warnings + 全测试
> 通过（daemon_ipc e2e 仍因沙箱命名管道限制除外）。剩余 S4 需人工管理员终端。
>
> **S4 准备就绪**：`scripts/verify-windows-tun.ps1`（管理员真机一键验证：
> 管理员校验 → 启 daemon → TUN 启用/适配器/拆分路由/DNS 接管逐项检查 →
> 经引擎访问外网 → 杀进程 fail-open 验证）。release 构建已通过
> （`target/release/proxyone.exe` + wintun.dll 427KB 就位；沙箱构建的 dll 缺失
> 属 build script 降级，真机 `cargo build --release` 会自动复制）。
> daemon 提权错误文案已按平台区分（Windows 显示 grant_hint）。
>
> **S4 探针就绪**：`crates/proxyone-core/examples/tun_priv_probe.rs`——特权环节
> 一键自检（建 wintun 适配器 → 就绪检测 → 拆分路由装/校验 → DNS 接管/校验 →
> fail-open（销毁适配器后拆分路由自动消失）→ revert 幂等回收），全程可逆。
> 管理员终端运行：`cargo run --release -p proxyone-core --example tun_priv_probe`；
> 或用 `scripts/verify-windows-tun.ps1` 做全链路（含引擎与真实流量）验证。
> 待人工执行（UAC 授权不可由会话代劳；已尝试代运行，UAC 被取消）。
>
> **2026-12-23 真机首轮反馈修复**：① 探针 [4]「拆分路由未出现」为**校验代码
> 误报**——`route print` 行首是对齐空格（不止 2 个），`starts_with("  0.0.0.0")`
> 匹配不到；`post_apply` 本身返回 Ok（否则会打印 API 错误），已改为按列解析
> （目的 ∈ {0.0.0.0,128.0.0.0} 且掩码 128.0.0.0）并附诊断输出。② 真机暴露提权
> UX 缺口：GUI 点启用 TUN 被「后台服务缺少 cap_net_admin」挡住且无出路。
> 已补齐 v1 提权模型：`daemon_launch::spawn_daemon_elevated`（ShellExecuteW
> runas + `cmd /c start /min`，控制台最小化可见便于排障）+ 设置页 TUN 卡片
> 「以管理员启动后台服务（UAC）」按钮（先停非提权实例→提权重启→GUI 经同一
> 用户 SID 管道重连）；`set_tun` 的 Windows 拦截文案改为指向该按钮。
>
> **2026-12-23 S4 特权链路真机验证：✅ PASSED**（管理员探针 7/7）：
> 建适配器（ifIndex=49）→ 就绪检测 → 拆分路由安装确认（证实此前失败确为
> 校验误报）→ DNS 接管（适配器 DNS → 198.18.0.1）→ **fail-open 成立**
> （销毁适配器后拆分路由自动消失）→ revert 幂等回收。提权模型 / 路由接管 /
> DNS 接管 / 冲突预检四个环节至此全部真机验证。剩余：GUI 提权（UAC 按钮）+
> 真实流量的全链路 e2e（需用户在真实配置上操作：设置页「以管理员启动后台
> 服务」→ 开启 TUN → 观察自检日志）。
>
> **2026-12-23 S4 全链路 e2e：✅ PASSED**（`examples/tun_e2e.rs`，自包含无需真实
> 上游/外网：本地 SOCKS5 前向器 + 本地 HTTP 目标）。真机证据链：预检通过
> （wgtun3 共存）→ IPv6 告警 → **回环上游豁免修复生效**（bypass 0 个上游服务器
> ——回环地址不进 TUN，装 bypass 反而会破坏回环上游连接）→ tun2proxy/wintun
> 0.14 建适配器 → 本机真实后台流量全部被 TUN 抓走并经引擎选路 → fake-IP
> （e2e.proxyone.test → 198.18.0.0）→ fake-IP → TUN → 引擎 → 前向器 → 目标
> 200 ✅ → 自检闸门正确触发回滚（gate 探 HTTPS 测试 URL 经假上游失败 →
> 「启用前链路正常，已回滚」→ 路由还原 + 适配器销毁）→ fail-open ✅。
> 目标七项能力全部真机验证。已知非目标项（记录于 §6/风险）：UDP ASSOCIATE
> 未实现（QUIC 回落 TCP，与 Linux 一致）——**已于 2026-12-24 补齐，见 §9/§10**；
> IPv6 数据面未实现（告警提示）。
> e2e 里自检回滚是假上游无法过 HTTPS 测试 URL 的必然结果，非缺陷。
>
> **2026-12-23 真机首轮日常使用反馈 → 回环上游豁免（方案 A）落地**：用户真实
> 配置（clash/mihomo:7890 + fmclient/ApexCore:8890 均为本机客户端）开 TUN 后
> 经引擎全部超时、tun2proxy 刷 `Too many sessions over 200`——回环上游出站被
> TUN 抓回形成环路（Linux 用 nftables 按进程打标解决，Windows 无等价手段）。
> 经 6 轮小规模技术验证（`examples/tun_sniff_{probe,timing,follow,crosscheck,e2e}.rs`）
> 确立**方案 A：嗅探上游进程的节点连接**：
> - E1 节点协议：两上游均为 **TCP**（此前「clash 是 UDP 节点」为误判——短连接
>   流量一停即关闭，采不到）；E2 空闲远端 5/5 轮稳定；E3 流量中节点 96% 采样
>   可见、首见 <1ms；E4 断开 0.15ms 撤下、新连 123ms 跟上；E5 与 netstat 逐条
>   一致；**E6 语义闭环：TUN 黑洞接管下，无 bypass 对照组 000 超时，装 bypass
>   后 204——路由层豁免真实有效**（3.6s 为节点本身基线，bypass 零额外延迟）。
> - 实现：`tun_peers_windows.rs`（`GetExtendedTcpTable` OWNER_PID：监听端口 →
>   属主 PID → ESTABLISHED 远端 IP）；`ExemptWatcherWindows` 改为嗅探驱动，
>   集合变化才重装，**节点切换时撤下旧节点的 bypass**（防残留累积）；识别不到
>   （未运行/UDP 类节点/空闲）的上游进 UNPROTECTED 禁转发。
> - 验证中修掉两个真 bug：IP/端口字节序解析反了（fmclient 曾解析成 1.0.0.127）。
> - 已知边界：TUN 启用瞬间上游空闲则首次嗅探为空 → 暂禁转发直至有流量（秒级，
>   日志提示）；UDP 类节点（hysteria/tuic）不在 TCP 表内，不可豁免。
>
> ## 9. UDP 支持方案与可行性验证（2026-12-24）
>
> 需求：TUN 长期开启下游戏/WebRTC/QUIC 等纯 UDP 流量可用。调研结论：
> - **tun2proxy 侧零改动**：对 SOCKS5 上游的 UDP 已走标准 UDP ASSOCIATE
>   （`handle_udp_associate_session`，`udp_associate=true`），客户端完整；引擎拒绝
>   0x03 是唯一缺口。
> - **协议层零手写**：tun2proxy 依赖的 `socks5-impl` crate 自带服务端 UDP ASSOCIATE
>   （`UdpAssociate::reply` / `AssociatedUdpSocket` 报文封拆 / `wait_until_closed`），
>   `server`+`client` 为可选 feature（仅拉 async-trait），**无新增依赖**。
> - 借鉴：hev-socks5-tunnel（UDP relay 模式/会话超时）、mihomo（NAT 表超时）。
>
> 方案：引擎 SOCKS5 入口改用 `socks5-impl::server`（CONNECT 迁移保持业务链路
> 不变，UDP ASSOCIATE 走新 `udp_relay`）；UDP 选路复用 `router`（规则/分流/
> fake-IP 域名语义与 TCP 一致）；Direct 出站绑物理口（Linux SO_MARK / Windows
> IP_UNICAST_IF），socks5 上游做 UDP ASSOCIATE 级联，http 上游拒绝；排除 53 端口；
> 10s 空闲超时 + 控制连接关闭即回收 + 全局上限；`TunConfig.udp_enabled` 默认开。
>
> **可行性验证（均真机通过）**：
> - V1–V5（`spike-udp-relay/`）：socks5-impl 服务端 UDP 中继 ↔ tun2proxy 同源客户端
>   协议配对 ✅、多会话隔离 ✅、**域名目标（DomainAddress）经服务端解析转发 ✅
>   （fake-IP 场景域名语义可直接进引擎）**、控制连接关闭中继退出 ✅、CONNECT 与
>   UDP ASSOCIATE 共存 ✅。验证中发现：域名解析需优先 v4（本期仅 v4 数据面）。
> - S1（`examples/tun_udp_bypass.rs`）：Windows 下 `IP_UNICAST_IF` 对 UDP 有效——
>   TUN 黑洞接管时，未绑物理口的 UDP 超时，绑物理口的收到 DNS 应答 ✅。
>   方案「最可能的平台坑」不成立。
> 结论：方案可行，可按 S1–S7 实施。

> ## 10. UDP 实现与验收（2026-12-24，实施完成）
>
> ### 10.1 落点
>
> - `engine/egress.rs`：新增 [`udp_socket_bound`]（Linux `SO_MARK` / Windows
>   `IP_UNICAST_IF`，回环目的跳过绑定）、[`resolve_out`]（旁路时走内部解析，
>   非旁路时 tokio 解析并过滤 IPv4）。Windows `new_bound_socket` 自持
>   `WSAStartup`（裸 `socket()` 不经 std 惰性初始化，实测 10093）。
> - `engine/udp_relay.rs`（新）：一条 UDP ASSOCIATE = 一张 NAT 表，表项键
>   `(客户端源地址, Address)`；Direct 绑物理口直连、Upstream 对 socks5 上游做
>   `socks5-impl::client::SocksDatagram` 级联；http 上游跳过（限速告警）；
>   `tun.udp_enabled=false` 回 0x07（旧行为）；丢弃 FRAG≠0 与 dst:53；
>   10s（可配）空闲回收 + 控制连接关闭整体回收 + 全局上限 1024
>   （`CountGuard` 建立中即占位）；流量经 `traffic_callbacks` 实时入账上游
>   累计字节；告警经 `RateLimit` 10s 限流。
> - `engine/socks5.rs`：改用 `socks5-impl::server`（`IncomingConnection::authenticate`
>   → `wait_request`）。CONNECT 业务链路不变（`router::connect_tracked` →
>   `CountingStream` → `rules::relay`）；UDP ASSOCIATE → `udp_relay::serve`；
>   BIND 回 0x07。`socks5-impl 0.10.3` 在 `proxyone-core` 作为通用依赖
>   （TUN 平台与 tun2proxy 已用的是同一 0.10.3，锁文件无新增 crate）。
> - `proxyone-types`：`TunConfig.udp_enabled`（默认 true，`skip_serializing_if =
>   "is_true"`）、`udp_timeout`（默认 10s，`skip_serializing_if` 默认值）；
>   `proxyone-core/config.rs` sanitize 将 `udp_timeout` 夹到 3..=300s。
> - 选路：`router::plan_route_with_split` 的结论与 TCP 同源——`Rule(Direct)` /
>   `DirectWithoutRule` / `Split(Direct)` 直连，其余走上游优先级链（CF 规则在
>   UDP 上不拨优选 IP，走链；链为空即直连）；规则动作记录（`record_rule_hit`）
>   与 TCP 一致仍只在 TCP 路径。
> - 两条实施中发现并修复的坑：
>   1. **回包竞态**：读侧任务若在建立任务里启动，回包可能早于 NAT 表登记到达
>      被丢；现在读侧任务由主循环在 `insert` 之后启动（`Session::start`）。
>   2. **Windows UDP 读缓冲**：`tokio::net::UdpSocket::recv(&mut Vec<u8>)` 实测报
>      `WSAEMSGSIZE(10040)`；改为固定 `[u8; 4096]` 切片读。
> - Windows `tun_routes_windows::post_apply`：wintun 适配器「别名可枚举」到
>   「IP 栈可装路由」之间有瞬时窗口，实测 `CreateIpForwardEntry2` 偶发返回
>   `ERROR_NOT_FOUND(1168)`；对 1168/50 做 25×200ms 有限重试。
>
> ### 10.2 验收（本机实测，2026-12-24）
>
> - 单测：`cargo test -p proxyone-core` 200 passed / 2 ignored（新增 11 条：
>   `udp_relay` 8 条含 3 条真实 SOCKS5 入口集成测试——Direct 往返 + 双目标隔离、
>   经另一台引擎 SOCKS5 级联、`udp_enabled=false` 拒绝；`egress` 若干）。
>   全工作区 clippy `--all-targets -D warnings` 0 违规。
> - `examples/tun_udp_e2e.rs`（管理员真机）：fake-IP `198.18.0.0` → TUN →
>   引擎 → 本地上游 SOCKS5 UDP 前向器 → UDP 回声 → 原路返回 25 字节 ✅；
>   上游累计 `bytes_up=164 bytes_down=184 conns=2`；停引擎后适配器销毁
>   （fail-open）✅。
> - `examples/udp_upstream_probe.rs`（无需提权）：引擎开 SOCKS5 入口、上游分别
>   指向用户真实 clash/mihomo `127.0.0.1:7890` 与 fmclient `127.0.0.1:8890`
>   （均探测为 socks5）→ 客户端 UDP ASSOCIATE 发 NTP 查询
>   `time.cloudflare.com:123` → 两者都收到 48 字节应答、`bytes_up/down=48` ✅。
> - 未在本机验证：Linux 分支（`SO_MARK` UDP socket、`resolve_out` 非 Windows
>   路径）仅做了代码审阅——本机未装 Linux target（`rustup target add` 镜像 404），
>   需在 Linux 机 `cargo check` + 真机再验。

## 0. 目标与现状

Linux 侧 TUN 已完整落地（数据面 tun2proxy 嵌入 + rtnetlink 路由 + nftables 出站豁免 +
前置冲突检查 + 自检闸门 + 环路看门狗）。Windows 侧全部走 stub：
`tun_embed::start` 返回 `Unsupported`、`tun_routes` 是空实现、`tun_auth::supported() = false`。
本文分析把 Linux 的每一层映射到 Windows 的等价机制，并给出分阶段实施路线。

接线总览（`engine/handle.rs::tun_setup`，Linux 版序列）：

```
权限预检 → 环境检查 → TunRouteSpec(默认路由探测) → 基线探测
→ 打标+pre_apply(fwmark 规则/旁路表) → 上游豁免 → 数据面(创建设备)
→ post_apply(拆分路由+bypass) → 自检 probe → 失败逐级回滚
```

Windows 版需要替换其中三块系统相关实现，纯逻辑层（`tun_conflict`、`tun_routes_spec`
的规格构建、`tun_gate`、`tun_watch`、`tun_exempt` 的识别/登记状态机）基本可复用。

## 1. 逐层映射：Linux 机制 → Windows 机制

| 层 | 文件 | Linux 机制 | Windows 对应 |
|---|---|---|---|
| 能力预检 | `tun_embed::has_cap_net_admin` | SO_MARK 实测 | 令牌提升检查（`TokenElevation` / `IsUserAnAdmin`），等价实测可用 `GetTokenInformation(TokenElevationType)` |
| 权限授予 | `tun_auth` | setcap cap_net_admin | 无 per-file 能力等价物，靠 UAC：提升的辅助进程或 Windows 服务（见 §4） |
| 设备驱动 | `/dev/net/tun` | 内核 TUN 模块 | **wintun.dll**（官方 WireGuard 用户态驱动，按架构附 amd64/arm64，放 exe 同目录） |
| 数据面 | `tun_embed` | tun2proxy（Linux 设备） | 同一个 tun2proxy crate，Windows 后端即 wintun；`setup=false` 语义保持 |
| 路由 | `tun_routes_linux`（rtnetlink） | fwmark 策略路由 + 旁路表 | Windows API（`CreateIpForwardEntry2`/`GetIpForwardTable2`）或 `route` 命令：拆分路由 0.0.0.0/1+128.0.0.0/1 → TUN ifindex；无 fwmark/多表概念（见 §3） |
| 出站豁免 | `tun_exempt`（nftables mark） | skuid/cgroup 打 fwmark | proxyone 自身出站：socket 绑定物理出口（`IP_UNICAST_IF`）；本机回环上游：对其**服务器 IP** 加 /32 bypass 路由（见 §3.3） |
| DNS 接管 | 路由层天然接管 53 端口 | fake-IP | 需显式改 DNS：把 TUN 适配器设为系统 DNS（`tproxy-config` 可做）+ 启停时 `FlushDns`；或 NRPT 规则（见 §3.4） |
| 环境探测 | `tun_env` | /dev/net/tun、resolved、IPv6 默认路由 | wintun.dll 存在与架构匹配；IPv6 泄漏检查同前（Windows 默认有 IPv6 默认路由，风险更高） |
| 冲突预检 | `tun_conflict` | /proc/net/route + netlink 规则/表 | `GetAdaptersAddresses`（IfType 判 TUN 型）+ `GetIpForwardTable2`（检测他人 0.0.0.0/1 拆分路由） |
| 自检闸门 | `tun_gate` | 不打标 DNS+TCP | 纯用户态 HTTP/DNS 探测，跨平台可复用；Windows 上额外做 DNS 缓存刷新 |
| 防环看门狗 | `tun_watch` | 重复率+全上游 DOWN | 纯逻辑，直接复用 |

## 2. 数据面：tun2proxy 在 Windows 上的可行性

项目已依赖 `tun2proxy = "0.8.8"`（仅 `cfg(target_os = "linux")`）。该 crate 上游
本身支持 Windows（wintun 后端），`Args`/`general_run_async` 接口一致。所需改动：

1. `Cargo.toml`：把 `tun2proxy` 依赖从 `[target.'cfg(target_os = "linux")']`
   扩到 `cfg(any(target_os = "linux", windows))`。
2. 运行时加载 wintun.dll：tun2proxy 的 Windows 设备层在运行时 `LoadLibrary`
   wintun.dll，需随发行版附上（GitHub wintun releases，amd64 与 arm64 各取
   `wintun/bin/<arch>/wintun.dll`，按进程架构选择）。**首个 spike 必须验证**
   当前依赖形态下 Windows 编译是否需要额外 feature（如 `tun` 后端开关）。
3. `args.tun = Some(name)` 在 Windows 上是适配器名；wintun 适配器生命周期与
   句柄绑定：进程被 kill -9 等价（进程终止）时适配器随句柄销毁，挂在它
   ifindex 上的路由自动消失——这与 Linux「设备绑定路由 fail-open」的内核保证
   对应，是 Windows 路由设计的**核心前提**（§3.1）。

`has_cap_net_admin` 的 Windows 版：检查当前进程令牌是否已提升（`TokenElevation`）。
提升前 `start` 直接报「需要管理员权限」，与 Linux 缺 cap 的错误路径对齐。

## 3. 路由与豁免：没有 fwmark 怎么办

Windows 没有策略路由、fwmark、多路由表，Linux 方案的三件套要整体换思路。

### 3.1 接管默认流量

与 Linux 相同的拆分路由手法即可：

- `0.0.0.0/1` 与 `128.0.0.0/1` 两条路由指向 TUN 适配器 ifindex，
  metric 设为 1（比物理默认路由更具体，优先匹配）；
- 用 `CreateIpForwardEntry2`（`GetIpForwardTable2` 遍历做幂等替换），
  或先走 `route add` 命令最快出 spike、二期换 API；
- 路由的 `InterfaceIndex` 绑定 TUN 适配器 → 适配器销毁（含进程被杀）时内核
  自动移除这批路由，恢复直连。revert 时同样显式删除（忽略错误）。

`TunRouteSpec` 的 `fwmark/table/prio` 字段在 Windows 上无意义，规格构建
（`from_config`）应输出平台无关的 `gateway/dev/bypass_hosts`，Windows 实现只消费后者。
默认路由探测不能用 `/proc/net/route`：Windows 版用 `GetIpForwardTable2` 找
目的前缀 0、下一跳非接口自身、metric 最小的活动 IPv4 默认路由。

### 3.2 需要旁路「谁」

Linux 上豁免的对象是「本机回环上游进程的出站」（进程级 mark）。Windows 上
进程级打标不可行，拆成两类处理：

- **proxyone 自身出站**（访问远端上游、健康探测）：在创建每个出站 socket 时
  `setsockopt(IP_UNICAST_IF)` 绑定物理出口接口 index（等价 SO_MARK+旁路表）。
  这需要把 `egress::set_egress_mark` 的抽象扩成平台 API：Linux 打 mark，
  Windows 设置默认绑定接口，所有出站连接工厂统一调用。无需管理员权限。
- **本机回环上游**（如 127.0.0.1:7890 的 v2ray/clash）：它们的出站进程不受
  我们控制，只能路由级旁路：对其**远端服务器 IP** 与 **DNS 服务器**安装
  /32（或带原网关的更具体）路由。域名上游存在鸡生蛋问题（解析本身可能被
  TUN 抓走）——解析由 proxyone 代做（其 socket 已绑物理口），把解析结果
  周期刷新为 bypass 路由；上游换 IP 的窗口期内该上游暂时禁用（复用
  `UNPROTECTED` 登记表 + `tun_watch` 的兜底）。

`ExemptWatcher` 的状态机（识别 → 规则集 → 整批替换 → 周期刷新 → teardown）
保持不变，`imp` 换成 Windows 实现：`listeners` 改读 `GetExtendedTcpTable`
（本机回环上游是否在监听），规则集从 nft 规则换成「bypass 路由清单」。
`classify`/cgroup 识别不再需要，可收敛为「端口在监听 → 代解析 + 装 bypass 路由」。

### 3.3 fail-open 与残留

- 拆分路由与 bypass 路由都绑定具体 ifindex：TUN 适配器随进程死亡消失，
  拆分路由随之消失（fail-open 成立）。
- bypass 路由指向**物理口**，进程死亡后**不会**自动消失——这正是 Linux 上
  「fwmark 规则/旁路表残留」的对应物，处理方式也相同：每次 apply 幂等写 +
  启动时按固定标记（路由 metric 或专用协议字段无法标记，故按「目的 IP +
  下一跳 == 当前网关」启发式清理，或像 Linux 一样靠幂等重写隐式覆盖）。
  二期可给 bypass 路由写一个独立的持久化清单（SQLite 配置库已有），启动时精确回收。

### 3.4 DNS 接管

Linux 上拆分路由顺带把 53 端口流量抓进 TUN，fake-IP 天然生效；Windows 上
系统解析器按「适配器 DNS + 跳数」选服务器，必须显式接管：

- 推荐：把 TUN 适配器的 DNS 设为 fake-IP 池内/池旁的任意地址并把它设为
  首选（`tproxy-config` crate 的 Windows 实现已封装这套，tun2proxy 的
  `setup=true` 走的就是它；我们可以只借其 DNS 部分，路由仍自管）；
- 启用时 `IpFlushDns`/`ipconfig /flushdns`，否则旧缓存里的真实 IP 会让
  域名绕过 fake-IP（自检闸门里 `dns_hijacked=false` 的 Windows 主因）；
- 停用时必须还原原 DNS 并再 flush（否则断网级事故）。
- systemd-resolved 的 Windows 等价干扰源是 DoH（浏览器内置）与 NRPT 规则：
  写进 `tun_env::environment_advisories` 的 Windows 分支即可，不阻塞启用。

### 3.5 IPv6 泄漏

P1 数据面仅 IPv4，而 Windows 桌面环境默认带 IPv6 默认路由（比 Linux 测试环境
更常见），泄漏概率高。两个选择：默认给 `::/1 + 8000::/1` 装黑洞路由（TUN 无 v6
时等于断 v6，安全但激进）或仅告警（同 Linux 现状）。建议先告警、配置项后加。

## 4. 权限模型：谁来跑数据面

wintun 建适配器与改路由都要求管理员。三个候选：

1. **整个应用 requireAdministrator**：最简单，但 GUI 日常以管理员跑是安全与
   体验双输，且 `daemon_launch_windows`（每用户后台进程）整个模型要重做。否决。
2. **按需 UAC 提升辅助进程**：启用 TUN 时 `ShellExecute runas` 拉起一个
   `proxyone tun-worker` 子进程，它持有 wintun 适配器 + 数据面 + 路由，经
   命名管道/现有 IPC 通道受引擎控制（启停、日志回传、drain）。关闭/崩溃时
   worker 退出即自动还原路由（§3.3 的 fail-open 正好兜底）。UAC 弹窗每次
   启用一次，用户可接受；自动更新无需重授权（对应 Linux 的 setcap 重打问题
   在 Windows 上不存在）。**推荐起步方案**。
3. **Windows 服务**（一次安装、SYSTEM 运行、无弹窗）：体验最好，但安装/卸载/
   升级要单独的管理员安装器，且 `docs/superpowers/specs/2026-12-23-windows-background-service-design.md`
   的服务化还在设计中，可等它落地后把 tun-worker 升级为同一服务的能力。

落到代码上：`tun_auth_windows.rs` 提供 `supported()=true`、`is_elevated()`、
`spawn_worker()`；`tun_embed` 的 `start/stop` 在 Windows 分支里改成「驱动
worker 进程」而非进程内 tokio 任务。`TunEmbedHandle` 收敛为 enum
（Linux: in-process；Windows: worker 进程句柄）。

## 5. 分阶段路线

- **S0 spike（先证明可行）**：独立 example/bin，在管理员终端里用 tun2proxy
  Windows 后端 + `setup=true` 建适配器，SOCKS5 指向本引擎，手动验证全机流量
  走代理、DNS 出 fake-IP、杀进程网络立即恢复。产出：wintun.dll 附带方式、
  所需 feature 清单、`general_run_async` 在 Windows 的行为差异记录。
- **S1 权限与进程模型**：`tun_auth_windows` + tun-worker + IPC 接线；
  `has_cap_net_admin` 的 Windows 等价 `is_elevated`；GUI 侧提示文案（复用
  `tun_auth::grant_hint`）。
- **S2 路由与 DNS 自管**：`tun_routes_windows.rs`（拆分路由 + 默认路由探测 +
  幂等/回滚），DNS 接管与缓存刷新，`tun_conflict` 的 Windows 采集
  （适配器枚举 + 拆分路由检测），`tun_setup` 去掉 `#[cfg(target_os = "linux")]`。
- **S3 豁免与防环**：出站 socket 绑定物理口（egress 抽象扩展）；回环上游的
  bypass 路由豁免（`tun_exempt` Windows imp）；`tun_watch` 直接生效兜底。
- **S4 收尾**：IPv6 泄漏告警/黑洞选项、wintun.dll 签名校验与更新器携带、
  安装包（NSIS/MSI）集成、`tun_gate` Windows 自检阈值校准。

## 6. 风险清单

- tun2proxy Windows 编译面未知（feature/依赖树），S0 必须最先验证；
  备选：`tun` crate + 自写 IP 栈（工作量大，仅作 Plan B），或 fork tun2proxy。
- bypass 路由在进程被杀后残留（§3.3）——比 Linux 的 nft 残留更刺眼（会导致
  该目标永久走旧网关直至下次覆盖），需要启动清理。
- DNS 还原失败会造成「关掉 TUN 就断网」的严重事故：还原逻辑必须独立于正常
  teardown 路径（worker 被杀时的兜底还原），并把原 DNS 持久化。
- 防病毒/防火墙对 wintun.dll 的加载拦截；企业环境 NRPT/GPO 冲突——只做检测与提示。
- UAC 弹窗与「服务化」的长期形态：S1 做成 worker 进程抽象，服务化时只换实现。

## 7. S0 验证结果（2026-12-23，本机实测）

spike 代码：原 `spike-tun-win/` 已完成使命并移除（vendor patch 迁至仓库根
`vendor/`，特权探针由 `examples/tun_priv_probe.rs` 承接）。

### 7.1 编译面：✅ 通过

- tun2proxy 解析到 **0.8.10**（caret 语义化版本；项目 Cargo.toml 的 `"0.8.8"` 即
  `^0.8.8`，依赖树最终为 tun 0.8.17 + wintun-bindings 0.7.41 + tproxy-config 8.0）。
- 完整依赖树在 `x86_64-pc-windows-msvc` 全部编译通过，spike 二进制构建并运行
  成功；`Args`/`ProxyParameters`/`ArgDns`/`CancellationToken`/`general_run_async`
  入参形态与 Linux 侧 `tun_embed.rs` 完全一致，无需任何 API 改动。
- tproxy-config 与 Linux 一样需要显式声明依赖（tun2proxy 不 re-export），
  Windows 侧版本是 8.x（Linux 侧锁的是 7.0.14，跨平台统一时要处理双版本）。
- ⚠ 本仓库开发环境（DSH 沙箱）下，build script 内 `Command::new("cargo").output()`
  的管道捕获返回空输出导致 `tun`/`tun2proxy` 的 build.rs 解析失败（serde EOF）。
  这是沙箱边界而非 Windows/crate 问题：手动以相同环境变量运行同一 build script
  exit 0。spike 用 `[patch.crates-io]` 本地副本绕过该脚本完成了编译验证；
  正常开发机上 `cargo build` 不受影响。

### 7.2 wintun.dll 分发：✅ 无需手动打包（修正 §2 原判断）

**wintun-bindings crate 自带全架构 wintun.dll**（vendored），其 build.rs 自动把
`wintun/bin/amd64/wintun.dll`（427KB）复制到 target 目录（exe 旁）。开发与
`cargo build` 场景零配置；发布打包只需确保把 build 产物里的 wintun.dll 一并
带走（NSIS/MSI 打包清单加一条即可），arm64 构建会自动选 arm64 的 dll。

### 7.3 运行时：部分通过（提权项待真机管理员终端补测）

- 本机已有 **wintun 内核驱动 RUNNING**（`sc query wintun` STATE=RUNNING），且
  正被 `wgtunnel-daemon`（"Wintun Userspace Tunnel" 适配器 `wgtun3`，Connected）
  使用——证明本机 wintun 基础设施可用，同时是 `tun_conflict` 预检的活样本。
- `libloading` 加载 wintun.dll 成功、导出符号齐全。
- 非提权进程 `WintunCreateAdapter` 被拒（返回 null，无残留适配器）——权限边界
  与设计 §4 一致。⚠ 两个待跟进项：`WintunGetRunningDriverVersion` 返回 0
  （预期 0.14，需查 wintun-bindings 0.7.41 的加载时序），且错误码为 0（API
  文档说应返回 LastError，实现细节待核）。
- 非提权写路由 `route add` 报 `requires elevation`——与设计一致。

### 7.4 环境探测结论（影响实现细节）

- 默认路由：`192.168.1.1` via `以太网`（InterfaceMetric 25），`route print`
  与 `netsh interface ip show config` 非提权也可读——`TunRouteSpec` 的
  Windows 默认路由探测走这两者或 IP Helper API 均可。
- ⚠ **`Get-NetAdapter` / `Get-DnsClientServerAddress` 在非提权进程返回「拒绝访问」**
  （本机实测）——冲突预检的适配器枚举不要走 PowerShell cmdlet，用
  `GetAdaptersAddresses`（IP Helper）或注册表/`netsh`；这正是 `tun_conflict`
  Windows 采集层要写用户态 API 而非壳命令的原因。
- DNS 为静态配置（223.5.5.5/223.6.6.6）——停用还原时必须精确记住并恢复原值。
- S0 剩余项：在管理员终端跑一次完整数据面（建适配器 + SOCKS5 指向引擎 +
  全机流量验证 + 杀进程恢复），需人工 UAC 授权，无法在本会话内完成。
