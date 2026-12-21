//! TUN 上游出站豁免的 Linux 实现：读 `/proc`，并以 ambient capability 调用系统 `nft`。
//!
//! 本程序只带文件能力 `cap_net_admin+eip`（不是 root）。文件能力不会随 `exec` 传给
//! 子进程，所以在 fork 之后、exec 之前，于子进程内把 CAP_NET_ADMIN 加进自己的
//! inheritable 集再提升到 ambient 集，然后 exec `nft`；父进程的能力集保持不变。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;

use super::{
    ListenEntry, NFT_CHAIN, NFT_TABLE, cgroup_v2_path, count_rules, is_local_bind,
    parse_proc_net_tcp,
};

/// 系统里是否有可用的 `nft` 命令。
pub fn nft_available() -> bool {
    nft_bin().is_some()
}

/// `nft` 的位置：常见路径优先，其次 `PATH`；进程内只解析一次。
fn nft_bin() -> Option<&'static PathBuf> {
    static NFT: OnceLock<Option<PathBuf>> = OnceLock::new();
    NFT.get_or_init(|| {
        [
            "/usr/sbin/nft",
            "/usr/bin/nft",
            "/sbin/nft",
            "/usr/local/sbin/nft",
        ]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
        .or_else(|| {
            std::env::var_os("PATH").and_then(|p| {
                std::env::split_paths(&p)
                    .map(|d| d.join("nft"))
                    .find(|f| f.is_file())
            })
        })
    })
    .as_ref()
}

/// 指定端口上绑定在未指定地址或回环地址上的监听 socket。
pub fn listeners(ports: &[u16]) -> io::Result<Vec<ListenEntry>> {
    let mut out = Vec::new();
    for file in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let text = match fs::read_to_string(file) {
            Ok(t) => t,
            // 内核未启用 IPv6 时没有 tcp6
            Err(e) if e.kind() == io::ErrorKind::NotFound && file.ends_with('6') => continue,
            Err(e) => return Err(e),
        };
        out.extend(
            parse_proc_net_tcp(&text)
                .into_iter()
                .filter(|e| ports.contains(&e.port) && is_local_bind(&e.local)),
        );
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// 监听 socket inode → 持有它的 pid 列表。只读得到同用户进程的 `/proc/<pid>/fd`；
/// 其他用户的 socket 读不到（返回里没有对应条目），由调用方按 UID 处理。
pub fn socket_owners(inodes: &[u64]) -> BTreeMap<u64, Vec<u32>> {
    let mut out: BTreeMap<u64, Vec<u32>> = BTreeMap::new();
    let want: BTreeSet<u64> = inodes.iter().copied().collect();
    let Ok(procs) = fs::read_dir("/proc") else {
        return out;
    };
    for proc in procs.flatten() {
        let Some(pid) = proc
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(fds) = fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            let Ok(link) = fs::read_link(fd.path()) else {
                continue;
            };
            let Some(num) = link
                .to_str()
                .and_then(|s| s.strip_prefix("socket:["))
                .and_then(|s| s.strip_suffix(']'))
                .and_then(|s| s.parse::<u64>().ok())
            else {
                continue;
            };
            if want.contains(&num) {
                out.entry(num).or_default().push(pid);
            }
        }
    }
    for pids in out.values_mut() {
        pids.sort_unstable();
        pids.dedup();
    }
    out
}

/// 进程所在的 cgroup v2 路径（`/proc/<pid>/cgroup` 的 `0::` 行）；不是 v2 返回 `None`。
pub fn cgroup_of(pid: u32) -> Option<String> {
    let text = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    cgroup_v2_path(&text).map(str::to_owned)
}

pub fn my_uid() -> u32 {
    // SAFETY: geteuid 无前置条件
    unsafe { libc::geteuid() }
}

/// 应用一批 `nft -f` 规则并校验规则条数。
pub fn apply_batch(text: &str, expected_rules: usize) -> io::Result<()> {
    // 先做 `-c` 预检：在整批原子生效之前把语法/路径错误挡下来
    run_nft(&["-c", "-f", "-"], Some(text), true)?;
    run_nft(&["-f", "-"], Some(text), true)?;
    let out = run_nft(
        &["-j", "list", "chain", "inet", NFT_TABLE, NFT_CHAIN],
        None,
        true,
    )?;
    let json: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| io::Error::other(format!("nft 输出不是合法 JSON：{e}")))?;
    match count_rules(&json) {
        Some(n) if n == expected_rules => Ok(()),
        Some(n) => Err(io::Error::other(format!(
            "规则条数不符（期望 {expected_rules}，实际 {n}）"
        ))),
        None => Err(io::Error::other("无法从 nft 输出里统计规则条数")),
    }
}

/// 删除豁免表；表不存在或系统没有 nft 都视为成功。
pub fn clear_table() -> io::Result<()> {
    if nft_bin().is_none() {
        return Ok(());
    }
    match run_nft(&["delete", "table", "inet", NFT_TABLE], None, true) {
        Ok(_) => Ok(()),
        Err(e) if is_missing(&e) => Ok(()),
        Err(e) => Err(e),
    }
}

// ---------------- 调用 nft：子进程临时获得 CAP_NET_ADMIN ----------------

/// 运行 `nft`；`privileged` 时在子进程里提升 ambient capability。失败时错误信息带
/// stderr 首行。
fn run_nft(args: &[&str], stdin: Option<&str>, privileged: bool) -> io::Result<Output> {
    let bin = nft_bin().ok_or_else(|| io::Error::other("找不到 nft 命令"))?;
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if privileged {
        use std::os::unix::process::CommandExt;
        // SAFETY: pre_exec 回调里只做 capset/prctl 两个系统调用，不分配内存、不取锁。
        unsafe {
            cmd.pre_exec(raise_ambient_net_admin);
        }
    }
    let mut child = cmd.spawn()?;
    if let Some(text) = stdin
        && let Some(mut pipe) = child.stdin.take()
    {
        // nft 预检失败会提前退出并关闭管道，写不进去不算错误
        let _ = pipe.write_all(text.as_bytes());
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "nft {} 失败：{}",
            args.join(" "),
            brief(&out.stderr)
        )));
    }
    Ok(out)
}

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

const CAP_VERSION_3: u32 = 0x2008_0522;
const CAP_NET_ADMIN: u32 = 12;
const PR_CAP_AMBIENT: libc::c_int = 47;
const PR_CAP_AMBIENT_RAISE: libc::c_ulong = 2;

// glibc 导出的 capget/capset（libc crate 在 linux gnu 下没有这些常量与包装）
unsafe extern "C" {
    fn capget(hdr: *mut CapHeader, data: *mut CapData) -> libc::c_int;
    fn capset(hdr: *mut CapHeader, data: *const CapData) -> libc::c_int;
}

/// 在 fork 出的子进程里把 CAP_NET_ADMIN 加进 inheritable 集并提升到 ambient 集。
fn raise_ambient_net_admin() -> io::Result<()> {
    let mut hdr = CapHeader {
        version: CAP_VERSION_3,
        pid: 0,
    };
    let mut data = [CapData {
        effective: 0,
        permitted: 0,
        inheritable: 0,
    }; 2];
    // SAFETY: 结构体布局与内核 __user_cap_header_struct / __user_cap_data_struct 一致，
    // 两个指针在调用期间有效。
    unsafe {
        if capget(&mut hdr, data.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        data[0].inheritable |= 1 << CAP_NET_ADMIN;
        if capset(&mut hdr, data.as_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        let rc = libc::prctl(
            PR_CAP_AMBIENT,
            PR_CAP_AMBIENT_RAISE,
            libc::c_ulong::from(CAP_NET_ADMIN),
            0,
            0,
        );
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// stderr 首个非空行（截断到 200 字符）。
fn brief(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("退出码非零且无输出");
    line.chars().take(200).collect()
}

/// nft 删除不存在的表时的报错。
fn is_missing(e: &io::Error) -> bool {
    e.to_string().contains("No such file or directory")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_texts_are_short_and_recognise_missing_table() {
        assert_eq!(
            brief(b"\nError: No such file or directory\nline2\n"),
            "Error: No such file or directory"
        );
        assert_eq!(brief(b""), "退出码非零且无输出");
        assert!(is_missing(&io::Error::other(
            "nft delete table inet proxyone_tun 失败：Error: No such file or directory"
        )));
        assert!(!is_missing(&io::Error::other("Operation not permitted")));
    }

    /// 手工验证（需测试二进制带 filecap cap_net_admin+eip）：装一批规则 → 校验 → 清表。
    #[test]
    #[ignore]
    fn ambient_nft_roundtrip() {
        let rules = [super::super::ExemptRule::Skuid(0)];
        let text = super::super::build_batch(&rules, 666);
        apply_batch(&text, 1).unwrap();
        clear_table().unwrap();
    }
}
