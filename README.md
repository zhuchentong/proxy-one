# proxyone

[![CI](https://github.com/zhuchentong/proxy-one/actions/workflows/ci.yml/badge.svg)](https://github.com/zhuchentong/proxy-one/actions/workflows/ci.yml)

简体中文 | [English](README.en.md)

**proxyone** 是一个轻量级代理故障切换网关：本机统一代理入口 `127.0.0.1:8888`，背后按优先级聚合多个上游代理。高优先级上游失效时自动切换、恢复后自动切回——应用程序只需指向 8888，无需手动调整。

> 典型用法：本机已有多个代理客户端（如 `127.0.0.1:8890`、`127.0.0.1:7890`），proxyone 把它们聚合成一个稳定入口，谁可用用谁，应用侧只配置一次。

> Lightweight proxy failover gateway: a mixed HTTP/SOCKS5 entry that aggregates prioritized upstream proxies with health-checked automatic failover.

## 截图

<p align="center">
  <img src="images/main-dark.png" width="320" alt="主界面（深色主题）">
  &nbsp;&nbsp;&nbsp;&nbsp;
  <img src="images/settings.png" width="320" alt="独立设置页">
</p>
<p align="center"><sub>左：主界面（深色主题，运行中）；右：独立设置页</sub></p>

## 目录

- [截图](#截图)
- [功能特性](#功能特性)
- [平台支持](#平台支持)
- [快速开始](#快速开始)
- [图形界面](#图形界面)
- [Chrome 插件](#chrome-插件)
- [系统代理](#系统代理)
- [TUN 模式](#tun-模式)
- [自动分流（gfwlist + GeoData）](#自动分流gfwlist--geodata)
- [开机启动](#开机启动)
- [自动更新](#自动更新)
- [配置文件](#配置文件)
- [工作原理](#工作原理)
- [项目结构](#项目结构)
- [构建与开发](#构建与开发)
- [已知限制](#已知限制)
- [许可证](#许可证)

## 功能特性

**核心代理**

- **混合入口**：同一端口同时支持 HTTP（CONNECT / 绝对 URI）与 SOCKS5；首字节协议嗅探，与 Clash mixed-port 同机制。
- **透明故障切换**：上游失效时，在向客户端转发任何字节之前就地切换；恢复后新连接自动切回。
- **健康检查**：周期主动探测 + 连续失败/成功滞后阈值，防止状态抖动。
- **上游认证**：SOCKS5 RFC 1929 与 HTTP Basic，按配置按需透传。
- **转发规则**：按 host（可选端口）三态转发——代理 / 直连 / CF 优选，first-match；规则页可视化编辑。
- **自动分流（可选）**：开启后按「手动规则 → gfwlist（含 `@@` 例外）→ GeoData（GeoSite CN / GeoIP CN 直连，其余代理）→ 上游优先级链」判定；默认关闭，自动下载并定期更新 gfwlist 与 Clash/Mihomo 兼容 GeoData，数据缺失时跳过对应层并降级到原逻辑；桌面端提供独立「自动分流」页管理开关、更新间隔、数据源与加载状态。
- **CF 优选**：自动发现并验证 Cloudflare 边缘 IP，按延迟或吞吐排序、Top-K 轮换，失败自动回退上游链；无规则时以通用池（内置 `cloudflare.com`）持续维护；独立「CF 优选」页负责池启停、默认策略、刷新进度与候选明细。
- **零上游直连**：未配置任何上游时，请求自动转为直连，网关仍可作为转发规则入口使用。

**系统集成**

- **系统代理接管**：一键将系统代理指向网关；快照恢复、崩溃自愈、冲突保护。
- **TUN 模式（Linux / Windows）**：全局透明接管 IPv4 TCP/DNS，并将 TUN 内 UDP 经 SOCKS5 UDP ASSOCIATE 转发（直连或 socks5 上游级联，http 上游跳过）；自动豁免本机回环上游防环路，启停闸门与环路看门狗兜底，异常退出 fail-open。
- **开机启动**：用户级配置，无需管理员权限；exe 移动或改名后路径自动修正。
- **自动更新**：基于 GitHub Releases；下载优先经自身网关转发（享受上游故障切换），三重完整性校验 + 原子替换。

**可观测与体验**

- **操作安全**：删除上游/规则、清空日志、清零统计均需二次确认；未保存的规则/上游/CF 池配置显示「待保存」；保存后校验引擎启动结果再提示成功或失败。
- **空状态引导**：无上游、无规则、无候选时提供下一步入口。
- **日志页**：整页日志浏览，关键字过滤 + 级别筛选（INFO / OK / WARN / ERR）。
- **统计页**：按上游汇总健康状态、累计流量、实时速率与峰值（每秒采样）。
- **单文件便携**：Rust 单二进制，egui 原生 GUI；代理入口转发 TCP，TUN 模式同时支持 IPv4 TCP/DNS/UDP。
- **深浅主题**与 Linux / Windows 后台守护进程（`--daemon`：Linux 由 systemd 用户服务托管，Windows 为 GUI 自动拉起的每用户后台进程；`--headless` 为兼容别名）。

## 平台支持

| 功能 | Windows | Linux |
| --- | --- | --- |
| 代理引擎（混合入口、故障切换、健康检查） | ✅ | ✅ |
| GUI | ✅ | ✅（Wayland / X11） |
| 托盘图标 | ✅ | ✅（KSNI/D-Bus，需托盘宿主如 waybar） |
| 系统代理接管 | WinINet 注册表，快照/恢复/冲突保护 | 由 daemon 写 `~/.config/environment.d/proxyone.conf` 并即时刷新 systemd 用户环境，新启动的桌面/服务应用重启即生效，关闭即删除恢复 |
| 开机启动 | HKCU Run 注册表 | XDG autostart `~/.config/autostart/proxyone.desktop`（sway 需会话内有 `dex -a`） |
| 自动更新 | ✅ | ✅（Linux 侧为 rename 原子替换，更新后自动重授 TUN 文件能力） |
| TUN 模式 | ✅（管理员运行后台服务；IPv4 TCP/DNS/UDP 透明代理，见下文） | ✅（IPv4 TCP/DNS/UDP 透明代理，需 `cap_net_admin`，安装脚本同时授予 `cap_net_raw`；见下文） |
| 后台常驻 | ✅ 每用户后台进程 `proxyone --daemon`（命名管道 IPC，GUI 启动时自动拉起，GUI 退出代理继续） | ✅ 拆分 `proxyone --daemon` + 桌面 GUI，由 `proxyone.service` 托管 |
| 无界面模式 | ✅（`--daemon`，`--headless` 兼容别名） | ✅（`--daemon`，`--headless` 兼容别名） |
| Chrome 插件（需安装脚本安装支持组件） | ✅（`install.ps1`） | ✅（`install.sh`，弹窗查看状态与开关操作） |

## 快速开始

### 获取与运行

**方式一：安装脚本（Linux 推荐）**

```bash
curl -fsSL https://raw.githubusercontent.com/zhuchentong/proxy-one/main/install.sh | bash
```

- 默认安装到 `~/.local/bin/proxyone`；`--system` 安装到 `/usr/local/bin`，`--prefix DIR` 自定义位置；请以普通用户运行（`--system` 会在需要时自动调用 sudo，勿用 `sudo` 运行整个脚本）；
- 同时写入桌面项（`~/.local/share/applications/proxyone.desktop`），安装后即可在应用启动器（KRunner / rofi / wofi 等，如 Alt+Space 呼出）中搜索 `proxyone`；
- 检测到可用的 systemd 用户实例时，安装脚本会生成并启用 `~/.config/systemd/user/proxyone.service`（`--no-service` 可跳过），让 `proxyone --daemon` 随用户管理器常驻（不依赖桌面登录）；启用 `Linger` 后未登录桌面也可代理，未启用时脚本会提示 `loginctl enable-linger`；升级时保留用户主动禁用/屏蔽的服务状态；检测到旧 `proxyone-headless.service` 时不会擅自停止，会提示迁移且本次不重启后台服务；
- 默认同时安装 Chrome 插件支持组件 `proxyone-nmh` 并写入用户级 Chrome Host 清单（`--no-browser` 可跳过；支持 Beta / Dev 通道目录）；
- 安装后自动尝试 `setcap cap_net_admin,cap_net_raw+eip` 授予 TUN 模式所需权限（`--no-setcap` 可跳过；失败会提示手动命令），可用 `proxyone --check-tun-cap` 检查；升级替换后会自动重新授权，若跳过或授权失败会明确提示旧 TUN 权限已清除；
- 自动下载 GitHub Releases 最新版并校验 sha256；下载遵循 `https_proxy` 环境变量，网络受限时设置代理后重试即可；
- 重复运行即覆盖升级：二进制先写同目录临时文件再原子改名替换（不打断正在运行的旧进程），后台 daemon 会被 systemd 重启为新版；桌面 GUI 不会被脚本结束，安装结束会提示完全退出后重新打开；`--no-service` 跳过服务更新时若旧服务仍在运行会提示手动 `systemctl --user restart proxyone.service`；
- 需较新发行版（glibc ≥ 2.35、OpenSSL 3），安装后自动检查缺失动态库并提示；
- 卸载：`./install.sh --uninstall`（系统级安装加 `--system`；`--purge` 同时删除用户数据目录），按安装记录清理可执行文件、桌面项、systemd unit 与 Chrome Host 清单，默认保留配置库与日志；安装记录位于 `~/.local/state/proxyone/install-record`（系统级为 `/usr/local/share/proxyone/install-record`）。

**方式一（Windows）：一行命令安装（仅支持 PowerShell 7+，用户级，无需管理员）**

若未安装 PowerShell 7，先执行一次并重新打开终端：

```powershell
winget install --id Microsoft.PowerShell --source winget
```

直连 GitHub：

```powershell
iwr https://github.com/zhuchentong/proxy-one/releases/latest/download/install.ps1 -OutFile "$env:TEMP\proxyone-install.ps1"; pwsh -NoProfile -ExecutionPolicy Bypass -File "$env:TEMP\proxyone-install.ps1"
```

国内网络可用镜像（示例域名可替换；优先本机代理或可信镜像）：

```powershell
iwr https://gh-proxy.org/https://github.com/zhuchentong/proxy-one/releases/latest/download/install.ps1 -OutFile "$env:TEMP\proxyone-install.ps1"; pwsh -NoProfile -ExecutionPolicy Bypass -File "$env:TEMP\proxyone-install.ps1" -Mirror https://gh-proxy.org/
```

> 第三方镜像可能失效或篡改安装脚本与程序，sha256 无法防恶意镜像；使用本机代理时先设置 `$env:HTTPS_PROXY='http://127.0.0.1:7890'` 再运行直连命令。

默认安装到 `%LOCALAPPDATA%\Programs\proxyone` 并自动启动 GUI；自定义目录、镜像/代理、开机启动、卸载（`-Uninstall` / `-Purge`）等选项见 `pwsh -File install.ps1 -Help`。

**方式二：手动下载**

从 [Releases](https://github.com/zhuchentong/proxy-one/releases) 下载 `proxyone.exe`（Linux 下载 `proxyone-linux-x64`；Windows TUN 模式同时下载 `wintun.dll` 放到同目录），运行即可（Windows 双击）。

**方式三：从源码构建**

```bat
cargo build --release
```

> Windows 从源码构建需要 MSVC Build Tools 与静态 CRT 设置，见下文「构建与开发 → Windows 构建依赖」。

### 命令行参数

| 参数 | 说明 |
| --- | --- |
| （无参数） | 打开 GUI，启动即自动开始代理 |
| `--daemon` | 后台常驻守护进程：持有代理引擎、配置、日志、系统代理、TUN 与自动更新；Linux 推荐由 `proxyone.service` 托管，Windows 由 GUI 自动拉起（每用户一个实例，无窗口） |
| `--headless` | 兼容别名，等同 `--daemon` |
| `--minimized` | 启动后最小化到托盘（开机启动项使用；无托盘宿主时保持窗口可见并记录日志） |
| `--updated` | 内部参数：自动更新替换完成后延迟启动，等待旧进程释放监听端口 |
| `--check-tun-cap` | 检查当前二进制/文件是否具备 TUN 权限（`cap_net_admin`）：可用退出码 0，否则 1 并打印授权命令；运行中守护进程是否生效以 GUI 内状态为准 |
| `--export-config <文件>` | 把当前配置导出为 TOML 文本（只读，不改动配置库）；还没有配置库时退出码 1 |
| `--import-config <文件>` | 从 TOML 文本导入配置（导入前自动备份配置库）；文件有误时退出码 1 且不改动任何内容 |
| `--no-service` | `install.sh` 选项：跳过 systemd 用户服务安装与启用 |
| `--uninstall` / `--purge` | `install.sh` 选项：按安装记录卸载已安装组件（系统级安装配合 `--system`）；`--purge` 仅与 `--uninstall` 连用，同时删除用户数据目录（配置库与日志） |
| `--no-browser` / `-NoBrowser` | 安装脚本选项：跳过 Chrome 插件支持组件（`proxyone-nmh`）与 Chrome Host 注册 |
| `-Mirror PREFIX` / `-DownloadBase URL` / `-Proxy URL` | `install.ps1` 选项：显式指定 ghproxy 类镜像 / 完整资产基地址 / 代理；默认直连 GitHub，不使用第三方镜像 |
| `-PreferMirror` / `-NoMirror` / `-NoLaunch` | `install.ps1` 选项：显式启用内置公共镜像列表 / 禁止第三方镜像 / 安装后不启动 GUI |
| `-DownloadOnly` | `install.ps1` 选项：只下载并校验到缓存目录（`%LOCALAPPDATA%\proxyone\downloads`），不停止进程、不安装。再次运行安装时，缓存里校验一致的文件不会重复下载；安装目录里已是最新版本的文件不覆盖、也不为此停止进程 |
| `-NoUac` | `install.ps1` 选项：检测到以管理员身份运行的后台服务（开启 TUN 时就是这样）时不请求管理员权限，只提示手动结束并等待。默认会弹出一次 UAC，同意后由脚本结束它 |

### 后台服务与桌面界面拆分（Linux / Windows）

- **后台守护进程**：`proxyone --daemon`，通常由 `systemctl --user` 服务 `proxyone.service` 在开机时启动（`Restart=on-failure`、`RuntimeDirectory=proxyone`），不依赖 Wayland/桌面会话；承载 8888 引擎、配置持久化、日志、系统代理同步、TUN 运行态与自动更新。
- **桌面 GUI**：`proxyone`（登录后由 `~/.config/autostart/proxyone.desktop` 以 `--minimized` 拉起），负责窗口、托盘与本地草稿，经本地 Unix socket JSON Lines IPC（`%t/proxyone/control.sock`，`SO_PEERCRED` 校验 UID）控制守护进程。GUI 重启或退出不影响 8888 继续代理。
- **单实例与唤起**：GUI 使用独立锁 `proxyone-gui` 与激活通道 `%t/proxyone-gui.sock`（独立于 daemon 的 `RuntimeDirectory`）；再次启动只唤起已有窗口。守护进程未运行时 GUI 会显示可见的「后台服务未连接」页面（即使带 `--minimized`），可重试或启动服务。
- **托盘退出语义**：托盘「退出」仅关闭 GUI，守护进程继续运行；需要停止代理时使用托盘「停止代理服务」（daemon 优雅停止引擎、恢复系统代理/TUN 路由后退出 0，`Restart=on-failure` 不会拉起）。
- **配置与日志**：配置保存在 SQLite 配置库 `config.db` 中（位置与迁移见「配置存放位置」），daemon 是唯一写入者；GUI 保存带 `base_revision`，版本过期时提示重新加载。日志按 `log_epoch` 增量同步，引擎重启/清空日志/daemon 重启后自动重置。
- **双系统 / WSL 隔离**：Linux、Windows 与 WSL 各自独立安装、独立后台托管与独立配置/数据目录，互不共享二进制、服务或 Chrome Host 清单；请在每个环境内分别运行对应安装脚本。
- **Windows**：同样的拆分，差异在承载方式与传输层——
  - 后台进程 `proxyone.exe --daemon` 作为**每用户**后台进程运行（无窗口、无需管理员），由桌面 GUI 启动时自动拉起并等待就绪（安装脚本默认在安装完成后启动 GUI；可用 `-Autostart` 写入登录启动项；后台进程本身不由计划任务或服务托管）；不需要 Windows 服务（系统代理、开机启动、配置库都是用户级 HKCU / `%LOCALAPPDATA%`，LocalSystem 服务不适用）；
  - 控制通道为命名管道 `\\.\pipe\proxyone-<用户 SID>`，DACL 仅授予当前用户，拒绝远程客户端；overlapped I/O 支持读写并发与写超时；
  - 单实例锁按用户隔离（`Global\proxyone-<SID>`）；
  - GUI 激活通道 `\\.\pipe\proxyone-gui-<SID>`，再次启动只唤起已有窗口；托盘「退出」仅关闭 GUI；
  - daemon 更新：替换 exe 后以 `--updated --daemon` 自行重启（不走 systemd）；`--headless` 等同 `--daemon`。

### 验证

```bat
curl -x http://127.0.0.1:8888 https://www.google.com
curl -x http://127.0.0.1:8888 http://www.google.com/generate_204
curl -x socks5h://127.0.0.1:8888 https://www.google.com
```

三条命令均应成功（仓库内 `test_curl.bat` 为以上测试的批处理版本）。

## 图形界面

### 主界面

紧凑卡片式布局，默认窗口 600×780（窗口尺寸自动记忆，下次启动还原，含最大化状态）；内容区在窄窗下自动改为纵向紧凑布局，宽屏下内容居中并限制在约 820px，避免卡片横跨整屏：

- **状态卡**：运行状态、监听地址、当前上游、累计转发流量与实时速率。
- **上游卡片**：优先级徽章、名称/地址编辑、类型下拉（auto/http/socks5）、健康状态与延迟着色、使用中高亮；每张卡片独立统计流量与当前速率，提供独立的编辑/上移/下移/删除图标操作栏；编辑时可填用户名/密码（可选，留空即不使用）。
- **临时停用上游**：每张卡片右侧有启停开关，即改即存、即时生效——不停监听、不重启引擎、在途连接不受影响，之后的新连接不再经过该上游，也不再去探测它；全部上游都停用时等同「没有配置上游」，未命中转发规则的连接直连（状态卡与托盘会提示）。规则里点名了一个已停用的上游时，视同不存在，回退到优先级链。
- **测试全部**：并发测试所有启用的上游。点下去立即提示并禁用按钮（「测试中…」），各卡片显示旋转等待动画；完成后在状态卡给出汇总（N 个可用 / M 个失败，附失败的上游名），日志里有一行同样的汇总。失败的探测不再沿用上一次的旧延迟，卡片改显示「探测失败」。因 TUN 环路保护被跳过的上游会在日志里逐条说明。
- **添加上游**：「＋ 添加」展开表单，可选择置顶优先级，支持可选的用户名/密码凭据。
- **主题**：侧栏底部图标切换深色/浅色，立即持久化到配置。
- **单实例**：同一时刻只允许一个实例运行（重复启动直接退出）；自动更新交接时短暂等待旧进程退出。
- 所有修改点「保存并应用」后写入配置库；只改了转发规则时，运行中的引擎即时生效（只断开路由结果变了的连接），其余修改会自动以新配置重启。无未保存修改时按钮置灰；监听地址无效时保存会被拦下并提示。上游的启停开关与转发规则的行内启停不在此列：即改即存、即时生效，不需要点「保存并应用」。

### 转发规则页

侧栏「转发规则」进入独立页面：

- **规则列表**：`host[:port]` + 动作徽章（代理 / 直连 / CF 优选）；卡片独立操作栏提供上移/下移、编辑、单条测试与删除，行内启停；新规则默认置顶；卡片结构化展示本次引擎启动内的命中次数、最近命中时间、CF 最近选用 IP 与最近一次测试结果（✅/❌ + 摘要）。
- **单条测试**：测试按钮按该规则的实际出站路径建连（不进入转发、不记流量）：`direct` 直连探测；`proxy` 测指定上游（未指定时取链上第一个非 DOWN）；`cf` 用池/手写候选优选 IP 拨号。通配主机剥掉前导 `*.` 后取具体域名测试；引擎运行中才可用。
- **三态字段**：`proxy` 可指定上游（不可用时按优先级链回退）；`direct` 系统 DNS 直连；`cf` 可选延迟/吞吐策略、手写候选与探活路径。
- **CF 优选摘要**：顶部只读展示池启停、host/存活数量与「管理」入口；启停、默认策略和候选明细统一在独立「CF 优选」页管理。
- 修改点「保存并应用」后写盘并重启引擎生效。

### CF 优选页

侧栏「CF 优选」进入独立管理页：

- **池启停与刷新**：启停开关、运行态/待保存徽章、刷新中的 stage 与分阶段进度（采集 / 粗筛 / 验证 / 吞吐）、「立即刷新」；配置与运行态不一致时禁止刷新，需先保存并重启引擎。刷新/复验完成会在状态卡提示结果摘要，切换页面也能看到。
- **池详情**：全量刷新、复验、健康检查三类任务的时间与倒计时分开展示；上次扫描数、耗时、本轮预算使用量/上限、默认策略；失败原因聚合（如 `TLS 握手失败 ×45`）；各 host 卡片默认折叠，只显示域名、通用池徽章与当前节点摘要（优先规则运行态最近成功拨号 IP，无记录回退按池排序第一的首选节点；手写候选或池外 IP 单独标注），点击卡头或「展开」查看池候选表格（IP / 延迟 / 吞吐 / 最近验证时间，当前节点高亮），通用池条目带「通用」徽章。
- **采集来源**：默认 `cleanip`（第三方优选列表，仅取 CF 官方网段 IPv4，10 分钟内存缓存，拉取失败沿用上次列表并回退其它来源）优先，其次 `seed`（系统 DNS）/ `dns`（DoH）；优先源粗筛存活足够（≥ `max_candidates × 2`）时跳过 `range` 网段抽样，不足时才兜底；所有候选仍经本地 TLS(SNI)+HTTP 验证与延迟/吞吐实测后才入池。
- **通用池**：未配置任何具体 `cf` 规则时，池仍自动维护——内置 `cloudflare.com`（CF 官方 ping 端点）验证边缘 IP，启动即构建，配置规则后自动为该域名验证专属候选；规则候选为空时回落上游链，不借用通用候选。
- **空状态**：区分「通用池验证中」「规则仅含通配主机」「暂无已验证候选」；探测全失败时显示失败原因与「域名需托管在 Cloudflare 且开启橙云代理」提示。
- 启停与默认策略属于配置修改，经页脚「保存并应用」写盘并重启引擎后生效。

### 日志与统计

- **日志页**：侧栏「日志」进入整页浏览；关键字过滤 + 级别筛选（INFO / OK / WARN / ERR 独立开关，开关上显示当前关键字匹配下各级数量），复制跟随筛选结果；「跟随最新」可暂停自动滚动，「跳到最新」恢复；`Esc` 回主界面。
- **统计页**：侧栏「统计」进入；按上游汇总健康状态（状态 / 延迟 / 检查次数与失败数）、累计流量与连接数、当前速率与峰值（每秒采样，峰值记录出现时刻），可一键「清零统计」。

### 托盘图标

- 状态图标（多路汇流标）：绿 = 运行中，橙 = 运行中但有上游故障，灰 = 已停止，红 = 端口绑定失败；悬停显示当前状态与监听地址。
- **左键单击**：显示 / 隐藏主窗口（隐藏后引擎继续在后台代理，不受影响）。
- **右键菜单**：显示主窗口 / 引擎运行中（勾选 = 启动，点击切换）/ 系统代理（勾选 = 接管）/ TUN 模式（Linux / Windows，勾选 = 启用；与系统代理互斥）/ 测试全部上游 / 上游状态（各上游健康/延迟/流量，已停用与测试中有单独标记）/ 打开配置文件 / 退出 / 停止代理服务（Linux，仅停止后台 daemon）。托盘「退出」仅退出 GUI，后台代理继续运行。
- 点击窗口 ✕ 首次会提示「最小化到托盘」并支持「不再提示」；无托盘宿主时直接退出，并恢复系统代理、停止引擎。彻底退出请使用托盘菜单「退出」。

> Linux 托盘基于 KSNI（D-Bus StatusNotifierItem）：左键单击显示/隐藏主窗口，右键菜单由托盘宿主（waybar、KDE 等）渲染；tooltip 呈现方式以宿主为准。无托盘宿主的极简会话中会降级为无托盘并记录日志，不影响代理。

> Windows 11 下若需托盘图标常显：在任务栏「设置 > 个人设置」中开启，或将 `HKCU\Control Panel\NotifyIconSettings\<id>\IsPromoted` 设为 `1`。

### 设置页与 TUN 模式页

侧栏「设置」进入独立设置页，`Esc` 退回主界面；侧栏提供独立的「TUN 模式」页（Linux / Windows）：

| 分区 | 内容 |
| --- | --- |
| 通用 | 监听地址（保存前校验 `host:port` 可解析性）、深色主题、转发日志、系统代理、开机启动、自动检查更新、打开日志目录、打开配置所在目录；「前往转发规则」跳转直连目标配置 |
| 健康检查 | 检查间隔、单次超时、连续失败/成功阈值、测试 URL |
| TUN 模式（独立页） | TUN 开关（与系统代理互斥）、权限状态与授权入口（Linux：`cap_net_admin,cap_net_raw` 授权按钮与手动命令提示；Windows：「以管理员启动后台服务（UAC）」）、会话/超时设置、绕过 TUN 地址列表（仅 IPv4 单地址 `/32`，保存自动规范化并去重） |
| 关于与更新 | 当前版本、检查更新、下载进度、重启并完成更新 |

## Chrome 插件

ProxyOne 提供 Chrome 插件，在浏览器工具栏弹出紧凑面板（Linux 与 Windows 桌面端），主要用来快速查看和编辑本机代理的转发规则，无需打开桌面端：

- **转发规则快捷编辑**：读取当前标签页域名（点击图标时通过 `activeTab` 读取，失败可手动输入），查看命中的规则和实际线路；一键把当前站点设为「直连 / 代理 / CF 优选」。命中同域名规则时直接改动作；命中父域、通配或未命中时在顶部新增当前域名规则，不修改范围更大的规则。
- **完整规则管理**：弹窗与选项页支持添加、编辑、删除、启停、排序、单条测试；动作包含 `直连 / 代理 / CF 优选`，可填上游、CF 策略、候选 IP、探活路径，并显示命中次数、最近使用、CF 最近 IP 与最近测试结果。规则修改复用后台热更新，即时生效并同步到桌面端。
- 查看后台服务版本、引擎阶段、监听地址、系统代理 / TUN 开关状态与上游健康 / 延迟（已停用、测试中、探测失败各有明确标记）；
- 一键启动 / 停止引擎、测试全部上游（进行中禁用按钮，结束后提示可用/失败汇总）、逐个启停上游、切换系统代理、切换 TUN 模式、清空日志、启动后台服务；
- 支持在「设置」标签中修改 daemon 控制通道地址（Linux 为 Unix socket 绝对路径，Windows 为 `\\.\pipe\...` 命名管道路径，留空恢复默认），便于连接隔离测试实例；当前地址可在桌面端「设置 → 通用」查看并复制；
- 支持在「设置」标签中启用自动分流、调整自动更新间隔、自定义数据源（仅 HTTPS）并查看数据加载状态、更新时间与错误信息；当前站点查询会显示命中来源（手动规则 / gfwlist / GeoSite / GeoIP 等）；
- 后台服务未运行、未安装插件支持组件或版本不兼容时给出明确提示与重试 / 启动入口。

**前提**：Linux 或 Windows 桌面端 v0.4.0 及以上（含插件支持组件 `proxyone-nmh`；自动分流需要桌面端与支持组件 v0.5.0 及以上，旧版会自动隐藏入口；上游启停与测试汇总提示同样需要较新的支持组件，旧版下点开关会提示「这项操作需要在桌面端进行」）；插件通过本机消息宿主 `com.zhuchentong.proxyone` 与本机后台服务通信。插件只申请 `nativeMessaging` 与 `activeTab` 权限，不控制浏览器代理，不访问网页内容，不收集任何数据（见[隐私政策](docs/privacy-policy.md)）。

**安装**

1. 运行安装脚本：
   - **Windows**：`install.ps1` 安装 `proxyone-nmh.exe` 到安装目录，并写入注册表项 `HKCU\Software\Google\Chrome\NativeMessagingHosts\com.zhuchentong.proxyone`（默认值指向安装目录内的 `com.zhuchentong.proxyone.json`；`-NoBrowser` 可跳过）。Windows 上 Chrome 按**注册表项**查找用户级 Host，`HKCU\Software` 不区分 32/64 位视图，无需管理员权限。
   - **Linux**：`install.sh` 默认安装 `proxyone-nmh`，并写入 Chrome Host 清单（默认 `~/.config/google-chrome/NativeMessagingHosts/com.zhuchentong.proxyone.json`；`--no-browser` 可跳过）。如果不存在 `google-chrome` 目录但存在 `google-chrome-beta` / `google-chrome-unstable`，会为每个已存在的通道目录各写一份清单；`--prefix` 使用相对路径时，清单里的 `path` 仍为绝对路径。
2. 插件上架 Chrome 应用商店后可直接搜索 ProxyOne 安装；上架前可按以下步骤以开发者模式加载：

   ```bash
   cd extension
   pnpm install
   pnpm build
   ```

   打开 `chrome://extensions`，开启「开发者模式」，点击「加载已解压的扩展程序」并选择 `extension/.output/chrome-mv3`。扩展 ID 应为 `hjdlajoblilabnkgmlfhddnnifnkknfa`（由 `extension/wxt.config.ts` 中的 `manifest.key` 决定，与开发者后台公钥一致）。

**转发规则快捷编辑**

弹窗顶部即规则区：自动显示当前标签页域名与命中的规则，点击「直连 / 代理 / CF 优选」即可切换；也可输入任意域名查询或「添加条件/编辑命中规则」。规则列表支持启停、上下移动、编辑、删除与单条测试（需引擎运行中）。弹窗中的「全部规则」会打开完整管理选项页，支持搜索筛选与任意 `host[:port]` 命中查询。

桌面端与插件同时修改规则时，后台会以配置版本阻止覆盖：插件提示冲突并刷新规则，保留当前表单内容供确认后重试。CF 优选规则使用桌面端「CF 优选」页配置的池，不支持含 `*` 的通配域名。

**自定义控制通道地址（高级）**

默认地址按平台：Linux 为 `$XDG_RUNTIME_DIR/proxyone/control.sock`，Windows 为 `\\.\pipe\proxyone-<用户 SID>`。需要连接隔离的测试 daemon 时，打开弹窗或规则管理页的「设置」标签，填写其控制通道绝对地址（Linux 以 `/` 开头，Windows 以 `\\.\pipe\` 开头）并保存；留空保存（或点击「恢复默认」）即回到默认地址。保存后会先清空旧实例的状态与日志并重连，地址不可用时显示「后台服务未运行」，可随时修改或恢复默认。桌面端 GUI 的「设置 → 通用」会显示当前控制通道地址，并提供「复制」按钮。该设置需要新版插件支持组件（v0.4.0+）；旧版 Host 会自动隐藏入口。

**常见问题**

- **提示「未检测到桌面端的插件支持组件」**：重新运行安装脚本（不要跳过浏览器支持），确认安装目录下存在 `proxyone-nmh`（Windows 为 `proxyone-nmh.exe`）且 Chrome Host 清单 / 注册表项已写入。
- **提示「后台服务未运行」**：Linux 执行 `systemctl --user start proxyone.service`；Windows 启动一次桌面端（会自动拉起后台服务）。也可以直接在面板中点击「启动后台服务」后重试。
- **桌面端升级后仍不可用**：应用内自动更新**不会更新**插件支持组件（`proxyone-nmh`）和 Chrome Host 清单 / 注册表项；桌面端有较大版本更新时，请重新运行安装脚本。插件本身由 Chrome 应用商店自动更新。
- **自定义 Chrome 用户数据目录**：使用 `--user-data-dir` 或 `CHROME_USER_DATA_DIR` 时读不到用户级清单，请手动把 `com.zhuchentong.proxyone.json` 放到该用户数据目录下的 `NativeMessagingHosts/`（或系统级目录）。

## 系统代理

设置页「通用」卡与托盘菜单均提供开关，状态跨重启保持。机制按平台不同（见「平台支持」）：Windows 即时生效；Linux 写入 environment.d 片段后随即刷新 systemd 用户实例环境（`daemon-reload`），桌面/服务方式新启动的应用重启即生效；从终端启动的应用继承 shell 登录环境，需重新登录；已运行程序不受影响。

- **开启**：WinINet 系统代理指向监听地址并广播刷新，已运行程序立即生效；开启前的原值（ProxyEnable / ProxyServer / ProxyOverride / AutoConfigURL）快照至数据目录。
- **绕过列表追加而非覆盖**：自动补充 `localhost;127.*;<local>`，用户自加条目原样保留。
- **关闭 / 退出**：恢复快照原值，而非简单置空；此前使用的其他代理（如 8890）照常还原。
- **崩溃自愈**：异常退出残留的指向本网关的系统代理，下次启动自动恢复原值；若开关原本开启，引擎启动后自动重新接管。
- **冲突保护**：仅当「已接管（快照存在）且会话中被其他程序改走」时判定为被抢占，自动放弃并关闭开关，避免与对方互相抢写。
- 引擎停止时开关自动失效；引擎恢复运行后自动重新接管。

## TUN 模式

TUN 模式通过虚拟网卡全局接管本机 IPv4 流量（TCP 与 DNS），无需逐个应用配置代理；TUN 内 UDP 经引擎 SOCKS5 UDP ASSOCIATE 转发（直连出站按平台打标 / 绑物理口旁路 TUN，socks5 上游做 UDP 级联，http 上游跳过；默认开启，可用 `[tun].udp_enabled = false` 关闭回退旧行为）。**默认关闭**。它与系统代理互斥：开启 TUN 时会自动关闭系统代理，反之亦然（配置加载时也会强制互斥并在日志/告警中说明）。

- **开关**：独立「TUN 模式」页或托盘右键菜单「TUN 模式」；切换后自动重启引擎生效。同一页面可调整会话上限、TCP/UDP 空闲超时，以及编辑「绕过 TUN 的地址」列表（仅 IPv4 单地址 `/32`，保存时自动规范化去重）。daemon 以持久化配置中的 `[tun].enabled` 为准。
- **绕过地址**：`[tun].bypass_cidrs` 仅接受 IPv4 单地址并保存为 `IP/32`。原本已有经原网关、原物理接口的 `/32` 路由会直接复用并保留；同目标存在经其他接口或下一跳的冲突路由时拒绝覆盖；TUN 关闭时只撤销 ProxyOne 本轮新安装的路由。Windows 托盘与页面共享 daemon 已确认的开关状态，未提权点击托盘时会把窗口带回并显示失败原因。
- **权限**：
  - **Linux（`cap_net_admin,cap_net_raw`）**：创建 TUN 设备与写入路由/nft 规则需要 `cap_net_admin`；`cap_net_raw` 用于 ICMP 直连转发的 raw socket 回退。二选一：`install.sh` 安装时自动执行 `setcap cap_net_admin,cap_net_raw+eip <可执行文件>`；或点击「TUN 模式」页「授权 TUN 权限」按钮在桌面 GUI 会话中调用 `grant_tun_cap_at()`（依次尝试已缓存的免密 `sudo -n`、图形 `pkexec`，最后回退到提示手动执行 `sudo setcap cap_net_admin,cap_net_raw+eip <路径>`），成功后自动重启后台服务使新 filecap 生效。自检：`proxyone --check-tun-cap`（检查当前进程/文件，可用退出码 0；未授权退出码 1 并打印命令）。**文件带 cap 但当前进程未生效时需重启后台服务**（`systemctl --user restart proxyone.service`）。自动更新替换可执行文件后会自动重新授予文件能力（非交互环境失败时向 GUI 提示，可手动重授）。
  - **Windows（管理员令牌）**：TUN 数据面运行在后台服务进程内（wintun），创建适配器与写入路由需要管理员权限。在桌面端「TUN 模式」页点击「以管理员启动后台服务（UAC）」后启用 TUN；未提权时 TUN 开关不可用并给出提示。
- **环境要求与提示**：Linux 需要 `/dev/net/tun`（缺失时拒绝启用并提示 `modprobe tun`）；Windows 需要 `wintun.dll`（`install.ps1` 会从发行包下载并放到程序同目录；也可手动放置于程序同目录或 `System32`）。启动时若检测到 systemd-resolved stub（`127.0.0.53`）或存在全局 IPv6 默认路由，会分别记录 WARN 提示。当前数据面仅接管 IPv4（IPv6 未接管）；TUN 内 UDP 仅支持未分片 IPv4 报文（`FRAG≠0` 丢弃；目标端口 53 由 virtual DNS 接管）。
- **上游豁免（防环路）**：TUN 开启后本机回环上游的出站也必须绕过 TUN，否则会形成环路：
  - **Linux**：引擎自动识别上游监听端口对应进程并写入 nft 表 `inet proxyone_tun`（chain `output`，标记后走旁路表）：root 上游按 `meta skuid 0` 豁免；同用户上游按 `/proc/<pid>/fd` 找到监听进程并定位其 cgroup v2 路径，写入 `socket cgroupv2 level N` 精确豁免；其它用户/无法识别或同用户带 filecap/setuid 的上游拒绝启用。上游监听尚未就绪时暂不转发并记录「尚未建立出站豁免」，等待监听后 2 秒内自动补豁免；上游重启后 cgroup id 变化会自动刷新规则。
  - **Windows**：两道措施叠加，效果等同 Linux 的按进程豁免。① 逐流拦截：TUN 捕获到的流若源自上游进程（按系统连接表反查「远端 = 该流目的地、属主 = 上游监听进程 PID」），引擎改为绑定物理网卡直连，并立即为该目的地补 `/32` bypass 路由，后续连接由内核直接绕过 TUN；② 周期嗅探：`GetExtendedTcpTable`（监听端口 → 属主 PID → ESTABLISHED 远端 IP）提前把在线节点放行。目的集在会话内只增不减（上限 512）；未运行（端口无监听）的上游暂禁转发以防环路。fake-IP 池内的地址永不豁免（它们只能经 TUN 交给 virtual DNS）；TUN 启停时会清掉残留在 fake-IP 池内、经原网关的 `/32` bypass 路由。已知边界：以域名形式到达的流、用独立进程出站的上游客户端无法按进程识别，由重复率告警与环路看门狗兜底；逐流拦截只看 TCP，上游进程自己发出的 UDP 不在其内（见下文「已知边界」）。
- **DNS 接管**：Linux 由 TUN 路由天然截获 53 端口并由 tun2proxy virtual DNS 应答 fake-IP；Windows 只修改 TUN 适配器自身 DNS 指向 `198.18.0.1`（不动物理适配器），启停时刷新 DNS 缓存，适配器销毁即还原。fake-IP 与域名的映射保留 10 分钟（应用用到缓存的解析结果或重试时仍能还原域名）；连接以已无映射的字面 fake-IP 到达时立即拒绝（不直连、不转上游），应用随之重新解析。
- **启用闸门**：先测经引擎入口的基线链路，再启用 TUN 并做 5 秒自检（DNS 解析进入 fake-IP 池 + 经 TUN 的 HTTP 请求）；启用后自检失败且基线正常时自动回滚，基线本身不通时保留并告警。
- **环路看门狗**：运行期若同一 `host:port` 在 1 秒内被请求 ≥30 次（锁存环路信号），且 15 秒内全部上游为 Down，判定为出站环路，自动关闭 TUN 并恢复直连，不自动重试。上游重启期间的分散流量突发不会误触发。
- **数据面退出监视**：TUN 运行期间数据面意外退出（适配器被系统重置、读包失败等）时，拆分路由与 DNS 接管仍在却没有人转发，等于全机断网——引擎立刻关闭 TUN 并还原路由，原因记入日志，不自动重试。启用阶段同样受保护：数据面启动后有 3 秒稳定窗口，期间退出（Windows 重建同名适配器时偶发被 PnP 重新配置）先回滚再重建适配器，最多尝试 3 次。
- **fail-open**：进程被 `SIGTERM` 退出时清理设备、拆分路由、规则（Linux fwmark 规则与 nft 表；Windows 适配器 DNS 与豁免）并还原；被 `kill -9` 时拆分路由绑定在 TUN 设备/适配器 LUID 上，随设备/适配器句柄销毁立即消失，系统回退直连（Linux 残留 nft 表/规则在下次启动时自动清理）。

```toml
[tun]
enabled = false              # 默认关闭；GUI/托盘可直接切换
tun_name = "proxyone"        # 接口名（≤15 字节）
mtu = 1500
fake_ip_pool = "198.18.0.0/15"
ipv6_enabled = false         # 预留；当前仅接管 IPv4
udp_enabled = true           # TUN 内 UDP 转发（SOCKS5 UDP ASSOCIATE）；false 时回 0x07，QUIC 等回落 TCP
udp_timeout = 10             # UDP NAT 会话空闲超时（秒，3–300）
icmp_forward = false         # Linux：允许真实单播 IPv4 ICMP Echo Request 直连转发；默认仅本地合成应答
max_sessions = 200           # tun2proxy TCP/UDP 共享会话上限（1–4096）
tcp_timeout_secs = 600       # tun2proxy TCP 会话空闲超时（秒，30–86400）
fwmark = 666
route_table = 100
drain_secs = 10
# 需要绕过 TUN 的目标网段（如 WireGuard endpoint 等），按更具体路由走原网关
# bypass_cidrs = ["39.107.90.188/32"]
```

**已知边界**：IPv6 数据面未接管（当前仅 IPv4）；ICMP 仅处理 IPv4 Echo Request（fake-IP/非单播目标本地合成 Echo Reply；Linux 开启 `tun.icmp_forward` 时真实单播 IPv4 可直连转发，失败降级合成；ICMP 不走代理/分流；合成应答延迟不代表真实 RTT；ICMPv6 未支持），TUN 内 UDP 不支持分片报文（`FRAG≠0` 丢弃）与目标 53 端口，http 上游不参与 UDP 转发，CF 优选规则在 UDP 上按上游优先级链处理；Linux 链式本地代理（上游再把流量转给另一个本机进程，如 fmclient）时实际出站进程不在豁免中，自检失败会回滚并拒绝启用；同用户带 filecap/setuid 的上游进程无法通过 `/proc/<pid>/fd` 识别，拒绝启用；Windows 的逐流拦截只覆盖 TCP，上游进程自己发出的 UDP 若目的地尚未豁免（hysteria/tuic 等 UDP 类节点，或上游按自身规则直连的 UDP 目标），会被 TUN 捕获并经引擎送回上游形成环路，直到 UDP 会话表满（1024）才停，此后约一个空闲超时周期内新的 UDP 目标被丢弃；组播、广播、链路本地目标不转发；上游短暂不可用时失败请求触发的健康检查已合并并带最小冷却间隔，避免短时高频探测风暴；无需/不提供 root 后台服务。

## 自动分流（gfwlist + GeoData）

默认关闭，升级不会改变现有路由。可在桌面端「自动分流」标签页或 Chrome 插件「设置」标签开启，也可通过配置 `[split_routing]`（`enabled = true`）开启。开启后按 first-match 顺序判定：

1. **手动规则** `routes`（最高优先级，可覆盖自动规则）；
2. 零上游回退直连（未命中规则且未配置任何上游时）；
3. **gfwlist**：域名命中代理条目时走代理；`@@` 例外条目命中时直连，且在 gfwlist 层内优先于代理条目；不支持的正则/路径等条目会被忽略并计数记录日志；
4. **GeoData**：域名命中 GeoSite CN / `geolocation-cn` 时直连；IP 字面量命中 `Country.mmdb` 中的 CN 时直连；其余（非国内或无法判断）走代理；
5. 默认回退上游优先级链（全局代理）；无上游时仍按原逻辑直连。

首版不做域名 DNS 解析后的 GeoIP 兜底。数据文件位于数据目录的 `split/` 子目录（Linux `~/.local/share/proxyone/split/`，Windows `%LOCALAPPDATA%\proxyone\split\`），不写入 `config.db`：

- `gfwlist.txt`：gfwlist 官方原始列表；
- `geosite.dat`、`Country.mmdb`：MetaCubeX `meta-rules-dat` 的 Clash/Mihomo 兼容分发版本。

首次开启或缺少文件时会在后台下载，之后按 `update_interval_hours`（1–720，默认 24）自动更新；也可在桌面端「自动分流」页或扩展中手动触发，或配置自定义 HTTPS 镜像地址。下载优先经本网关转发，失败自动回退直连；写入前校验大小（上限 64 MiB）与格式并原子替换，失败时保留旧数据并记录错误。数据缺失或解析失败时跳过对应层，不影响原有代理。数据更新只影响新连接，不会主动断开已有连接。

## 开机启动

设置页「开机启动」开关，均无需管理员权限：

- **Windows**：写入当前用户注册表 Run 键（`HKCU\...\Run\proxyone`）。
- **Linux**：写入 XDG autostart 桌面项（`~/.config/autostart/proxyone.desktop`）。
- **登录行为**：自动以 `--minimized` 启动并隐藏，代理登录后直接可用。
- **路径自愈**：exe 移动位置、应用改名后，下次启动自动修正已保存路径（曾用名残留会被清理，开机启动意图自动迁移）。
- **状态以系统为准**：GUI 每次启动读取真实状态，不凭记忆显示。

> sway 注意：sway 本体不解析 XDG autostart 目录，需在 sway config 中加入 `exec dex -a` 以启动桌面 GUI；后台代理由 systemd 用户服务 `proxyone.service`（`proxyone --daemon`）独立常驻。

## 自动更新

设置页「关于与更新」卡片可手动检查、下载与应用更新；「自动检查更新」开关（默认开启）每 24 小时在启动时静默检查一次。

- **更新源**：GitHub Releases（仓库取自 `Cargo.toml` 的 `repository` 字段），仅使用 latest release，预发布版本不会推送给用户。
- **限流回退**：检查更新先走 GitHub API；未登录调用按出口 IP 限 60 次/小时，多人共用同一代理出口时会被限流（403）。此时改读发布页 `releases/latest` 的跳转目标得到最新版本号，下载地址按版本号拼接，检查更新不因限流失败。
- **下载通道**：引擎运行时优先经本网关自身转发下载，享受上游故障切换保护；失败自动回退直连。
- **完整性校验**：Content-Length 长度、`sha256` 校验和、PE 文件头三重校验全部通过后才落盘。
- **原子替换**：Windows 利用「允许改名运行中的 exe」完成 `当前 exe → .old`、`.new → 当前名` 的原子交换，Linux 为 rename 覆盖；Linux 替换前若旧可执行文件带 `cap_net_admin`/`cap_net_raw`，替换后自动重新 `setcap` 恢复 TUN 权限（失败不阻断更新，可在应用内重新授权）。Linux 后台 daemon 在替换后以约定非零退出码退出，由 `proxyone.service` 的 `Restart=on-failure` 拉起新二进制（手动模式保留 `--updated` 交接）；替换前先恢复系统代理、停止引擎/TUN，新实例按持久化意图自动重新接管。桌面 GUI 会检测后台版本/实例变化并提示一键重启界面，保留未保存草稿。
- **回滚**：`.old` 保留上一版本；exe 目录只读等异常时更新中止并给出提示，也可手动将 `.old` 改回。
- **协议握手**：GUI 与 daemon 建立 IPC 时校验协议版本；不兼容时显示错误并禁止写入配置，提示重启界面。
- 检查 / 下载失败仅轻提示或静默处理，不影响代理主功能。

## 配置文件

配置保存在 SQLite 配置库 `config.db` 中，由后台服务统一读写，不再手工编辑；需要批量查看或修改时，用 `proxyone --export-config <文件>` / `proxyone --import-config <文件>` 以 TOML 文本导出、导入（见「导入与导出」）。下面的 TOML 即导入 / 导出用的格式，与旧版 `config.toml` 相同。

### 示例

```toml
[general]
listen = "127.0.0.1:8888"
max_connections = 4096       # 从 accept 起计数的在途 TCP 连接上限；0 表示不限制（非 0 时 16–65536）
handshake_timeout_secs = 10  # 首字节嗅探与 SOCKS5 认证/请求读取超时（秒，1–60）
# 新装的配置在规则表顶部带有 4 条默认直连规则（localhost / 127.* / ::1 / 192.168.*）。
# 规则匹配方式：example.com 含子域；*.a.com 仅子域；192.168.* 前缀通配；IP 精确匹配。

[health]
interval_secs = 8        # 检查间隔
timeout_secs = 4         # 单次探测超时
test_url = "http://www.google.com/generate_204"
fail_threshold = 2       # 连续失败 N 次 → 下线
success_threshold = 2    # 连续成功 N 次 → 恢复（防抖动）

[update]
auto_check = true        # 启动时静默检查 GitHub 新版本（每 24h 至多一次）

[[upstreams]]
name = "fmclient"
addr = "127.0.0.1:8890"
type = "auto"            # auto | http | socks5
priority = 1             # 数值越小优先级越高
# username = "u"         # 可选：上游认证（SOCKS5 RFC 1929 / HTTP Basic）
# password = "p"
# enabled = true         # 可选：false = 临时停用（保留配置，不参与选路、不做健康检查；缺省即启用）

[[upstreams]]
name = "clash"
addr = "127.0.0.1:7890"
type = "auto"
priority = 2

# 转发规则：自上而下 first-match，命中即停。
# 默认值不落盘，通常只需 host + action 两行。
[[routes]]
host = "opencode.ai"       # 精确 / *.子域 / 前缀 * / IP 字面量
action = "cf"              # proxy | direct | cf

[[routes]]
host = "models.opencode.ai"
action = "cf"
strategy = "throughput"    # 可选：覆盖全局默认策略
test_path = "/experimental/v2.0/api.json"  # 可选：探活路径
# candidates = ["104.18.33.45"]  # 可选：手写候选，优先于自动池

[[routes]]
host = "github.com"
action = "proxy"
# upstream = "clash"       # 可选：指定上游；空 = 按优先级链

[[routes]]
host = "*.corp.example"
action = "direct"

# 自动分流（默认关闭；也可在桌面端「自动分流」页或 Chrome 插件「设置」标签中管理）
[split_routing]
enabled = false
auto_update = true
update_interval_hours = 24   # 1–720
# 可选：仅支持 https 的自定义镜像地址，留空使用内置源
# gfwlist_url = "https://..."
# country_mmdb_url = "https://..."
# geosite_url = "https://..."

# CF 优选池：自动发现/验证/持久化（数据目录 ip_pool.json）。
# 所有字段可省略；与默认值相同的字段不落盘。
[cf_pool]
enabled = true
strategy = "latency"       # 全局默认排序：latency | throughput
# 其余可选项（括号内为默认值）：
# sources = ["cleanip", "seed", "dns", "range"]
# cleanip_url = "https://cleanip.io/api/cf-best-ip?format=txt"  # 可选覆盖（仅 https）
# refresh_secs = 604800 / revalidate_secs = 86400 / health_secs = 600
# scan_sample = 1500 / scan_concurrency = 64 / probe_concurrency = 8
# dial_timeout_ms = 1500 / probe_timeout_secs = 4
# max_hosts = 32 / max_candidates = 12 / max_latency_ms = 0
# throughput_bytes = 131072 / throughput_top_n = 8
# rotate_candidates = 3 / budget_mb_per_refresh = 15
```

> 旧版的 `general.bypass_hosts` 与规则中的 `use_pool` 不再读取或迁移；升级前请手动将需要的直连项写成 `[[routes]]`（`action = "direct"`）。

### 配置存放位置

- 配置库是单个文件 `config.db`（SQLite 已内置在程序里，不依赖系统库；文件权限仅本人可读写）。
- **查找顺序**：exe 同目录（便携模式）→ 用户配置目录 → 数据目录 → 工作目录；都不存在时在用户配置目录（Windows 为数据目录）新建。
- exe 同目录存在 `config.db` 时始终优先使用，便于便携携带；exe 位于只读目录时依然可用。
- **从旧版升级**：首次启动时若没有 `config.db` 而找到了旧版 `config.toml`，就在它所在目录建库并导入其中的内容。原 `config.toml` 保留不动、之后不再读取（权限收紧为仅本人可读写），界面会提示导入来源。旧文件有语法错误时按默认配置运行，并提示用导入命令修复。
- **升级后重启后台和界面**：升级后重启后台服务（安装脚本会自动重启；若服务此前被用户禁用则保持禁用，需手动启动；用软件包升级时手动执行 `systemctl --user restart proxyone.service`），并退出后重新打开界面。升级前就在运行的旧版界面、或尚未重启的旧版后台，会因协议版本不一致被限制为只读（界面有提示），直到重启。
- **降级到旧版**：旧版读取的仍是保留下来的 `config.toml`，看不到升级后的改动；降级前先用 `--export-config` 导出，需要时用它覆盖保留的 `config.toml`。
- **用户配置目录**：Windows 为 `%LOCALAPPDATA%\proxyone`，Linux 为 `$XDG_CONFIG_HOME/proxyone`（默认 `~/.config/proxyone`）。
- **数据目录**（状态文件、日志）：Windows 同配置目录，Linux 为 `$XDG_DATA_HOME/proxyone`（默认 `~/.local/share/proxyone`）。
- **引擎日志**落盘至 `<数据目录>/logs/proxyone.log`，超过 5MB 自动轮转为 `proxyone.log.1`；设置页提供「打开日志目录」「打开配置所在目录」快捷入口。
- **降级后再升级**：如果降级到旧版期间改过 `config.toml`，升级回来时只提示、不自动合并，请用导入命令手动导入。
- **配置库损坏**：打不开时会改名留存（`config.db.corrupt.<时间戳>`）并按上面的规则重建，界面会提示。

### 导入与导出

```bash
proxyone --export-config backup.toml     # 只读导出当前配置（文件权限仅本人可读写）
proxyone --import-config backup.toml     # 导入；导入前自动把配置库备份为 config.db.bak-<时间戳>
```

- 导入文件有语法错误或监听地址无效时拒绝导入，配置保持不变。
- Linux 上后台服务在运行时由后台服务执行导入，并按「保存并应用」的方式生效；后台服务没在运行时由命令行进程直接写库（无界面模式在运行时需重启后才生效）。
- Windows 上需先退出 ProxyOne 再导入。

### 上游认证

`username` / `password` 为可选字段，留空即无认证：

- **SOCKS5 上游**：按 RFC 1929 完成用户名/密码子协商；greeting 同时提供 `0x02`（优先）与 `0x00`（兜底）两种方法，服务端任选其一均可。
- **HTTP 上游**：CONNECT 隧道与纯 HTTP 转发请求自动携带 `Proxy-Authorization: Basic`；仅经 HTTP 型上游转发时添加，不泄漏给目标站点。
- 认证失败按上游故障处理：标记 DOWN 并自动切换到下一个上游。

## 工作原理

1. **协议探测**：`type = "auto"` 时向上游发送 SOCKS5 握手包，响应 `0x05` 判为 SOCKS5，否则判为 HTTP；探测结果缓存，也可手动指定类型。
2. **主动健康检查**：每 `interval_secs` 经各上游对 `test_url` 发起 GET（期望 2xx）并记录延迟；连续失败 `fail_threshold` 次标记 DOWN，连续成功 `success_threshold` 次恢复 UP；启动时立即执行一轮。
3. **被动快速切换**：新连接拨号失败（拒连 / 握手失败）立即标记 DOWN，并在向客户端转发任何字节之前就地切换重试，同时触发一轮全量检查；经代理转发后才发现目标不可达（CONNECT 非 2xx、SOCKS5 错误码）不标记 DOWN，但同样切换。
4. **路由与切回**：每次新连接选择状态为 UP 的最高优先级上游；高优先级恢复后新连接自动切回。全部 DOWN 时仍按优先级尽力拨号。
5. **连接不迁移**：切换只影响新连接，已建立连接继续使用原上游直至结束。
6. **转发规则**：新连接先按 `[[routes]]` first-match 分派——`direct` 直连、`proxy` 指定/优先级链、`cf` 拨优选 IP；未命中且有上游时走上游链。`cf` 无可用候选或拨号失败时回退上游链（零上游回退直连），并对该 host 触发惰性验证。
7. **优选池维护**：独立后台任务按周刷新（优先源采集 → TCP 粗筛 → 优先源不足时补 range 抽样 → 按 host 校验证书与状态码 → 吞吐采样 → 原子持久化），期间共享并发闸门与 15MB 流量预算；健康周期只复验各 host 前 2 个候选。

## 项目结构

```text
Cargo.toml              workspace 根：根 package proxyone（唯一的二进制 crate）+ crates/* 成员；共享依赖版本只在 [workspace.dependencies] 声明
src/
  main.rs                入口：CLI 参数（--daemon / --headless / --minimized / --updated / --check-tun-cap、--export-config / --import-config）、单实例锁、分发到 daemon / 无界面模式 / GUI
crates/                 依赖方向：types <- protocol <- ipc、types <- store；core 依赖 types + store；daemon / client 依赖 core + protocol + ipc；gui 依赖 client + core + protocol
  proxyone-types/        纯数据模型（只依赖 serde）：配置结构、引擎可观测状态、目录约定与版本号
    config.rs            配置的数据结构、默认值、加载错误类型与配置文件 / 配置库的位置候选
    engine/state.rs      快照、日志条目、阶段、健康状态、规则运行态与时间线格子
    engine/cf.rs         CF 优选池的可观测状态：池状态、任务统计与进度、候选摘要
    paths.rs             用户数据/配置目录与 XDG 基目录解析
    version.rs           版本号唯一来源（CURRENT_VERSION）
  proxyone-protocol/     本地 IPC wire 协议（只依赖 types）：JSON Lines 请求/响应/事件、规则行级请求、RuntimeView、日志 epoch 与时间线 wire DTO
  proxyone-store/        配置库（SQLite，内置；只依赖 types）：表结构与版本、事务读写、版本冲突检测、待确认提示
  proxyone-ipc/          IPC 客户端底座：平台传输层 transport（Unix socket / Windows 命名管道 Overlapped I/O + 仅当前用户 DACL）、控制通道路径、一次性直连客户端（DirectClient），以及长连接事件会话 Session
  proxyone-nmh/          Chrome 原生消息宿主（Linux / Windows）：复用 proxyone-ipc::Session，按白名单转发状态 / 日志 / 动作；不依赖 core / client / GUI
  proxyone-core/         后台核心：配置持久化、代理引擎、自动更新与系统侧平台能力
    store.rs             配置库引导：定位 config.db、从旧版 config.toml 自动迁移、提示簿记、TOML 导入 / 导出
    config.rs            配置清洗、规则规范化、备份文件名与即改即存字段
    update.rs            自动更新：GitHub Releases 检查、经网关优先下载、原子替换
    httpc.rs             最小 HTTPS 客户端（native-tls，支持经网关 CONNECT 隧道）
    util.rs              通用小工具（字节数人性化展示、监听地址校验等）
    headless.rs          非 Linux 的无界面常驻模式：进程内引擎 + Ctrl+C / SIGTERM 优雅退出
    platform/            系统侧平台层：业务层只面向统一 API，平台差异不出本层
      mod.rs             模块开关：autostart / sysproxy / instance 按 #[cfg] + #[path] 文件对切换
      desktop.rs         桌面互操作：用文件管理器打开或定位路径
      autostart_windows.rs  开机启动（Windows）：HKCU Run 注册表读写 + 路径自愈与改名迁移
      autostart_linux.rs    开机启动（Linux）：XDG autostart 桌面项
      sysproxy_windows.rs   系统代理（Windows）：WinINet 注册表 + 快照恢复/崩溃自愈/冲突保护
      sysproxy_linux.rs     系统代理（Linux）：environment.d 片段写入
      instance_windows.rs   单实例锁（Windows）：命名互斥量 Global\<name>-<用户SID>
      daemon_launch_*.rs    拉起后台 daemon：Linux systemctl --user start；Windows 无窗口 spawn proxyone.exe --daemon
      instance_linux.rs     单实例锁（Linux）：data_dir 锁文件 + flock
      tun_auth_linux.rs / tun_auth_stub.rs  TUN 权限（cap_net_admin,cap_net_raw）检测、按需授权与更新后重授
      tun_embed.rs      tun2proxy 数据面嵌入（TUN 转发内核会话生命周期）
      tun_routes_linux.rs / tun_routes_spec.rs / tun_routes_stub.rs  TUN 拆分路由规格与 Linux rtnetlink 安装/回滚
      tun_exempt.rs / tun_exempt_linux.rs  回环上游出站豁免：进程/cgroup 识别、nft 规则与监听刷新
      tun_peers_windows.rs / tun_guard_windows.rs  Windows 回环上游出站：连接表嗅探与按属主逐流拦截（防 TUN 环路）
      tun_conflict.rs   TUN 启用前置检查（其他 VPN/TUN 是否已接管默认流量）
      tun_env.rs        TUN 运行环境探测与提示（/dev/net/tun、systemd-resolved、全局 IPv6）
    engine/              代理引擎
      handle.rs        引擎生命周期（后台线程 + tokio runtime、启停控制）
      state.rs         运行时共享状态：快照、200 条日志环、EngineCtx（数据类型在 proxyone-types）
      rates.rs         流量速率采样：每秒差分累计字节 → 当前速率与峰值
      filelog.rs       日志落盘：追加写 + 5MB 轮转
      server.rs        入站监听 + 首字节协议嗅探（0x05 SOCKS5 / HTTP / 0x04 拒绝）
      http.rs          入站 HTTP：CONNECT 隧道、绝对 URI 改写、hop-by-hop 剥离
      socks5.rs        入站 SOCKS5：无认证握手 + CONNECT
      router.rs        上游选择：优先级排序纯函数 + 连接级故障就地切换
      egress.rs        直连出站打标（SO_MARK 旁路 TUN）与内部 DNS 解析
      tun_gate.rs      TUN 启用闸门：基线探测 → 启用后 5 秒自检 → 失败回滚
      tun_watch.rs     环路看门狗：同一目标 1 秒 ≥30 次且全部上游 Down → 自动关闭 TUN
      ruletest.rs      单条规则连通性测试：按出站路径建连，结果写日志与规则运行态
      health.rs        健康检查循环 + 滞后阈值状态转移纯函数
      cf.rs            转发规则下的 CF 优选池：采集/验证/吞吐/持久化/调度与惰性验证
      upstream.rs      上游拨号入口：协议探测/缓存 + DialError 分级
      upstream/
        dial_http.rs   HTTP CONNECT 上游拨号（含 Basic 认证）
        dial_socks5.rs SOCKS5 上游拨号（RFC 1929 用户名/密码认证）
        mock.rs        测试专用 mock 上游（仅测试构建编译）
      b64.rs           标准带填充的 Base64 编码（认证头用）
      stream.rs        隧道流工具：PrefixedStream（前缀回放）、read_head、CountingStream（流量实时记账）
      url.rs           host:port / authority / 探测 URL 解析
  proxyone-daemon/       后台守护进程（lib.rs，Linux / Windows）：配置/引擎/系统代理/TUN/更新、本地控制通道服务（Unix socket / 命名管道）与动作 worker；不依赖 client / GUI
  proxyone-client/       统一 Backend 接口：RemoteBackend（IPC 重连/事件缓存，Linux / Windows）与 LocalBackend（进程内引擎，非 Linux 平台使用）
    lib.rs              Backend 抽象、事件与结果类型
    local.rs            进程内后端：直接持有引擎与配置库
    config_cmd.rs       命令行导入 / 导出：后台在运行时交给后台执行，否则直接读写配置库
    remote.rs           daemon IPC 客户端：长连接、事件订阅与断线重连；托盘直连动作（tray_*_direct）
  proxyone-gui/          桌面界面（egui/eframe）：页面与交互、托盘、窗口显隐与激活通道
    lib.rs              对外入口：run_gui_local / run_gui_remote 与激活通道
    runner.rs           GUI 进程入口：组装窗口、主题、字体与托盘后进入事件循环
    platform/           界面侧平台层
      tray.rs           托盘：状态图标/右键菜单（Windows 原生，Linux KSNI/D-Bus，含停止代理服务）
      window_control.rs 主窗口显示/隐藏控制
      gui_activation.rs Linux GUI 单实例本地激活通道（%t/proxyone-gui.sock，SO_PEERCRED）
    ui.rs               App 状态与 eframe 编排（logic 托盘/关闭拦截 + 布局）
    ui/
      update_flow.rs    自动更新的 UI 编排：检查/下载后台线程与状态机
      cards.rs          主界面视图与卡片：状态卡 / 上游卡 / 添加 / 日志 / 页脚
      nav.rs            侧边导航栏：页面切换、主题切换与 SVG 矢量图标
      logs.rs           独立日志页：关键字与级别筛选、命中计数与筛选复制
      stats.rs          独立统计页：按上游汇总健康状态、流量、速率与峰值
      settings.rs       独立设置页：通用 / 健康检查 / 关于与更新
      rules.rs          独立转发规则页：三态规则编辑、单条测试与 CF 池摘要
      cf_pool.rs        独立 CF 优选页：池启停、策略、刷新状态与候选明细
      dialogs.rs        全局浮层：toast、配置修正详情、覆盖确认与关闭确认
      window_state.rs   窗口尺寸持久化：window.json 读写（防抖落盘）
      theme.rs          明暗两套配色、Visuals 定制、中文字体加载
      widgets.rs        基础组件：卡片、胶囊徽章、拨动开关、按钮、日志着色
      style_guard_tests.rs  样式守卫测试：页面代码不得绕过主题 token 直接写色值/字号/圆角/间距
extension/              Chrome 插件（WXT + Vue 3 + TypeScript）：弹窗面板、Chrome 原生消息客户端、Vitest 单测与商店素材
tests/
  test_install.sh         install.sh 行为测试（隔离 HOME/XDG，不触碰真实用户目录）
  test_dep_boundaries.sh  crate 分层门禁：用 cargo tree 断言依赖方向（CI 也运行）
```

## 构建与开发

```bat
cargo build --release
```

产物为自包含单文件 `target/release/proxyone`（Windows 为 `proxyone.exe`；TUN 模式另需同目录或 `System32` 的 `wintun.dll`，release 与 `install.ps1` 会提供）。单元测试：`cargo test --workspace`（覆盖配置解析、版本号比较、GitHub 资产筛选、sha256 解析、URL/authority 解析、HTTP 改写语义、路由候选排序、健康检查滞后转移、头部读取器等，另含平台专属用例）。

> workspace 的默认成员只有根 package：`cargo test` / `cargo clippy` 不带 `--workspace` 时只覆盖根 crate（它本身没有测试），在本仓库开发请始终带 `--workspace`。提交前建议跑 `cargo fmt --all -- --check` 与 `cargo clippy --workspace --all-targets -- -D warnings`（`--all-targets` 覆盖 examples / benches，与 CI 门禁一致）。crate 分层门禁：`bash tests/test_dep_boundaries.sh`。

> Rust 工具链版本由根目录 `rust-toolchain.toml` 固定（当前 1.101.0，与 CI 一致），进入仓库后 `rustup` 会自动安装并切换到该版本；升级工具链时同步修改 `rust-toolchain.toml` 与 `.github/workflows/ci.yml`。

### Windows 构建依赖

安装 Rust 工具链（`rustup` 会按 `rust-toolchain.toml` 自动切换到 1.101.0）以及 Visual Studio Build Tools，勾选「使用 C++ 的桌面开发」工作负载（提供 MSVC 链接器与 C 编译器；`rusqlite` 的 bundled SQLite 需要 C 编译器）。发布构建使用静态 CRT，不依赖 `VCRUNTIME140.dll`；本地复现时设置：

```powershell
$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = '-C target-feature=+crt-static'
cargo build --release
```

### Linux 构建依赖（Manjaro / Arch）

```bash
sudo pacman -S --needed rust gtk3 openssl pkgconf
cargo build --release
```

GUI 依赖 Wayland 或 X11 会话；中文字体建议安装 `noto-fonts-cjk`。Debian/Ubuntu 系对应包为 `libgtk-3-dev`、`pkg-config`、`libssl-dev`。

### Chrome 插件构建

需要 Node.js ≥ 22 与 pnpm：

```bash
cd extension
pnpm install
pnpm exec wxt prepare
pnpm compile      # vue-tsc 类型检查
pnpm test         # Vitest 单测
pnpm build        # 输出 .output/chrome-mv3
pnpm zip          # 输出 .output/proxyone-extension-<版本>-chrome.zip
```

### 开发环境说明

- GUI 渲染使用 **wgpu**（DX12/Vulkan，兼容远程桌面）；glow（OpenGL）实测存在窗口白屏问题——不仅限远程会话，本地 NVIDIA 驱动同样复现（2026-09 二次验证后回退），勿再切回。
- Windows 发布构建使用 MSVC 工具链（`x86_64-pc-windows-msvc`）并启用静态 CRT（CI 设置 `CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS=-C target-feature=+crt-static`），release 不依赖 `VCRUNTIME140.dll`；本仓库没有目录级 `rustup override`。
- 仓库不包含 `.cargo/config.toml`（`/.cargo/` 被 `.gitignore` 忽略）；crates 镜像等个人配置需自行创建，不影响仓库默认构建。

## 已知限制

**代理语义**

- SOCKS5 支持 CONNECT 与 UDP ASSOCIATE（UDP 转发受 `[tun] udp_enabled` 控制）；BIND 明确拒绝；UDP 经网关转发时受 `MAX_SESSIONS=1024` 与每会话出站队列上限约束
- 转发规则与 CF 优选仅覆盖经本网关的 TCP 入站（HTTP CONNECT / SOCKS5）
- `cf` 动作在代理侧只做 TCP 拨号，TLS 由客户端校验；错误 IP 表现为客户端握手失败，靠 Top-K 轮换与复验收敛
- 优选池刷新默认 15MB/轮、仅访问公共种子域名与规则 host 的 `test_path`
- 入站 SOCKS5 仅支持无认证（仅监听回环地址，本地使用无需认证）；SOCKS4 请求被拒绝
- 纯 HTTP 转发强制 `Connection: close`（客户端每请求一条连接；浏览器与 WebSocket 不受影响，ws 走 CONNECT）
- 健康检查 `test_url` 仅支持 `http://`（默认 generate_204 即为 http）

**平台与部署**

- Linux 托盘依赖会话内的 SNI 托盘宿主（waybar tray 模块、KDE 等）；无宿主时降级为无托盘
- Linux 系统代理为 environment.d 片段，切换后新启动的桌面/服务应用即生效（终端内应用需重登），不支持已运行程序的即时接管
- 默认 8s 间隔的健康检查对每个上游每天约 1 万次 204 探测，量级无害；如需调整可在 GUI 修改检查间隔
- **TUN 模式**：Linux / Windows 均仅接管 IPv4（IPv4/IPv6 混合环境只走 IPv4；TUN 内 UDP 经 SOCKS5 UDP ASSOCIATE 转发，默认开启）。Linux 回环上游为链式本地代理（上游再转给另一本机进程）或同用户但带 filecap/setuid 的上游时无法自动豁免，启用自检会回滚并拒绝；需 `cap_net_admin`（ICMP raw socket 回退另需 `cap_net_raw`）权限，更新后自动重授失败时需手动重授；不提供 root 后台服务。Windows 回环上游豁免靠逐流拦截加 TCP 连接嗅探，上游进程自己的 UDP 出站不在拦截范围内（见上文「已知边界」）；全隧道 WireGuard/VPN 适配器已接管默认路由时会被 TUN 冲突预检拒绝。外部 VPN 客户端（如 WireGuard Tunnel）可能在 ProxyOne 启用 TUN 后重写其 endpoint 的 `/32` 路由指向 TUN；静态 bypass 当前只在启用前安装、运行期不持续重新主张，因此该动态共存场景尚未保证。Windows 进程被强制终止后，ProxyOne 安装的 bypass `/32` 路由可能作为无害的直连主机路由残留，需手动移除或重启系统（落在 fake-IP 池内的残留例外：它们一定是黑洞，下次启停 TUN 时自动清理）。
- **单二进制 filecap 边界**：当前 Linux 首版 GUI 与 daemon 共用同一可执行文件，文件级 `cap_net_admin,cap_net_raw` 也会被 GUI 进程继承（受信任本地程序，不含远程内容）；`cap_net_raw` 用于 ICMP raw socket 回退，扩大权限边界；后续可拆出无 GUI 的 daemon 专用二进制收敛边界
- **Windows 后台服务范围**：每用户后台进程（登录后由 GUI / 开机启动项拉起），不提供 Windows 服务（未登录时常驻）；TUN 数据面随后台 daemon 运行，需通过 UAC 以管理员身份启动该 daemon；`proxyone.service` 不会自动停止旧 `proxyone-headless.service`（需按提示手动迁移）
- **Chrome 插件**：支持 Linux / Windows 桌面端 v0.4.0+ 与本机后台服务；插件支持组件（`proxyone-nmh`）和 Chrome Host 清单 / 注册表项不随应用内自动更新，桌面端升级后需重新运行安装脚本；自定义 Chrome 用户数据目录需手动放置清单

## 许可证

本项目采用 [MIT](LICENSE-MIT) 与 [Apache-2.0](LICENSE-APACHE) 双许可，任选其一遵循即可。
