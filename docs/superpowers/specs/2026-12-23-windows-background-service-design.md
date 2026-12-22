# Windows 后台常驻支持设计（v0.4）

> 状态：已实现（WP1–WP6）。本文记录目标架构、关键设计决策与理由，供后续维护参考。

## 目标

在 Windows 10/11 x64 上补齐与 Linux 对齐的能力：后台常驻（GUI 退出代理继续）、
GUI 经本地 IPC 控制后台、Chrome 插件（Native Messaging Host）可用；保留现有
Windows 系统代理 / 开机启动 / 自动更新 / 托盘 / 无管理员运行特性。
明确不做：Windows TUN、Windows 服务（Session 0）、macOS。

## 架构

```text
Chrome 扩展 ──(stdio, 4 字节长度前缀 JSON)──▶ proxyone-nmh.exe ─┐
                                                                  │ \\.\pipe\proxyone-<SID>
桌面 GUI（proxyone.exe）─────────────────────────────────────────┤   JSON Lines / 协议 v2
                                                                  ▼
                              proxyone.exe --daemon（每用户后台进程）
                              引擎 / 配置库 / 系统代理 / 开机启动 / 更新
```

- 传输层 `proxyone_ipc::transport`：Unix 为 `UnixStream`/`UnixListener` 薄包装；
  Windows 为命名管道 + Overlapped I/O。两端接口同形（`connect`/`bind`/`accept`/
  `try_clone`/`set_*_timeout`/`shutdown`/`canceller`/`peer_is_same_user`）。
- 协议不变：仍是 `proxyone-protocol` 的 JSON Lines，`Session` / `DirectClient` /
  daemon `handle_connection` / nmh 全部复用。

## 关键决策

### 1. 每用户后台进程，而不是 Windows 服务

系统代理（HKCU Internet Settings）、开机启动（HKCU Run）、配置库
（`%LOCALAPPDATA%\proxyone`）都是用户级状态；LocalSystem 服务既拿不到用户
的 HKCU，也无法在未登录时替代用户代理。因此 daemon 以当前用户身份运行：
无窗口、无需管理员；由桌面 GUI 启动时自动拉起（`ensure_daemon_running`），
或由开机启动项（`proxyone.exe --minimized` → GUI → daemon）间接拉起。

### 2. 必须使用 Overlapped I/O（命名管道）

同步（非 overlapped）文件对象在同一时刻只允许一个同步 I/O 挂起——I/O 管理器用
**文件对象级锁**串行化，`DuplicateHandle` 出来的句柄共享同一文件对象。读线程阻塞在
`ReadFile` 时持有该锁，另一线程对复制句柄 `WriteFile` 会等锁：客户端把自己锁死
（开发中实测复现，表现为「写永不返回、服务端也收不到」）。overlapped 句柄不走该锁。

取消模型：同一连接（所有复制句柄）共享一个**取消事件**；等待方用
`WaitForMultipleObjects([完成事件, 取消事件])`，被取消时对自己的 OVERLAPPED 调
`CancelIoEx(&ov)`（同线程、精确指针）。不依赖跨线程 `CancelIoEx(NULL)`——对
overlapped 句柄它可能返回成功却不唤醒等待方（实测）。

### 3. 取消不能返回 `ErrorKind::Interrupted`

Rust 的 `read_until` / `read_line` 把 `Interrupted` 当作「请重试」；取消事件保持触发
时会变成热循环。取消与 `ERROR_OPERATION_ABORTED` 一律映射为 `BrokenPipe`。

### 4. 命名与隔离

| 对象 | 名称 | 保护 |
| --- | --- | --- |
| 控制管道 | `\\.\pipe\proxyone-<用户SID>` | SDDL `D:P(A;;GA;;;<SID>)`、`PIPE_REJECT_REMOTE_CLIENTS`、首个实例 `FILE_FLAG_FIRST_PIPE_INSTANCE` |
| GUI 激活管道 | `\\.\pipe\proxyone-gui-<用户SID>` | 同上 |
| daemon 单实例锁 | `Global\proxyone-<SID>` | 命名互斥量 |
| GUI 单实例锁 | `Global\proxyone-gui-<SID>` | 命名互斥量 |
| 旧版机器级锁 | `Global\proxyone` | daemon 启动时同时获取（迁移保护） |

### 5. `accept` 顺序

管道实例自 `CreateNamedPipe` 起就接受客户端连接。若先补建下一实例再对当前实例调
`ConnectNamedPipe`，客户端可能连到新实例上，当前实例的 `ConnectNamedPipe` 永久阻塞
（时序死锁）。正确顺序：拿到连接**之后**再补建下一实例。

### 6. 迁移保护（v0.3 → v0.4）

v0.3 的 Windows GUI 内嵌引擎并持有机器级锁 `Global\proxyone`。新版 daemon 启动时
先获取该锁：旧版仍在运行则拒绝启动并提示；这也阻止旧版在新版运行期间启动，
避免两个引擎抢 8888。旧的开机启动项（`"exe" --minimized`）无需重写——新版 GUI
启动时自动拉起 daemon。配置库路径与格式不变。

### 7. 安装与注册（install.ps1）

用户级安装到 `%LOCALAPPDATA%\Programs\proxyone\`；`proxyone-nmh.exe --print-manifest`
生成清单写入安装目录，注册表 `HKCU\Software\Google\Chrome\NativeMessagingHosts\com.zhuchentong.proxyone`
默认值指向清单（`HKCU\Software` 不区分 32/64 位视图）。卸载只移除**指向被卸载目录**
的开机启动项，不碰其他安装位置的启动项。

## 测试

- `proxyone-ipc`：transport 层（并发读写不死锁、取消、写超时、对端断开、首实例独占、1 MiB 回显）与 Session 协议测试，Linux / Windows 共用。
- `proxyone-daemon/tests/daemon_ipc.rs`：隔离数据目录下真正启动 daemon，经控制通道握手 / 取状态 / `StopDaemon` 退出码 0。
- `proxyone-nmh/tests/host.rs`：真实 `proxyone-nmh` 子进程经控制通道对接假 daemon（Linux 用 `XDG_RUNTIME_DIR`，Windows 用测试专用 `PROXYONE_PIPE_NAME` 重定向默认端点）。
- 扩展：Vitest 覆盖平台判定与 `\\.\pipe\` 地址校验。
