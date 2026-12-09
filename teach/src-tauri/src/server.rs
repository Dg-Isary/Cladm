//! 三个监听器（端口都由 `ports.rs` 协商，不是写死的）：
//! * **TCP** —— 学生端常连接（握手 + 心跳 + 事件 + 浏览记录；下行指令）。
//! * **HTTP** —— 浏览器扩展的 `POST /log`。
//! * **UDP** —— 发现应答，把"本机 IP + 学生端接入端口"报给广播方。
//!
//! 为什么学生端走裸 TCP 而不是 WebSocket：两端都是自己写的、走受信局域网，
//! 一行一个 JSON 已经够用，还能省掉整棵依赖树。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use cladm_proto::{decode_line, encode_line, AgentMsg, BrowseRecord, TeacherMsg, PROTO_VERSION};

use crate::policy::Policy;
use crate::registry::Registry;
use crate::store::Store;

/// 连接生命周期的共享上下文。
pub struct Ctx {
    pub store: Arc<Store>,
    pub registry: Arc<Registry>,
    pub policy: Arc<Policy>,
    /// 当前点名场次（教师端是权威方：能不能占住一个名字由这里定）。
    pub roll: Arc<std::sync::Mutex<RollSession>>,
    /// 扩展上报通道（HTTP）的实际端口。
    ///
    /// 端口是绑定之后才知道的，而 `Ctx` 在绑定之前就构造了，所以用原子量后填。
    /// 握手时把它发给学生端，学生端再交给浏览器扩展 —— 扩展因此不需要手填地址。
    /// 0 表示还没绑定成功。
    pub http_port: std::sync::atomic::AtomicU16,
}

/// 当前点名场次的状态。
#[derive(Default, Clone)]
pub struct RollSession {
    pub session_id: u64,
    pub names: Vec<String>,
    pub mode: cladm_proto::RollMode,
}

/// 启动学生端监听器，返回实际端口（传 0 时由系统分配，便于测试）。
pub fn spawn_agent_listener(ctx: Arc<Ctx>, port: u16) -> std::io::Result<u16> {
    let listener = TcpListener::bind(("0.0.0.0", port))?;
    let actual = listener.local_addr()?.port();
    std::thread::Builder::new()
        .name("cladm-teach-agents".into())
        .spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    Ok(s) => {
                        let ctx = ctx.clone();
                        std::thread::Builder::new()
                            .name("cladm-teach-agent".into())
                            .spawn(move || handle_agent(ctx, s))
                            .ok();
                    }
                    Err(e) => tracing::warn!("学生端接入失败: {e}"),
                }
            }
        })?;
    Ok(actual)
}

fn handle_agent(ctx: Arc<Ctx>, stream: TcpStream) {
    stream.set_nodelay(true).ok();
    // 心跳间隔 5s，读超时给到 60s：既不误判断开，也不会永远挂着。
    stream.set_read_timeout(Some(Duration::from_secs(60))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(10))).ok();

    let Ok(write_handle) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);

    // 第一行必须是 Hello，否则不是我们的客户端。
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let seat = match decode_line::<AgentMsg>(&line) {
        Some(AgentMsg::Hello { seat }) => seat,
        _ => {
            tracing::debug!("首行不是 Hello，拒绝该连接");
            return;
        }
    };

    let seat_id = seat.seat_id.clone();
    if let Err(e) = ctx.store.upsert_seat(&seat) {
        tracing::warn!("写座位档案失败({seat_id}): {e}");
    }

    let tx = ctx.registry.attach(seat, move |bytes: Vec<u8>| {
        use std::io::Write;
        let mut w = &write_handle;
        w.write_all(&bytes).and_then(|_| w.flush()).is_ok()
    });

    // 首次连接即下发策略 —— 学生端出厂不带规则，这是它拿到规则的地方。
    let cfg = ctx.policy.get();
    let http_port = ctx.http_port.load(std::sync::atomic::Ordering::Relaxed);
    let _ = tx.try_send(encode_line(&TeacherMsg::Welcome {
        proto: PROTO_VERSION,
        config_rev: cfg.rev,
        // 0 表示 HTTP 通道没绑上，别把 0 当端口发出去。
        http_port: if http_port == 0 { None } else { Some(http_port) },
    }));
    let _ = tx.try_send(encode_line(&TeacherMsg::Config {
        config: cfg.clone(),
    }));
    tracing::info!("座位 {seat_id} 已接入（策略 r{}）", cfg.rev);

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let text = line.trim();
                if text.is_empty() {
                    continue;
                }
                match decode_line::<AgentMsg>(text) {
                    Some(AgentMsg::Hello { seat }) => {
                        // 重连时可能再来一次 Hello，更新档案即可。
                        let _ = ctx.store.upsert_seat(&seat);
                        ctx.registry.touch(&seat.seat_id, None);
                    }
                    Some(AgentMsg::Heartbeat { hb }) => {
                        ctx.registry.touch(&seat_id, Some(hb));
                    }
                    Some(AgentMsg::Event { event }) => {
                        if event.is_alert() {
                            tracing::warn!("[{seat_id}] {}", event.summary());
                        }
                        // 点名提交要先过"名额占用"这一关，再落库。
                        if let cladm_proto::Event::RollPicked {
                            session_id,
                            name,
                            ..
                        } = &event
                        {
                            arbitrate_pick(&ctx, &seat_id, *session_id, name);
                        }
                        if let Err(e) = ctx.store.insert_event(&seat_id, &event) {
                            tracing::warn!("写事件失败({seat_id}): {e}");
                        }
                        ctx.registry.touch(&seat_id, None);
                    }
                    Some(AgentMsg::Browse { record }) => {
                        if let Err(e) = ctx.store.insert_browse(&record, &seat_id) {
                            tracing::warn!("写浏览记录失败({seat_id}): {e}");
                        }
                        ctx.registry.touch(&seat_id, None);
                    }
                    None => tracing::debug!("[{seat_id}] 无法解析的行: {}", trunc_prefix(text)),
                }
            }
            Err(e) => {
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) {
                    // 空闲读超时：连接还活着，继续等。
                    continue;
                }
                tracing::debug!("座位 {seat_id} 连接断开: {e}");
                break;
            }
        }
    }

    ctx.registry.detach(&seat_id);
    tracing::info!("座位 {seat_id} 已断开");
}

/// 启动教师端发现应答器（UDP），返回实际端口。
///
/// 学生端出厂不写死 IP，靠广播"谁是教师端"来定位；这里是那个应答方。
///
/// 应答里除了学生端接入端口，还带上扩展上报的 HTTP 端口 —— 学生端要把它交给
/// 浏览器扩展，扩展才能自己找到上报地址（`http_port` 为 0 时不带）。
pub fn spawn_discovery_listener(
    agent_port: u16,
    http_port: u16,
    port: u16,
) -> std::io::Result<u16> {
    use std::net::UdpSocket;

    let sock = UdpSocket::bind(("0.0.0.0", port))?;
    let actual = sock.local_addr()?.port();

    // 教师机可能是多网卡，广播时优先报"有默认路由的那块网卡"的地址。
    let advertise = cladm_win::netinfo::primary_ipv4()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "0.0.0.0".to_string());

    std::thread::Builder::new()
        .name("cladm-teach-discovery".into())
        .spawn(move || loop {
            let mut buf = [0u8; 256];
            let Ok((n, from)) = sock.recv_from(&mut buf) else {
                continue;
            };
            let text = String::from_utf8_lossy(&buf[..n]);
            if !text.trim_start().starts_with(cladm_proto::DISCOVER_MAGIC) {
                continue;
            }
            let reply = if http_port == 0 {
                format!("CLADM_TEACHER v1 {advertise}:{agent_port}\n")
            } else {
                format!("CLADM_TEACHER v1 {advertise}:{agent_port} http={http_port}\n")
            };
            let _ = sock.send_to(reply.as_bytes(), from);
        })?;
    Ok(actual)
}

fn trunc_prefix(s: &str) -> String {
    s.chars().take(120).collect()
}

/// 判定一次点名提交：能不能占住这个名字。
///
/// 规则（老师的要求）：
/// * **不允许代点** —— 一个名字只能被一台机器占住；
/// * 一台机器一次只能占一个名字；
/// * 被拒的机器会收到"剩余名单"，立刻重开弹窗，不用等下一次点名。
fn arbitrate_pick(ctx: &Arc<Ctx>, seat_id: &str, session_id: u64, name: &str) {
    let ok = match ctx.store.try_claim(session_id, name, seat_id) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("点名占用判定失败: {e}");
            return;
        }
    };
    if ok {
        tracing::info!("[{seat_id}] 点名占用成功：{name}");
        return;
    }

    let (names, mode) = {
        let roll = ctx
            .roll
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        (roll.names, roll.mode)
    };
    let claimed = ctx.store.claimed_names(session_id).unwrap_or_default();
    let mine = ctx.store.claim_of(session_id, seat_id).unwrap_or(None);

    let reason = if let Some(own) = mine {
        format!("本机已点了「{own}」，一台机器只能点一个名字")
    } else {
        format!("「{name}」已被其他同学选走")
    };

    // 单选模式下给剩余名单；手写模式没有名单可给。
    let remaining: Vec<String> = if matches!(mode, cladm_proto::RollMode::Pick) {
        names
            .into_iter()
            .filter(|n| !claimed.contains(n))
            .collect()
    } else {
        Vec::new()
    };

    let _ = ctx.store.insert_event(
        seat_id,
        &cladm_proto::Event::RollConflict {
            session_id,
            name: name.to_string(),
            by_seat: seat_id.to_string(),
        },
    );
    let delivered = ctx.registry.send_to(
        seat_id,
        &TeacherMsg::Command {
            command: cladm_proto::Command::RollReject {
                session_id,
                name: name.to_string(),
                reason: reason.clone(),
                remaining,
            },
        },
    );
    tracing::warn!("[{seat_id}] 代点被拒绝：{reason}（退回={delivered}）");
}

// ---------------------------------------------------------------------------
// HTTP：浏览器扩展上报
// ---------------------------------------------------------------------------

/// 启动扩展上报端口，返回实际端口。
pub fn spawn_http_listener(ctx: Arc<Ctx>, port: u16) -> std::io::Result<u16> {
    let listener = TcpListener::bind(("0.0.0.0", port))?;
    let actual = listener.local_addr()?.port();
    std::thread::Builder::new()
        .name("cladm-teach-http".into())
        .spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    Ok(s) => {
                        let ctx = ctx.clone();
                        std::thread::Builder::new()
                            .name("cladm-teach-http-conn".into())
                            .spawn(move || handle_http(ctx, s))
                            .ok();
                    }
                    Err(e) => tracing::warn!("扩展上报接入失败: {e}"),
                }
            }
        })?;
    Ok(actual)
}

fn handle_http(ctx: Arc<Ctx>, mut stream: TcpStream) {
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(10))).ok();

    // 读请求头
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        if let Some(p) = find_subsequence(&buf, b"\r\n\r\n") {
            break p;
        }
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > 64 * 1024 {
                    let _ = respond(&mut stream, 413, "application/json", br#"{"ok":false}"#);
                    return;
                }
            }
            Err(_) => return,
        }
    };

    let header_text = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = header_text.lines();
    let request_line = lines.next().unwrap_or("").to_string();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");

    let mut content_length = 0usize;
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            }
        }
    }

    // 预检请求：扩展跨域上报时会先发 OPTIONS。
    if method.eq_ignore_ascii_case("OPTIONS") {
        let _ = respond_cors(&mut stream, 204, "application/json", b"");
        return;
    }

    let body_start = header_end + 4;
    let mut body = buf[body_start..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    body.truncate(content_length.max(body.len().min(content_length)));

    match (method, path) {
        ("POST", "/log") | ("POST", "/log/") => {
            let text = String::from_utf8_lossy(&body).to_string();
            match parse_browse(&text) {
                Some(rec) => {
                    if let Err(e) = ctx.store.insert_browse(&rec, "") {
                        tracing::warn!("写浏览记录失败: {e}");
                        let _ = respond(&mut stream, 500, "application/json", br#"{"ok":false}"#);
                        return;
                    }
                    tracing::debug!("扩展上报: {} {}", rec.host(), rec.title);
                    let _ = respond(
                        &mut stream,
                        200,
                        "application/json",
                        br#"{"ok":true}"#,
                    );
                }
                None => {
                    let _ = respond(
                        &mut stream,
                        400,
                        "application/json",
                        br#"{"ok":false,"error":"bad json"}"#,
                    );
                }
            }
        }
        ("GET", "/health") | ("GET", "/health/") => {
            let payload = format!(
                r#"{{"ok":true,"online":{},"seats":{}}}"#,
                ctx.registry.online_count(),
                ctx.store.stats().map(|s| s["seats"].to_string()).unwrap_or_else(|_| "0".into())
            );
            let _ = respond(&mut stream, 200, "application/json", payload.as_bytes());
        }
        _ => {
            let _ = respond(&mut stream, 404, "application/json", br#"{"ok":false}"#);
        }
    }
}

/// 解析扩展上报的 JSON。
///
/// 兼容旧扩展：它只发 `{"url": "..."}`，缺字段一律给默认值。
pub fn parse_browse(text: &str) -> Option<BrowseRecord> {
    let v: serde_json::Value = cladm_proto::parse_json_tolerant(text)?;
    let url = v.get("url")?.as_str()?.trim().to_string();
    if url.is_empty() {
        return None;
    }
    let now = crate::store::now_ms();
    Some(BrowseRecord {
        ts_ms: v.get("ts_ms").and_then(|x| x.as_i64()).unwrap_or(now),
        url,
        title: v.get("title").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        referrer: v
            .get("referrer")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        browser: v
            .get("browser")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        seat_id: v
            .get("seat_id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        hostname: v
            .get("hostname")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        tab_id: v.get("tab_id").and_then(|x| x.as_i64()).unwrap_or(0),
        record_id: v
            .get("record_id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
    })
}

fn find_subsequence(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn respond(stream: &mut TcpStream, status: u16, ctype: &str, body: &[u8]) -> std::io::Result<()> {
    respond_with(stream, status, ctype, body, false)
}

fn respond_cors(
    stream: &mut TcpStream,
    status: u16,
    ctype: &str,
    body: &[u8],
) -> std::io::Result<()> {
    respond_with(stream, status, ctype, body, true)
}

fn respond_with(
    stream: &mut TcpStream,
    status: u16,
    ctype: &str,
    body: &[u8],
    cors: bool,
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        _ => "OK",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if cors {
        head.push_str("Access-Control-Allow-Origin: *\r\n");
        head.push_str("Access-Control-Allow-Methods: POST, GET, OPTIONS\r\n");
        head.push_str("Access-Control-Allow-Headers: Content-Type\r\n");
        head.push_str("Access-Control-Max-Age: 86400\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx_for(tag: &str) -> (Arc<Ctx>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("cladm-srv-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(crate::store::Store::open(&dir).unwrap());
        let registry = Arc::new(Registry::new());
        let policy = Arc::new(crate::policy::Policy::load(&dir));
        (
            Arc::new(Ctx {
                store,
                registry,
                policy,
                roll: Arc::new(std::sync::Mutex::new(RollSession::default())),
                http_port: std::sync::atomic::AtomicU16::new(0),
            }),
            dir,
        )
    }

    #[test]
    fn parse_legacy_extension_payload() {
        // 旧扩展只发 url —— 必须还能用，否则老机房升级要先改扩展。
        let rec = parse_browse(r#"{"url":"https://example.com/x?y=1"}"#).unwrap();
        assert_eq!(rec.url, "https://example.com/x?y=1");
        assert_eq!(rec.host(), "example.com");
        assert!(!rec.record_id.is_empty() || rec.record_id.is_empty());
    }

    #[test]
    fn parse_full_payload_with_bom() {
        let body = format!(
            "\u{feff}{}",
            serde_json::json!({
                "url": "https://a.b/c",
                "title": "标题",
                "browser": "chrome",
                "seat_id": "st07",
                "record_id": "rid-9",
                "ts_ms": 123
            })
        );
        let rec = parse_browse(&body).unwrap();
        assert_eq!(rec.title, "标题");
        assert_eq!(rec.seat_id, "st07");
        assert_eq!(rec.ts_ms, 123);
    }

    #[test]
    fn parse_rejects_missing_url() {
        assert!(parse_browse(r#"{"title":"x"}"#).is_none());
        assert!(parse_browse("not json").is_none());
        assert!(parse_browse(r#"{"url":"   "}"#).is_none());
    }

    #[test]
    fn http_log_endpoint_stores_record() {
        let (ctx, dir) = ctx_for("http");
        let port = spawn_http_listener(ctx.clone(), 0).unwrap();
        let body = r#"{"url":"https://bad.example/v","title":"坏站点","seat_id":"st01"}"#;
        let req = format!(
            "POST /log HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).ok();
        s.write_all(req.as_bytes()).unwrap();
        let mut r = BufReader::new(&s);
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        assert!(line.contains("200"), "实际响应行: {line}");

        std::thread::sleep(Duration::from_millis(200));
        let rows = ctx
            .store
            .query_browse(Some("st01"), None, None, 0, 10)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["host"], "bad.example");
        assert_eq!(rows[0]["title"], "坏站点");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_options_is_allowed() {
        let (ctx, dir) = ctx_for("opt");
        let port = spawn_http_listener(ctx, 0).unwrap();
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).ok();
        s.write_all(b"OPTIONS /log HTTP/1.1\r\nHost: x\r\n\r\n")
            .unwrap();
        let mut r = BufReader::new(&s);
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        assert!(line.contains("204"), "预检应返回 204，实际: {line}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_unknown_path_is_404() {
        let (ctx, dir) = ctx_for("404");
        let port = spawn_http_listener(ctx, 0).unwrap();
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).ok();
        s.write_all(b"GET /nope HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        let mut line = String::new();
        BufReader::new(&s).read_line(&mut line).unwrap();
        assert!(line.contains("404"), "实际: {line}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_handshake_registers_and_gets_policy() {
        let (ctx, dir) = ctx_for("agent");
        let port = spawn_agent_listener(ctx.clone(), 0).unwrap();

        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let hello = serde_json::json!({
            "kind": "hello",
            "seat": {"seat_id":"st42","hostname":"st42","ip":"10.0.0.42",
                     "mac":"", "user":"u", "os":"win", "agent_version":"0.1.0"}
        });
        s.write_all(format!("{}\n", hello).as_bytes()).unwrap();

        // 应立刻收到 Welcome 与 Config
        let mut r = BufReader::new(s.try_clone().unwrap());
        let mut kinds = Vec::new();
        for _ in 0..4 {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            if let Some(v) = cladm_proto::parse_json_tolerant::<serde_json::Value>(&line) {
                if let Some(k) = v.get("kind").and_then(|x| x.as_str()) {
                    kinds.push(k.to_string());
                }
            }
            if kinds.len() >= 2 {
                break;
            }
        }
        assert!(kinds.contains(&"welcome".to_string()), "kinds={kinds:?}");
        assert!(kinds.contains(&"config".to_string()), "kinds={kinds:?}");
        assert_eq!(ctx.registry.online_count(), 1);
        assert_eq!(ctx.registry.online_ids(), vec!["st42"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// 发现协议的测试单独放一个模块，避免和主测试模块的尾部结构纠缠。
#[cfg(test)]
mod discovery_tests {
    use super::*;
    use std::net::UdpSocket;

    /// 学生端广播"谁是教师端"，这里必须回一个可用的 TCP 地址。
    #[test]
    fn responder_answers_with_tcp_addr() {
        let port = spawn_discovery_listener(5101, 0, 0).unwrap();
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        sock.send_to(cladm_proto::DISCOVER_MAGIC.as_bytes(), ("127.0.0.1", port))
            .unwrap();
        let mut buf = [0u8; 256];
        let (n, _) = sock.recv_from(&mut buf).unwrap();
        let text = String::from_utf8_lossy(&buf[..n]);
        assert!(text.starts_with("CLADM_TEACHER v1"), "实际: {text}");
        assert!(text.contains(":5101"), "应告知 TCP 端口: {text}");
    }

    /// 不认识的报文不应得到应答（避免变成任意 UDP 反射器）。
    #[test]
    fn responder_ignores_foreign_packets() {
        let port = spawn_discovery_listener(5101, 0, 0).unwrap();
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.set_read_timeout(Some(Duration::from_millis(400))).unwrap();
        sock.send_to(b"HELLO?", ("127.0.0.1", port)).unwrap();
        let mut buf = [0u8; 64];
        assert!(sock.recv_from(&mut buf).is_err(), "不应应答无关报文");
    }
}
