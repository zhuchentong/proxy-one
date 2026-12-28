//! 自动分流：gfwlist + GeoData（GeoSite + GeoIP）规则集、加载与更新。
//!
//! 规则优先级由路由层统一决定：手动规则 → 零上游 → gfwlist →
//! GeoData → 上游优先级链。本模块只负责数据解析、快照替换与缓存。

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::UNIX_EPOCH;

use maxminddb::{Reader, path};
use proxyone_types::config::{RouteAction, SplitRouting};

pub const DEFAULT_GFWLIST_URL: &str =
    "https://raw.githubusercontent.com/gfwlist/gfwlist/master/gfwlist.txt";
pub const DEFAULT_COUNTRY_MMDB_URL: &str =
    "https://github.com/MetaCubeX/meta-rules-dat/releases/download/latest/Country.mmdb";
pub const DEFAULT_GEOSITE_URL: &str =
    "https://github.com/MetaCubeX/meta-rules-dat/releases/download/latest/geosite.dat";

pub const GFWLIST_FILE: &str = "gfwlist.txt";
pub const COUNTRY_MMDB_FILE: &str = "Country.mmdb";
pub const GEOSITE_FILE: &str = "geosite.dat";
/// 单个数据文件的大小上限（与 httpc 的响应上限一致）。
pub const MAX_SPLIT_FILE: usize = 64 * 1024 * 1024;
const CACHE_CAP: usize = 4096;

/// 选路来源；协议里用小写字符串表示。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleSource {
    Gfwlist,
    GfwlistWhitelist,
    GeoSite,
    GeoIp,
    GeoData,
}

impl RuleSource {
    pub fn key(self) -> &'static str {
        match self {
            RuleSource::Gfwlist => "gfwlist",
            RuleSource::GfwlistWhitelist => "gfwlist_whitelist",
            RuleSource::GeoSite => "geosite",
            RuleSource::GeoIp => "geoip",
            RuleSource::GeoData => "geodata",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RuleSource::Gfwlist => "gfwlist",
            RuleSource::GfwlistWhitelist => "gfwlist 例外",
            RuleSource::GeoSite => "GeoSite CN",
            RuleSource::GeoIp => "GeoIP CN",
            RuleSource::GeoData => "GeoData",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitDecision {
    pub action: RouteAction,
    pub source: RuleSource,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SplitLoadReport {
    pub gfwlist_loaded: bool,
    pub gfwlist_entries: usize,
    pub gfwlist_skipped: usize,
    pub geosite_loaded: bool,
    pub geosite_entries: usize,
    pub geosite_skipped: usize,
    pub geoip_loaded: bool,
    pub data_version: u64,
    /// 最近一次成功更新/文件修改的 Unix 秒数（三份文件取最大）。
    pub last_update: Option<u64>,
    /// 缺失、解析失败等告警；缺失文件不算错误，只提示跳过该层。
    pub messages: Vec<String>,
}

impl SplitLoadReport {
    pub fn any_loaded(&self) -> bool {
        self.gfwlist_loaded || self.geosite_loaded || self.geoip_loaded
    }
}

#[derive(Debug, Clone, Default)]
struct DomainSet {
    domains: HashSet<String>,
}

impl DomainSet {
    fn insert(&mut self, domain: &str) {
        let d = normalize_domain(domain);
        if !d.is_empty() {
            self.domains.insert(d.into_owned());
        }
    }

    #[cfg(test)]
    fn matched(&self, host: &str) -> Option<&str> {
        let host = normalize_domain(host);
        self.matched_normalized(host.as_ref())
    }

    /// host 已归一化；供 SplitRules 内部避免重复归一化与分配。
    fn matched_normalized(&self, host: &str) -> Option<&str> {
        if host.is_empty() {
            return None;
        }
        let mut cur = host;
        loop {
            if let Some(hit) = self.domains.get(cur) {
                return Some(hit.as_str());
            }
            match cur.find('.') {
                Some(idx) if idx + 1 < cur.len() => cur = &cur[idx + 1..],
                _ => break,
            }
        }
        None
    }
}

#[derive(Debug, Clone, Default)]
struct GfwlistData {
    proxy: DomainSet,
    whitelist: DomainSet,
    skipped: usize,
}

#[derive(Debug, Clone, Default)]
struct GeoSiteData {
    suffix: DomainSet,
    full: HashSet<String>,
    plain: Vec<String>,
    skipped: usize,
}

impl GeoSiteData {
    fn entries(&self) -> usize {
        self.suffix.domains.len() + self.full.len() + self.plain.len()
    }

    #[cfg(test)]
    fn matched(&self, host: &str) -> Option<&str> {
        let host = normalize_domain(host);
        self.matched_normalized(host.as_ref())
    }

    /// host 已归一化；避免上层已归一化后在此重复处理。
    fn matched_normalized(&self, host: &str) -> Option<&str> {
        if host.is_empty() {
            return None;
        }
        if let Some(hit) = self.full.get(host) {
            return Some(hit.as_str());
        }
        if let Some(hit) = self.suffix.matched_normalized(host) {
            return Some(hit);
        }
        for p in &self.plain {
            if host.contains(p.as_str()) {
                return Some(p.as_str());
            }
        }
        None
    }
}

fn normalize_domain(raw: &str) -> Cow<'_, str> {
    let s = raw.trim();
    let s = s.trim_start_matches('[');
    let s = s.trim_end_matches(']');
    let s = s.trim_end_matches('.');
    if s.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(s.to_ascii_lowercase())
    } else {
        Cow::Borrowed(s)
    }
}

fn valid_domain(domain: &str) -> bool {
    if domain.is_empty() || domain.len() > 253 {
        return false;
    }
    if domain.starts_with('.') || domain.ends_with('.') || domain.contains("..") {
        return false;
    }
    domain
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
        && domain.bytes().any(|b| b.is_ascii_alphabetic())
}

fn decode_base64(input: &[u8]) -> Result<Vec<u8>, String> {
    let mut clean = Vec::with_capacity(input.len());
    for &b in input {
        if b.is_ascii_whitespace() {
            continue;
        }
        clean.push(b);
    }
    if clean.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    let mut buf = [0u8; 4];
    let mut n = 0usize;
    let mut pad = 0usize;
    for b in clean {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                pad += 1;
                buf[n] = 0;
                n += 1;
                if n == 4 {
                    let triple = ((buf[0] as u32) << 18)
                        | ((buf[1] as u32) << 12)
                        | ((buf[2] as u32) << 6)
                        | buf[3] as u32;
                    let bytes = triple.to_be_bytes();
                    let take = 3usize.saturating_sub(pad);
                    out.extend_from_slice(&bytes[1..1 + take]);
                    n = 0;
                }
                continue;
            }
            _ => return Err("gfwlist base64 含有非法字符".into()),
        };
        if pad > 0 {
            return Err("gfwlist base64 填充位置非法".into());
        }
        buf[n] = val;
        n += 1;
        if n == 4 {
            let triple = ((buf[0] as u32) << 18)
                | ((buf[1] as u32) << 12)
                | ((buf[2] as u32) << 6)
                | buf[3] as u32;
            out.extend_from_slice(&triple.to_be_bytes()[1..4]);
            n = 0;
        }
    }
    if n != 0 {
        if n == 1 {
            return Err("gfwlist base64 长度非法".into());
        }
        let triple = ((buf[0] as u32) << 18)
            | ((buf[1] as u32) << 12)
            | if n > 2 { (buf[2] as u32) << 6 } else { 0 };
        let bytes = triple.to_be_bytes();
        out.extend_from_slice(&bytes[1..1 + n - 1]);
    }
    Ok(out)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AbpTarget {
    Proxy,
    Whitelist,
}

fn parse_gfwlist_line(raw: &str) -> Option<(AbpTarget, String)> {
    let line = raw.trim();
    if line.is_empty() || line.starts_with('!') || line.starts_with('[') {
        return None;
    }
    let (target, mut rest) = match line.strip_prefix("@@") {
        Some(r) => (AbpTarget::Whitelist, r),
        None => (AbpTarget::Proxy, line),
    };
    // 正则表达式、路径、通配符与非域名规则首版忽略。
    if rest.starts_with('/') || rest.contains('*') || rest.contains('/') || rest.contains('?') {
        return None;
    }
    if let Some(r) = rest.strip_prefix("||") {
        rest = r;
    } else if rest.starts_with('|') || rest.contains(':') || rest.contains('=') {
        return None;
    } else if let Some(r) = rest.strip_prefix('.') {
        rest = r;
    }
    let rest = rest.strip_suffix('^').unwrap_or(rest);
    if rest.contains('^') || rest.is_empty() {
        return None;
    }
    let domain = normalize_domain(rest);
    if !valid_domain(domain.as_ref()) {
        return None;
    }
    Some((target, domain.into_owned()))
}

fn parse_gfwlist_bytes(bytes: &[u8]) -> Result<GfwlistData, String> {
    if bytes.len() > MAX_SPLIT_FILE {
        return Err("gfwlist 文件超过大小上限".into());
    }
    let text =
        String::from_utf8(bytes.to_vec()).map_err(|_| "gfwlist 不是 UTF-8 文本".to_string())?;
    let decoded = if text.contains("[AutoProxy") || text.contains("||") {
        text
    } else {
        let raw = decode_base64(bytes)?;
        String::from_utf8(raw).map_err(|_| "gfwlist base64 内容不是 UTF-8 文本".to_string())?
    };
    let mut data = GfwlistData::default();
    let mut recognized = 0usize;
    for line in decoded.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('!') || line.starts_with('[') {
            continue;
        }
        match parse_gfwlist_line(line) {
            Some((AbpTarget::Proxy, domain)) => {
                data.proxy.insert(&domain);
                recognized += 1;
            }
            Some((AbpTarget::Whitelist, domain)) => {
                data.whitelist.insert(&domain);
                recognized += 1;
            }
            None => data.skipped += 1,
        }
    }
    if recognized == 0 {
        return Err("gfwlist 未解析出任何可用规则".into());
    }
    Ok(data)
}

// ---- 最小 protobuf 解码（仅覆盖 geosite.dat） ----

fn read_varint(buf: &[u8], pos: &mut usize) -> Result<u64, String> {
    let mut value = 0u64;
    let mut shift = 0;
    loop {
        let b = *buf
            .get(*pos)
            .ok_or_else(|| "protobuf varint 被截断".to_string())?;
        *pos += 1;
        value |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
        if shift >= 64 {
            return Err("protobuf varint 溢出".into());
        }
    }
}

fn read_len<'a>(buf: &'a [u8], pos: &mut usize) -> Result<&'a [u8], String> {
    let len = read_varint(buf, pos)? as usize;
    let end = pos
        .checked_add(len)
        .ok_or_else(|| "protobuf 长度溢出".to_string())?;
    if end > buf.len() {
        return Err("protobuf 字段被截断".into());
    }
    let out = &buf[*pos..end];
    *pos = end;
    Ok(out)
}

fn skip_field(buf: &[u8], pos: &mut usize, wire: u64) -> Result<(), String> {
    match wire {
        0 => {
            let _ = read_varint(buf, pos)?;
        }
        1 => {
            *pos = pos
                .checked_add(8)
                .ok_or_else(|| "protobuf 长度溢出".to_string())?;
        }
        2 => {
            let _ = read_len(buf, pos)?;
        }
        5 => {
            *pos = pos
                .checked_add(4)
                .ok_or_else(|| "protobuf 长度溢出".to_string())?;
        }
        _ => return Err(format!("protobuf 不支持的 wire type {wire}")),
    }
    if *pos > buf.len() {
        return Err("protobuf 字段被截断".into());
    }
    Ok(())
}

fn parse_geo_domain(msg: &[u8]) -> Result<(u64, String), String> {
    let mut pos = 0usize;
    let mut kind = 0u64;
    let mut value = String::new();
    while pos < msg.len() {
        let key = read_varint(msg, &mut pos)?;
        let field = key >> 3;
        let wire = key & 7;
        match (field, wire) {
            (1, 0) => kind = read_varint(msg, &mut pos)?,
            (2, 2) => {
                value = String::from_utf8(read_len(msg, &mut pos)?.to_vec())
                    .map_err(|_| "geosite 域名不是 UTF-8".to_string())?
            }
            _ => skip_field(msg, &mut pos, wire)?,
        }
    }
    Ok((kind, value))
}

fn parse_geosite_entry(msg: &[u8], out: &mut GeoSiteData, wanted: bool) -> Result<bool, String> {
    let mut pos = 0usize;
    let mut code = String::new();
    let mut domains: Vec<(u64, String)> = Vec::new();
    while pos < msg.len() {
        let key = read_varint(msg, &mut pos)?;
        let field = key >> 3;
        let wire = key & 7;
        match (field, wire) {
            (1, 2) => {
                code = String::from_utf8(read_len(msg, &mut pos)?.to_vec())
                    .map_err(|_| "geosite country_code 不是 UTF-8".to_string())?
            }
            (2, 2) => domains.push(parse_geo_domain(read_len(msg, &mut pos)?)?),
            _ => skip_field(msg, &mut pos, wire)?,
        }
    }
    let selected =
        wanted || code.eq_ignore_ascii_case("CN") || code.eq_ignore_ascii_case("GEOLOCATION-CN");
    if !selected {
        return Ok(false);
    }
    for (kind, value) in domains {
        match kind {
            0 => {
                let v = normalize_domain(&value);
                if !v.is_empty() {
                    out.plain.push(v.into_owned());
                }
            }
            1 => out.skipped += 1, // 正则：首版忽略
            2 => {
                let v = normalize_domain(&value);
                if valid_domain(v.as_ref()) {
                    out.suffix.insert(v.as_ref());
                } else {
                    out.skipped += 1;
                }
            }
            3 => {
                let v = normalize_domain(&value);
                if valid_domain(v.as_ref()) {
                    out.full.insert(v.into_owned());
                } else {
                    out.skipped += 1;
                }
            }
            _ => out.skipped += 1,
        }
    }
    Ok(true)
}

fn parse_geosite_bytes(bytes: &[u8]) -> Result<GeoSiteData, String> {
    if bytes.len() > MAX_SPLIT_FILE {
        return Err("geosite 文件超过大小上限".into());
    }
    let mut pos = 0usize;
    let mut out = GeoSiteData::default();
    let mut entries = 0usize;
    let mut selected = 0usize;
    while pos < bytes.len() {
        let key = read_varint(bytes, &mut pos)?;
        let field = key >> 3;
        let wire = key & 7;
        if field == 1 && wire == 2 {
            let msg = read_len(bytes, &mut pos)?;
            entries += 1;
            if parse_geosite_entry(msg, &mut out, false)? {
                selected += 1;
            }
        } else {
            skip_field(bytes, &mut pos, wire)?;
        }
    }
    if entries == 0 || selected == 0 || out.entries() == 0 {
        return Err("geosite 未包含 CN/GEOLOCATION-CN 规则".into());
    }
    Ok(out)
}

fn parse_geoip_bytes(bytes: &[u8]) -> Result<Reader<Vec<u8>>, String> {
    if bytes.len() > MAX_SPLIT_FILE {
        return Err("Country.mmdb 超过大小上限".into());
    }
    Reader::from_source(bytes.to_vec()).map_err(|e| format!("Country.mmdb 无法解析: {e}"))
}

pub struct SplitRules {
    pub report: SplitLoadReport,
    gfwlist_loaded: bool,
    gfwlist: GfwlistData,
    geosite_loaded: bool,
    geosite: GeoSiteData,
    geoip_loaded: bool,
    geoip: Option<Reader<Vec<u8>>>,
}

impl Default for SplitRules {
    fn default() -> Self {
        SplitRules {
            report: SplitLoadReport {
                data_version: 1,
                ..SplitLoadReport::default()
            },
            gfwlist_loaded: false,
            gfwlist: GfwlistData::default(),
            geosite_loaded: false,
            geosite: GeoSiteData::default(),
            geoip_loaded: false,
            geoip: None,
        }
    }
}

impl SplitRules {
    /// 查询自动分流判定；返回 `None` 表示数据缺失、回退默认链。
    pub fn decide(&self, host: &str) -> Option<SplitDecision> {
        let host = normalize_domain(host);
        self.decide_normalized(host.as_ref())
    }

    /// 对已归一化的 host 做 gfwlist → GeoData 判定，避免重复归一化。
    pub fn decide_normalized(&self, host: &str) -> Option<SplitDecision> {
        if host.is_empty() {
            return None;
        }
        if self.gfwlist_loaded {
            if let Some(hit) = self.gfwlist.whitelist.matched_normalized(host) {
                return Some(SplitDecision {
                    action: RouteAction::Direct,
                    source: RuleSource::GfwlistWhitelist,
                    detail: Some(hit.to_string()),
                });
            }
            if let Some(hit) = self.gfwlist.proxy.matched_normalized(host) {
                return Some(SplitDecision {
                    action: RouteAction::Proxy,
                    source: RuleSource::Gfwlist,
                    detail: Some(hit.to_string()),
                });
            }
        }
        if let Ok(ip) = host.parse::<IpAddr>() {
            if !self.geoip_loaded {
                return None;
            }
            if let Some(reader) = &self.geoip
                && let Ok(lookup) = reader.lookup(ip)
            {
                let country: Option<&str> = lookup
                    .decode_path(&path!["country", "iso_code"])
                    .ok()
                    .flatten();
                let registered: Option<&str> = lookup
                    .decode_path(&path!["registered_country", "iso_code"])
                    .ok()
                    .flatten();
                let iso = country.or(registered);
                if iso.is_some_and(|c| c.eq_ignore_ascii_case("CN")) {
                    return Some(SplitDecision {
                        action: RouteAction::Direct,
                        source: RuleSource::GeoIp,
                        detail: Some("CN".into()),
                    });
                }
                return Some(SplitDecision {
                    action: RouteAction::Proxy,
                    source: RuleSource::GeoData,
                    detail: iso.map(str::to_string),
                });
            }
            return Some(SplitDecision {
                action: RouteAction::Proxy,
                source: RuleSource::GeoData,
                detail: None,
            });
        }
        if !self.geosite_loaded {
            return None;
        }
        if let Some(hit) = self.geosite.matched_normalized(host) {
            return Some(SplitDecision {
                action: RouteAction::Direct,
                source: RuleSource::GeoSite,
                detail: Some(hit.to_string()),
            });
        }
        Some(SplitDecision {
            action: RouteAction::Proxy,
            source: RuleSource::GeoData,
            detail: None,
        })
    }
}

fn unix_mtime(meta: &std::fs::Metadata) -> Option<u64> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
}

fn fnv1a(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

pub fn default_split_dir() -> Option<PathBuf> {
    proxyone_types::paths::data_dir().map(|d| d.join("split"))
}

pub fn load_rules_from_dir(dir: &Path, enabled: bool) -> Arc<SplitRules> {
    let mut report = SplitLoadReport::default();
    if !enabled {
        return Arc::new(SplitRules::default());
    }
    let mut version = 0xcbf29ce484222325u64;
    let mut last_update: Option<u64> = None;
    let mut bump = |path: &Path| {
        if let Ok(meta) = std::fs::metadata(path)
            && let Some(t) = unix_mtime(&meta)
        {
            last_update = Some(last_update.map_or(t, |cur| cur.max(t)));
        }
    };

    let gfwlist_path = dir.join(GFWLIST_FILE);
    let gfwlist_data = match std::fs::read(&gfwlist_path) {
        Ok(bytes) => {
            bump(&gfwlist_path);
            version = fnv1a(version, &bytes);
            match parse_gfwlist_bytes(&bytes) {
                Ok(data) => {
                    report.gfwlist_loaded = true;
                    report.gfwlist_entries =
                        data.proxy.domains.len() + data.whitelist.domains.len();
                    report.gfwlist_skipped = data.skipped;
                    Some(data)
                }
                Err(e) => {
                    report.messages.push(format!("{GFWLIST_FILE}: {e}"));
                    None
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            report
                .messages
                .push(format!("未找到 {GFWLIST_FILE}，已跳过 gfwlist 层"));
            None
        }
        Err(e) => {
            report
                .messages
                .push(format!("读取 {GFWLIST_FILE} 失败: {e}"));
            None
        }
    };

    let geosite_path = dir.join(GEOSITE_FILE);
    let geosite_data = match std::fs::read(&geosite_path) {
        Ok(bytes) => {
            bump(&geosite_path);
            version = fnv1a(version, &bytes);
            match parse_geosite_bytes(&bytes) {
                Ok(data) => {
                    report.geosite_loaded = true;
                    report.geosite_entries = data.entries();
                    report.geosite_skipped = data.skipped;
                    Some(data)
                }
                Err(e) => {
                    report.messages.push(format!("{GEOSITE_FILE}: {e}"));
                    None
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            report
                .messages
                .push(format!("未找到 {GEOSITE_FILE}，已跳过 GeoSite 层"));
            None
        }
        Err(e) => {
            report
                .messages
                .push(format!("读取 {GEOSITE_FILE} 失败: {e}"));
            None
        }
    };

    let mmdb_path = dir.join(COUNTRY_MMDB_FILE);
    let geoip_reader = match std::fs::read(&mmdb_path) {
        Ok(bytes) => {
            bump(&mmdb_path);
            version = fnv1a(version, &bytes);
            match parse_geoip_bytes(&bytes) {
                Ok(reader) => {
                    report.geoip_loaded = true;
                    Some(reader)
                }
                Err(e) => {
                    report.messages.push(format!("{COUNTRY_MMDB_FILE}: {e}"));
                    None
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            report
                .messages
                .push(format!("未找到 {COUNTRY_MMDB_FILE}，已跳过 GeoIP 层"));
            None
        }
        Err(e) => {
            report
                .messages
                .push(format!("读取 {COUNTRY_MMDB_FILE} 失败: {e}"));
            None
        }
    };

    report.data_version = if version == 0xcbf29ce484222325 {
        1
    } else {
        version
    };
    report.last_update = last_update;

    Arc::new(SplitRules {
        gfwlist_loaded: report.gfwlist_loaded,
        gfwlist: gfwlist_data.unwrap_or_default(),
        geosite_loaded: report.geosite_loaded,
        geosite: geosite_data.unwrap_or_default(),
        geoip_loaded: report.geoip_loaded,
        geoip: geoip_reader,
        report,
    })
}

/// 缓存值显式区分负结果与命中，外层 HashMap 是否存在才表示「未缓存」。
enum CachedDecision {
    Negative,
    Hit(Arc<SplitDecision>),
}

#[derive(Default)]
struct SplitCache {
    version: u64,
    entries: HashMap<String, CachedDecision>,
}

/// 可热替换的自动分流快照 + 有界查询缓存。
pub struct SplitMatcher {
    current: RwLock<Arc<SplitRules>>,
    cache: RwLock<SplitCache>,
}

impl Default for SplitMatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl SplitMatcher {
    pub fn new() -> Self {
        SplitMatcher {
            current: RwLock::new(Arc::new(SplitRules::default())),
            cache: RwLock::new(SplitCache::default()),
        }
    }

    pub fn snapshot(&self) -> Arc<SplitRules> {
        self.current.read().unwrap().clone()
    }

    pub fn replace(&self, rules: Arc<SplitRules>) {
        let version = rules.report.data_version;
        *self.current.write().unwrap() = rules;
        let mut cache = self.cache.write().unwrap();
        if cache.version != version {
            cache.version = version;
            cache.entries.clear();
        }
    }

    /// 从默认数据目录重新加载；`enabled = false` 时清空快照。
    pub fn reload(&self, cfg: &SplitRouting) -> SplitLoadReport {
        let rules = match default_split_dir() {
            Some(dir) => load_rules_from_dir(&dir, cfg.enabled),
            None => Arc::new(SplitRules::default()),
        };
        let report = rules.report.clone();
        self.replace(rules);
        report
    }

    /// 查询自动分流判定（带缓存）；缓存按数据版本失效，容量有上限。
    ///
    /// 命中与负结果都缓存；返回值共享 `Arc`，调用方无需再克隆明细字符串。
    pub fn decide(&self, host: &str) -> Option<Arc<SplitDecision>> {
        let key = normalize_domain(host);
        if key.is_empty() {
            return None;
        }
        let rules = self.snapshot();
        let version = rules.report.data_version;
        {
            let cache = self.cache.read().unwrap();
            if cache.version == version
                && let Some(hit) = cache.entries.get(key.as_ref())
            {
                return match hit {
                    CachedDecision::Negative => None,
                    CachedDecision::Hit(decision) => Some(decision.clone()),
                };
            }
        }
        let decision = rules.decide_normalized(key.as_ref()).map(Arc::new);
        let mut cache = self.cache.write().unwrap();
        if cache.version != version {
            cache.version = version;
            cache.entries.clear();
        }
        if cache.entries.len() >= CACHE_CAP {
            // 有界淘汰一条而不是整表清空，避免满容量后的查询全部回到慢路径。
            if let Some(k) = cache.entries.keys().next().cloned() {
                cache.entries.remove(&k);
            }
        }
        cache.entries.insert(
            key.into_owned(),
            match &decision {
                Some(decision) => CachedDecision::Hit(decision.clone()),
                None => CachedDecision::Negative,
            },
        );
        decision
    }
}

fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// 把一份数据原子写入目标文件：先写同目录临时文件，再替换；旧文件保留为 `.old`。
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if bytes.len() > MAX_SPLIT_FILE {
        return Err(format!(
            "{} 超过 {} 字节上限",
            path.display(),
            MAX_SPLIT_FILE
        ));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {e}"))?;
    }
    let tmp = path.with_extension(format!(
        "{}.tmp",
        path.extension().and_then(|s| s.to_str()).unwrap_or("dat")
    ));
    if let Err(e) = write_synced(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("写入或刷新临时文件失败: {e}"));
    }
    let old = path.with_extension(format!(
        "{}.old",
        path.extension().and_then(|s| s.to_str()).unwrap_or("dat")
    ));
    if path.exists() {
        let _ = std::fs::remove_file(&old);
        if let Err(e) = std::fs::rename(path, &old) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("备份旧文件失败: {e}"));
        }
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        if old.exists() {
            let _ = std::fs::rename(&old, path);
        }
        return Err(format!("替换数据文件失败: {e}"));
    }
    Ok(())
}

/// 一次更新三份文件：先写全部临时文件并校验，再逐个替换；任一失败恢复旧版本。
pub fn commit_split_files(
    dir: &Path,
    gfwlist: &[u8],
    geoip: &[u8],
    geosite: &[u8],
) -> Result<(), String> {
    for (name, bytes) in [
        (GFWLIST_FILE, gfwlist),
        (COUNTRY_MMDB_FILE, geoip),
        (GEOSITE_FILE, geosite),
    ] {
        if bytes.len() > MAX_SPLIT_FILE {
            return Err(format!("{name} 超过 {} 字节上限", MAX_SPLIT_FILE));
        }
    }
    // 再次做可解析性校验，避免直接调用方绕过下载校验。
    parse_gfwlist_bytes(gfwlist)?;
    parse_geoip_bytes(geoip)?;
    parse_geosite_bytes(geosite)?;
    std::fs::create_dir_all(dir).map_err(|e| format!("创建数据目录失败: {e}"))?;
    let names = [GFWLIST_FILE, COUNTRY_MMDB_FILE, GEOSITE_FILE];
    let payloads = [gfwlist, geoip, geosite];
    let tmp_path = |name: &str| dir.join(format!("{name}.tmp"));
    let old_path = |name: &str| dir.join(format!("{name}.old"));
    for (name, bytes) in names.iter().zip(payloads) {
        let tmp = tmp_path(name);
        if let Err(e) = write_synced(&tmp, bytes) {
            for n in names {
                let _ = std::fs::remove_file(tmp_path(n));
            }
            return Err(format!("写入或刷新 {name}.tmp 失败: {e}"));
        }
    }
    let mut backed_up: Vec<&str> = Vec::new();
    for name in names {
        let path = dir.join(name);
        if path.exists() {
            let old = old_path(name);
            let _ = std::fs::remove_file(&old);
            if let Err(e) = std::fs::rename(&path, &old) {
                for done in backed_up.iter().rev() {
                    let _ = std::fs::rename(old_path(done), dir.join(done));
                }
                for n in names {
                    let _ = std::fs::remove_file(tmp_path(n));
                }
                return Err(format!("备份旧 {name} 失败: {e}"));
            }
            backed_up.push(name);
        }
    }
    for (idx, name) in names.iter().enumerate() {
        let tmp = tmp_path(name);
        let path = dir.join(name);
        if let Err(e) = std::fs::rename(&tmp, &path) {
            for done in names.iter().take(idx) {
                let _ = std::fs::remove_file(dir.join(done));
            }
            for done in backed_up.iter().rev() {
                let _ = std::fs::rename(old_path(done), dir.join(done));
            }
            for n in names {
                let _ = std::fs::remove_file(tmp_path(n));
            }
            return Err(format!("替换 {name} 失败: {e}"));
        }
    }
    Ok(())
}

fn fetch_bytes(gateway: Option<&str>, url: &str) -> Result<Vec<u8>, String> {
    let try_url = |gw: Option<&str>| -> Result<Vec<u8>, String> {
        let (status, _headers, body) = crate::httpc::get_follow(gw, url, "", None)
            .map_err(|e| format!("下载 {url} 失败: {e}"))?;
        if status != 200 {
            return Err(format!("下载 {url} 返回 HTTP {status}"));
        }
        if body.len() > MAX_SPLIT_FILE {
            return Err(format!("下载 {url} 超过 {} 字节上限", MAX_SPLIT_FILE));
        }
        Ok(body)
    };
    match try_url(gateway) {
        Ok(body) => Ok(body),
        Err(first) if gateway.is_some() => {
            try_url(None).map_err(|second| format!("{first}; 直连回退也失败: {second}"))
        }
        Err(e) => Err(e),
    }
}

/// 下载、校验并原子替换三份数据文件；任何一份校验失败都不会动旧文件。
pub fn update_split_data(
    cfg: &SplitRouting,
    gateway: Option<&str>,
    dir: &Path,
) -> Result<SplitLoadReport, String> {
    let gfwlist_url = cfg.gfwlist_url.as_deref().unwrap_or(DEFAULT_GFWLIST_URL);
    let mmdb_url = cfg
        .country_mmdb_url
        .as_deref()
        .unwrap_or(DEFAULT_COUNTRY_MMDB_URL);
    let geosite_url = cfg.geosite_url.as_deref().unwrap_or(DEFAULT_GEOSITE_URL);

    let gfwlist = fetch_bytes(gateway, gfwlist_url)?;
    parse_gfwlist_bytes(&gfwlist)?;
    let geoip = fetch_bytes(gateway, mmdb_url)?;
    parse_geoip_bytes(&geoip)?;
    let geosite = fetch_bytes(gateway, geosite_url)?;
    parse_geosite_bytes(&geosite)?;

    commit_split_files(dir, &gfwlist, &geoip, &geosite)?;
    Ok(load_rules_from_dir(dir, true).report.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "proxyone-split-{}-{name}-{uniq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn b64(input: &[u8]) -> String {
        const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in input.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
            let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(T[((n >> 18) & 63) as usize] as char);
            out.push(T[((n >> 12) & 63) as usize] as char);
            out.push(if chunk.len() > 1 {
                T[((n >> 6) & 63) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                T[(n & 63) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    fn pb_varint(mut v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
        out
    }

    fn pb_field(field: u64, wire: u64, payload: &[u8]) -> Vec<u8> {
        let mut out = pb_varint((field << 3) | wire);
        if wire == 2 {
            out.extend(pb_varint(payload.len() as u64));
        }
        out.extend_from_slice(payload);
        out
    }

    fn geosite_fixture() -> Vec<u8> {
        // entry: country_code = CN, domains: Domain(2) example.cn, Full(3) exact.cn, Regex(1) ignored
        let domain = |kind: u64, value: &str| {
            let mut d = pb_field(1, 0, &pb_varint(kind));
            d.extend(pb_field(2, 2, value.as_bytes()));
            d
        };
        let mut entry = pb_field(1, 2, b"CN");
        for (kind, value) in [(2, "example.cn"), (3, "exact.cn"), (1, ".*\\.cn")] {
            entry.extend(pb_field(2, 2, &domain(kind, value)));
        }
        let mut other = pb_field(1, 2, b"US");
        other.extend(pb_field(2, 2, &domain(2, "example.us")));
        let mut out = pb_field(1, 2, &entry);
        out.extend(pb_field(1, 2, &other));
        out
    }

    #[test]
    fn gfwlist_parses_domains_exceptions_and_skips_unsupported() {
        let text = "[AutoProxy 0.2.9]\n! comment\n||google.com\n@@||github.com^\n.example.org\n/^regex$/\n||wild*card.com\n||path.com/foo\n|\n";
        let encoded = b64(text.as_bytes());
        let data = parse_gfwlist_bytes(encoded.as_bytes()).unwrap();
        assert!(data.proxy.matched("www.google.com").is_some());
        assert!(data.proxy.matched("google.com").is_some());
        assert!(!data.proxy.matched("notgoogle.com").is_some());
        assert!(data.whitelist.matched("github.com").is_some());
        assert!(data.proxy.matched("sub.example.org").is_some());
        assert!(data.skipped >= 3);
        // whitelist 优先
        let rules = SplitRules {
            report: SplitLoadReport {
                data_version: 2,
                ..Default::default()
            },
            gfwlist_loaded: true,
            gfwlist: data,
            geosite_loaded: true,
            geosite: GeoSiteData {
                suffix: DomainSet {
                    domains: ["google.com".into(), "example.cn".into()].into(),
                },
                ..Default::default()
            },
            geoip_loaded: false,
            geoip: None,
        };
        let d = rules.decide("github.com").unwrap();
        assert_eq!(d.action, RouteAction::Direct);
        assert_eq!(d.source, RuleSource::GfwlistWhitelist);
        let d = rules.decide("www.google.com").unwrap();
        assert_eq!(d.action, RouteAction::Proxy);
        assert_eq!(d.source, RuleSource::Gfwlist);
        let d = rules.decide("example.cn").unwrap();
        assert_eq!(d.action, RouteAction::Direct);
        assert_eq!(d.source, RuleSource::GeoSite);
        let d = rules.decide("not-listed.com").unwrap();
        assert_eq!(d.action, RouteAction::Proxy);
        assert_eq!(d.source, RuleSource::GeoData);
    }

    #[test]
    fn geosite_parses_synthetic_protobuf_and_skips_regex() {
        let data = parse_geosite_bytes(&geosite_fixture()).unwrap();
        assert_eq!(data.entries(), 2);
        assert_eq!(data.skipped, 1);
        assert!(data.matched("example.cn").is_some());
        assert!(data.matched("sub.example.cn").is_some());
        assert!(data.matched("exact.cn").is_some());
        assert!(data.matched("sub.exact.cn").is_none());
        assert!(data.matched("example.us").is_none());
    }

    #[test]
    fn missing_data_skips_layer_and_matcher_cache_invalidates_by_version() {
        let dir = temp_dir("missing");
        let rules = load_rules_from_dir(&dir, true);
        assert!(!rules.report.gfwlist_loaded);
        assert!(!rules.report.geosite_loaded);
        assert!(!rules.report.geoip_loaded);
        assert!(!rules.report.any_loaded());
        assert!(rules.decide("example.com").is_none());

        let matcher = SplitMatcher::new();
        matcher.replace(load_rules_from_dir(&dir, true));
        assert!(matcher.decide("example.com").is_none());
        assert!(matcher.decide("sub.example.com").is_none());
        // 归一化后的同一域名大小写/尾点查询复用同一缓存项
        assert!(matcher.decide("SUB.Example.COM.").is_none());

        std::fs::write(dir.join(GFWLIST_FILE), b64(b"||example.com\n")).unwrap();
        let rules2 = load_rules_from_dir(&dir, true);
        assert!(rules2.report.gfwlist_loaded);
        matcher.replace(rules2);
        // 旧版本缓存过的负结果在数据版本变化后必须失效
        let hit = matcher.decide("sub.example.com").unwrap();
        assert_eq!(hit.source, RuleSource::Gfwlist);
        assert_eq!(hit.action, RouteAction::Proxy);
        let upper = matcher.decide("SUB.Example.COM.").unwrap();
        assert_eq!(upper.action, RouteAction::Proxy);
    }

    #[test]
    fn routing_priority_matrix_manual_bypass_gfwlist_geosite_default_and_zero_upstream() {
        use crate::config::{Config, RouteRule};
        use crate::engine::{RoutePlan, plan_route_with_split};
        use crate::split::load_rules_from_dir;

        let dir = temp_dir("matrix");
        std::fs::write(
            dir.join(GFWLIST_FILE),
            b64(b"||blocked.com\n@@||allowed.com\n"),
        )
        .unwrap();
        std::fs::write(dir.join(GEOSITE_FILE), geosite_fixture()).unwrap();
        let matcher = SplitMatcher::new();
        matcher.replace(load_rules_from_dir(&dir, true));

        let mut cfg = Config::default();
        cfg.split_routing.enabled = true;
        let manual = RouteRule {
            host: "blocked.com".into(),
            action: RouteAction::Direct,
            ..RouteRule::default()
        };
        let routes = vec![manual];

        let plan = |host: &str, cfg: &Config, rules: &[RouteRule]| {
            plan_route_with_split(rules, cfg, Some(&matcher), host, 443)
        };
        assert!(matches!(
            plan("blocked.com", &cfg, &routes),
            RoutePlan::Rule {
                index: 0,
                action: RouteAction::Direct
            }
        ));
        assert!(matches!(
            plan("blocked.com", &cfg, &[]),
            RoutePlan::Split {
                action: RouteAction::Proxy,
                source: RuleSource::Gfwlist,
                ..
            }
        ));
        assert!(matches!(
            plan("sub.allowed.com", &cfg, &routes),
            RoutePlan::Split {
                action: RouteAction::Direct,
                source: RuleSource::GfwlistWhitelist,
                ..
            }
        ));
        assert!(matches!(
            plan("example.cn", &cfg, &routes),
            RoutePlan::Split {
                action: RouteAction::Direct,
                source: RuleSource::GeoSite,
                ..
            }
        ));
        assert!(matches!(
            plan("exact.cn", &cfg, &routes),
            RoutePlan::Split {
                action: RouteAction::Direct,
                source: RuleSource::GeoSite,
                ..
            }
        ));
        assert!(matches!(
            plan("outside.example", &cfg, &routes),
            RoutePlan::Split {
                action: RouteAction::Proxy,
                source: RuleSource::GeoData,
                ..
            }
        ));

        cfg.split_routing.enabled = false;
        assert_eq!(plan("blocked.com", &cfg, &[]), RoutePlan::Chain);
        assert_eq!(plan("allowed.com", &cfg, &[]), RoutePlan::Chain);
        cfg.split_routing.enabled = true;

        cfg.upstreams.clear();
        assert_eq!(plan("blocked.com", &cfg, &[]), RoutePlan::DirectWithoutRule);
        assert_eq!(plan("allowed.com", &cfg, &[]), RoutePlan::DirectWithoutRule);
    }

    #[test]
    fn invalid_update_commit_leaves_old_files_untouched() {
        let dir = temp_dir("invalid-update");
        let gfw = dir.join(GFWLIST_FILE);
        std::fs::write(&gfw, b"old-gfwlist").unwrap();
        let err =
            commit_split_files(&dir, b"not base64 !!!", b"bad-mmdb", b"bad-geosite").unwrap_err();
        assert!(!err.is_empty());
        assert_eq!(std::fs::read(&gfw).unwrap(), b"old-gfwlist");
        assert!(!dir.join("gfwlist.txt.tmp").exists());
    }

    #[test]
    fn write_atomic_replaces_and_keeps_old_version() {
        let dir = temp_dir("atomic");
        let path = dir.join(GFWLIST_FILE);
        std::fs::write(&path, b"old").unwrap();
        write_atomic(&path, b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        let old = dir.join("gfwlist.txt.old");
        assert_eq!(std::fs::read(&old).unwrap(), b"old");
        assert!(write_atomic(&path, &vec![0u8; MAX_SPLIT_FILE + 1]).is_err());
    }
}
