//! 浏览记录「IDF 排行」：多粒度（域名 + URL 形态）聚合打分。
//!
//! 为什么不直接按次数排：全班都在用的域名（百度首页、B 站首页……）次数最高、
//! 却没有信息量。这里按 **seat 去重算 DF**，再取平滑 IDF（越稀有分越高）：
//!
//! * `host_idf`  —— 域名粒度：访问过该域名的座位数 `df_host` / 窗口活跃座位数 `N`
//! * `shape_idf` —— URL 形态粒度：URL 归一化后的形态被多少座位访问过 `df_shape`
//!   形态 = `host + path_shape + sorted_query_keys`：
//!   - 去掉 `utm_*`、`spm`、`t`、`ts`、`_`、`sig`、`token` … 噪音参数（只留键名，不取值）
//!   - 路径里的纯数字 / UUID / 长哈希 / 字母数字混合 ID（B 站 BV 号等）→ `<ID>`
//!   - 查询参数按键名排序去重
//!
//! 只做统计与标签：referrer 是搜索引擎、且带擦边/黑话搜索词外跳时，
//! 只打 `euphemism_referrer` 标签并小幅加分 —— **不硬编码「涉黄」定性**，由老师判断。
//!
//! 任何非法 URL / 空标题 / 空 referrer 都只是被跳过或空串，绝不 panic。

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use serde::Serialize;

use crate::store::{BrowseRow, Store};

// ---------------------------------------------------------------------------
// 数据结构
// ---------------------------------------------------------------------------

/// 排行里的一条（一个 host + 一种 URL 形态）。
#[derive(Serialize, Clone, Debug)]
pub struct BrowseIdfItem {
    pub host: String,
    /// 归一化后的 URL 形态：`host + path_shape + ?排序后的查询键`
    pub url_shape: String,
    pub visits: u64,
    /// 访问过该形态的座位数（按 seat 去重）
    pub seats: usize,
    pub host_idf: f64,
    pub shape_idf: f64,
    pub score: f64,
    /// 降权之前的综合分（`score = base_score × DOWNWEIGHT_FACTOR^downweight`；
    /// 全部降权修改都被撤销（downweight=0）时恢复成 base_score）。
    pub base_score: f64,
    /// 被老师点了几次「降权」（持久化在 browse_weights 表）。
    pub downweight: i64,
    pub sample_title: String,
    pub reasons: Vec<String>,
}

/// 每点一次「降权」，综合分乘以多少（百分比降权，可多次点，累积 ×0.8^n）。
pub const DOWNWEIGHT_FACTOR: f64 = 0.8;

// ---------------------------------------------------------------------------
// IDF 数学
// ---------------------------------------------------------------------------

/// 平滑 IDF：`ln((N+1)/(df+1)) + 1`。
///
/// * df = N（全班都访问）→ 1.0（最低）
/// * df 越小 → 越大（稀有）
pub fn smooth_idf(n: usize, df: usize) -> f64 {
    if n == 0 {
        return 1.0; // 没有活跃座位：无从谈稀有度
    }
    let n_f = n as f64;
    let df = (df as f64).clamp(0.0, n_f);
    ((n_f + 1.0) / (df + 1.0)).ln() + 1.0
}

/// 小班/冷启动（N<=2）时把 IDF 超出 1 的部分压低。
///
/// 只有 1~2 台机器上网时，「只有这台访问过」几乎是必然，IDF 极端值全是噪声；
/// N>=3 后不再压。
pub fn damp_idf(raw: f64, n: usize) -> f64 {
    let excess = raw - 1.0;
    match n {
        0 | 1 => 1.0 + excess * 0.35,
        2 => 1.0 + excess * 0.60,
        _ => raw,
    }
}

/// IDF 综合分（浏览记录排行与 AdGuard DNS 审计排行共用）：
/// 形态/域名稀有度为主，访问次数只取对数的小权重（避免刷次数霸榜）。
pub fn composite_score(shape_idf: f64, host_idf: f64, visits: u64) -> f64 {
    0.65 * shape_idf + 0.35 * host_idf + 0.05 * (1.0 + visits as f64).ln()
}

fn round3(v: f64) -> f64 {
    if v.is_finite() {
        (v * 1000.0).round() / 1000.0
    } else {
        0.0
    }
}

// ---------------------------------------------------------------------------
// URL 归一化
// ---------------------------------------------------------------------------

/// 查询参数噪音清单（键名，小写比较）。`utm_*` 另外按前缀处理。
const NOISE_PARAMS: [&str; 15] = [
    "spm", "t", "ts", "_", "sig", "token", "from", "share_token", "share_id", "vd_source", "wfr",
    "buvid", "timestamp", "nonce", "sign",
];

fn is_noise_key(key_lower: &str) -> bool {
    key_lower.starts_with("utm_") || NOISE_PARAMS.contains(&key_lower)
}

fn looks_like_uuid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 5 {
        return false;
    }
    let lens = [8usize, 4, 4, 4, 12];
    parts
        .iter()
        .zip(lens.iter())
        .all(|(p, l)| p.len() == *l && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// 路径里的一段 → 形态段：数字/UUID/长哈希/字母数字混合 ID → `<ID>`，其余小写。
fn shape_segment(seg: &str) -> String {
    if seg.is_empty() {
        return String::new();
    }
    if seg.chars().all(|c| c.is_ascii_digit()) {
        return "<ID>".into();
    }
    if looks_like_uuid(seg) {
        return "<ID>".into();
    }
    // 长哈希：>=12 位纯十六进制、且含数字（纯字母的英文单词不算）
    if seg.len() >= 12
        && seg.len() <= 64
        && seg.chars().all(|c| c.is_ascii_hexdigit())
        && seg.chars().any(|c| c.is_ascii_digit())
    {
        return "<ID>".into();
    }
    // 字母数字混合且带多个数字的标识符（BV1GJ411x7h7、video123 之类）
    let digits = seg.chars().filter(|c| c.is_ascii_digit()).count();
    if seg.len() >= 6
        && seg.chars().all(|c| c.is_ascii_alphanumeric())
        && digits >= 2
        && seg.chars().any(|c| c.is_ascii_alphabetic())
    {
        return "<ID>".into();
    }
    seg.to_ascii_lowercase()
}

/// 从 URL 里取 host（小写）。解析失败/空 → None（调用方会跳过，不 panic）。
pub fn host_of(url: &str) -> Option<String> {
    let u = url.trim();
    if u.is_empty() {
        return None;
    }
    let after = u.split_once("://").map(|(_, r)| r).unwrap_or(u);
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let authority = &after[..end];
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    // IPv6 [::1]:8080 保留方括号部分
    let host = if hostport.starts_with('[') {
        hostport.split(']').next().map(|h| format!("{h}]")).unwrap_or_default()
    } else {
        hostport.split(':').next().unwrap_or(hostport).to_string()
    };
    let host = host.to_ascii_lowercase();
    if host.is_empty() {
        None
    } else {
        Some(host)
    }
}

/// host 是否像个正常域名（含点 / localhost / IP / IPv6）。不合法返回 false → 跳过该条。
fn looks_like_host(host: &str) -> bool {
    if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    host.contains('.')
        || host == "localhost"
        || host.starts_with('[')
        || host.parse::<std::net::IpAddr>().is_ok()
}

/// URL → 归一化形态 `host + path_shape + ?排序后的查询键`。
///
/// `host` 用调用方传入的（= DB 的 host 列，前端按它筛选用），保证一致。
/// 任何畸形 URL（没有 `://`、空路径、奇怪字符）都安全降级，不 panic。
pub fn url_shape(host: &str, url: &str) -> String {
    let no_frag = url.trim().split('#').next().unwrap_or("");
    let after_scheme = no_frag.split_once("://").map(|(_, r)| r).unwrap_or(no_frag);
    // 去掉 authority（直到第一个 '/'）—— host 已由调用方给定
    let rest = match after_scheme.find('/') {
        Some(i) => &after_scheme[i..],
        None => "",
    };
    let (path, query) = match rest.split_once('?') {
        Some((p, q)) => (p, q),
        None => (rest, ""),
    };
    let path = if path.is_empty() { "/" } else { path };
    let shape_path: String = path
        .split('/')
        .map(shape_segment)
        .collect::<Vec<_>>()
        .join("/");

    let mut keys: Vec<String> = query
        .split('&')
        .filter_map(|pair| {
            let k = pair.split('=').next().unwrap_or("").trim().to_ascii_lowercase();
            if k.is_empty() || is_noise_key(&k) {
                None
            } else {
                Some(k)
            }
        })
        .collect();
    keys.sort();
    keys.dedup();

    let mut out = String::with_capacity(host.len() + shape_path.len() + 16);
    out.push_str(host);
    out.push_str(&shape_path);
    if !keys.is_empty() {
        out.push('?');
        out.push_str(&keys.join("&"));
    }
    out
}

// ---------------------------------------------------------------------------
// referrer：搜索词外跳（仅标签 + 加分）
// ---------------------------------------------------------------------------

/// 常见搜索引擎域名。
const SEARCH_HOSTS: [&str; 13] = [
    "baidu.com",
    "sogou.com",
    "so.com",
    "sm.cn",
    "bing.com",
    "bing.net",
    "google.com",
    "google.com.hk",
    "google.co.jp",
    "yandex.com",
    "yandex.ru",
    "duckduckgo.com",
    "search.brave.com",
];

/// 擦边/黑话搜索词（只是「值得看一眼」的线索，**不构成任何定性**）。
const EUPHEMISM_TERMS: [&str; 30] = [
    "番号", "磁力", "种子", "福利", "资源", "黑料", "吃瓜", "女优", "无码", "有码", "写真",
    "福利姬", "擦边", "深夜", "涩", "色色", "黄片", "成人", "约炮", "裸聊", "泄密", "流出",
    "不雅", "porn", "nsfw", "hentai", "xxx", "onlyfans", "xvideos", "pornhub",
];

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 百分号解码（非法转义原样保留，不 panic）。
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// referrer 是否「搜索引擎 + 擦边/黑话搜索词 + 外跳到别的站」。
///
/// 只返回 bool：命中会打 `euphemism_referrer` 标签并加分，不定性。
pub fn euphemism_referrer(referrer: &str, target_host: &str) -> bool {
    let r = referrer.trim();
    if r.is_empty() {
        return false;
    }
    let Some(rhost) = host_of(r) else {
        return false;
    };
    if rhost == target_host {
        return false; // 同站内跳转不算外跳
    }
    let is_search = SEARCH_HOSTS
        .iter()
        .any(|s| rhost == *s || rhost.ends_with(&format!(".{s}")));
    if !is_search {
        return false;
    }
    let after = r.split_once("://").map(|(_, x)| x).unwrap_or(r);
    let query = after.split_once('?').map(|(_, q)| q).unwrap_or("");
    let query = query.split('#').next().unwrap_or(query);
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k = k.to_ascii_lowercase();
        if !matches!(
            k.as_str(),
            "wd" | "q" | "word" | "query" | "kw" | "keyword" | "search_query" | "w"
        ) {
            continue;
        }
        let decoded = percent_decode(v).to_lowercase();
        if EUPHEMISM_TERMS.iter().any(|t| decoded.contains(*t)) {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// 聚合器
// ---------------------------------------------------------------------------

#[derive(Default)]
struct HostAgg {
    seats: HashSet<String>,
    visits: u64,
}

struct ShapeAgg {
    host: String,
    shape: String,
    seats: HashSet<String>,
    visits: u64,
    sample_title: String,
    sample_ts: i64,
    /// 该形态最近一次出现的时间（ms）：只用于「时间窗内是否出现过」的列表筛选，
    /// **不参与打分**（打分用全量历史聚合，不随时间筛选变化）。
    last_ts: i64,
    /// 该形态下是否出现过「搜索引擎擦边词外跳」的 referrer
    euphemism: bool,
}

/// 滑动窗口内浏览记录的增量聚合器（`push` 每条记录，`finish` 出排行）。
pub struct Ranker {
    /// 窗口内活跃座位（按 seat 去重），N
    seats_all: HashSet<String>,
    /// 只保留这些域名（空 = 不过滤）
    allow: HashSet<String>,
    hosts: HashMap<String, HostAgg>,
    shapes: HashMap<String, ShapeAgg>,
    total_rows: u64,
    skipped_invalid: u64,
}

impl Ranker {
    pub fn new(allowlist_hosts: &[String]) -> Self {
        let allow: HashSet<String> = allowlist_hosts
            .iter()
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty())
            .collect();
        Self {
            seats_all: HashSet::new(),
            allow,
            hosts: HashMap::new(),
            shapes: HashMap::new(),
            total_rows: 0,
            skipped_invalid: 0,
        }
    }

    /// 喂一条浏览记录（原始字段，可能含非法 URL / 空标题 / 空 referrer）。
    pub fn push(&mut self, row: BrowseRow) {
        self.total_rows += 1;
        let seat = row.seat.trim().to_string();
        if !seat.is_empty() {
            self.seats_all.insert(seat.clone());
        }
        let host = row.host.trim().to_ascii_lowercase();
        // 非法 URL / 空 host：安全跳过（只计数，不 panic、不进排行）
        if !looks_like_host(&host) || !row.url.contains("://") {
            self.skipped_invalid += 1;
            return;
        }
        if !self.allow.is_empty() && !self.allow.contains(&host) {
            return;
        }
        let shape = url_shape(&host, &row.url);

        let h = self.hosts.entry(host.clone()).or_default();
        h.visits += 1;
        if !seat.is_empty() {
            h.seats.insert(seat.clone());
        }

        let entry = self.shapes.entry(shape.clone()).or_insert_with(|| ShapeAgg {
            host: host.clone(),
            shape: shape.clone(),
            seats: HashSet::new(),
            visits: 0,
            sample_title: String::new(),
            sample_ts: i64::MIN,
            last_ts: i64::MIN,
            euphemism: false,
        });
        entry.visits += 1;
        if row.ts > entry.last_ts {
            entry.last_ts = row.ts;
        }
        if !seat.is_empty() {
            entry.seats.insert(seat);
        }
        if !entry.euphemism && euphemism_referrer(&row.referrer, &host) {
            entry.euphemism = true;
        }
        let title = row.title.trim();
        if !title.is_empty() && row.ts >= entry.sample_ts {
            entry.sample_ts = row.ts;
            // 标题只留前 120 个字符（显示用），避免超长值把 JSON 撑爆
            entry.sample_title = title.chars().take(120).collect();
        }
    }

    pub fn total_rows(&self) -> u64 {
        self.total_rows
    }

    pub fn skipped_invalid(&self) -> u64 {
        self.skipped_invalid
    }

    pub fn active_seats(&self) -> usize {
        self.seats_all.len()
    }

    /// 出排行（按 score 降序，确定性 tie-break）；`limit` 为 None 或 <=0 → 全部返回。
    ///
    /// 等价 `finish_since(limit, i64::MIN)`（不按时间过滤）。
    #[allow(dead_code)] // 旧入口：单测/其它调用仍用；生产走 finish_since
    pub fn finish(&self, limit: Option<i64>) -> Vec<BrowseIdfItem> {
        self.finish_since(limit, i64::MIN)
    }

    /// 出排行，但**只列出 `last_ts >= since_ms`（该时间窗内出现过）的形态**。
    ///
    /// 关键语义：聚合器里装的是**全量历史**数据，所以 N / df_host / df_shape / visits 与 score
    /// 都不随 `since_ms` 变化——时间筛选只决定「哪些行显示」，不改分数。
    pub fn finish_since(&self, limit: Option<i64>, since_ms: i64) -> Vec<BrowseIdfItem> {
        let n = self.seats_all.len();
        let mut items: Vec<BrowseIdfItem> = self
            .shapes
            .values()
            .filter(|agg| agg.last_ts >= since_ms)
            .map(|agg| {
                let df_host = self.hosts.get(&agg.host).map(|h| h.seats.len()).unwrap_or(0);
                let df_shape = agg.seats.len();
                let host_idf = damp_idf(smooth_idf(n, df_host), n);
                let shape_idf = damp_idf(smooth_idf(n, df_shape), n);

                // 综合分：形态稀有度为主、域名稀有度兜底（全班共用域名被压到 1），
                // 访问次数只取对数的小权重，避免刷次数霸榜。
                let mut score = composite_score(shape_idf, host_idf, agg.visits);

                let mut reasons: Vec<String> = Vec::new();
                if agg.euphemism {
                    score += 0.8;
                    reasons.push("euphemism_referrer".to_string());
                }
                if n >= 3 && df_host == n {
                    // 全班共用域名：host_idf 已经 = 1（最低），这里只打标签提示
                    reasons.push("shared_host".to_string());
                }
                if n >= 3 && df_shape == 1 {
                    reasons.push("rare_shape".to_string());
                }
                if n <= 2 {
                    reasons.push("cold_start_small_n".to_string());
                }

                BrowseIdfItem {
                    host: agg.host.clone(),
                    url_shape: agg.shape.clone(),
                    visits: agg.visits,
                    seats: df_shape,
                    host_idf: round3(host_idf),
                    shape_idf: round3(shape_idf),
                    score: round3(score),
                    base_score: round3(score),
                    downweight: 0,
                    sample_title: agg.sample_title.clone(),
                    reasons,
                }
            })
            .collect();

        items.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.visits.cmp(&a.visits))
                .then_with(|| a.host.cmp(&b.host))
                .then_with(|| a.url_shape.cmp(&b.url_shape))
        });

        if let Some(l) = limit {
            if l > 0 && (l as usize) < items.len() {
                items.truncate(l as usize);
            }
        }
        items
    }

    /// 把持久化的「降权」应用到排行：`score = round3(base_score × 0.8^clicks)`，
    /// 并给条目加上 `downweighted` 标签；有变化就重新按新分数排序（同一形态的 IDF 不变）。
    pub fn apply_downweights(
        items: &mut Vec<BrowseIdfItem>,
        weights: &std::collections::HashMap<String, i64>,
    ) {
        let mut changed = false;
        for it in items.iter_mut() {
            let clicks = weights.get(&it.url_shape).copied().unwrap_or(0).max(0);
            it.downweight = clicks;
            if clicks > 0 {
                it.score = round3(it.base_score * DOWNWEIGHT_FACTOR.powi(clicks.min(300) as i32));
                if !it.reasons.iter().any(|r| r == "downweighted") {
                    it.reasons.push("downweighted".to_string());
                }
                changed = true;
            }
        }
        if changed {
            items.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| b.visits.cmp(&a.visits))
                    .then_with(|| a.host.cmp(&b.host))
                    .then_with(|| a.url_shape.cmp(&b.url_shape))
            });
        }
    }
}

/// 排行入口：流式读取 `browse` 表的**全部历史记录** → IDF 聚合 → 再按时间窗筛显示行 → 应用降权。
///
/// 打分（N / df / IDF / score）始终用全量历史（保留期 90 天内的所有行）计算，
/// **不受时间筛选影响**；`since_ms` 只保留「该时间窗内出现过」的形态（`last_ts >= since_ms`）。
/// 这样同一个形态在 1 小时 / 24 小时 / 7 天窗口下分数一致，只是显示的行多少不同。
///
/// * `since_ms`：显示用的时间下界（含）；`i64::MIN` = 全部
/// * `limit`：`None` 或 `<= 0` → 不截断，返回全部
/// * `allowlist_hosts`：非空时只统计这些域名（空 = 全部）
pub fn top_browse_idf(
    store: &Store,
    since_ms: i64,
    limit: Option<i64>,
    allowlist_hosts: &[String],
) -> Result<Vec<BrowseIdfItem>> {
    let mut ranker = Ranker::new(allowlist_hosts);
    // 全量历史（不传 since）：IDF 的语料统计不随时间筛选变。
    store.each_browse_since(0, 500, |row| ranker.push(row))?;
    tracing::debug!(
        "browse_idf: 全量 {} 条记录，{} 个活跃座位，跳过非法 {} 条，形态 {} 个（显示窗口 since={since_ms}）",
        ranker.total_rows(),
        ranker.active_seats(),
        ranker.skipped_invalid(),
        ranker.shapes.len()
    );
    let mut items = ranker.finish_since(None, since_ms);
    let weights = store.browse_downweights()?;
    Ranker::apply_downweights(&mut items, &weights);
    if let Some(l) = limit {
        if l > 0 && (l as usize) < items.len() {
            items.truncate(l as usize);
        }
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(seat: &str, host: &str, url: &str, title: &str, referrer: &str) -> BrowseRow {
        BrowseRow {
            ts: 1_000,
            seat: seat.into(),
            host: host.into(),
            url: url.into(),
            title: title.into(),
            referrer: referrer.into(),
        }
    }

    fn rank(rows: Vec<BrowseRow>, limit: Option<i64>) -> Vec<BrowseIdfItem> {
        let mut rk = Ranker::new(&[]);
        for row in rows {
            rk.push(row);
        }
        rk.finish(limit)
    }

    fn find<'a>(items: &'a [BrowseIdfItem], host: &str) -> &'a BrowseIdfItem {
        items
            .iter()
            .find(|i| i.host == host)
            .unwrap_or_else(|| panic!("排行里没有 {host}: {items:?}"))
    }

    // ---- 1. 全班共用域名降权 ----

    #[test]
    fn shared_host_is_downweighted_below_rare_host() {
        // 4 台机器：全班都在用 baidu 的不同频道（host 粒度 df=4=N）；只有 1 台访问 rare.example.cn
        let rows = vec![
            r("st01", "baidu.com", "https://baidu.com/news", "新闻", ""),
            r("st02", "baidu.com", "https://baidu.com/map", "地图", ""),
            r("st03", "baidu.com", "https://baidu.com/tieba", "贴吧", ""),
            r("st04", "baidu.com", "https://baidu.com/video", "视频", ""),
            r("st01", "rare.example.cn", "https://rare.example.cn/doc/1", "稀有", ""),
        ];
        let items = rank(rows, None);
        let baidu = items.iter().filter(|i| i.host == "baidu.com").collect::<Vec<_>>();
        assert_eq!(baidu.len(), 4, "各频道形态不同，应各一条");
        for b in &baidu {
            assert_eq!(b.host_idf, 1.0, "全班共用的域名 host_idf 必须 = 1: {b:?}");
            assert!(b.reasons.iter().any(|x| x == "shared_host"), "应带 shared_host 标签: {b:?}");
        }
        let rare = find(&items, "rare.example.cn");
        assert!(rare.host_idf > 1.5, "稀有域名 host_idf 应明显高于 1: {}", rare.host_idf);
        assert!(rare.shape_idf > 1.5);
        assert!(
            rare.score > baidu.iter().map(|b| b.score).fold(f64::MIN, f64::max),
            "稀有域名的综合分应高于共用域名的任何形态"
        );
        assert_eq!(items[0].host, "rare.example.cn", "第一应是最稀有的那个");
    }

    #[test]
    fn idf_is_monotonic_in_df_and_zero_for_everyone() {
        assert_eq!(smooth_idf(10, 10), 1.0, "df=N → idf=1（最低）");
        assert!(smooth_idf(10, 1) > smooth_idf(10, 5));
        assert!(smooth_idf(10, 5) > smooth_idf(10, 9));
        assert_eq!(smooth_idf(0, 0), 1.0);
        assert_eq!(smooth_idf(4, 0), smooth_idf(4, 4).max(0.0).max(((5.0f64) / (1.0f64)).ln() + 1.0));
    }

    // ---- 2. 刷参数归并 ----

    #[test]
    fn noise_params_are_stripped_and_merged_into_one_shape() {
        let rows = vec![
            r(
                "st01",
                "shop.example.com",
                "https://shop.example.com/item/12345?utm_source=wx&utm_medium=share&spm=a.b&t=111&b=2&a=1#frag",
                "商品 A",
                "",
            ),
            r(
                "st02",
                "shop.example.com",
                "https://shop.example.com/item/67890?a=9&b=3&ts=999&sig=abc&token=zzz&_=1",
                "",
                "",
            ),
        ];
        let items = rank(rows, None);
        assert_eq!(items.len(), 1, "去噪后应是同一形态: {items:?}");
        let it = &items[0];
        assert_eq!(it.url_shape, "shop.example.com/item/<ID>?a&b");
        assert_eq!(it.visits, 2);
        assert_eq!(it.seats, 2);
        assert_eq!(it.sample_title, "商品 A", "空标题不覆盖已有标题");
    }

    #[test]
    fn uuid_and_bvid_like_segments_become_id() {
        let url1 = "https://x.example.com/u/550e8400-e29b-41d4-a716-446655440000";
        let url2 = "https://x.example.com/u/6ba7b810-9dad-11d1-80b4-00c04fd430c8";
        assert_eq!(url_shape("x.example.com", url1), "x.example.com/u/<ID>");
        assert_eq!(url_shape("x.example.com", url2), "x.example.com/u/<ID>");
        // B 站 BV 号（字母数字混合带多个数字）
        assert_eq!(
            url_shape("www.bilibili.com", "https://www.bilibili.com/video/BV1GJ411x7h7"),
            "www.bilibili.com/video/<ID>"
        );
        // 普通路径保留（小写）
        assert_eq!(
            url_shape("a.example", "https://a.example/Path/About"),
            "a.example/path/about"
        );
        // 纯字母段不是 ID
        assert_eq!(url_shape("a.example", "https://a.example/abcdef"), "a.example/abcdef");
    }

    #[test]
    fn sorted_query_keys_are_order_independent_and_values_dropped() {
        let a = url_shape("a.example", "https://a.example/p?b=1&a=2");
        let b = url_shape("a.example", "https://a.example/p?a=9&b=8");
        assert_eq!(a, "a.example/p?a&b");
        assert_eq!(b, a, "只留键名并排序，值不同也归并");
        // 全部是噪音参数 → 不带 ?
        let c = url_shape("a.example", "https://a.example/p?utm_source=x&spm=1&_=2");
        assert_eq!(c, "a.example/p");
    }

    // ---- 3. 非法 URL / 空标题 / 空 referrer 安全降级 ----

    #[test]
    fn invalid_urls_and_empty_fields_degrade_safely_without_panic() {
        let rows = vec![
            r("st01", "", "https://a.example/x", "空 host", ""),
            r("st02", "bad host", "https://bad host/x", "host 带空格", ""),
            r("st03", "nourl.example", "not a url", "没有协议", ""),
            r("st04", "emptyurl.example", "", "空 URL", ""),
            r("st01", "ok.example", "https://ok.example/x", "", ""),
            r("st02", "ok.example", "https://ok.example/x", "   ", ""),
        ];
        let mut rk = Ranker::new(&[]);
        for row in rows {
            rk.push(row);
        }
        assert_eq!(rk.total_rows(), 6);
        assert_eq!(rk.skipped_invalid(), 4, "4 条非法 URL/host 应被跳过");
        let items = rk.finish(None);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].host, "ok.example");
        assert_eq!(items[0].sample_title, "", "空/全空白标题安全降级为空串");
        assert_eq!(items[0].seats, 2);
        // 活跃座位仍按窗口里的所有浏览座位计（含非法 URL 的那几条）
        assert_eq!(rk.active_seats(), 4);
    }

    #[test]
    fn weird_inputs_never_panic() {
        for s in ["", " ", "http://", "https://", "://x", "https://[::1]:80/a?b=1", "https://a.example/%zz?%=", "a\u{0}b"] {
            let _ = host_of(s);
            let _ = url_shape("a.example", s);
            let _ = euphemism_referrer(s, "a.example");
            let _ = percent_decode(s);
        }
        assert_eq!(host_of("https://user:pw@Host.Example:8080/p?q=1#f").as_deref(), Some("host.example"));
        assert_eq!(host_of("https://[::1]:8080/p").as_deref(), Some("[::1]"));
        assert_eq!(host_of(""), None);
        assert_eq!(percent_decode("%zz"), "%zz");
        assert_eq!(percent_decode("%E7%95%AA+%E5%8F%B7"), "番 号");
    }

    // ---- 4. limit None / <=0 → 全量返回 ----

    #[test]
    fn limit_none_or_nonpositive_returns_everything() {
        let rows: Vec<BrowseRow> = (0..12)
            .map(|i| {
                r(
                    &format!("st{:02}", i % 5 + 1),
                    &format!("h{i}.example.com"),
                    &format!("https://h{i}.example.com/p/{i}"),
                    &format!("标题 {i}"),
                    "",
                )
            })
            .collect();
        let all = rank(rows.clone(), None);
        assert_eq!(all.len(), 12, "limit=None 不截断");
        assert_eq!(rank(rows.clone(), Some(0)).len(), 12, "limit=0 不截断");
        assert_eq!(rank(rows.clone(), Some(-5)).len(), 12, "limit<0 不截断");

        let top3 = rank(rows.clone(), Some(3));
        assert_eq!(top3.len(), 3);
        assert!(top3[0].score >= top3[1].score && top3[1].score >= top3[2].score);
        assert_eq!(top3[0].host, all[0].host, "截断后顺序与全量一致");

        let top100 = rank(rows, Some(100));
        assert_eq!(top100.len(), 12, "limit 大于总数时返回全部");
    }

    // ---- 5. DF 按 seat 去重（刷次数无效） ----

    #[test]
    fn df_counts_distinct_seats_not_visits() {
        let mut rows = Vec::new();
        for i in 0..30 {
            rows.push(r(
                "st01",
                "spam.example.com",
                "https://spam.example.com/p/1",
                &format!("第 {i} 次"),
                "",
            ));
        }
        rows.push(r("st02", "other.example.com", "https://other.example.com/p/1", "", ""));
        let items = rank(rows, None);
        let spam = find(&items, "spam.example.com");
        assert_eq!(spam.visits, 30);
        assert_eq!(spam.seats, 1, "df 按座位去重：同一台刷 30 次仍只算 1 个座位");
        assert_eq!(spam.shape_idf, find(&items, "other.example.com").shape_idf);
    }

    // ---- 6. 小班 / 冷启动平滑 ----

    #[test]
    fn small_n_dampens_extreme_idf() {
        // N=2（st01 访问过某个域名，st02 访问过另一个）：每个 host 的 df=1
        let rows = vec![
            r("st01", "a.example", "https://a.example/x", "", ""),
            r("st02", "b.example", "https://b.example/y", "", ""),
        ];
        let items = rank(rows, None);
        let a = find(&items, "a.example");
        let raw = smooth_idf(2, 1);
        let damped = 1.0 + (raw - 1.0) * 0.60;
        assert!(raw > 1.4);
        assert!(
            (a.host_idf - round3(damped)).abs() < 1e-9,
            "N=2 应压低 IDF 极端权重: {} vs {}",
            a.host_idf,
            damped
        );
        assert!(a.host_idf < raw, "平滑后必须小于原始 IDF");
        assert!(a.reasons.iter().any(|x| x == "cold_start_small_n"));

        // N>=3 不再压：damp_idf(raw,3) == raw
        assert_eq!(damp_idf(raw, 3), raw);
        assert_eq!(damp_idf(raw, 10), raw);
        assert_eq!(damp_idf(raw, 0), 1.0 + (raw - 1.0) * 0.35);
    }

    // ---- 7. referrer 擦边/黑话搜索词：只打标签 + 加分 ----

    #[test]
    fn euphemism_referrer_adds_tag_and_bonus_only() {
        let search_ref = "https://www.baidu.com/s?ie=utf-8&wd=%E7%95%AA%E5%8F%B7%20%E7%A3%81%E5%8A%9B";
        let plain_ref = "https://www.baidu.com/s?wd=%E8%8B%B1%E8%AF%AD%E8%83%8C%E8%AF%B5";
        let same_host_ref = "https://target.example/list?wd=%E7%95%AA%E5%8F%B7";
        let other_ref = "https://friend.example/page?from=x";

        let with = rank(vec![r("st01", "target.example", "https://target.example/play/1", "t", search_ref)], None);
        let without = rank(vec![r("st01", "target.example", "https://target.example/play/1", "t", plain_ref)], None);
        assert!(with[0].reasons.iter().any(|x| x == "euphemism_referrer"));
        assert!(!without[0].reasons.iter().any(|x| x == "euphemism_referrer"));
        assert!(
            (with[0].score - without[0].score - 0.8).abs() < 1e-6,
            "只应多 0.8 分: {} vs {}",
            with[0].score,
            without[0].score
        );
        assert_eq!(with[0].shape_idf, without[0].shape_idf, "IDF 本身不受 referrer 影响");

        assert!(!euphemism_referrer(same_host_ref, "target.example"), "同站不算外跳");
        assert!(!euphemism_referrer(other_ref, "target.example"));
        assert!(!euphemism_referrer("", "target.example"));
        assert!(!euphemism_referrer("not a url", "target.example"));
        assert!(euphemism_referrer("https://cn.bing.com/search?q=NSFW+game", "target.example"));
        assert!(euphemism_referrer("https://www.google.com/search?q=onlyfans", "target.example"));
    }

    #[test]
    fn allowlist_hosts_limits_output_but_keeps_active_seats() {
        let rows = vec![
            r("st01", "a.example", "https://a.example/x", "", ""),
            r("st02", "b.example", "https://b.example/y", "", ""),
            r("st03", "c.example", "https://c.example/z", "", ""),
        ];
        let mut rk = Ranker::new(&["B.EXAMPLE".to_string(), " ".into()]);
        for row in rows {
            rk.push(row);
        }
        let items = rk.finish(None);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].host, "b.example");
        assert_eq!(rk.active_seats(), 3, "N 仍是窗口内全部活跃座位");
        assert_eq!(items[0].host_idf, round3(damp_idf(smooth_idf(3, 1), 3)));
    }

    #[test]
    fn idf_scores_do_not_change_with_time_window_filter() {
        // 全量历史：a.example 只有 st01 在很早以前访问；rare.example 在窗口内被 st02 访问。
        // 窗口只该决定「哪些行显示」，不能改变 N/df/IDF/score。
        let mut rows = vec![
            r("st01", "a.example", "https://a.example/old", "", ""),
            r("st02", "rare.example", "https://rare.example/new", "", ""),
            r("st03", "common.example", "https://common.example/1", "", ""),
        ];
        rows[0].ts = 1000; // 老记录
        rows[1].ts = 9_000_000; // 窗口内
        rows[2].ts = 9_000_000; // 窗口内
        let mut rk = Ranker::new(&[]);
        for row in rows {
            rk.push(row);
        }
        let all = rk.finish(None);
        let since = 9_000_000;
        let windowed = rk.finish_since(None, since);
        // 窗口内只显示 rare / common，老形态 a.example 被隐藏
        assert!(windowed.iter().all(|i| i.host != "a.example"), "老形态不在当前窗口里，不该显示");
        assert_eq!(windowed.len(), 2);
        for w in &windowed {
            let a = all.iter().find(|i| i.url_shape == w.url_shape).expect("同一形态应在全量里");
            // 分数 / IDF / visits / seats 一律与全量一致（基于全量历史聚合）
            assert_eq!(w.score, a.score, "score 不受时间筛选影响: {}", w.url_shape);
            assert_eq!(w.host_idf, a.host_idf, "host_idf 不受时间筛选影响");
            assert_eq!(w.shape_idf, a.shape_idf, "shape_idf 不受时间筛选影响");
            assert_eq!(w.visits, a.visits);
            assert_eq!(w.seats, a.seats);
        }
        // 没给时间过滤（i64::MIN）= 全部行
        assert_eq!(rk.finish_since(None, i64::MIN).len(), all.len());
    }

    #[test]
    fn downweight_lowers_score_cumulatively_and_keeps_idf() {
        let rows = vec![
            r("st01", "a.example", "https://a.example/x", "", ""),
            r("st02", "b.example", "https://b.example/y", "", ""),
            r("st03", "b.example", "https://b.example/y", "", ""),
        ];
        let mut rk = Ranker::new(&[]);
        for row in rows {
            rk.push(row);
        }
        let base = rk.finish(None);
        let top_shape = base[0].url_shape.clone();
        let top_base = base[0].base_score;
        let mut items = base.clone();
        let mut w = std::collections::HashMap::new();
        w.insert(top_shape.clone(), 2i64);
        Ranker::apply_downweights(&mut items, &w);
        let got = items.iter().find(|i| i.url_shape == top_shape).unwrap();
        assert_eq!(got.downweight, 2);
        assert_eq!(got.base_score, top_base, "base_score 不变");
        let expect = (top_base * 0.64 * 1000.0).round() / 1000.0;
        assert!((got.score - expect).abs() < 1e-9, "降权 2 次应为 base × 0.8² = {expect}, got {}", got.score);
        assert!(got.score > 0.0, "百分比降权不会变成负数");
        assert!(got.reasons.iter().any(|x| x == "downweighted"));
        assert_eq!(items.last().unwrap().url_shape, top_shape, "降权后掉到后面");
        // 重置（空权重）恢复 base
        let mut reset = base.clone();
        Ranker::apply_downweights(&mut reset, &std::collections::HashMap::new());
        assert_eq!(reset[0].score, base[0].score);
        assert_eq!(reset[0].downweight, 0);
    }
}
