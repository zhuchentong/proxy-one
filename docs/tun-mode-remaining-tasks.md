# TUN 模式独立页与绕过地址：执行状态

更新：2026-12-24。基线为 `cbcfab5`，后续改动见工作区/提交历史。

## 已完成

### 功能与一致性

- 独立「TUN 模式」页、IPv4 `/32` 绕过地址规范化与 GUI 编辑入口、core / daemon / GUI 共享校验保留。
- Windows 托盘「TUN 模式」项已启用。托盘继续走现有 `TrayMsg` 通路，由 GUI 的 `set_tun` 统一处理权限与系统代理互斥；无权限或失败时唤回主窗口显示原因，不再静默失败。Linux 的 Sway 隐藏窗口直连逻辑保持不变。
- `merge_config` 已从整块 `TunConfig` 改为逐字段合并。托盘仅改 `enabled` 时，不再与本地未保存的绕过地址、超时或其他 TUN 草稿产生假冲突；同一子字段两端都改时仍保留本地草稿并报冲突。

### Windows 绕过路由安全

- 新增进程内路由归属账本：原本已有且经原网关、原物理接口的 `/32` 直接复用，不重新安装也不认领；同目标存在经其他接口/下一跳的 `/32` 时拒绝覆盖。
- 只有 ProxyOne 新安装的 bypass 路由才进入账本。关闭 TUN、动态豁免撤下时只删除仍与账本（目标、原网关、原接口）匹配的自有路由；原先按「同接口 + 同网关 + `/32`」全表删除的危险逻辑已移除。
- 动态豁免收敛时，如目标仍属于静态 `bypass_cidrs`，不会撤销该路由；路由被外部改写（网关或接口不同）时也不会按旧账本删除。
- 已知边界：归属账本仅在进程内保存。Windows daemon 被强制终止后，原本由 ProxyOne 安装的 bypass `/32` 可能作为无害的直连主机路由残留，需手动删除或重启系统；TUN `/1` 拆分路由仍随适配器句柄销毁而 fail-open。

### 自动化测试

- daemon：新增 `normalize_config_for_save` 纯函数测试，覆盖非法 TUN bypass 返回 `ErrorCode::InvalidConfig`、裸 IP 规范化及去重、空行忽略。
- GUI：新增 `merge_config` TUN 字段独立合并/同字段冲突/开关与草稿不冲突测试，以及保存前绕过地址规范化和错误草稿不被改写的测试。
- core：新增绕过路由分类测试（复用/冲突/更短前缀不冲突）和动态清理保留静态目标、拒绝按旧账本删除被外部改写的路由测试。
- `proxyone-client` 的 split-routing 保存测试不再假设真实用户数据目录不存在规则文件，避免本机已有数据导致误报。

### 文档

- 同步 `README.en.md`：独立 TUN 页、Windows 支持、`bypass_cidrs` 路由归属语义、Windows 托盘/UAC 行为、平台限制。
- 同步中文 `README.md`：TUN 绕过路由语义、Windows 限制（TCP 嗅探、全隧道 WireGuard 冲突、强制终止后 bypass 残留）。
- `scripts/verify-windows-tun.ps1` 标记为历史核心探针，明确不能作为当前 GUI / 托盘 / bypass 的发布验收依据。

## 仍待实机验收（不能由当前非管理员/Windows 环境替代）

1. **Windows 最新 release GUI / UAC / 托盘**
   - 用最新提交重新执行 `cargo build --release -p proxyone --locked`，确认 `proxyone.exe` 与 `wintun.dll` 同目录；旧 release 构建不包含本次改动。
   - 管理员终端进行路由验收：TUN 页布局与保存规范化、UAC 提权、托盘开启/关闭/隐藏时切换、未提权失败提示、与系统代理互斥。
   - 绕过路由：已有正确 `/32` 复用并保留、冲突 `/32` 拒绝覆盖、关闭后自有路由清除且其他 `/32` 保留。管理员 PowerShell 或 `route print` 检查；非管理员 `Get-NetRoute`/`Find-NetRoute` 会被拒绝。
   - 以管理员身份复跑现有 `tun_e2e` 等真机示例，确认动态豁免仍正常。
2. **Linux 实机**
   - 独立 TUN 页布局/保存/非法地址拦截、裸 IP `/32` 与去重、`cap_net_admin` 授权入口、`bypass_cidrs` 安装/撤销及既有路由不被覆盖。
   - 当前 Windows 主机不能替代 Linux 实机；需要另行准备带 `/dev/net/tun` 和 `cap_net_admin` 的环境。
3. **WireGuard 网络效果**
   - 用短 UDP 超时 + 配置 bypass 做对照，确认实际选路经原网关/原接口且 endpoint 端口跨多个 keepalive 周期稳定；再单独验证 UDP 超时设置，不能把提高超时带来的稳定性当作 bypass 生效证据。
   - Windows 全隧道 WireGuard 会因默认路由在 WireGuard 适配器上触发 TUN `preflight` 拒绝；验收前明确使用拆分隧道或旁路设备，或另行立项支持全隧道共存。

## 验收命令补充

- 全量测试将 `TEMP`、`TMP`、`LOCALAPPDATA` 指向工作区临时目录后执行 `cargo test --workspace --lib --bins --locked`；不得删除真实用户的 `%LOCALAPPDATA%\proxyone` 来让测试通过。`daemon_ipc` 集成测试需在允许访问当前用户命名管道的普通桌面/CI 环境复跑。
- 旧 `scripts/verify-windows-tun.ps1` 不会检查 `bypass_cidrs` 路由归属，缺失项仅告警，且会强制结束所有 `proxyone` 进程，不能直接作为本次发布判据。
