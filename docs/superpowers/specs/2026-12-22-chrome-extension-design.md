# Chrome 插件 + Native Messaging Host 设计（v0.4.0）

> 状态：已确认并开始实施。日期：2026-12-22。已经过独立审阅与方案核验，改动见文末「审阅记录」。
> 本文面向实现者：读完应当能直接排实现计划，不必回头问需求方。
> 文中「已定」是用户明确的决定；「我的决定」是设计者替用户做的选择，用户可能会改；
> 「留给实现者」是可以自行决定且不改变交付内容的细节。

## 1. 意图

proxyone 的桌面端在 v0.2.0 已拆成「后台服务（`proxyone --daemon`）+ 桌面界面（GUI / 托盘）」，
monorepo 改造把 IPC 协议与客户端底座抽成了独立 crate；v0.3.0 已把配置改存 SQLite、支持规则热更新
并把协议升到 2。本版（v0.4.0）让用户**在 Chrome 里直接看到代理状态并执行开关，不必切回桌面窗口**，
并且**上架 Chrome 应用商店**给其他用户安装。

## 2. 目标、非目标、反目标

### 目标（v0.4.0）

- 一个 Chrome 插件（WXT + Vue 3 + TypeScript，仅 Chrome、MV3），经 Native Messaging Host
  （下称 Host，二进制名 `proxyone-nmh`）控制本机 daemon。
- 插件 v1 功能：运行状态、系统代理 / TUN / 引擎三个开关、「全部测试」、最近日志；
  以及几类未连接引导（插件支持组件未安装、后台服务未运行、版本不兼容）。
- 上架 Chrome 应用商店（用户已确认，开发者账号已备好）。
- 发布产物与 `install.sh` 提供 Host 与 Chrome Host 清单。
- 升级路径说得清楚：应用内自动更新**不会**带上 Host，插件要能明确告诉用户怎么补装或更新它。
- 守住边界：Host 只依赖 `proxyone-protocol` / `proxyone-ipc` / `proxyone-types`；
  按现有协议 v2 通信（`PROTO_VERSION = 2`），**不修改协议、daemon 与桌面端**；
  最低桌面端要求为 v0.3.0。

### 非目标（v1 不做，后续版本再评估）

- 配置编辑（上游、转发规则、CF 优选、设置页）。
- 安装更新、停止 / 重启 daemon、开机启动、主题等动作。
- 侧边栏（Side Panel）、工具栏角标、后台常驻的 service worker、系统通知。
- 把 Host 纳入应用内自动更新（v0.4.0 靠 5.3 的「兼容契约」保证旧 Host 无害）。
- Windows / macOS（后台 daemon 目前仅 Linux；Windows 仍是进程内 `LocalBackend`）。
- Chrome 之外的 Chromium 系浏览器（Host 清单目录不同）。

### 反目标（做了就算失败）

- 插件直接访问 Unix socket，或让 daemon 为插件开放本地网络端口。
- Host 持有 `cap_net_admin`，或能执行任意命令 / 任意参数。
- 向 stdout 写出协议帧以外的任何内容（会破坏与浏览器的通道）。
- 为了插件改动桌面 GUI / 托盘 / daemon 的既有行为。
- 已装出去的旧 Host 在遇到新 daemon 或新插件时断线、崩溃或刷屏（Host 发布后无法召回）。

## 3. 约束（均已对照代码、官方文档或 Chromium 源码核实）

**协议与客户端现状**

- `crates/proxyone-protocol/src/lib.rs`（`PROTO_VERSION = 2`）：`ClientMessage` = `Hello` /
  `GetState` / `GetLogs` / `GetTimeline` / `Subscribe` / `SaveConfig` / `ReloadConfig` /
  `GetRules` / `RuleLookup` / `RuleAdd` / `RuleUpdate` / `RuleDelete` / `RuleMove` /
  `RuleSetEnabled` / `ImportConfig` / `NoticeAck` / `Action` / `Ping`；`ServerMessage` 含请求响应
  与 7 种订阅事件（`StateEvent` / `LogDelta` / `LogReset` / `ConfigChanged` / `Toast` /
  `UpdateProgress` / `DaemonNotice`）。**v0.4.0 不改协议，也不改 daemon。**
- `StateResponse`（v2）含 `config_revision`、`warnings`、`notices`、`cfg_path`；
  `ConfigChanged` 含 `revision` / `config` / `cfg_path` / `warnings`；`ActionOutcomeWire` 含 `revision`；
  `SaveOutcomeWire` 含 `applied_live`、无 `backup`。插件 v1 只在类型中保留 `warnings` / `notices`，
  **不展示、不发 `NoticeAck`**（由桌面端确认）。规则行级接口与 `ImportConfig` 不进入浏览器侧协议与
  Host 白名单。
- 消息在 daemon 连接上的实际形态（serde 内部标签，变体名 snake_case）：`ClientMessage` 与
  `ServerMessage` 以 `type` 为标签（`{"type":"get_state","id":1}`、`{"type":"state_event","view":{…}}`），
  `Action` 以 `action` 为标签（`{"action":"engine_start"}`、`{"action":"set_sysproxy","on":true}`）。
- daemon 每条连接一个处理循环（`crates/proxyone-daemon/src/lib.rs` 的 `handle_connection`）：
  写请求前必须先 `Hello`；订阅后事件与响应**同一条连接**交错下发（响应带 `id`，事件不带）；
  向已订阅者广播 1 Hz `StateEvent`；连接方经 `SO_PEERCRED` 校验同 UID；socket 文件 0600、目录 0700。
- 协议版本不一致时：`Hello` 仍会回应（带 daemon 的版本号）；之后该连接上的 `Subscribe`、
  `SaveConfig`、`ReloadConfig`、`Action` 以及规则行级接口、`ImportConfig`、`NoticeAck` 一律回
  `version_mismatch`，`GetState` / `GetLogs` 照常应答。
  所以 `Session::connect` 会在 `Subscribe` 这一步得到 `ConnectError::VersionMismatch`
  （daemon 的版本号取自 `Hello` 的应答）。
- `Action::TestUpstream{idx}` 在 daemon 里恒回 `bad_request`（提示改用「测试全部」）；
  `TestRule{idx}` 可用，但 v1 界面用不到。
- `LogReset` 只带 `epoch`：daemon 广播它的同时把日志缓存整体换成当前日志，**之后不补发这些行**
  （`sync_logs`），所以客户端收到后必须重新 `GetLogs`。桌面端就是这么做的。
- `crates/proxyone-ipc/src/lib.rs` 只有一次性的 `DirectClient`（握手身份写死 `role: "tray"`），
  其文档明确「长连接、事件订阅与断线重连属于应用层 `proxyone-client` 的 `RemoteBackend`」。
  `RemoteBackend` 依赖 `proxyone-core`，Host 不能用它。
- 桌面端的连接序列（`crates/proxyone-client/src/remote.rs`）：`Hello` → `GetState` → `GetLogs`
  → `GetTimeline` → `Subscribe`；收到 `LogReset` 会重新 `GetLogs` / `GetTimeline`；
  读循环遇到解析不了的行只打 stderr 然后继续（约 653–656 行），不断开。
- 控制通道路径：`$XDG_RUNTIME_DIR/proxyone/control.sock`（`proxyone_ipc::control_socket_path`）。

**Host 没有更新通道**

- 应用内自动更新只认固定资产名 `proxyone-linux-x64` / `proxyone.exe`（及各自的 `.sha256`），
  并且只 rename 替换 `current_exe()`，也就是 `proxyone` 本体
  （`crates/proxyone-core/src/update.rs` 26–32、88–97、257–269 行）。
- `proxyone-nmh` 只在用户重新运行 `install.sh` 时才会更新；插件则由商店自动更新。
  因此「旧 Host + 新 daemon」「新插件 + 旧 Host」是常态，不是异常。

**Chrome Native Messaging（官方文档，2026-12-22 抓取）**

- 帧格式：每条消息为 UTF-8 JSON，前置 32 位原生字节序长度。Host → 插件单条上限 **1 MB**；
  插件 → Host 上限 **64 MiB**。
- 每次 `runtime.connectNative()` 启动**一个** Host 进程，端口销毁时进程随之结束；
  `runtime.sendNativeMessage()` 则每条消息一个进程。
- Host 的第一个参数是调用方 origin（`chrome-extension://<ID>/`）。
- 只有插件页面与 service worker 能使用该 API，内容脚本不能。
- Linux 系统级清单：`/etc/opt/chrome/native-messaging-hosts/<name>.json`；
  用户级清单在**用户数据目录**下的 `NativeMessagingHosts/<name>.json`。
  默认用户数据目录是 `<config-home>/<product>`：`<config-home>` 依次取 `$CHROME_CONFIG_HOME`、
  `$XDG_CONFIG_HOME`、`~/.config`；`<product>` 对正式版是 `google-chrome`，Beta / Dev 通道是
  `google-chrome-beta` / `google-chrome-unstable`；`--user-data-dir` 或 `$CHROME_USER_DATA_DIR`
  会整体覆盖它（Chromium 源码 `chrome/common/chrome_paths.cc` 489–506 行、
  `chrome_paths_linux.cc` 63–100 行）。
- `path` 必须是绝对路径；`allowed_origins` 不能用通配符。

**插件 ID 与商店**

- ID 由 manifest 的 `key`（公钥）决定。官方做法：先把插件 zip 上传到开发者后台（**不发布**），
  在 Package 页查看公钥，写进 `manifest.key`，此后本地「加载已解压的扩展程序」与商店使用同一 ID。
  自己本地生成的密钥上传后 ID 是否保持不变，文档没有承诺。
- 商店上架必备（官方「Store listing」文档）：128×128 商店图标；至少一张 1280×800 或 640×400
  截图；详细描述、分类、语言；隐私权声明；分发范围。商店页的语言对应插件内的 `_locales/` 目录。

**service worker 生命周期（官方文档）**

- Chrome 105 起，service worker 连着 Native Messaging 端口就不会被回收；Host 退出后端口关闭，
  随后按空闲计时回收。官方同时建议尽量不要让 service worker 无限常驻。

**工具链与打包现状**

- WXT（0.21.5，要求 Node ≥ 22）：`modules: ['@wxt-dev/module-vue']` 启用 Vue；入口放
  `entrypoints/<name>/` 目录（`index.html` / `main.ts` / `App.vue` / `style.css`）；manifest 在
  `wxt.config.ts` 的 `manifest` 字段；默认目标就是 Chrome（`-b chrome`）。单测用 Vitest +
  `wxt/testing/vitest-plugin` 的 `WxtVitest` + `wxt/testing/fake-browser` 的 `fakeBrowser`
  （**不是**独立的 `@wxt-dev/vitest-plugin` 包，该包不存在）。`wxt zip` 默认产物名
  `{{name}}-{{packageVersion}}-{{browser}}.zip`，发布时需重命名为固定资产名。
- 本机：Chrome stable 原生安装（非 flatpak）；node v24.18.0、pnpm 12.23.0、bun 1.4.5 都在。
- `install.sh`（255 行）：`--prefix` / `--system` / `--no-setcap` / `--no-service`；
  从 GitHub Releases `latest/download` 取 `proxyone-linux-x64` 与 `.sha256`，用 `install_to`
  安装到 `$PREFIX/bin`，再装桌面项与 systemd 用户单元；`tests/test_install.sh` 以隔离的
  HOME/XDG 与假 `systemctl` 做行为测试（现有 45 条）。
- CI（`.github/workflows/ci.yml`）：`check`（Windows fmt/clippy/test/依赖门禁）、`build`
  （Windows release）、`build-linux`（v0.3.0 已修复：上传前会构建 release）、tag 触发的
  `create-release` / `release-windows` / `release-linux`。仓库尚无 Node / pnpm 设置步骤，
  `release-linux` 通过 `needs: [check, create-release]` + `permissions: contents: write` 调
  `gh release upload`。
- `assets/icons/` 只有导航用的线性图标（chart-column / cloud / file-text / house / route /
  settings / sun-moon）；`extension/public/icon/` 已有阶段 1 的占位应用图标
  （16/32/48/96/128），上架前可重画。`images/` 有桌面端截图。

**桌面端可照搬的行为**

- 「启动后台服务」= 执行 `systemctl --user start proxyone.service`
  （`crates/proxyone-gui/src/ui.rs`）。
- 托盘开关语义（`crates/proxyone-client/src/remote.rs`）：引擎在 `Running` / `Starting`
  时发 `EngineStop`，否则 `EngineStart`；系统代理看 `runtime_view.sysproxy_on`；
  TUN 看 `config.tun.enabled`；TUN 需要 `runtime_view.tun_cap` 为真。

## 4. 方案比较（Approaches）

**插件如何连到 daemon**

| 方案 | 取舍 | 结论 |
|---|---|---|
| A. 插件 ↔ Host（Native Messaging）↔ daemon 的 Unix socket | 复用现有协议与同用户校验；不开网络端口；多一个要分发的小二进制 | **选定**（此前已定） |
| B. daemon 开本地 HTTP/WebSocket 端口，插件直连 | 少一个二进制；但要引入令牌、来源校验，并把控制面暴露到回环网络端口 | 排除（此前已定） |
| C. 复用主二进制 `proxyone` 充当 Host | Linux 的 Host 清单没有参数字段，只能靠环境嗅探或再包一层脚本；且会让 Host 继承 GUI 依赖与 filecap | 排除 |

**选定 A 之后的子选择**

| 议题 | 选项 | 取舍 | 结论 |
|---|---|---|---|
| 实时事件 | A1 持久订阅会话（在 `proxyone-ipc` 补一个类型） | 一条连接收状态、日志增量、提示；要在 ipc 里写读线程 | **我的决定：A1** |
| | A2 插件每秒发 `get_state` 轮询 | 实现最简；但每秒新建连接与线程，且拿不到日志增量与提示 | 排除 |
| 浏览器端口归属 | A3 由弹出的面板页面持有 | 面板关闭 Host 即退出，无常驻进程；首版做不了角标 | **我的决定：A3（v1）** |
| | A4 service worker 持有并向页面中转 | 能做角标；要处理 worker 生命周期、定时唤醒来重连 | 推迟到做角标时再改，改动只在一个模块内 |
| daemon 未运行时 | A5 Host 常驻并按退避重试 daemon | 「启动后台服务」后能立刻接上；Host 进程在面板打开期间常驻 | **我的决定：A5** |
| | A6 Host 报错即退出，插件定时重连 | 不留进程；但定时器最短 30 秒，恢复慢 | 排除 |
| Host 清单安装 | A7 `install.sh` 写用户级 | 只有一种安装方式 | **我的决定：A7** |
| Host 的更新 | A8 不纳入应用内更新；Host 按「兼容契约」设计成对上对下都兼容 | 不动 daemon 的更新流程；Host 有改进时要用户重跑 `install.sh` | **我的决定：A8（v0.4.0）** |
| | A9 扩展应用内更新器，让它一并替换 Host 并重写 Chrome 清单 | 用户无感；但要改 daemon 的更新流程、新增资产校验与失败回滚，属于反目标「为插件改 daemon」 | 推迟，等真的需要频繁改 Host 时再评估 |

## 5. 设计

### 5.1 总体结构

```text
Chrome（工具栏弹出的面板页面）
    │  chrome.runtime.connectNative('com.zhuchentong.proxyone')   stdio，长度前缀 JSON
    ▼
proxyone-nmh（每次连接一个进程；校验调用方 origin；动作白名单；连不上时退避重试）
    │  proxyone-ipc::Session（新增：握手 + 初始快照 + 订阅 + 事件通道）
    ▼
proxyone --daemon（现有 Unix socket JSON Lines，SO_PEERCRED 同用户校验）
```

- Host 是独立的小二进制，依赖里没有引擎、HTTP 客户端与 GUI 库，不持有 `cap_net_admin`。
- daemon、协议、桌面 GUI 一行行为都不改；唯一新增的 Rust 公共 API 在 `proxyone-ipc`。
- Host 发布后无法召回，所以 5.3 开头的「兼容契约」是硬要求，不是建议。

### 5.2 `proxyone-ipc`：新增订阅会话

保留现有 `DirectClient` 不动，新增：

```rust
pub struct Session { /* … */ } // Send + Sync

impl Session {
    /// 连接 daemon，依次完成 Hello → GetState → GetLogs → Subscribe（不请求时间线）。
    pub fn connect(role: &str) -> Result<Session, ConnectError>;
    /// 显式指定 socket 路径（测试/嵌入用，不读环境变量）。
    #[cfg(unix)]
    pub fn connect_at(socket_path: &std::path::Path, role: &str)
        -> Result<Session, ConnectError>;
    /// 握手时拿到的完整状态与日志。
    pub fn initial_state(&self) -> &StateResponse;
    pub fn initial_logs(&self) -> &[LogEntry];
    /// 发一条请求，等待同一连接上 id 匹配的响应；可以从多个线程同时调用，
    /// 期间事件照常进入事件通道。
    pub fn request(&self, make: impl FnOnce(u64) -> ClientMessage)
        -> Result<ServerMessage, RequestError>;
    /// 订阅事件接收端；连接断开时通道关闭。
    pub fn events(&self) -> &mpsc::Receiver<Incoming>;
}

/// 读循环交给上层的东西。
pub enum Incoming {
    /// 认识的 daemon 消息（不带 id 的订阅事件）。
    Message(ServerMessage),
    /// 合法 JSON、但本版本不认识的行，原样交给上层。
    Unknown(serde_json::Value),
}

pub enum ConnectError {
    DaemonNotRunning,                 // socket 文件不存在或拒绝连接
    VersionMismatch { daemon: u32, client: u32 },
    Unauthorized(String),
    Io(String),
    Protocol(String),
}

pub enum RequestError {
    DaemonClosed,
    Timeout,
    Io(String),
    /// 配对到的响应是合法 JSON 但本版本不认识。
    Unrecognized(serde_json::Value),
}
```

要求：

- 只依赖 std 线程与通道，不引入 tokio；`proxyone-ipc` 的依赖清单不变（已有 `serde_json`）。
- 连接失败/文件不存在归 `DaemonNotRunning`；`Hello` 返回的版本不为 2 或 `Subscribe` 回
  `VersionMismatch` 归 `VersionMismatch`；握手前 EOF / 连接被拒（daemon 对不同 UID 静默关闭连接）
  归 `Unauthorized`。测试通过 `Session::connect_at` 注入临时 socket 路径，不修改进程环境变量
  （edition 2024 下 `std::env::set_var` 为 unsafe，且并行测试会相互干扰）；`connect` 内部使用
  `control_socket_path()`。
- 读循环对每一行的处理顺序，就是兼容契约的前两条：
  1. 能解析成 `ServerMessage` 且带 `id`：配对给对应的 `request`；
  2. 能解析成 `ServerMessage` 且不带 `id`：作为 `Incoming::Message` 入队；
  3. 解析失败但仍是合法 JSON：顶层带 `id` 的归给对应挂起的请求（`RequestError::Unrecognized`），
     其余作为 `Incoming::Unknown` 入队；
  4. 连合法 JSON 都不是：跳过并写 stderr，**不断开连接**（与桌面端一致）。
- 只有 EOF、写失败时才关闭事件通道并让后续 `request` 立即返回 `DaemonClosed`；
  单个请求超时只让该请求失败，连接保持可用，迟到的响应按无主 `id` 丢弃。
- v0.4.0 不把 `RemoteBackend` 切换到 `Session`（避免桌面端行为漂移），只要求两者逻辑同源。
- 依赖门禁追加：`cargo tree -p proxyone-ipc -e normal | grep proxyone-core` 仍必须为空。

### 5.3 `proxyone-nmh`

**兼容契约（硬要求：v0.4.0 的 Host 装出去之后，它对未知输入的行为就再也改不了）**

1. 从 daemon 读到不认识的行：按 5.2 的规则处理，绝不因此断开。
2. 不认识的 daemon 事件**原样转发**给插件（包成 `event`），新插件可能认识它。
3. 认识的事件里多出来的字段：忽略（serde 默认行为），不报错。
4. 不认识的请求种类回 `unknown_request`；认识但策略不允许的回 `forbidden`。两者给插件的文案不同。
5. `hello` 必须带 `wire_version` 与 `capabilities`；插件只按能力开关功能，**不比较版本号**。
6. 任何单个请求失败都不影响其他请求，也不结束与浏览器的会话。

**crate 与二进制**：`crates/proxyone-nmh`，二进制 `proxyone-nmh`；库代码放在 `src/lib.rs`
以便单测。依赖：`proxyone-protocol`、`proxyone-ipc`、`proxyone-types`、`serde`、`serde_json`
（仅 Unix 使用的依赖放 `[target.'cfg(unix)'.dependencies]`）。运行时只支持 Linux；Unix 实现与
单测置于 `#[cfg(unix)]` 模块，其他目标提供一个只报错退出的桩 `main`，保证 Windows 交叉 clippy
与 `cargo test --workspace` 通过。

**常量（单一事实来源）**

```rust
pub const HOST_NAME: &str = "com.zhuchentong.proxyone";
pub const EXTENSION_ID: &str = "<开发者后台公钥对应的 32 位 ID>";
pub const NM_WIRE_VERSION: u32 = 1;
/// 与「认识的请求种类」一一对应；ping 永远支持，不列入。
pub const CAPABILITIES: &[&str] = &["state", "logs", "action", "start_service", "custom_endpoint", "rules"];
```

- `host_version` 取 `proxyone_types::version::CURRENT_VERSION`（与 workspace 版本一致）。
- 只有调试构建允许用环境变量覆盖 `EXTENSION_ID`，方便真实 ID 到手之前和测试里使用；发布构建只认常量。

**启动流程**

1. 若参数为 `--print-manifest <绝对路径>`：向 stdout 打印 Chrome Host 清单 JSON 后退出 0
   （供 `install.sh` 生成清单，避免 ID 在脚本里重复写）；参数非绝对路径时报 stderr 错误并退出非 0。
2. 否则第一个参数必须是 `chrome-extension://<EXTENSION_ID>/`；不符则只向 stderr 报错并以退出码 2 结束，
   **不向 stdout 写任何内容**，也不读 stdin。
3. 向浏览器发一条 `hello`。
4. 启动 daemon 连接任务：`Session::connect("extension")`；失败则发一条 `status{state: "disconnected", reason}`
   并按退避重试（1 s、2 s … 封顶 5 s，带抖动）；成功后依次发 `status{state: "connected"}`、
   `state`、`logs_snapshot`，之后把 `events()` 里的每条事件包成 `event` 转发。
   连接断开时回到重试。
5. 连接任务收到 `LogReset{epoch}` 时：主动发 `GetLogs`，把结果作为 `logs_snapshot` 下发
   （整体替换），`LogReset` 本身不转发。原因见第 3 节：daemon 之后不会补发已有的日志行。
6. 主线程读 stdin：逐帧处理浏览器请求。stdin 读到 EOF（面板关闭）后在 100 ms 内退出，
   退出前关闭 daemon 连接。
7. 日志一律写 stderr；任何 stdout 写失败都视为端口已关闭并退出。
8. 连接失败到 `status.reason` 的映射：`DaemonNotRunning → daemon_not_running`、
   `VersionMismatch → version_mismatch`、`Unauthorized`（握手前 EOF/连接被拒）`→ unauthorized`、
   `Io → io_error`、`Protocol → protocol_error`。请求失败：`Timeout → result.error.code = failed`
   （消息含超时）；连接断开或 `DaemonClosed`/`Io` → `daemon_not_running` 并触发重连；
   `Unrecognized → failed`。连接断开时所有挂起的浏览器请求立即以 `daemon_not_running` 失败。
9. `set_endpoint`（需 `custom_endpoint` 能力）接受字符串 `endpoint`：空串表示恢复默认
   `control_socket_path()`；非空 Linux 下必须是绝对路径、不含 NUL、长度 ≤ 4096 字节，否则返回
   `failed` 且不改变当前连接。校验通过时先回 `result{ok: true}`，再更新地址、递增 generation、
   关闭旧 `Session` 并立即重连（重置退避）；旧连接的事件与断线状态不得在新地址切换后转发，
   `sleep_backoff` 在 generation 变化时提前唤醒。`NM_WIRE_VERSION`、`PROTO_VERSION` 均不变；
   将来 Windows 可把同一 `endpoint` 字符串解释为 Named Pipe 名。

**浏览器 ↔ Host 消息（每帧一个 JSON 对象，判别键是 `kind`）**

浏览器 → Host（`id` 由插件生成，用来配对结果）：

```json
{"kind": "ping", "id": 1}
{"kind": "get_state", "id": 2}
{"kind": "get_logs", "id": 3}
{"kind": "action", "id": 4, "payload": {"action": "engine_start"}}
{"kind": "action", "id": 5, "payload": {"action": "set_sysproxy", "on": true}}
{"kind": "start_service", "id": 6}
{"kind": "set_endpoint", "id": 7, "endpoint": "/run/user/1000/proxyone/control.sock"}
{"kind": "get_rules", "id": 8}
{"kind": "rule_lookup", "id": 9, "host": "example.com", "port": 443}
{"kind": "rule_add", "id": 10, "base_revision": 12, "position": 0, "rule": {"host": "example.com", "action": "cf"}}
{"kind": "rule_update", "id": 11, "base_revision": 13, "index": 0, "rule": {"host": "example.com", "action": "direct"}}
{"kind": "rule_delete", "id": 12, "base_revision": 14, "index": 0}
{"kind": "rule_move", "id": 13, "base_revision": 15, "from": 2, "to": 0}
{"kind": "rule_set_enabled", "id": 14, "base_revision": 16, "index": 1, "on": false}
{"kind": "action", "id": 15, "payload": {"action": "test_rule", "idx": 1}}
```

Host → 浏览器：

```json
{"kind": "hello", "wire_version": 1, "host_version": "0.4.0", "capabilities": ["state", "logs", "action", "start_service", "custom_endpoint", "rules"]}
{"kind": "status", "state": "disconnected", "reason": "daemon_not_running"}
{"kind": "status", "state": "connected", "daemon_version": "0.4.0", "daemon_instance": 1234}
{"kind": "state", "state": <StateResponse>}
{"kind": "logs_snapshot", "epoch": 3, "entries": [<LogEntry>…]}
{"kind": "event", "event": {"type": "state_event", "view": <RuntimeView>}}
{"kind": "event", "event": {"type": "log_delta", "epoch": 3, "seq": 12, "entries": [<LogEntry>…]}}
{"kind": "result", "id": 2, "ok": true, "result": <StateResponse>}
{"kind": "result", "id": 4, "ok": true, "result": <ActionOutcomeWire>}
{"kind": "result", "id": 6, "ok": false, "error": {"code": "daemon_not_running", "message": "后台服务未运行"}}
```

- 判别键用 `kind` 而不是 `type`：daemon 的协议消息自己已经用 `type` 做标签，
  `event.event` 与 `state.state` 里的对象保持 daemon 输出的原样，不做任何改名。
- `state` / `event` 内层对象按协议 v2 原样透传；`warnings` / `notices` 仅保留在类型中，
  v1 插件不展示、不发 `NoticeAck`。
- `payload` 里的动作就是 `Action` 的 serde 输出（内部标签 `action`，变体名 snake_case）。
- `reason` 取值：`daemon_not_running` / `version_mismatch` / `unauthorized` / `io_error` / `protocol_error`。
- Host 自己产生的错误码只有四个：`daemon_not_running` / `forbidden` / `unknown_request` / `failed`；
  daemon 返回的错误原样放进 `error`（`ProtocolError`，`code` 是协议的 `ErrorCode`）。

**动作白名单（我的决定）**

- 允许的请求种类：`ping`、`get_state`、`get_logs`、`action`、`start_service`、`set_endpoint`、
  `get_rules`、`rule_lookup`、`rule_add`、`rule_update`、`rule_delete`、`rule_move`、`rule_set_enabled`；
  其他种类一律回 `{"ok": false, "error": {"code": "unknown_request"}}`。
- 允许的 `Action`：`engine_start`、`engine_stop`、`test_all`、`set_sysproxy`、`set_tun`、`clear_logs`、`test_rule`。
- 其余动作回 `forbidden`：不开放配置写入、开机启动、主题、更新检查 / 下载 / 安装、
  停止或重启 daemon。插件里的「停止」是 `engine_stop`。
- `test_upstream` 仍不列入；单条规则测试通过 `test_rule` 开放（提示用户需引擎运行中）。
- 未连接时收到 `get_state` / `get_logs` / `action` / 规则请求：回 `daemon_not_running`。

**转发规则请求（v0.4.0 增补，能力 `rules`）**

- 规则请求字段直接放在 Host 帧顶层（与 `set_endpoint` 一致），响应为 Host `result`：
  - `get_rules` → daemon `GetRules` → `{rules, revision}`；
  - `rule_lookup`（`host`、可选 `port`）→ `RuleLookup` → `{rule, action, engine_running}`；
  - `rule_add`（`base_revision`、`rule`、可选 `position`）→ `RuleAdd`；
  - `rule_update`（`base_revision`、`index`、`rule`）→ `RuleUpdate`；
  - `rule_delete`（`base_revision`、`index`）→ `RuleDelete`；
  - `rule_move`（`base_revision`、`from`、`to`）→ `RuleMove`；
  - `rule_set_enabled`（`base_revision`、`index`、`on`）→ `RuleSetEnabled`；
  - 写请求成功结果为 `{rules, outcome}`（`outcome` 即 `SaveOutcomeWire`，含 `revision`）。
- Host 只做字段形状检查（缺失/类型错误回 `failed`）；规则语义校验由 daemon 的 `normalize_rule`
  完成，错误码（`invalid_config` / `conflict` / `not_found` 等）与文案原样返回。
- 所有写请求必须带 `base_revision`；与桌面端或其他页面并发修改冲突时插件刷新规则并提示，不自动重放。
- `action` 请求里的 `test_rule{idx}` 结果通过既有 `state_event` 的 `snapshot.rules[idx].last_test`
  与日志呈现。
- 规则变更复用 daemon 热更新；`config_changed` 事件已由 Host 原样转发，插件据此刷新规则列表。

**`start_service`**

执行固定命令 `systemctl --user start proxyone.service`（不经 shell，不接受任何参数），
把成功或 stderr 摘要作为结果返回；之后由重试循环接上 daemon。与桌面界面「启动后台服务」同义。
命令执行抽象为可注入 runner，单测使用假 runner / 假 `PATH`，不触碰真实用户服务。

**帧与大小**

- 读：处理分段读取；入站帧上限留给实现者（浏览器侧官方上限 64 MiB，本项目的请求都很小）。
- 写：序列化后必须 ≤ 1 MiB 才写出；超限时的处理留给实现者，硬要求是**绝不写出超过 1 MiB 的帧**。

**Chrome Host 清单（由 `--print-manifest` 生成）**

```json
{
  "name": "com.zhuchentong.proxyone",
  "description": "ProxyOne 本地代理控制通道（Chrome 插件 ↔ proxyone 后台服务）",
  "path": "<proxyone-nmh 的绝对路径>",
  "type": "stdio",
  "allowed_origins": ["chrome-extension://<EXTENSION_ID>/"]
}
```

### 5.4 插件 `extension/`

**位置与选型**：仓库根 `extension/`（不加入 Cargo workspace）。WXT + `@wxt-dev/module-vue` +
Vue 3 + TypeScript，包管理器 pnpm，锁文件入库。v1 不引入状态管理库、路由与 i18n 框架。
`.gitignore` 追加 `extension/node_modules/`、`extension/.output/`、`extension/.wxt/`。

**manifest（`wxt.config.ts`）**：名称 `ProxyOne`；权限只有 `nativeMessaging`；无 `host_permissions`；
`key` 填开发者后台公钥；版本号取 `package.json`，与 `[workspace.package] version` 保持一致。

**入口**：只有 `entrypoints/popup/`（`index.html` / `main.ts` / `App.vue` / `style.css`）。
v1 **没有** background service worker。面板宽 360 px，高度随内容，最高 520 px。

**界面状态**

| 状态 | 触发 | 页面内容 |
|---|---|---|
| `unsupported` | 系统不是 Linux | 「proxyone 插件目前仅支持 Linux 桌面端」 |
| `not_installed` | 连接 Host 失败且原因是找不到 Host 或无法启动 | 「未检测到桌面端的插件支持组件」+「需要 Linux 桌面端 v0.3.0 及以上（插件支持组件的协议要求）；如果是通过应用内更新升级的，请重新运行 install.sh」+ 安装说明链接 + 重试 |
| `connecting` | 正在建立连接 | 轻量加载态 |
| `disconnected` | Host 在，但 daemon 连不上 | 「后台服务未运行」+「启动后台服务」+「重试」 |
| `connected` | 收到 `status{connected}` | 下图的面板 |

叠加显示的横幅（不替换页面主体）：

| 触发 | 文案 |
|---|---|
| `reason` 为 `version_mismatch`（daemon 协议版本与插件支持组件不一致） | 「插件与后台服务版本不兼容：请把桌面端更新到最新版，重新运行 install.sh，再把插件更新到最新版」 |
| 结果的 `error.code` 是 `unknown_request`，或 `hello.capabilities` 缺少某功能所需的能力 | 「当前插件支持组件不支持这项功能：请重新运行 install.sh」 |
| 结果的 `error.code` 是 `forbidden` | 「这项操作需要在桌面端进行」 |

- 功能按 `hello.capabilities` 显隐（例如没有 `start_service` 就不显示「启动后台服务」）。
- 收到不认识的 `kind` 直接忽略，不报错（兼容将来的 Host）。

**`connected` 面板草图**

```text
┌────────────────────────────────────────┐
│ ● 运行中   127.0.0.1:8888       v0.4.0 │   阶段徽标、监听地址、后台版本
│ 系统代理 [开]         TUN 模式 [关]     │   两个开关；TUN 无权限时置灰并说明
│ [停止引擎]   [全部测试]                 │
├────────────────────────────────────────┤
│ 上游                                   │
│  ● clash          正常      120 ms     │
│  ● v2ray          异常   连续 3 次失败  │
├────────────────────────────────────────┤
│ 最近日志              [清空]            │
│ 12:01:03 [INFO] 上游 clash 可用        │
│ 12:01:02 [WARN] …                      │
└────────────────────────────────────────┘
```

- 阶段徽标对应 `snapshot.phase`（`Stopped` / `Starting` / `Running` / `BindFailed` / `Stopping`）。
- 开关语义与托盘一致：引擎在 `Running` / `Starting` 时发 `engine_stop`，否则 `engine_start`；
  系统代理发 `set_sysproxy{on: !runtime_view.sysproxy_on}`；TUN 发 `set_tun{on: !config.tun.enabled}`，
  且 `runtime_view.tun_cap` 为假时不可点并提示去桌面端授权。
- 上游行：`name`、健康状态（`Up` / `Down` / `Unknown`）、`latency_ms`、`fail_streak`、`testing` 时显示等待。
- 日志（内存里最多 200 条）：`logs_snapshot` **整体替换**；`log_delta` 只在 `epoch` 与当前列表
  一致时**追加**，`epoch` 不同就丢弃（新 epoch 的完整列表随后由 `logs_snapshot` 送来）；
  daemon 重连后整体替换。
- `Toast` 显示为顶部短暂横幅；`UpdateProgress` 只显示一行「有新版本可用，请在桌面端安装」；
  `ConfigChanged` 用于刷新 `config`（含 `revision` / `warnings`，开关状态依赖它）；
  `state_event` 只替换 `runtime_view`；v2 新增的 `warnings` / `notices` 不展示、不确认。

**连接管理（`utils/nm.ts`，留给实现者定内部结构）**

- 面板加载时 `browser.runtime.connectNative('com.zhuchentong.proxyone')`；卸载时断开。
- `onDisconnect`：读取 `runtime.lastError.message`；匹配「找不到 Host / 无法启动」类错误 → `not_installed`；
  其他情况 → `disconnected`，并在面板打开期间按 1 s、2 s、5 s 封顶重连；用户点「重试」立即重连。
- 重连成功时（新的 `status{connected}`）整体替换状态与日志。

**自定义控制通道地址（高级，v0.4.0 配套）**

- 仅当 `hello.capabilities` 含 `custom_endpoint` 时显示「连接设置（高级）」区域；旧 Host 隐藏该入口。
- localStorage key `proxyone.endpoint`（空串/无值表示默认），集中文案在 `utils/copy.ts`，校验与
  Host 一致（空合法；NUL、超 4096 字节、非 `/` 开头的 Linux 路径在本地提示错误）。
- 保存/恢复默认时先清空旧状态、日志、横幅并进入 `connecting`，请求期间忽略旧帧，成功后保存
  新设置并在收到首个 `status` 后才接受后续 `state` / `logs_snapshot` / `event`；失败则恢复旧状态
  并提示错误，不覆盖已保存的有效地址。打开面板收到 `hello` 时若已保存自定义地址且 Host 支持，
  自动发送 `set_endpoint` 切换，避免把默认实例数据当作当前实例。
- 说明文案引导用户到桌面端 GUI「设置 → 通用」查看并复制控制通道地址。桌面端 GUI 在 Linux
  远程后台服务模式下于「设置 → 通用」卡片底部只读展示 `proxyone_client::control_socket_path()`
  并提供「复制」按钮（不写配置、不触发 dirty、无新 IPC）；Windows 本地后端模式不显示。

**类型**：在 `utils/protocol.ts` 手写与实际输出一致的 TypeScript 类型——
浏览器 ↔ Host 的消息（各 `kind`），以及内层的 `StateResponse`（含 v2 的 `config_revision` /
`warnings` / `notices`）、`RuntimeView`、`Snapshot`、`UpstreamState`、`LogEntry`、`Action`、
`ActionOutcomeWire`（含 `revision`）、`ProtocolError`、订阅事件。忽略未知字段，不能因多出字段而崩溃。

**界面语言**：v1 只做中文（与桌面端一致），文案集中在一处，方便以后加英文。

**视觉**：沿用桌面端的卡片式布局与色调（成功 / 警告 / 危险 / 强调四色，见
`crates/proxyone-gui/src/ui/theme.rs`），跟随系统深浅色。

**测试（Vitest + `wxt/testing/vitest-plugin` 的 `WxtVitest` + `wxt/testing/fake-browser` 的 `fakeBrowser`）**

- 事件归约：日志上限、`logs_snapshot` 整体替换、不同 `epoch` 的增量被丢弃、重连后替换。
- 开关决策：三种开关在不同状态下应发出的 `Action`。
- 连接状态归类：不同 `lastError` 文案对应的状态。
- 能力缺失时功能隐藏；三类横幅的触发条件。
- 失败结果的展示。
- v2 新字段容错及未知 `kind` / 未知字段忽略。
- 类型检查在 `wxt prepare` 之后运行（`vue-tsc --noEmit`）。

**转发规则快捷编辑（v0.4.0 主功能）**

- 插件不控制浏览器或系统代理，只通过 Host 规则能力读写 ProxyOne 转发规则表。
- 弹窗顶部为规则区：当前标签页域名（`activeTab` 权限，仅在点击图标时读取一次，非 http(s) 或失败回退手动输入）
  经 `rule_lookup` 显示命中规则与实际线路；一键「直连 / 代理 / CF 优选」：
  - 仅当命中规则本身的 host 规范化后等于当前域名且端口适用时，更新该规则的 `action`（保留其余字段）；
  - 命中父域、通配、默认线路或未命中时，在规则表顶部新增当前域名规则，不修改范围更大的已有规则。
- 规则列表与共享编辑表单支持增删改、排序、启停、单条测试与运行态展示；动作完整包含 `proxy` / `direct` / `cf`，
  可编辑上游、CF 策略、候选 IP、探活路径；客户端校验与 daemon `normalize_rule` 保持一致，错误以内联展示。
- 编辑规则以原对象展开后只覆盖表单字段，保留未知字段与隐藏的动作字段；`port` / `strategy` / `upstream`
  清空时移除字段。
- 选项页（`entrypoints/options`，`options_ui.open_in_tab=true`）提供完整管理：查询器、筛选、排序、编辑、测试。
- Host 缺少 `rules` 能力时隐藏规则界面并提示更新支持组件；旧扩展仍可使用状态/动作。
- 新权限仅 `activeTab`；不申请 `proxy` / `tabs` / 主机权限。隐私政策说明该权限仅用于读取当前标签页域名
  并随本地 Host 请求发送，不记录、不上传。

**构建产物**：`pnpm build` → `.output/chrome-mv3`（开发者模式加载）；`pnpm zip` 默认输出
`proxyone-extension-<packageVersion>-chrome.zip`，发布时重命名/配置为
`proxyone-chrome-extension-<版本>.zip`（上传商店，并作为 release 资产）。

**商店相关**

- 第一步先上传一个最小可用的 zip 到开发者后台（不发布）换取公钥，再继续开发；
  这样开发期与上架后是同一个 ID。占位 zip 用低版本（如 `0.1.0`，从临时版本打包、不提交该版本号），
  拿到公钥后 `extension/package.json` 回到 workspace 版本，正式上传使用 `0.4.0`。
- 图标：需要新画一套（16 / 32 / 48 / 128），`assets/icons/` 里没有可复用的应用图标。
- 截图：从构建出的面板截取 1280×800 或 640×400，至少一张。
- 隐私权声明：不收集任何数据、不含远程代码、不访问网页内容。
- `nativeMessaging` 权限说明（我的草稿，用户可改）：
  「与本机已安装的 proxyone 桌面端后台服务通信，用于读取代理状态并执行用户主动点击的开关操作；
  不访问网页内容、不收集数据、不含远程代码。」

### 5.5 打包、安装与发布

**Release 资产（tag 触发）**：现有资产名全部不变，新增
`proxyone-nmh-linux-x64`、`proxyone-nmh-linux-x64.sha256`、`proxyone-chrome-extension-<版本>.zip`；
`proxyone-linux-x64.tar.gz` 内额外放入 `proxyone-nmh`。

**`install.sh`**

- 新选项 `--no-browser`：跳过 Host 与 Chrome 清单；默认执行。
- 安装目录绝对化：在创建 `$INSTALL_DIR` 后把路径转为绝对路径（如 `cd "$INSTALL_DIR" && pwd`），
  保证 `--prefix` 为相对路径时清单 `path` 仍为绝对路径。
- 下载 `proxyone-nmh-linux-x64` 与 `.sha256`，同样校验后装到 `$INSTALL_DIR/proxyone-nmh`（755）。
- 写用户级清单。目录按第 3 节的 Chromium 规则：
  - 根目录 `${CHROME_CONFIG_HOME:-${XDG_CONFIG_HOME:-$HOME/.config}}/`；
  - 默认写 `google-chrome/NativeMessagingHosts/com.zhuchentong.proxyone.json`；
  - 如果 `google-chrome` 不存在，而 `google-chrome-beta` / `google-chrome-unstable` 存在，
    就往**已存在的**每个 `google-chrome*` 目录各写一份；一个都没有时仍写 `google-chrome`。
  - 内容由 `"$INSTALL_DIR/proxyone-nmh" --print-manifest "$INSTALL_DIR/proxyone-nmh"` 生成；
    目录 0700、文件 0644；可重复执行。
  - 以 root 执行 `--system` 时按 `SUDO_USER` 的原用户 home/config 定位用户级清单；无法确定原用户
    （直接以 root 运行且无 `SUDO_USER`）时告警跳过清单写入，不写 `/root`。
- 下载/校验/安装/写清单整体封装为函数并在 `if ...; then ... else 告警; fi` 中调用，避免
  `set -euo pipefail` 因 Host 步骤失败而中止桌面端安装。`--no-browser` 跳过 Host 下载、安装与清单写入。
  非 Linux 在脚本开头平台检查已退出，这里的跳过分支仅作防御。
- 安装完成与卸载提示里补充 Host 与清单路径。
- `tests/test_install.sh` 按现有风格补用例：默认写清单且 `path` 为实际安装路径、相对 `--prefix`
  下 `path` 仍为绝对路径、`CHROME_CONFIG_HOME` 生效、Beta 通道目录、`--no-browser` 跳过 Host 与清单、
  清单可重复生成、Host 下载失败只告警且 `proxyone` 正常安装。

**CI**

- `build-linux` 的旧问题已在 v0.3.0 修复，无需再改。
- 新增 `extension` job：`actions/setup-node`（Node 24）+ `pnpm/action-setup`（或 corepack）+ 缓存 →
  `pnpm install --frozen-lockfile` → `pnpm exec wxt prepare` → 类型检查 → `pnpm test` → `pnpm build`。
- Tag 上传用独立的 `release-extension` job（或条件步骤）：`if: startsWith(github.ref, 'refs/tags/v')`、
  `needs: [check, create-release]`、`permissions: contents: write`；`pnpm zip` 后重命名为
  `proxyone-chrome-extension-<版本>.zip`，用 `GH_TOKEN` 执行 `gh release upload ... --clobber`。
- `release-linux`：改为构建 `-p proxyone -p proxyone-nmh`，打包并上传新增资产。
- `tests/test_dep_boundaries.sh` 追加 NMH 断言（host 与 Windows target）。另加一条
  「`extension/package.json` 版本与 workspace 版本一致」的检查；在 `extension/` 落地后加入
  （若提前加入，脚本在 `extension/package.json` 不存在时须提示并跳过，落地后移除跳过分支）。

**README（中英文）**：新增「Chrome 插件」一节：功能、前提（Linux、桌面端 v0.3.0+）、安装
（上架后放商店链接，之前写开发者模式加载）、常见问题（找不到插件支持组件、后台服务未运行）。
必须写明两条容易踩的坑：

- 应用内自动更新**不更新**插件支持组件；从 v0.2.x 升上来的用户要重新运行 `install.sh`
  才会装上它，之后桌面端有大的更新时也一样。
- 自己指定 Chrome 用户数据目录（`--user-data-dir` / `CHROME_USER_DATA_DIR`）的配置读不到
  用户级清单，请手动把清单放到该用户数据目录下的 `NativeMessagingHosts/`（或系统级目录）。

### 5.6 依赖门禁（追加到 `tests/test_dep_boundaries.sh`，host 与 Windows 两个 target）

```bash
cargo tree -p proxyone-nmh -e normal | grep -E 'proxyone-(core|client|gui|daemon)'   # 必须为空
cargo tree -p proxyone-nmh -e normal | grep -E 'tokio|eframe|egui|native-tls'          # 必须为空
```

## 6. 验证方式

- **Rust**：`proxyone-ipc` 的 `Session` 与 `proxyone-nmh` 各带单测（帧读写、origin 校验、白名单、
  状态流转、断线后重试、错误码映射、`start_service` 假 runner），用一个测试内的假 daemon
  （`UnixListener` + 临时 socket 路径，经 `Session::connect_at` 注入，不改进程环境变量）驱动。
  兼容契约的每一条都要有对应用例：坏行跳过且连接不断、未知事件原样转发、未知带 `id` 的行归为
  该请求的错误、多出的字段被忽略、`unknown_request` 与 `forbidden` 区分、`LogReset` 触发 `logs_snapshot`。
  常规门禁全部沿用：fmt、Linux / Windows workspace clippy、`cargo test --workspace`、依赖门禁。
- **Host ↔ 真实 daemon**：用一次性脚本冒烟（按 Native Messaging 帧格式与 Host 对话），
  daemon 跑在隔离的运行目录里；核对握手、取状态、三个开关、事件转发、启动引擎后日志快照里
  带有「启动引擎…」、最大帧长不超过 1 MiB。脚本只用于验证，不入库。
- **插件**：`wxt prepare` + Vitest 单测 + 类型检查 + 构建；然后在**隔离的 Chrome 实例**里验收
  （独立的用户数据目录，不碰日常配置）：未连接的各类状态、`connected` 面板、开关生效、日志滚动、
  关闭面板后 Host 进程退出。隔离实例的清单放在它自己用户数据目录下的 `NativeMessagingHosts/`。
- **安装脚本**：扩展后的 `tests/test_install.sh` 全绿。
- **发布**：本地按 release job 的命令构建出全部新增资产并核对文件名；按发布流程打 tag。

## 7. 实施顺序

| 步骤 | 内容 | 需要 用户的地方 |
|---|---|---|
| 1 | 搭最小 WXT 工程（只有名字、图标、弹窗占位页），临时版本 `0.1.0` 打 zip 出包 | **上传 zip 到开发者后台（不发布），把 Package 页的公钥发回** |
| 2 | 记录公钥与对应 ID；实现 `proxyone-ipc::Session`、`proxyone-nmh`（含兼容契约）与测试 | 无 |
| 3 | 插件 v1 全部功能与单测；隔离 Chrome 实例验收 | 可选：在自己的 Chrome 里试用 |
| 4 | `install.sh`、CI、README；商店页素材（描述、截图、隐私与权限说明） | 商店文案与图标定稿 |
| 5 | 发 v0.4.0；插件提交商店审核 | 在后台点提交 |

步骤 1 与步骤 2 可以并行：Host 的测试用一个测试用 ID，不依赖真实 ID。

## 8. 留给实现者的决定

- `Session` 与 Host 的线程 / 通道具体结构（std 线程与通道足够，Host 不引入 tokio）。
  注意连接任务与请求处理会同时在途（`LogReset` 触发的 `GetLogs` 与主线程等待中的动作），
  所以 `Session::request` 取 `&self`。
- `request` 的读写超时数值（`DirectClient` 现为读 20 s、写 5 s，可参照）。
- 入站帧上限，以及出站帧超 1 MiB 时的具体处理（截断日志批次或丢弃并发提示均可）。
- 调试构建里覆盖 `EXTENSION_ID` 用的环境变量名。
- `lastError` 文案的匹配方式（匹配已知英文文案，其余归入 `disconnected`）。
- 载荷校验用手写类型守卫还是 schema 库。
- Vue 组件拆分与样式细节；面板高度与滚动行为。
- `tests/test_install.sh` 里 Host 假件的构造方式。
- 插件图标的具体画面（先做一版简单的，用户可随时更换）。

## 9. 我替你做的决定（请逐条检查）

1. 包管理器用 pnpm（本机已有，锁文件稳定）。
2. v1 只做弹出面板，不做侧边栏；由面板页面持有与 Host 的连接，不做后台常驻与角标。
3. v1 不做配置编辑与更新相关动作；停止代理用 `engine_stop`，不开放停止 / 重启 daemon。
   可执行的只有：启动 / 停止引擎、全部测试、系统代理开关、TUN 开关、清空日志。
4. daemon 未运行时 Host 常驻重试，并提供「启动后台服务」（执行 `systemctl --user start proxyone.service`）。
5. v1 界面只有中文；商店页也先只做中文。
6. Host 名称 `com.zhuchentong.proxyone`，插件在商店里叫 `ProxyOne`。
7. `install.sh` 默认安装 Host 并写用户级 Chrome 清单（含 Beta / Dev 通道的配置目录），`--no-browser`
   可跳过；清单 `path` 必须绝对化，root/`--system` 下按 `SUDO_USER` 定位原用户，Host 步骤失败只告警。
8. 版本号定为 v0.4.0；插件版本与 workspace 版本保持一致，CI 检查（在 `extension/` 落地后加入）。
9. release 里附带提交给商店的同一个插件 zip（固定名 `proxyone-chrome-extension-<版本>.zip`），
   方便存档与手动加载。
10. `build-linux` 已在 v0.3.0 修复；本版新增扩展 CI job 与 `release-extension` 上传 job。
11. **v0.4.0 不把插件支持组件纳入应用内自动更新。** 桌面端以后更新时，用户需要重新运行
    `install.sh` 才会更新它。为了让这不成问题，Host 按「兼容契约」设计：
    遇到不认识的事件原样转发、不认识的请求明确报错、告诉插件自己支持哪些功能，
    这样旧 Host 配新插件、新 daemon 都能正常工作，只是新功能要等用户更新后才出现。
    （另一个选择是改应用内更新器让它一并更新 Host，会动到 daemon 的更新流程，这次不做。）
12. 协议保持 v2 不改；v1 插件不展示/不确认 `notices` / `warnings`，规则行级接口与 `ImportConfig`
    不进入 Host 白名单。
13. 不把桌面端 `RemoteBackend` 切到 `Session`；只保证协议处理规则一致并各自测试。
14. 阶段 1 占位 zip 用低版本 `0.1.0`（临时版本、不提交），正式版本 `0.4.0`；`extension/package.json`
    在占位包打出后回到 workspace 版本。

## 10. 未核验的假设

| 假设 | 如果不成立 | 怎么验证 |
|---|---|---|
| 按官方顺序（先上传后台拿公钥）得到的 ID，在上架后保持不变 | 上架后 ID 变化，已安装用户的 Host 清单失效 | 步骤 1 拿到公钥后，本地加载已解压插件核对 ID；首次上架后再核对一次 |
| 用低版本 `0.1.0` 占位包上传换取公钥后，正式上传 `0.4.0` 不会被商店的版本递增规则拒绝 | 需要删掉后台草稿或改用更高版本 | 步骤 1 上传后确认 Package 页公钥可见；首次正式上传时核对 |
| Chrome 从图形会话启动 Host 时，环境里带有 `XDG_RUNTIME_DIR` 与用户会话总线 | Host 找不到 socket，`systemctl --user` 也失败 | 隔离 Chrome 实例验收时让 Host 把相关环境变量是否存在的布尔值打到 stderr |
| 正式版 Chrome 仍能用命令行自动加载未打包插件（`--load-extension`） | 无法全自动验收，改为请用户手动加载验收 | 步骤 3 开头先做一次连通性试验；不行就退回手动 |
| 商店审核对「仅 Linux 可用」的插件与 `nativeMessaging` 权限无额外要求 | 需要补材料或调整说明，不影响代码 | 提交后看审核反馈 |
| 插件未带 `_locales` 时，商店页语言可以选中文 | 需要补一个只含名称与描述的 `_locales/zh_CN` | 步骤 4 填商店页时确认 |

已由源码证实、不再算假设：隔离 Chrome 实例从它自己的用户数据目录下读取 Host 清单
（第 3 节的 Chromium 规则）。

## 附：审阅记录

独立审阅（2026-12-22，由一位没有参与设计的实现者视角通读）提出 5 条，均已对照代码或
Chromium 源码核实并采纳：

1. **Host 没有更新通道，需要定兼容契约。** 原稿没有写清 Host 遇到不认识的输入怎么办，
   且写的是「解析失败就关闭事件通道」——那会让 daemon 将来新增的事件类型变成所有旧 Host 的
   断线。→ 新增 5.3「兼容契约」、5.2 的 `Incoming` 与读循环规则、`hello.capabilities`、
   `unknown_request` / `forbidden` 区分、第 9 节决定 11，以及 5.4 / README 的升级提示。
2. **`LogReset` 之后必须重新拉日志。** 原稿写「`LogReset` 清空」会丢掉每次引擎启动、
   清空日志、切换 TUN 时已有的日志行。→ Host 收到后主动 `GetLogs` 并下发 `logs_snapshot`；
   插件归约改为「快照替换、同 epoch 的增量追加」。
3. **动作载荷的示例写错了。** 原稿写的是 PascalCase 外部标签，与 serde 的实际输出不符。
   → 按 `{"action":"set_sysproxy","on":true}` 改正；信封判别键由 `type` 改为 `kind`，
   避免与协议消息自己的 `type` 混淆。
4. **白名单里的 `test_upstream` 是无效项**（daemon 恒回 `bad_request`）。→ 连同 v1 用不到的
   `test_rule` 一起移出白名单。
5. **Chrome 用户级清单目录跟随用户数据目录**，原稿漏了 `CHROME_CONFIG_HOME` 与 Beta / Dev 通道。
   → `install.sh` 的目录规则改为第 5.5 节所写；隔离实例读清单一事由源码证实。

第二次核验（2026-12-22，v0.4.0 实施前只读核对代码与工具链）修正：
- 协议按 v2 对齐（含 `warnings` / `notices` / `config_revision` 与规则行级接口的取舍）；不改协议/daemon。
- WXT 单测插件入口改为 `wxt/testing/vitest-plugin` 与 `wxt/testing/fake-browser`（独立包不存在）。
- 测试通过 `Session::connect_at` 注入路径、不改进程环境变量；`start_service` 用可注入 runner。
- `install.sh`：安装目录绝对化、root/`--system` 定位原用户、Host 步骤用 `if` 包裹防 `set -e`。
- CI 明确 Node 24 / pnpm / `wxt prepare` / 上传 job 的 needs 与权限 / zip 重命名 / 版本检查时序。
- 删除重复的步骤 0（`build-linux` 已在 v0.3.0 修复）与残留 PKGBUILD 引用。
