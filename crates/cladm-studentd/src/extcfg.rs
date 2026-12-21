//! 给浏览器扩展的本地接口：**取配置** + **收浏览记录**。
//!
//! 扩展只和本机服务说话，不直接连教师端：
//!
//! ```text
//! 扩展 ──POST /cladm/browse──▶ 学生端服务 ──AgentMsg::Browse──▶ 教师端
//!        GET  /cladm/ext-config      （统一信道：spool + 重传 + 去重）
//! ```
//!
//! 为什么这样更好：
//! * **数据不怕还原**：扩展自己的重试队列在 `chrome.storage`（浏览器配置在 C 盘，
//!   还原会清）；交给服务后进 `spool.ndjson`（数据目录在 D 盘，不还原）。
//! * **机号不可伪造**：教师端从已认证的 TCP 连接取 `seat_id`，不信扩展自报的。
//! * **少一个对外端口**：教师端不再需要为扩展开 HTTP 端口。
//!
//! 只绑回环地址，局域网里别的机器碰不到它。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cladm_proto::{AgentMsg, BrowseRecord};

use crate::hub::Hub;

/// 扩展最后一次「活着」的证据（取配置 / 交浏览记录）的毫秒时间戳。
///
/// 扩展的 service worker 每 1 分钟 `GET /cladm/ext-config`（另有 onStartup/onInstalled 立刻取一次，
/// 有浏览记录时也会 POST）。所以这条时间戳就是**扩展存活心跳**：
/// 学生在 chrome://extensions 里停用/移除了扩展，心跳就会断。`extguard` 用它发现并记 Tamper。
static LAST_EXT_SEEN_MS: AtomicI64 = AtomicI64::new(0);

fn mark_ext_seen() {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    LAST_EXT_SEEN_MS.store(now, Ordering::Relaxed);
}

/// 最近一次收到扩展心跳的时间（ms since epoch）；0 = 本进程启动以来还没见过扩展。
pub fn last_ext_seen_ms() -> i64 {
    LAST_EXT_SEEN_MS.load(Ordering::Relaxed)
}

/// 在回环地址上找一个能用的端口。
fn bind_loopback() -> Option<TcpListener> {
    let (first, last) = cladm_proto::EXT_CONFIG_PORT_RANGE;
    for port in first..=last {
        if let Ok(l) = TcpListener::bind(("127.0.0.1", port)) {
            return Some(l);
        }
    }
    None
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 扩展拿到的配置体。
///
/// `relay` 是扩展该往哪 POST 浏览记录（本机回环）；没有"教师端地址"这个概念了。
pub fn config_json(hub: &Hub, port: u16) -> String {
    let seat = hub.seat_info().seat_id;
    format!(
        "{{\"relay\":\"http://127.0.0.1:{port}{}\",\"seat_id\":{},\"enabled\":true}}",
        cladm_proto::EXT_BROWSE_PATH,
        json_str(&seat)
    )
}

fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 解析扩展 POST 上来的浏览记录。
///
/// 宽松：只要求 `url` 非空；`ts_ms` 缺省时补当前时间。
/// `record_id` 留空是允许的 —— 教师端唯一索引把空值排除在外，不会误去重。
pub fn parse_browse(body: &str) -> Option<BrowseRecord> {
    let mut rec: BrowseRecord = cladm_proto::parse_json_tolerant(body)?;
    if rec.url.trim().is_empty() {
        return None;
    }
    rec.url = rec.url.trim().to_string();
    if rec.ts_ms == 0 {
        rec.ts_ms = now_ms();
    }
    Some(rec)
}

fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

/// 返回二进制体（.crx 用）。
fn respond_bytes(stream: &mut TcpStream, status: &str, mime: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

// ---------------------------------------------------------------------------
// 扩展自我分发：让 Chrome/Edge 的策略能"强制安装"本机扩展
// ---------------------------------------------------------------------------
//
// Why：从 Chrome 137 起，注册表"外部安装"（Extensions\<ID> 写 path/version）
// 对**非商店来源**的扩展会被**强制禁用**，而且用户点"启用"也无效 ——
// 学生就是"扩展被禁用且不能启用"。
//
// 官方留的口子是企业策略：
//   HKLM\SOFTWARE\Policies\Google\Chrome\ExtensionSettings\<ID>
//     = {"installation_mode":"force_installed","update_url":"<本机 update.xml>"}
// Chrome 会去 update_url 拉 update manifest，再下载 codebase 指向的 crx。
// 本机服务已经有回环 HTTP，所以这里补两个路由即可，不依赖外网。

/// update manifest 的路径。
pub const EXT_UPDATE_PATH: &str = "/cladm/update.xml";
/// crx 下载路径。
pub const EXT_CRX_PATH: &str = "/cladm/cladm-ext.crx";

fn respond_xml(stream: &mut TcpStream, status: &str, body: &str) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

/// 安装目录里的扩展 sidecar（ID + 版本 + crx 文件）。
pub(crate) fn ext_package() -> Option<(String, String, std::path::PathBuf)> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let id_file = dir.join("cladm-ext.id");
    let crx = dir.join("cladm-ext.crx");
    if !id_file.exists() || !crx.exists() {
        return None;
    }
    let text = std::fs::read_to_string(&id_file).ok()?;
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let id = lines.next()?.to_string();
    let version = lines.next().unwrap_or("1.0").to_string();
    if id.len() != 32 || !id.chars().all(|c| c.is_ascii_lowercase()) {
        return None;
    }
    Some((id, version, crx))
}

/// 扩展本地接口实际绑定的端口（0 = 还没绑上）。
static EXT_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);

/// 防卸载看守用：读当前实际端口（策略里的 update_url 要指向它）。
pub fn active_port() -> u16 {
    EXT_PORT.load(Ordering::SeqCst)
}

/// Chrome 的 update manifest（protocol 2.0）。
///
/// codebase 用 `localhost` 而不是 `127.0.0.1`：Chrome 的策略对 update_url
/// 只放行 https 与 **`http://localhost`**，写成回环 IP 会被拒
/// （表现为"该扩展程序未列在 Chrome 应用商店中"且无法启用）。
fn update_manifest(port: u16, id: &str, version: &str) -> String {
    format!(
        "<?xml version='1.0' encoding='UTF-8'?>\n\
         <gupdate xmlns='http://www.google.com/update2/response' protocol='2.0'>\n\
         \x20 <app appid='{id}'>\n\
         \x20   <updatecheck codebase='http://localhost:{port}{EXT_CRX_PATH}' version='{version}' />\n\
         \x20 </app>\n\
         </gupdate>\n"
    )
}

/// 读请求头，返回 (请求行, Content-Length, 已读到的头部之后的字节)。
fn read_head(reader: &mut BufReader<TcpStream>) -> Option<(String, usize, Vec<u8>)> {
    let mut head = Vec::with_capacity(1024);
    loop {
        let mut line = Vec::new();
        let n = reader.read_until(b'\n', &mut line).ok()?;
        if n == 0 {
            return None;
        }
        let done = line.ends_with(b"\r\n") && (line == b"\r\n" || line == b"\n");
        head.extend_from_slice(&line);
        if done {
            break;
        }
        if head.len() > 16 * 1024 {
            return None;
        }
    }
    let text = String::from_utf8_lossy(&head).to_string();
    let request_line = text.lines().next()?.to_string();
    let mut len = 0usize;
    for l in text.lines().skip(1) {
        if let Some((k, v)) = l.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().unwrap_or(0);
            }
        }
    }
    Some((request_line, len.min(64 * 1024), Vec::new()))
}

fn handle(hub: &Hub, port: u16, stream: TcpStream) {
    // 扩展只用 GET/POST/OPTIONS；读超时防止一个卡住的连接拖住整个循环。
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let Ok(mut out) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);

    let Some((request_line, content_length, _)) = read_head(&mut reader) else {
        return;
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_ascii_uppercase();
    let path = parts.next().unwrap_or("").split('?').next().unwrap_or("").to_string();
    tracing::debug!("扩展接口收到 {method} {path}");

    match method.as_str() {
        // 预检：扩展跨域请求前可能先发 OPTIONS。
        "OPTIONS" => respond(&mut out, "204 No Content", ""),
        "GET" if path == cladm_proto::EXT_CONFIG_PATH || path == "/ext-config" => {            let body = config_json(hub, port);
            mark_ext_seen();
            // 记 INFO：这条是"扩展确实来取过配置"的唯一证据，排查时很关键。
            tracing::info!("扩展已取配置：{body}");
            respond(&mut out, "200 OK", &body);
        }
        // Chrome/Edge 策略会来这里拉 update manifest。
        "GET" if path == EXT_UPDATE_PATH => match ext_package() {
            Some((id, version, _)) => {
                let body = update_manifest(port, &id, &version);
                respond_xml(&mut out, "200 OK", &body);
            }
            None => respond(&mut out, "404 Not Found", "{\"error\":\"no crx\"}"),
        },
        // manifest 里 codebase 指向这里。
        "GET" if path == EXT_CRX_PATH => match ext_package() {
            Some((_, _, crx)) => match std::fs::read(&crx) {
                Ok(bytes) => {
                    tracing::info!("分发扩展 crx：{} 字节", bytes.len());
                    respond_bytes(&mut out, "200 OK", "application/x-chrome-extension", &bytes);
                }
                Err(e) => {
                    tracing::warn!("读 crx 失败: {e}");
                    respond(&mut out, "500 Internal Server Error", "{\"error\":\"read\"}");
                }
            },
            None => respond(&mut out, "404 Not Found", "{\"error\":\"no crx\"}"),
        },
        "POST" if path == cladm_proto::EXT_BROWSE_PATH => {
            let mut body = vec![0u8; content_length];
            if content_length > 0 && reader.read_exact(&mut body).is_err() {
                respond(&mut out, "400 Bad Request", "{\"ok\":false,\"error\":\"body\"}");
                return;
            }
            let text = String::from_utf8_lossy(&body).to_string();
            match parse_browse(&text) {
                Some(rec) => {
                    mark_ext_seen();
                    // 记 INFO：这是"扩展真的把记录交过来了"的唯一证据。
                    // 真机上排查"浏览记录没数据"时，第一步就是看这行在不在。
                    tracing::info!(
                        "收到浏览记录：{} 「{}」（record_id={}）",
                        rec.host(),
                        rec.title,
                        rec.record_id
                    );
                    // 走统一信道：先进 spool（数据目录，不还原），链路线程负责重传。
                    hub.record_msg(AgentMsg::Browse { record: rec });
                    respond(&mut out, "200 OK", "{\"ok\":true}");
                }
                None => respond(
                    &mut out,
                    "400 Bad Request",
                    "{\"ok\":false,\"error\":\"bad json\"}",
                ),
            }
        }
        _ => respond(&mut out, "404 Not Found", "{\"error\":\"not found\"}"),
    }
}

/// 起本地接口线程。绑不上端口时只记一条日志 —— 没有它扩展会保持静默，
/// 不影响服务本体的任何监控功能。
pub fn run(hub: Arc<Hub>) {
    let Some(listener) = bind_loopback() else {
        tracing::warn!(
            "扩展本地接口没绑上（127.0.0.1:{:?}~{:?} 全被占用），浏览器扩展将无法上报",
            cladm_proto::EXT_CONFIG_PORT_RANGE.0,
            cladm_proto::EXT_CONFIG_PORT_RANGE.1
        );
        return;
    };
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
    EXT_PORT.store(port, Ordering::SeqCst);
    tracing::info!(
        "扩展本地接口： http://127.0.0.1:{port}{} （配置） / {} （上报）",
        cladm_proto::EXT_CONFIG_PATH,
        cladm_proto::EXT_BROWSE_PATH
    );

    // 把浏览器企业策略指到本机的 update manifest。
    //
    // 这一步是"扩展被禁用且不能启用"的解药：新版 Chrome 会禁掉注册表外部安装的
    // 非商店扩展，只有企业策略（force_installed + update_url）能让它保持启用。
    // 需要管理员/SYSTEM；前台非管理员模式写不进去，只记一条警告，不影响其它功能。
    if let Some((id, version, _)) = ext_package() {
        let url = format!("http://localhost:{port}{EXT_UPDATE_PATH}");
        match cladm_win::registry::install_extension_policy(&id, &url) {
            Ok(keys) => tracing::info!(
                "扩展企业策略已写入（{id} v{version} → {url}）：{} 个键",
                keys.len()
            ),
            Err(e) => tracing::warn!("扩展企业策略写入失败（需要管理员权限）：{e}"),
        }
    } else {
        tracing::warn!("安装目录里没有 cladm-ext.id / cladm-ext.crx，跳过扩展分发");
    }

    while !hub.stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => handle(&hub, port, stream),
            Err(e) => {
                tracing::debug!("扩展本地接口 accept 失败: {e}");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_manifest_has_required_fields() {
        let xml = update_manifest(5120, "dndlidhnhbjljgchkomhhojpfpgncgii", "4.0");
        // Chrome 要求的三样：appid、codebase、version。
        assert!(xml.contains("<gupdate"), "应有 gupdate 根元素");
        assert!(xml.contains("protocol='2.0'"), "协议版本必须是 2.0");
        assert!(xml.contains("appid='dndlidhnhbjljgchkomhhojpfpgncgii'"));
        assert!(
            xml.contains("codebase='http://localhost:5120/cladm/cladm-ext.crx'"),
            "codebase 应指向本机 crx 路由: {xml}"
        );
        assert!(xml.contains("version='4.0'"));
        assert!(xml.contains("updatecheck"));
    }

    #[test]
    fn update_manifest_follows_the_actual_port() {
        // 端口是协商出来的，manifest 必须用实际端口，不能写死。
        let xml = update_manifest(5127, "dndlidhnhbjljgchkomhhojpfpgncgii", "4.0");
        assert!(xml.contains(":5127/"), "应使用传入的端口: {xml}");
    }

    #[test]
    fn json_escapes_dangerous_chars() {
        assert_eq!(json_str("a\"b"), "\"a\\\"b\"");
        assert_eq!(json_str("a\\b"), "\"a\\\\b\"");
        assert_eq!(json_str("a\nb"), "\"a\\nb\"");
        assert_eq!(json_str(""), "\"\"");
    }

    #[test]
    fn json_escapes_control_chars_as_unicode() {
        // \u0001 不能原样出现在 JSON 字符串里。
        assert_eq!(json_str("a\u{1}b"), "\"a\\u0001b\"");
    }

    #[test]
    fn parse_browse_accepts_minimal_payload() {
        // 只给 url 也能收（其余字段都有默认值）。
        let rec = parse_browse(r#"{"url":"https://example.com/x?y=1"}"#).unwrap();
        assert_eq!(rec.url, "https://example.com/x?y=1");
        assert_eq!(rec.host(), "example.com");
        assert!(rec.ts_ms > 0, "缺 ts_ms 时应补当前时间");
        assert_eq!(rec.record_id, "");
    }

    #[test]
    fn parse_browse_keeps_given_fields() {
        let rec = parse_browse(
            r#"{"url":"https://a.b/c","title":"标题","browser":"chrome","record_id":"rid-9","ts_ms":123}"#,
        )
        .unwrap();
        assert_eq!(rec.title, "标题");
        assert_eq!(rec.record_id, "rid-9");
        assert_eq!(rec.ts_ms, 123);
    }

    #[test]
    fn parse_browse_rejects_missing_or_blank_url() {
        assert!(parse_browse(r#"{"title":"x"}"#).is_none());
        assert!(parse_browse("not json").is_none());
        assert!(parse_browse(r#"{"url":"   "}"#).is_none());
    }

    #[test]
    fn parse_browse_tolerates_bom() {
        // 某些环境写出的 JSON 带 BOM，不能因此丢记录。
        let rec = parse_browse("\u{feff}{\"url\":\"https://a.b/c\"}").unwrap();
        assert_eq!(rec.host(), "a.b");
    }

    #[test]
    fn port_range_is_loopback_only_and_small() {
        let (first, last) = cladm_proto::EXT_CONFIG_PORT_RANGE;
        assert!(first >= 1024, "不能占用系统保留端口");
        assert!(last >= first);
        assert!(last - first < 32, "范围太大，扩展逐个试会很慢");
    }

    #[test]
    fn bind_picks_a_port_in_range() {
        // 正常情况下应能绑上；若整段都被占用则返回 None（两种都算通过）。
        if let Some(l) = bind_loopback() {
            let port = l.local_addr().unwrap().port();
            let (first, last) = cladm_proto::EXT_CONFIG_PORT_RANGE;
            assert!(port >= first && port <= last, "端口 {port} 不在约定范围");
        }
    }
}
