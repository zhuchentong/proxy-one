//! 主窗口显示/隐藏控制。
//!
//! winit 在 Wayland 上 `set_visible` 为 no-op、`focus_window` 为空实现，
//! 导致 eframe 的 `ViewportCommand::Visible/Focus` 在 sway 下无法隐藏窗口
//! 或把窗口从其他工作区唤到前台。若检测到 Sway（`SWAYSOCK`），优先通过
//! `swaymsg` 操作窗口：
//! - 隐藏：`move scratchpad`（真正离开当前工作区，不依赖隐藏帧循环）
//! - 显示：`scratchpad show` + `floating disable` + `focus`（恢复平铺并聚焦）
//!
//! 其他环境回退到 eframe 的视口命令。
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use eframe::egui;
use std::sync::atomic::{AtomicBool, Ordering};

static WINDOW_HIDDEN: AtomicBool = AtomicBool::new(false);
static GUI_DIRTY: AtomicBool = AtomicBool::new(false);

pub fn set_window_hidden(hidden: bool) {
    WINDOW_HIDDEN.store(hidden, Ordering::SeqCst);
}

pub fn window_hidden() -> bool {
    WINDOW_HIDDEN.load(Ordering::SeqCst)
}

pub fn set_gui_dirty(dirty: bool) {
    GUI_DIRTY.store(dirty, Ordering::SeqCst);
}

pub fn gui_dirty() -> bool {
    GUI_DIRTY.load(Ordering::SeqCst)
}

/// 与 eframe `run_native` 标题一致的 sway `app_id`/`title`。
pub const SWAY_APP_ID: &str = "proxyone · 代理故障切换网关";

#[cfg(target_os = "linux")]
pub fn is_sway() -> bool {
    std::env::var_os("SWAYSOCK").is_some_and(|s| !s.is_empty())
}

#[cfg(not(target_os = "linux"))]
pub fn is_sway() -> bool {
    false
}

#[cfg(target_os = "linux")]
fn run_sway(cmd: &str) -> bool {
    let Some(sock) = std::env::var_os("SWAYSOCK").filter(|s| !s.is_empty()) else {
        return false;
    };
    std::process::Command::new("swaymsg")
        .arg("-s")
        .arg(sock)
        .arg(cmd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(not(target_os = "linux"))]
fn run_sway(_cmd: &str) -> bool {
    false
}

/// 显示并尽量聚焦主窗口（Sway 下切回窗口所在工作区/从 scratchpad 还原）。
pub fn show(ctx: &egui::Context) {
    if is_sway()
        && run_sway(&format!(
            "[app_id=\"{SWAY_APP_ID}\"] scratchpad show; [app_id=\"{SWAY_APP_ID}\"] floating disable; [app_id=\"{SWAY_APP_ID}\"] focus"
        ))
    {
        set_window_hidden(false);
        return;
    }
    set_window_hidden(false);
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
}

/// 隐藏主窗口到托盘；返回是否由 Sway 接管（用于首次 `--minimized` 重试判断）。
pub fn hide(ctx: &egui::Context) -> bool {
    if is_sway() && run_sway(&format!("[app_id=\"{SWAY_APP_ID}\"] move scratchpad")) {
        set_window_hidden(true);
        return true;
    }
    set_window_hidden(true);
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    false
}
