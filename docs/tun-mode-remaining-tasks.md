# TUN 模式独立页与绕过地址：剩余任务

本次已完成：TUN 模式独立标签页、`[tun].bypass_cidrs` IPv4 `/32` 规范化与 GUI 编辑入口、core/daemon/GUI 共享校验、图标与中文 README 更新。

以下为后续仍需处理或决策的事项。

## 1. Windows 托盘 TUN 项（待决策）

- **现状**：`crates/proxyone-gui/src/platform/tray.rs` 中托盘「TUN 模式」菜单项及隐藏窗口分支仍使用 `cfg!(target_os = "linux")`，Windows 托盘不可直接切换 TUN，尽管 TUN 模式在 Windows 已支持。
- **待决策**：是否在 Windows 托盘启用 TUN 菜单项，并同步勾选状态与隐藏窗口分支。
- **验收**：Windows 下托盘菜单可切换 TUN，状态与 GUI 一致；与系统代理仍保持互斥。

## 2. Windows 目标编译与运行验证

- **现状**：当前 Linux 环境缺少 MSVC `lib.exe`，仅完成了 Linux 目标的测试与构建；Windows 条件编译分支（`#[cfg(windows)]`）尚未实际编译验证。
- **后续**：在 Windows 主机或 CI 的 Windows runner 上执行 `cargo check --workspace`、`cargo test -p proxyone-gui --lib`、`cargo build`，并在 Windows 实机验证 TUN 页、UAC 提权入口和 `bypass_cidrs` 路由安装/撤销。

## 3. GUI 人工验收与回归

- Linux：确认侧栏顺序为「主页 → 转发规则 → 自动分流 → TUN 模式 → CF 优选 → 统计 → 日志 → 设置」，TUN 页开关、超时设置、地址增删行与保存校验正常；底部保存按钮可应用配置。
- 保存非法地址（如 `10.0.0.0/8`、IPv6、乱码）时，TUN 页顶部显示错误并阻止保存；保存裸 IP 后自动规范化为 `IP/32` 并去重。
- 不支持 TUN 的平台打开 TUN 页时显示「当前平台不支持 TUN 模式」，不 panic。
- 窗口最小尺寸与滚动布局在浅色/深色主题下正常，不出现控件截断。

## 4. 网络效果验证

- Linux：在 TUN 页加入 WireGuard 服务端地址 `39.107.90.188`（保存为 `39.107.90.188/32`），将 UDP 空闲超时设为 60s 以上；确认默认路由中该地址直走原网关，`wg show` 的 endpoint 端口不再周期性变化，WG 内层 RTT 回落且移动端延迟尖峰消失。
- Windows：同样验证 bypass 路由安装/撤销、WireGuard 连接与延迟表现。

## 5. 测试补充

- 为 daemon `save_config` 增加测试：非法 `tun.bypass_cidrs` 返回 `ErrorCode::InvalidConfig`，合法裸 IP 保存后规范化为 `/32` 并去重。
- 视需要为 GUI `merge_config` 增加 `tun.bypass_cidrs` 草稿保留/冲突测试。

## 6. 文档同步

- 同步 `README.en.md`：当前仍将 TUN 描述为「Settings page TUN mode card」及「Linux-only / no TUN on Windows」，需与中文 README 的独立 TUN 模式页、Windows 支持和 `bypass_cidrs` 说明保持一致。
