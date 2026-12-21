//! AdGuard Home DNS 查询审计。
//!
//! * 从 AdGuard Home 的 `GET /control/querylog?limit=N` 拉查询日志（Basic Auth）。
//! * 只依赖 std 的 HTTP/1.1 客户端（仅 `http://`；AdGuard Home 管理界面默认端口 3000）。
//! * 排行复用 `browse_rank` 的 IDF 数学与综合分公式（`smooth_idf` / `damp_idf` / `composite_score`）。

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};

use anyhow::Result;
use serde::Serialize;

use crate::browse_rank::{composite_score, damp_idf, smooth_idf};
use crate::store::Store;

#[derive(Clone, Debug)]
pub struct DnsQuery {
    pub uid: String,
    pub ts: i64,
    pub client: String,
    pub domain: String,
    pub qtype: String,
}

/// DNS 排行的一条（字段与浏览排行 `BrowseIdfItem` 对齐，前端用同一套排序/置顶逻辑）。
#[derive(Serialize, Clone, Debug)]
pub struct DnsIdfItem {
    pub host: String,
    pub url_shape: String,
    pub visits: u64,
    /// 查询过该域名的客户端 IP 数（按 client 去重，相当于浏览排行的 seats）。
    pub seats: usize,
    pub host_idf: f64,
    pub shape_idf: f64,
    pub score: f64,
    pub base_score: f64,
    pub downweight: i64,
    pub sample_title: String,
    pub reasons: Vec<String>,
}

fn r3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

// ---------------------------------------------------------------------------
// 时间解析（AdGuard 返回 RFC3339：2026-12-21T08:00:00.123456789Z / +08:00）
// ---------------------------------------------------------------------------

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |at: usize, n: usize| -> Option<i64> {
        let mut v = 0i64;
        for &c in &b[at..at + n] {
            if !c.is_ascii_digit() {
                return None;
            }
            v = v * 10 + (c - b'0') as i64;
        }
        Some(v)
    };
    if b[4] != b'-' || b[7] != b'-' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    if b[10] != b'T' && b[10] != b't' && b[10] != b' ' {
        return None;
    }
    let y = num(0, 4)?;
    let m = num(5, 2)?;
    let d = num(8, 2)?;
    let hh = num(11, 2)?;
    let mi = num(14, 2)?;
    let ss = num(17, 2)?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mi > 59 || ss > 60 {
        return None;
    }
    let mut i = 19usize;
    let mut millis = 0i64;
    if i < b.len() && (b[i] == b'.' || b[i] == b',') {
        i += 1;
        let st = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        let frac = &b[st..i];
        if frac.is_empty() {
            return None;
        }
        let mut v = 0i64;
        for k in 0..3 {
            let digit = frac.get(k).copied().unwrap_or(b'0');
            v = v * 10 + (digit - b'0') as i64;
        }
        millis = v;
    }
    let mut off_secs = 0i64;
    if i < b.len() {
        if b[i] == b'Z' || b[i] == b'z' {
            i += 1;
        } else if b[i] == b'+' || b[i] == b'-' {
            let sign = if b[i] == b'+' { 1 } else { -1 };
            i += 1;
            if i + 5 > b.len() || b[i + 2] != b':' {
                return None;
            }
            let oh = num(i, 2)?;
            let om = num(i + 3, 2)?;
            i += 5;
            off_secs = sign * (oh * 3600 + om * 60);
        } else {
            return None;
        }
    }
    if i < b.len() && !b[i..].iter().all(|c| c.is_ascii_whitespace()) {
        return None;
    }
    let days = days_from_civil(y, m, d);
    Some((days * 86_400 + hh * 3600 + mi * 60 + ss - off_secs) * 1000 + millis)
}

// ---------------------------------------------------------------------------
// 最小 HTTP/1.1 客户端（仅 http）
// ---------------------------------------------------------------------------

fn b64(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((input.len() + 2) / 3 * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(T[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(T[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// 把 `http://host[:port][/prefix]` 拆成 (连接 host, port, prefix, Host 头)。
fn split_http_url(url: &str) -> Result<(String, u16, String, String), String> {
    let u = url.trim();
    let lower = u.to_ascii_lowercase();
    if lower.starts_with("https://") {
        return Err(
            "目前只支持 http:// 的 AdGuard Home 地址（管理界面默认端口 3000；HTTPS 暂未支持）".into(),
        );
    }
    let rest = if lower.starts_with("http://") {
        &u[7..]
    } else if u.contains("://") {
        return Err("地址只支持 http:// 开头".into());
    } else {
        u
    };
    let (hostport, mut prefix) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, String::new()),
    };
    if hostport.is_empty() {
        return Err("AdGuard Home 地址缺少主机名".into());
    }
    let (host, port) = if let Some(i) = hostport.rfind(':') {
        let p: u16 = hostport[i + 1..]
            .parse()
            .map_err(|_| "AdGuard Home 地址端口不是数字".to_string())?;
        (&hostport[..i], p)
    } else {
        (hostport, 80u16)
    };
    if host.starts_with('[') || host.is_empty() {
        return Err("暂不支持 IPv6 / 空主机名，请填 IPv4 或主机名".into());
    }
    while prefix.ends_with('/') {
        prefix.pop();
    }
    let host_header = if port == 80 {
        host.to_string()
    } else {
        format!("{host}:{port}")
    };
    Ok((host.to_string(), port, prefix, host_header))
}

fn decode_chunked(mut data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let Some(nl) = data.windows(2).position(|w| w == b"\r\n") else {
            return Err("chunked 响应格式错误".into());
        };
        let line = std::str::from_utf8(&data[..nl]).map_err(|_| "chunked 长度不是文本".to_string())?;
        let size_hex = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16).map_err(|_| "chunked 长度解析失败".to_string())?;
        data = &data[nl + 2..];
        if size == 0 {
            break;
        }
        if data.len() < size + 2 {
            return Err("chunked 响应被截断".into());
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
    Ok(out)
}

fn http_get_json(
    url: &str,
    path_query: &str,
    username: &str,
    password: &str,
) -> Result<serde_json::Value, String> {
    let (host, port, prefix, host_header) = split_http_url(url)?;
    let addrs = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("解析 AdGuard Home 地址失败：{e}"))?;
    let mut stream = None;
    let mut last_err = String::new();
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(5)) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last_err = e.to_string(),
        }
    }
    let mut stream = stream.ok_or_else(|| format!("连不上 AdGuard Home（{host}:{port}）：{last_err}"))?;
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(5)));
    let mut req = format!(
        "GET {prefix}{path_query} HTTP/1.1\r\nHost: {host_header}\r\nAccept: application/json\r\nConnection: close\r\nUser-Agent: cladm-teach\r\n"
    );
    if !username.is_empty() || !password.is_empty() {
        req.push_str(&format!(
            "Authorization: Basic {}\r\n",
            b64(format!("{username}:{password}").as_bytes())
        ));
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("向 AdGuard Home 发送请求失败：{e}"))?;
    let mut buf = Vec::new();
    stream
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取 AdGuard Home 响应失败：{e}"))?;
    let Some(head_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err("AdGuard Home 响应没有 HTTP 头".into());
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let status_line = head.lines().next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let mut body = buf[head_end + 4..].to_vec();
    let head_lower = head.to_ascii_lowercase();
    if head_lower.contains("transfer-encoding: chunked") {
        body = decode_chunked(&body)?;
    } else if let Some(line) = head_lower.lines().find(|l| l.starts_with("content-length:")) {
        if let Ok(n) = line.split(':').nth(1).unwrap_or("").trim().parse::<usize>() {
            if body.len() > n {
                body.truncate(n);
            }
        }
    }
    if status == 401 || status == 403 {
        return Err(format!(
            "AdGuard Home 拒绝访问（HTTP {status}）：请检查设置里的用户名/密码（管理界面账号）"
        ));
    }
    if status != 200 {
        let snippet: String = String::from_utf8_lossy(&body).chars().take(200).collect();
        return Err(format!("AdGuard Home 返回 HTTP {status}：{snippet}"));
    }
    serde_json::from_slice(&body).map_err(|e| format!("AdGuard Home 响应不是 JSON：{e}"))
}

/// 拉取 AdGuard Home 最近 `limit` 条查询日志 → 规范化成 DnsQuery。
pub fn fetch_queries(
    url: &str,
    username: &str,
    password: &str,
    limit: u32,
) -> Result<Vec<DnsQuery>, String> {
    let limit = limit.clamp(1, 5000);
    let v = http_get_json(
        url,
        &format!("/control/querylog?limit={limit}"),
        username,
        password,
    )?;
    let arr = v.get("data").and_then(|d| d.as_array()).cloned().unwrap_or_default();
    let mut out = Vec::new();
    for it in arr {
        let Some(domain) = it
            .pointer("/question/name")
            .and_then(|s| s.as_str())
            .map(|s| s.trim().trim_end_matches('.').to_ascii_lowercase())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let time_raw = it.get("time").and_then(|s| s.as_str()).unwrap_or("");
        let Some(ts) = parse_rfc3339_ms(time_raw) else {
            continue;
        };
        let qtype = it
            .pointer("/question/type")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_uppercase();
        let client = it
            .get("client")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        out.push(DnsQuery {
            uid: format!("{time_raw}|{client}|{domain}|{qtype}"),
            ts,
            client,
            domain,
            qtype,
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 域名 IDF 排行（复用浏览排行的 IDF 数学：DF 按 client 去重，N = 全部客户端）
// ---------------------------------------------------------------------------

struct Agg {
    clients: HashSet<String>,
    visits: u64,
    last_ts: i64,
}

pub fn dns_idf(store: &Store, since_ms: i64, limit: Option<i64>) -> Result<Vec<DnsIdfItem>> {
    let mut all_clients: HashSet<String> = HashSet::new();
    let mut aggs: HashMap<String, Agg> = HashMap::new();
    store.each_dns_since(0, 1000, |row| {
        let d = row.domain.trim().to_ascii_lowercase();
        if d.is_empty() {
            return;
        }
        all_clients.insert(row.client.clone());
        let e = aggs.entry(d).or_insert_with(|| Agg {
            clients: HashSet::new(),
            visits: 0,
            last_ts: i64::MIN,
        });
        e.visits += 1;
        e.clients.insert(row.client.clone());
        if row.ts > e.last_ts {
            e.last_ts = row.ts;
        }
    })?;
    let n = all_clients.len();
    let mut items: Vec<DnsIdfItem> = aggs
        .into_iter()
        .filter(|(_, a)| a.last_ts >= since_ms)
        .map(|(domain, a)| {
            let df = a.clients.len();
            let idf = damp_idf(smooth_idf(n, df), n);
            // 只有一个粒度（域名）：host_idf = shape_idf = idf → 与浏览排行同一公式
            let score = composite_score(idf, idf, a.visits);
            let mut reasons: Vec<String> = Vec::new();
            if n >= 3 && df == n {
                reasons.push("shared_domain".to_string());
            }
            if n >= 3 && df == 1 {
                reasons.push("rare_domain".to_string());
            }
            if n <= 2 {
                reasons.push("cold_start_small_n".to_string());
            }
            let base = r3(score);
            DnsIdfItem {
                host: domain.clone(),
                url_shape: domain,
                visits: a.visits,
                seats: df,
                host_idf: r3(idf),
                shape_idf: r3(idf),
                score: base,
                base_score: base,
                downweight: 0,
                sample_title: String::new(),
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
    });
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

    #[test]
    fn rfc3339_parsing_handles_z_offset_and_fraction() {
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339_ms("1970-01-01T08:00:00+08:00"), Some(0));
        assert_eq!(parse_rfc3339_ms("1969-12-31T16:00:00-08:00"), Some(0));
        assert_eq!(
            parse_rfc3339_ms("2024-02-29T12:34:56.789123456Z"),
            Some(1_709_210_096_789)
        );
        assert_eq!(parse_rfc3339_ms("bad"), None);
    }

    #[test]
    fn base64_matches_reference() {
        assert_eq!(b64(b"user:pass"), "dXNlcjpwYXNz");
        assert_eq!(b64(b"f"), "Zg==");
        assert_eq!(b64(b"fo"), "Zm8=");
        assert_eq!(b64(b"foo"), "Zm9v");
        assert_eq!(b64(b""), "");
    }

    #[test]
    fn chunked_body_is_decoded() {
        let body = b"4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n";
        assert_eq!(decode_chunked(body).unwrap(), b"Wikipedia");
    }

    #[test]
    fn http_url_split_accepts_prefix_and_port() {
        let (h, p, pre, hh) = split_http_url("http://192.168.1.2:3000/adguard/").unwrap();
        assert_eq!((h.as_str(), p, pre.as_str(), hh.as_str()), ("192.168.1.2", 3000, "/adguard", "192.168.1.2:3000"));
        assert!(split_http_url("https://adguard.lan").is_err());
        assert_eq!(split_http_url("http://adguard.lan").unwrap().1, 80);
    }

    #[test]
    fn dns_idf_uses_all_history_for_scores_and_window_only_filters_rows() {
        let root = std::env::temp_dir().join(format!("cladm-dns-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let s = Store::open(&root).unwrap();
        let rows = vec![
            ("u1".to_string(), 1000i64, "10.0.0.1".to_string(), "old.example".to_string(), "A".to_string()),
            ("u2".to_string(), 9_000_000i64, "10.0.0.2".to_string(), "rare.example".to_string(), "A".to_string()),
            ("u3".to_string(), 9_000_000i64, "10.0.0.3".to_string(), "common.example".to_string(), "A".to_string()),
            ("u4".to_string(), 9_000_001i64, "10.0.0.2".to_string(), "common.example".to_string(), "A".to_string()),
        ];
        assert_eq!(s.insert_dns_queries(&rows).unwrap(), 4);
        // uid 去重：重复同步不会重复计数
        assert_eq!(s.insert_dns_queries(&rows[..1]).unwrap(), 0);
        assert_eq!(s.dns_count().unwrap(), 4);
        let all = dns_idf(&s, i64::MIN, None).unwrap();
        let win = dns_idf(&s, 9_000_000, None).unwrap();
        assert!(win.iter().all(|i| i.host != "old.example"), "老域名不在窗口里，只隐藏行");
        assert_eq!(win.len(), 2);
        let common = win.iter().find(|i| i.host == "common.example").unwrap();
        let common_all = all.iter().find(|i| i.host == "common.example").unwrap();
        assert_eq!(common.score, common_all.score, "分数用全量历史，不随时间筛选变");
        assert_eq!(common.host_idf, common_all.host_idf);
        assert_eq!(common.visits, 2);
        assert_eq!(common.seats, 2, "DF 按客户端去重");
        // N=3（全量 3 个客户端），common df=2 → smooth(3,2)（n>=3 不压）
        assert!((common.host_idf - r3(damp_idf(smooth_idf(3, 2), 3))).abs() < 1e-9);
        let rare = win.iter().find(|i| i.host == "rare.example").unwrap();
        assert!(rare.score > common.score, "稀有域名分数更高");
        // 明细查询：关键词 / 已选域名 OR
        assert_eq!(s.query_dns_queries(0, Some("rare"), &[], 100).unwrap().len(), 1);
        assert_eq!(
            s.query_dns_queries(0, None, &["common.example".to_string()], 100)
                .unwrap()
                .len(),
            2
        );
        let csv = s.export_dns_csv_filtered(0, Some("rare"), &[]).unwrap();
        assert!(csv.starts_with("时间,客户端,域名,类型"), "CSV 表头: {csv}");
        assert!(csv.contains("rare.example") && !csv.contains("common.example"));
        let csv_hosts = s
            .export_dns_csv_filtered(0, None, &["common.example".to_string()])
            .unwrap();
        assert!(csv_hosts.contains("common.example") && !csv_hosts.contains("rare.example"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
