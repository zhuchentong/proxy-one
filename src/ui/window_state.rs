//! 窗口尺寸持久化：`data_dir/window.json`。
//!
//! 独立于 config.toml：尺寸属于会话观感而非配置语义，避免每次拖拽都
//! 触发「待保存」状态。写入走防抖（稳定 1s 后落盘），崩溃最多丢最后一次
//! 变化；最大化时只记标志不覆盖常规尺寸，恢复时两者叠加。

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// 默认窗口尺寸与 main.rs 启动参数保持一致。
const DEFAULT_W: f32 = 520.0;
const DEFAULT_H: f32 = 700.0;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct WindowState {
    pub(crate) w: f32,
    pub(crate) h: f32,
    pub(crate) maximized: bool,
}

impl Default for WindowState {
    fn default() -> Self {
        WindowState {
            w: DEFAULT_W,
            h: DEFAULT_H,
            maximized: false,
        }
    }
}

fn path() -> Option<PathBuf> {
    crate::platform::dirs::data_dir().map(|d| d.join("window.json"))
}

pub(crate) fn load() -> WindowState {
    let parsed: Option<WindowState> = path()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice(&b).ok());
    parsed
        // 防御异常文件：过滤掉会撑爆或缩没窗口的值
        .filter(|s| (200.0..=10_000.0).contains(&s.w) && (200.0..=10_000.0).contains(&s.h))
        .unwrap_or_default()
}

pub(crate) fn save(state: &WindowState) {
    let Some(p) = path() else {
        return;
    };
    match serde_json::to_vec(state) {
        Ok(bytes) => {
            if let Err(e) = std::fs::write(p, bytes) {
                eprintln!("[WARN] 保存窗口状态失败: {e}");
            }
        }
        Err(e) => eprintln!("[WARN] 序列化窗口状态失败: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_H, DEFAULT_W, WindowState};

    #[test]
    fn default_matches_startup_size() {
        let s = WindowState::default();
        assert_eq!((s.w, s.h, s.maximized), (DEFAULT_W, DEFAULT_H, false));
    }

    #[test]
    fn window_state_json_roundtrips() {
        let s = WindowState {
            w: 1280.0,
            h: 860.0,
            maximized: true,
        };
        let b = serde_json::to_vec(&s).unwrap();
        let back: WindowState = serde_json::from_slice(&b).unwrap();
        assert_eq!(back.w, 1280.0);
        assert_eq!(back.h, 860.0);
        assert!(back.maximized);
    }
}
