//! TUN 启用前置检查的纯逻辑（跨平台）：探测「其他 TUN / VPN 已接管默认流量」。
//!
//! 判据不是「存在别的 tun 型网卡」本身：WireGuard 这类 split-tunnel 网卡同样是
//! tun 型（`/sys/class/net/<if>/type` = 65534 / `ARPHRD_NONE`，wg0 即此类），只承载
//! 少量网段，与本程序的 TUN 可以共存。真正的冲突是**它已经接管了默认流量**，
//! 以下两条路径任一命中即判定冲突：
//!
//! - **main 表**：经某个非本程序的 tun 型网卡的路由，合计覆盖 ≥ 半个 IPv4 地址空间
//!   （`default dev X`、`0.0.0.0/1 + 128.0.0.0/1`、sing-tun 的 `1/8 … 128/1` 序列
//!   都满足）；
//! - **策略路由规则**：非本程序、非内核默认的规则把流量引向某个专属表
//!   （`lookup 2022` 等），且该表路由合计覆盖 ≥ 半个地址空间。mihomo / sing-box 的
//!   TUN auto-route 在 Linux 上正是这一形态：main 表保持不变，只靠规则 → 专属表接管，
//!   所以只看 main 表会漏掉它。
//!
//! 另有两种情况直接判冲突：外来规则用了本程序的旁路表号（双方会互相改写）；
//! 需要检查的专属表没有读到（无法确认，按不安全处理）。
//!
//! 本程序自己的残留（kill -9 后不会消失的 fwmark 规则）按身份豁免，由启动流程的
//! 幂等清理处理。仅检查 IPv4：P1 数据面不接管 IPv6。

use std::collections::{BTreeMap, BTreeSet};

/// 视为「接管默认流量」的覆盖率阈值：半个 IPv4 地址空间。
pub const BROAD_COVERAGE: u128 = 1 << 31;
/// `/sys/class/net/<if>/type` 中 tun 型设备的取值（十进制 `ARPHRD_NONE`）。
pub const ARPHRD_NONE: u16 = 65534;
/// `RTF_UP`
const RTF_UP: u32 = 0x1;
/// `RTF_REJECT`：blackhole / unreachable / prohibit
const RTF_REJECT: u32 = 0x200;
/// 内核默认的三条规则 (优先级, 表)：local / main / default。
const KERNEL_DEFAULT_RULES: [(u32, u32); 3] = [(0, 255), (32766, 254), (32767, 253)];

/// 本程序在路由系统里的身份，用于把自己的残留与外来项区分开。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnIdentity {
    pub tun_name: String,
    pub rule_prio: u32,
    pub fwmark: u32,
    pub table: u32,
}

/// 一条 IPv4 策略路由规则的摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleBrief {
    pub prio: u32,
    pub table: u32,
    pub fwmark: Option<u32>,
    /// 动作为 `lookup <表>`（而非 goto / nop / blackhole 等）。
    pub to_table: bool,
    /// 没有任何选择器（源/目的地址、入出接口、fwmark、UID、协议、端口等），即对
    /// 全部流量生效。内核默认规则即如此——它们带 `suppress_prefixlen`、
    /// `protocol kernel` 等修饰项，但没有选择器。
    pub selector_free: bool,
}

/// 判定所需的全部输入，由平台层采集。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// main 表 IPv4 路由：(出口接口, 前缀长度)。
    pub main_routes: Vec<(String, u8)>,
    /// tun 型网卡名。
    pub tun_like: Vec<String>,
    /// 全部 IPv4 策略路由规则。
    pub rules: Vec<RuleBrief>,
    /// 已读取的专属表：表号 → 其路由前缀长度列表。
    pub tables: BTreeMap<u32, Vec<u8>>,
}

/// 判定结果。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// 冲突项，非空即拒绝启用 TUN。
    pub conflicts: Vec<String>,
    /// 看到但放行的项（仅用于日志说明）。
    pub coexisting: Vec<String>,
}

impl Verdict {
    pub fn is_clear(&self) -> bool {
        self.conflicts.is_empty()
    }
}

impl OwnIdentity {
    /// 内核默认规则（local / main / default，无额外选择器）或本程序自己的 fwmark 规则。
    pub fn is_exempt(&self, r: &RuleBrief) -> bool {
        if KERNEL_DEFAULT_RULES.contains(&(r.prio, r.table)) && r.selector_free && r.to_table {
            return true;
        }
        r.to_table
            && r.prio == self.rule_prio
            && r.fwmark == Some(self.fwmark)
            && r.table == self.table
    }
}

/// `/proc/net/route` 全表 → main 表 IPv4 路由 (出口接口, 前缀长度)。
///
/// 只保留 UP 且非拒绝（blackhole / unreachable / prohibit）的路由；Mask 列是按值
/// 存放的十六进制，直接数 1 的位数即前缀长度（`00FEFFFF` → 23）。
pub fn parse_proc_routes(text: &str) -> Vec<(String, u8)> {
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let c: Vec<&str> = line.split_whitespace().collect();
            if c.len() < 8 {
                return None;
            }
            let flags = u32::from_str_radix(c[3], 16).ok()?;
            if flags & RTF_UP == 0 || flags & RTF_REJECT != 0 {
                return None;
            }
            let plen = u32::from_str_radix(c[7], 16).ok()?.count_ones() as u8;
            Some((c[0].to_string(), plen))
        })
        .collect()
}

/// `/sys/class/net/<if>/type` 的内容（**十进制** ARPHRD 编号）是否为 tun 型。
pub fn is_tun_type(type_text: &str) -> bool {
    type_text.trim().parse::<u16>() == Ok(ARPHRD_NONE)
}

/// 只读「会把流量引向 local / main / default 之外的表、且不是本程序旁路表」的
/// 外来规则所指向的表（指向旁路表的规则直接判冲突，无需读表）。
pub fn tables_to_dump(s: &Snapshot, own: &OwnIdentity) -> Vec<u32> {
    s.rules
        .iter()
        .filter(|r| r.to_table && !is_kernel_table(r.table) && r.table != own.table)
        .filter(|r| !own.is_exempt(r))
        .map(|r| r.table)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// 终判：main 表按出口网卡统计覆盖，专属表按表统计覆盖。
pub fn evaluate(s: &Snapshot, own: &OwnIdentity) -> Verdict {
    let mut conflicts = Vec::new();
    let mut coexisting = Vec::new();

    // 路径一：main 表里经外来 tun 型网卡的路由
    let foreign_tun: BTreeSet<&str> = s
        .tun_like
        .iter()
        .map(String::as_str)
        .filter(|n| **n != own.tun_name)
        .collect();
    let mut coverage: BTreeMap<&str, u128> = BTreeMap::new();
    for (dev, plen) in &s.main_routes {
        if foreign_tun.contains(dev.as_str()) {
            *coverage.entry(dev.as_str()).or_default() += address_space(*plen);
        }
    }
    for dev in &foreign_tun {
        match coverage.get(*dev) {
            Some(c) if *c >= BROAD_COVERAGE => {
                conflicts.push(format!("接口 {dev} 已接管默认路由"));
            }
            _ => coexisting.push(format!("接口 {dev}")),
        }
    }

    // 路径二：外来策略路由规则 → 专属表。同一张表常被多条规则引用（mihomo 即如此），
    // 按表汇总，每张表只报一次
    let mut broad_tables: BTreeMap<u32, u32> = BTreeMap::new();
    let mut unreadable: BTreeSet<u32> = BTreeSet::new();
    let mut shared_own_table = false;
    let mut foreign_rules = 0usize;
    for r in &s.rules {
        if own.is_exempt(r) {
            continue;
        }
        foreign_rules += 1;
        if !r.to_table || is_kernel_table(r.table) {
            continue;
        }
        if r.table == own.table {
            shared_own_table = true;
        } else {
            match s.tables.get(&r.table) {
                Some(plens) if table_coverage(plens) >= BROAD_COVERAGE => {
                    broad_tables
                        .entry(r.table)
                        .and_modify(|p| *p = (*p).min(r.prio))
                        .or_insert(r.prio);
                }
                Some(_) => {}
                None => {
                    unreadable.insert(r.table);
                }
            }
        }
    }
    for (table, prio) in broad_tables {
        conflicts.push(format!(
            "策略规则（优先级 {prio}）→ 路由表 {table} 已接管默认流量"
        ));
    }
    for table in unreadable {
        conflicts.push(format!("外来策略规则指向的路由表 {table} 无法读取"));
    }
    if shared_own_table {
        conflicts.push(format!("外来策略规则使用了本程序的旁路表 {}", own.table));
    }
    if conflicts.is_empty() && foreign_rules > 0 {
        coexisting.push(format!("{foreign_rules} 条外来策略路由规则"));
    }

    Verdict {
        conflicts,
        coexisting,
    }
}

fn is_kernel_table(table: u32) -> bool {
    matches!(table, 255 | 254 | 253)
}

/// 一条前缀覆盖的 IPv4 地址数。
fn address_space(plen: u8) -> u128 {
    1u128 << (32 - u32::from(plen.min(32)))
}

fn table_coverage(plens: &[u8]) -> u128 {
    plens.iter().map(|p| address_space(*p)).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own() -> OwnIdentity {
        OwnIdentity {
            tun_name: "proxyone".into(),
            rule_prio: 5000,
            fwmark: 666,
            table: 100,
        }
    }

    fn rule(prio: u32, table: u32) -> RuleBrief {
        RuleBrief {
            prio,
            table,
            fwmark: None,
            to_table: true,
            selector_free: false,
        }
    }

    fn kernel_rules() -> Vec<RuleBrief> {
        [(0u32, 255u32), (32766, 254), (32767, 253)]
            .into_iter()
            .map(|(prio, table)| RuleBrief {
                prio,
                table,
                fwmark: None,
                to_table: true,
                selector_free: true,
            })
            .collect()
    }

    fn snap(
        main_routes: &[(&str, u8)],
        tun_like: &[&str],
        rules: Vec<RuleBrief>,
        tables: &[(u32, Vec<u8>)],
    ) -> Snapshot {
        Snapshot {
            main_routes: main_routes
                .iter()
                .map(|(d, p)| (d.to_string(), *p))
                .collect(),
            tun_like: tun_like.iter().map(ToString::to_string).collect(),
            rules,
            tables: tables.iter().cloned().collect(),
        }
    }

    /// `default dev tun0` 之外再加 1/8 … 128/1 的每一条，都应超过阈值。
    const SING_TUN_SET: [u8; 8] = [8, 7, 6, 5, 4, 3, 2, 1];

    #[test]
    fn parse_proc_routes_keeps_up_non_reject_routes() {
        let text = concat!(
            "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n",
            "enp3s0\t00000000\t010AA8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n",
            "enp3s0\t000AA8C0\t00000000\t0001\t0\t0\t100\t00FEFFFF\t0\t0\t0\n",
            "wg0\t0000420A\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0\n",
            "!\t00000000\t00000000\t0201\t0\t0\t0\t00000000\t0\t0\t0\n",
            "tun9\t00000000\t00000000\t0000\t0\t0\t0\t00000000\t0\t0\t0\n",
            "坏行\n",
        );
        let routes = parse_proc_routes(text);
        assert_eq!(
            routes,
            vec![
                ("enp3s0".to_string(), 0),
                ("enp3s0".to_string(), 23),
                ("wg0".to_string(), 24),
            ]
        );
    }

    #[test]
    fn is_tun_type_uses_decimal() {
        assert!(is_tun_type("65534\n"));
        assert!(!is_tun_type("1\n")); // ether
        assert!(!is_tun_type("772\n")); // loopback
        assert!(!is_tun_type("fffe")); // 不是十六进制
        assert!(!is_tun_type("bogus"));
    }

    #[test]
    fn clean_host_with_split_tunnel_wg_is_clear() {
        let mut rules = kernel_rules();
        rules.push(RuleBrief {
            prio: 5000,
            table: 100,
            fwmark: Some(666),
            to_table: true,
            selector_free: false,
        });
        let s = snap(
            &[("enp3s0", 0), ("enp3s0", 23), ("wg0", 24)],
            &["wg0"],
            rules,
            &[],
        );
        assert!(tables_to_dump(&s, &own()).is_empty());
        let v = evaluate(&s, &own());
        assert!(v.is_clear());
        assert_eq!(v.coexisting, vec!["接口 wg0".to_string()]);
    }

    #[test]
    fn own_device_and_residue_are_not_foreign() {
        // kill -9 之外的情形：自己的设备仍在（如重复调用检查）
        let s = snap(
            &[("enp3s0", 0), ("proxyone", 1), ("proxyone", 1)],
            &["proxyone", "wg0"],
            kernel_rules(),
            &[],
        );
        let v = evaluate(&s, &own());
        assert!(v.is_clear());
        assert_eq!(v.coexisting, vec!["接口 wg0".to_string()]);
    }

    #[test]
    fn other_tun_holding_split_default_is_rejected() {
        for (dev, plens) in [("Meta", vec![1u8, 1]), ("tun0", vec![0u8])] {
            let routes: Vec<(&str, u8)> = std::iter::once(("enp3s0", 0))
                .chain(plens.iter().map(|p| (dev, *p)))
                .collect();
            let s = snap(&routes, &["wg0", dev], kernel_rules(), &[]);
            let v = evaluate(&s, &own());
            assert_eq!(v.conflicts, vec![format!("接口 {dev} 已接管默认路由")]);
            assert_eq!(v.coexisting, vec!["接口 wg0".to_string()]);
        }
    }

    #[test]
    fn other_tun_with_sing_tun_prefix_set_in_main_is_rejected() {
        let routes: Vec<(&str, u8)> = std::iter::once(("enp3s0", 0))
            .chain(SING_TUN_SET.iter().map(|p| ("Meta", *p)))
            .collect();
        let s = snap(&routes, &["Meta"], kernel_rules(), &[]);
        assert_eq!(
            evaluate(&s, &own()).conflicts,
            vec!["接口 Meta 已接管默认路由".to_string()]
        );
    }

    #[test]
    fn broad_coverage_threshold_is_half_the_space() {
        // 单条 0.0.0.0/1 恰好一半 → 冲突；/2 只有四分之一 → 放行
        let half = snap(&[("tun0", 1)], &["tun0"], kernel_rules(), &[]);
        assert!(!evaluate(&half, &own()).is_clear());
        let quarter = snap(&[("tun0", 2)], &["tun0"], kernel_rules(), &[]);
        assert!(evaluate(&quarter, &own()).is_clear());
    }

    #[test]
    fn mihomo_style_rule_to_own_table_is_rejected() {
        // main 表不变；规则 9000+ 把流量引向表 2022（sing-tun 的前缀序列）
        let mut rules = kernel_rules();
        rules.push(rule(9010, 2022));
        rules.push(rule(11200, 2022));
        let mut s = snap(&[("enp3s0", 0)], &[], rules, &[]);
        assert_eq!(tables_to_dump(&s, &own()), vec![2022]);
        // 尚未读取表 2022：无法确认 → 冲突（两条规则指向同一张表，只报一次）
        assert_eq!(
            evaluate(&s, &own()).conflicts,
            vec!["外来策略规则指向的路由表 2022 无法读取".to_string()]
        );
        s.tables.insert(2022, SING_TUN_SET.to_vec());
        let v = evaluate(&s, &own());
        assert_eq!(
            v.conflicts,
            vec!["策略规则（优先级 9010）→ 路由表 2022 已接管默认流量".to_string()]
        );
    }

    #[test]
    fn foreign_rule_to_narrow_table_is_allowed() {
        // Tailscale 形态：规则 → 表 52，表里只有零星 /32
        let mut rules = kernel_rules();
        rules.push(rule(5210, 52));
        rules.push(rule(5270, 52));
        let s = snap(&[("enp3s0", 0)], &[], rules, &[(52, vec![32, 32, 10])]);
        assert_eq!(tables_to_dump(&s, &own()), vec![52]);
        let v = evaluate(&s, &own());
        assert!(v.is_clear());
        assert_eq!(v.coexisting, vec!["2 条外来策略路由规则".to_string()]);
    }

    #[test]
    fn foreign_rules_on_kernel_tables_need_no_table_dump() {
        // sing-tun 的辅助规则 lookup main / lookup default：不引向专属表，无需读取
        let mut rules = kernel_rules();
        rules.push(rule(10700, 254));
        rules.push(rule(11000, 253));
        rules.push(RuleBrief {
            prio: 11010,
            table: 254,
            fwmark: Some(0x2023),
            to_table: false,
            selector_free: false,
        });
        let s = snap(&[("enp3s0", 0)], &[], rules, &[]);
        assert!(tables_to_dump(&s, &own()).is_empty());
        let v = evaluate(&s, &own());
        assert!(v.is_clear());
        assert_eq!(v.coexisting, vec!["3 条外来策略路由规则".to_string()]);
    }

    #[test]
    fn foreign_rule_sharing_bypass_table_is_rejected() {
        let mut rules = kernel_rules();
        rules.push(rule(9000, 100));
        let s = snap(&[("enp3s0", 0)], &[], rules, &[]);
        assert!(tables_to_dump(&s, &own()).is_empty());
        assert_eq!(
            evaluate(&s, &own()).conflicts,
            vec!["外来策略规则使用了本程序的旁路表 100".to_string()]
        );
    }

    #[test]
    fn own_rule_is_matched_by_full_identity() {
        let mut r = RuleBrief {
            prio: 5000,
            table: 100,
            fwmark: Some(666),
            to_table: true,
            selector_free: false,
        };
        assert!(own().is_exempt(&r));
        r.prio = 5001;
        assert!(!own().is_exempt(&r));
        r.prio = 5000;
        r.fwmark = Some(667);
        assert!(!own().is_exempt(&r));
        r.fwmark = None;
        assert!(!own().is_exempt(&r));
        r.fwmark = Some(666);
        r.table = 101;
        assert!(!own().is_exempt(&r));
    }

    #[test]
    fn kernel_default_rule_slots_with_selectors_are_foreign() {
        // 占用 32766 优先级但带选择器的规则不是内核默认的 main 规则
        let r = RuleBrief {
            prio: 32766,
            table: 254,
            fwmark: Some(1),
            to_table: true,
            selector_free: false,
        };
        assert!(!own().is_exempt(&r));
        assert!(!own().is_exempt(&rule(0, 100)));
    }
}
