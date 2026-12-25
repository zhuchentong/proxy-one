//! 样式守卫：页面代码不得绕过主题 token 直接写色值、字号、圆角与间距数字。
//!
//! 允许例外仅在 `theme.rs`（定义 token）与 `widgets.rs`（基础组件实现）；
//! 本测试文件自身也跳过扫描。

use std::fs;
use std::path::{Path, PathBuf};

fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("读取 ui 目录失败") {
        let entry = entry.expect("读取 ui 条目失败");
        let path = entry.path();
        if path.is_dir() {
            collect_rs(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn has_numeric_call(line: &str, needle: &str) -> bool {
    let mut rest = line;
    while let Some(pos) = rest.find(needle) {
        let after = &rest[pos + needle.len()..];
        let after = after.trim_start();
        if after.starts_with(|c: char| c.is_ascii_digit() || c == '-') {
            return true;
        }
        rest = after;
    }
    false
}

#[test]
fn ui_pages_use_theme_tokens_only() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_rs(&root.join("ui"), &mut files);
    files.push(root.join("ui.rs"));
    files.sort();
    let mut violations = Vec::new();
    for path in files {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if matches!(name, "theme.rs" | "widgets.rs" | "style_guard_tests.rs") {
            continue;
        }
        let text = fs::read_to_string(&path).expect("读取源文件失败");
        for (idx, line) in text.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            let checks = [
                ("Color32::from_rgb(", line.contains("Color32::from_rgb(")),
                (".size(<number>)", has_numeric_call(line, ".size(")),
                (
                    "CornerRadius::same(<number>)",
                    has_numeric_call(line, "CornerRadius::same("),
                ),
                ("add_space(<number>)", has_numeric_call(line, "add_space(")),
                (
                    "Margin::same(<number>)",
                    has_numeric_call(line, "Margin::same("),
                ),
                (
                    "Margin::symmetric(<number>)",
                    has_numeric_call(line, "Margin::symmetric("),
                ),
            ];
            for (rule, hit) in checks {
                if hit {
                    violations.push(format!("{}:{}: {} -> {}", name, idx + 1, rule, line.trim()));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "发现绕过主题 token 的写法：\n{}",
        violations.join("\n")
    );
}
