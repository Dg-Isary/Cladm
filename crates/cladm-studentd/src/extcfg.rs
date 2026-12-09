//! 给浏览器扩展的本地配置端点。
//!
//! 目的：让扩展**不需要手填教师端地址**。
//!
//! 为什么需要它：教师端的上报端口是协商出来的（每台机器、每次启动都可能不同），
//! 让老师手填进扩展既容易错又难维护。这里由服务在 `127.0.0.1` 上起一个极小的
//! HTTP 服务，扩展启动后轮询它，拿到：
//!
//! * `server`  —— 该往哪上报（`http://<教师机>:<端口>/log`），未知时为空串；
//! * `seat_id` —— 本机机号（比扩展自己猜主机名可靠）；
//! * `enabled` —— 现在能不能上报。
//!
//! 只绑回环地址，局域网里别的机器碰不到它。

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use crate::hub::Hub;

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

/// 扩展拿到的配置体。
pub fn config_json(hub: &Hub) -> String {
    let server = hub.teacher_report_url().unwrap_or_default();
    let seat = hub.seat_info().seat_id;
    let enabled = !server.is_empty();
    // 手写 JSON：字段少，且不想为它引入新的序列化依赖路径。
    format!(
        "{{\"server\":{},\"seat_id\":{},\"enabled\":{}}}",
        json_str(&server),
        json_str(&seat),
        if enabled { "true" } else { "false" }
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

fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: *\r\nAccess-Control-Allow-Methods: GET, OPTIONS\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

fn handle(hub: &Hub, stream: TcpStream) {
    // 扩展只用 GET/OPTIONS；读超时防止一个卡住的连接拖住整个循环。
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let Ok(mut reader) = stream.try_clone().map(BufReader::new) else {
        return;
    };
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    // 路径后面可能带查询串，截掉再比。
    let path = path.split('?').next().unwrap_or(path);
    tracing::debug!("扩展配置端点收到 {method} {path}");

    let mut out = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    match method {
        // 预检：扩展跨域请求前可能先发 OPTIONS。
        "OPTIONS" => respond(&mut out, "204 No Content", ""),
        "GET" if path == cladm_proto::EXT_CONFIG_PATH || path == "/ext-config" => {
            let body = config_json(hub);
            // 记 INFO：这条是"扩展确实来取过配置"的唯一证据，排查时很关键。
            // 频率很低（扩展每分钟一次），不会刷屏。
            tracing::info!("扩展已取配置：{body}");
            respond(&mut out, "200 OK", &body);
        }
        _ => respond(&mut out, "404 Not Found", "{\"error\":\"not found\"}"),
    }
}

/// 起配置端点线程。绑不上端口时只记一条日志 —— 没有它扩展会保持静默，
/// 不影响服务本体的任何监控功能。
pub fn run(hub: Arc<Hub>) {
    let Some(listener) = bind_loopback() else {
        tracing::warn!(
            "扩展配置端点没绑上（127.0.0.1:{:?}~{:?} 全被占用），浏览器扩展将无法自动获取上报地址",
            cladm_proto::EXT_CONFIG_PORT_RANGE.0,
            cladm_proto::EXT_CONFIG_PORT_RANGE.1
        );
        return;
    };
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
    tracing::info!("扩展配置端点： http://127.0.0.1:{port}{}", cladm_proto::EXT_CONFIG_PATH);

    while !hub.stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => handle(&hub, stream),
            Err(e) => {
                tracing::debug!("扩展配置端点 accept 失败: {e}");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
