# TUN 模式 Windows 实机验证记录

本文记录 2026-12-24/25 的 Windows 实机测试、复测与问题修复过程；当前状态与待验收清单见 [tun-mode-remaining-tasks.md](tun-mode-remaining-tasks.md)。

## 当前环境已验证

- 环境：Windows 11（10.0.26100）、`stable-x86_64-pc-windows-gnu`、非管理员会话。
- `cargo fmt --all -- --check`：通过。
- `cargo clippy --workspace --all-targets --locked -- -D warnings`：通过。
- `cargo check --workspace --locked`：通过。
- `cargo test --workspace --lib --bins --locked`（隔离测试临时目录）：全部通过（core 213 passed / 2 ignored，GUI 60 passed，daemon 6 passed，client 11 passed，其余 crate 的单测通过）。
- `cargo test -p proxyone-core --lib --locked`：213 passed，2 ignored。
- `cargo test -p proxyone-gui --lib --locked`：60 passed。
- `cargo build --release -p proxyone --locked`：通过；22:48 的 release 已完成首轮真机测试。测试中发现的立即回滚残留问题修复后，又于 00:56 生成修复版并替换 `target/release/proxyone.exe`，经 `RestartDaemon` 让管理员 daemon 以新二进制重启后完成复测。
- `target/release/proxyone.exe --check-tun-cap`：当前非管理员会话按预期退出码 1，提示需要管理员权限；未启动或干扰当前正在运行的旧版 proxyone 进程。
- daemon 新增的 2 个 `save_config_candidate` 测试通过。
- 客户端的 split-routing 测试在隔离测试临时目录后通过。
- `cargo test --workspace --locked` 中的集成测试 `daemon_ipc::daemon_serves_ipc_and_stops_cleanly` 在本 DSH 会话因命名管道 `\\.\pipe\proxyone-...` 返回 `os error 5 (拒绝访问)` 失败；同一限制已在 [Windows TUN 设计记录](superpowers/specs/2026-12-23-windows-tun-design.md#L27)记录为环境边界，应在可在普通桌面会话运行命名的管道环境重跑。
- 之前已有记录：[Windows TUN 设计记录](superpowers/specs/2026-12-23-windows-tun-design.md) 中 S4 管理员探针/全链路 e2e 通过；本次路由归属与托管改动完成后仍须复跑管理员真机回归。

## 2026-12-25 Windows 实机测试记录（进行中）

- 启动 `target/release/proxyone.exe`（管理员 daemon）后，首次以默认 `max_sessions = 200` 启用 TUN 时因瞬时会话超过上限、启用后自检失败而自动回滚；这属于容量配置问题，不是路由归属代码失败。
- 通过 daemon IPC 将 `max_sessions` 设为 `4096`、`udp_timeout` 设为 `60`，保存裸地址 `39.107.90.188` 后状态中规范化为 `39.107.90.188/32`；TUN 自检通过并显示 `TUN 已启用`。
- TUN 启用期间路由表存在 `0.0.0.0/1`、`128.0.0.0/1` 走 proxyone 适配器，以及 `39.107.90.188/32` 经原网关 `192.168.1.1`、物理接口 `192.168.1.59`；不经显式代理的系统 curl 请求返回 HTTP 204。
- 通过 IPC `SetTun(false)` 关闭后，TUN 拆分路由与自有 bypass 路由清除，路由表与测试前基线一致。
- 通过 IPC 保存 `10.0.0.0/8` 返回 `invalid_config`，错误信息指出仅支持 IPv4 `/32`，revision 与已保存配置不变。
- 将 `192.168.1.59`（已有本机 on-link `/32`）放入 `bypass_cidrs` 后启用被拒绝，日志明确提示「已有经其他接口或下一跳的 /32 路由，拒绝覆盖」，原路由保留。
- **测试发现的缺陷（已修复并在修复版复测通过）**：当首个 bypass 已安装、第二个地址冲突导致立即回滚时，`CreateIpForwardEntry2` 返回后 `GetIpForwardTable2` 存在短暂可见性延迟；旧回滚按 dump 清理并清空账本，导致首个 `39.107.90.188/32` 残留。现改为按账本记录的接口/目标/下一跳/metric 直接 `DeleteIpForwardEntry2`，仅 `ERROR_SUCCESS` 才从账本移除，并作 10×50ms 重试；其余结果保留账本供后续 `revert` 重试。修复版上以 `1.2.3.4`（先安装）+ `192.168.1.59`（冲突）复测，冲突按预期拒绝，且 `1.2.3.4/32` 已无残留。
- 修复版正常启用：`1.2.3.4/32` 和已有等效路由 `39.107.90.188/32` 均可经原网关；关闭后本次新安装的 `1.2.3.4/32` 被清除，而原本已存在的 `39.107.90.188/32` 保留。
- **未关闭的风险**：测试环境同时运行 `wgtunnel-daemon`（WireGuard 拆分隧道）。修复版 TUN 启用期间再次观察到 `39.107.90.188` 的下一跳由原网关变为 proxyone TUN 网关 `10.0.0.1`，关闭 TUN 后恢复经原网关。该现象与 ProxyOne 的静态 bypass 只在启用前安装、运行期不重新主张路由有关，需要确认是否由外部 VPN 改写；该动态共存场景未通过验收，需要后续加固。
- 修复版复测结束后，临时地址 `1.2.3.4` 已从配置移除；测试配置保留 `max_sessions = 4096`、`udp_timeout = 60`、`bypass_cidrs = ["39.107.90.188/32"]`，TUN 当前关闭，代理引擎运行正常。

## 2026-12-25 问题修复与可行性验证

### 已落地的修复

- **UDP 发现流量在会话分配前丢弃**：`vendor/tun2proxy` 的 TUN 接入层在 `SessionCountGuard` 之前过滤组播、受限广播、未指定、链路本地及 240/4 目标；`proxyone-core` 的 UDP 中继入口再做一次防御性过滤（保留回环目标以兼容 SOCKS 本机测试与用法）。此前统计一次 TUN 会话内 2092 条 `→ UDP` 转发日志，其中 2039 条是 SSDP/WS-Discovery、LLMNR、mDNS 组播，属于实际占满 1024 会话和 SOCKS UDP 中继端口的主因。过滤必须在 tun2proxy 分配会话前完成，只在 engine 内过滤不足以释放 tun2proxy 的会话与中继端口。
- **静态 bypass 运行期守护**：Windows `ExemptWatcherWindows` 每 2s 刷新周期先调用 `reassert_static_bypass`，即使没有回环上游也会运行。对账本明确拥有的目标，如果路由被外部 VPN 改写为冲突路由，删除冲突行并重新安装自有 bypass；原本不是本轮安装的路由仍不覆盖、不删除。修复数量限频记录到 `[TUN 豁免]` 日志。
- **启用前已存在的正确静态路由纳入守护**：WireGuard 客户端会在 TUN 关闭后重新添加自己的 endpoint 路由，下一次启用时该路由已存在。现在 `pre_apply` 会把这种原本正确、经原网关/原接口的静态 `/32` 标记为 `adopted`：只纳入运行期守护，若被外部改写则恢复物理绕行路由；`revert` 不会删除 adopted 路由。这样跨 TUN 启停周期仍能持续保护，不要求每次启用前手工删路由。

### 可行性边界

- UDP 过滤的收益可以直接从日志量化，且过滤点位于 tun2proxy 会话计数与 SOCKS UDP 中继绑定之前，能同时缓解 tun2proxy 4096 上限、engine 1024 NAT 上限和端口耗尽，方案可行。
- 静态路由守护只能处理**本轮已拥有**的路由。测试环境中残留的 `39.107.90.188/32` 是上一轮旧二进制回滚缺陷留下的“原本已存在”路由，新 daemon 不会认领它；因此要实机验证路由守护，需先以管理员删除该残留路由（或重启系统）后再启用 TUN，让 `pre_apply` 重新安装并纳入账本。
- 连接风暴仍有独立根因：现场观察到 `ApexCore`（本机上游 fmclient 的进程）在豁免抖动期间建立大量到 `95.40.213.174:14501` 等节点的连接，tun2proxy 会话号超过 20000，并出现 `os error 10048/10055`。这是 Windows 回环上游靠“已建立 TCP 连接嗅探”豁免时的启动/换节点窗口问题；组播过滤不能根治 TCP 回环，需要后续做失败关闭或更早的进程级豁免设计，不能宣称本次已解决。

### 本轮验证

- `cargo check --workspace --locked`：通过（含修改后的 vendored tun2proxy）。
- `cargo test -p tun2proxy --lib --offline unicast_destination`：通过。
- `cargo test -p proxyone-core --lib --locked engine::udp_relay`：9 passed，覆盖非单播丢弃、回环直连往返与级联。
- `cargo test -p proxyone-core --lib --locked tun_routes` / `tun_exempt`：通过。
- TUN 关闭后 `cargo test --workspace --lib --bins --locked`：全部通过（core 214 passed、2 ignored；GUI 60、daemon 6、client 11 等）。此前 TUN 开启时 `connect_marked_rejected_is_path_ok` 因真实 TUN 拦截而失败，确认为测试环境依赖；UDP 回环测试修正过滤器保留回环后通过。
- `cargo clippy --workspace --all-targets --locked -- -D warnings` 与 `cargo fmt --all -- --check` 通过。
- 经管理员 UAC 清理后，旧测试残留的 `39.107.90.188/32` 路由已删除；随后用修复版重新启用 TUN，由 `pre_apply` 新装并纳入归属账本，完成下述路由守护验证。

### 2026-12-25 02:03–02:12 修复版实机复测

- 使用管理员 UAC 删除旧残留路由后，重启到修复版 daemon 并启用 TUN；`39.107.90.188/32` 由 `pre_apply` 新装并纳入账本。
- **静态路由守护已验证**：日志在 `02:03:36`、`02:03:46`、`02:04:54`、`02:05:01` 多次记录「已重新主张 1 条被外部改写的静态 bypass 路由」；轮询路由表时该目标保持经原网关 `192.168.1.1` / 物理接口 `192.168.1.59`，未被 WireGuard 客户端长期改成 TUN。该场景下 WireGuard 仍会反复尝试改写，守护需持续对抗，但本次测试中每次均恢复。
- **首版过滤仍不足**：仅过滤组播后，02:03:34 启用的 TUN 在约 5 秒内仍被 `10.0.0.255:137`（相对 TUN 地址 10.0.0.33 的 /24 定向广播）用不同源端口填满 1024 个 UDP 会话；随后增加相对本地 /8、/16、/24 的定向广播过滤。
- **最终版资源验证**：再次重建并重启 daemon 后，约 40 秒观察窗口内：
  - 组播/定向广播转发日志为 0；
  - `UDP 会话数达上限 1024`、`UDP 中继端口绑定失败`、`Too many sessions` 均为 0；
  - UDP 成功转发日志约 37–62 条，仅有 21 个左右单播目标（STUN、QUIC、NTP 等）；
  - daemon 约 255–745 个 TCP 端点、66–174 个 UDP 端点、560–1289 个句柄、工作集约 197–235 MB，未再出现此前数千端点/上万句柄的增长。
- 复测结束已通过 IPC 关闭 TUN；配置仍为 `max_sessions=4096`、`udp_timeout=60`、`bypass_cidrs=["39.107.90.188/32"]`。关闭后 `39.107.90.188/32` 由 WireGuard 客户端重新放回原网关路由，属于预期状态。
- 本次短时观察未再出现 ApexCore 的 TCP 回环风暴；但该风险依赖本机上游豁免时序，仍需更长时间浸泡与失败关闭策略验证，不能仅凭短测判定彻底关闭。
- **跨启停周期 adoption 复测**：WireGuard 在 TUN 关闭后重新添加 `39.107.90.188/32` 的物理路由。重新构建并重启 daemon 后，02:25:18 自动启用 TUN，`pre_apply` 将该既有正确路由标记为 `adopted`；02:25:20、02:25:26 再次记录「已重新主张 1 条被外部改写的静态 bypass 路由」，随后 12 次、每次间隔 2 秒的路由采样全部经原网关 `192.168.1.1`，没有再次指向 TUN。说明 adoption 后守护可跨启停周期持续生效，且撤销不会删除原本存在的 adopted 路由。
- **TCP 回环风暴的残余表现**：02:25 新会话开始阶段仍一度达到 7228 个 TCP 端点（其中 2891 个 Bound），日志出现到 `18.166.82.45:14501/14507` 经 clash 的重复转发；等本机上游节点的 `/32` 豁免路由补齐后，端点回落到约 175 TCP、87 UDP、958 句柄，CPU 不再持续增长。当前属于“启动/换节点窗口短暂风暴，随后自愈”，不是完全消除。彻底修复仍需更早的进程级豁免或失败关闭策略。
