//! 教师端发现：不写死 IP，靠 UDP 广播问"谁是教师端"。
//!
//! 为什么用广播而不是写死地址：机房换网段、换教师机、克隆镜像时，
//! 写死的 IP 会让整批机器静默失联。广播发现让"学生端指向谁"变成一个
//! 运行时可回答的问题，而不是安装时的常量。
//!
//! 兜底顺序：
//! 1. 配置里显式写了 `teacher_addr`（老师手工指定）→ 直接用；
//! 2. 广播发现（本网段可见即可）；
//! 3. 都没结果 → 休眠后重试，不影响本机其它监控功能。

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Mutex;
use std::time::Duration;


/// 请求报文：简单文本，便于用 `nc` 或抓包排查。
pub const MAGIC: &str = cladm_proto::DISCOVER_MAGIC;

/// 单次发现的默认超时。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(900);

static CACHE: Mutex<Option<String>> = Mutex::new(None);
/// 最近一次应答里带的扩展上报端口（`http=NNNN`）。
static HTTP_CACHE: Mutex<Option<u16>> = Mutex::new(None);

/// 已经发现过的地址（同一进程内复用，避免每轮重连都广播）。
pub fn cached() -> Option<String> {
    CACHE.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// 最近一次发现到的**扩展上报端口**。
///
/// 扩展要往教师的 HTTP 通道上报，而发现应答里现在带着这个端口；
/// 学生端把它交给浏览器扩展，扩展就完全不需要手填地址。
pub fn cached_http() -> Option<u16> {
    *HTTP_CACHE.lock().unwrap_or_else(|p| p.into_inner())
}

pub fn remember(addr: &str) {
    *CACHE.lock().unwrap_or_else(|p| p.into_inner()) = Some(addr.to_string());
}

fn remember_http(port: Option<u16>) {
    if port.is_some() {
        *HTTP_CACHE.lock().unwrap_or_else(|p| p.into_inner()) = port;
    }
}

pub fn clear() {
    *CACHE.lock().unwrap_or_else(|p| p.into_inner()) = None;
    *HTTP_CACHE.lock().unwrap_or_else(|p| p.into_inner()) = None;
}

/// 向一组目标发查询，返回第一个应答里的教师端地址。
///
/// 单独暴露出来是为了可测试：单播到 127.0.0.1 就能验证协议，
/// 不必依赖真实广播能否穿过虚拟网卡。
pub fn find_at(targets: &[SocketAddr], timeout: Duration) -> Option<String> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.set_broadcast(true).ok()?;
    sock.set_read_timeout(Some(timeout)).ok()?;
    for t in targets {
        let _ = sock.send_to(MAGIC.as_bytes(), t);
    }

    let mut buf = [0u8; 256];
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let left = deadline.checked_duration_since(std::time::Instant::now())?;
        if left.is_zero() {
            return None;
        }
        sock.set_read_timeout(Some(left)).ok()?;
        let Ok((n, from)) = sock.recv_from(&mut buf) else {
            return None;
        };
        if let Some((mut addr, http)) = parse_reply_full(&buf[..n]) {
            remember_http(http);
            // 教师端可能不知道自己的地址（多网卡/虚拟网卡），此时用报文源地址。
            if addr.starts_with("0.0.0.0:") {
                let port = addr.rsplit(':').next().unwrap_or("5101");
                addr = format!("{}:{port}", from.ip());
            }
            return Some(addr);
        }
        // 不是我们的应答，继续等。
    }
}

/// 解析教师端应答：`CLADM_TEACHER v1 192.168.1.5:5101 [http=2198]`
///
/// 只返回学生端接入地址（保持旧签名不变）；`http=` 由 [`parse_reply_full`] 负责。
pub fn parse_reply(bytes: &[u8]) -> Option<String> {
    parse_reply_full(bytes).map(|(addr, _)| addr)
}

/// 同 [`parse_reply`]，但同时返回扩展上报端口。
///
/// `http=` 是后加的字段：旧教师端不带它，这时返回 `None`，
/// 学生端会退化成"等握手时再问"（`Welcome` 里也带这个端口）。
pub fn parse_reply_full(bytes: &[u8]) -> Option<(String, Option<u16>)> {
    let text = String::from_utf8_lossy(bytes);
    let line = text.lines().next()?.trim();
    let mut parts = line.split_whitespace();
    if parts.next()? != "CLADM_TEACHER" {
        return None;
    }
    let _version = parts.next()?;
    let addr = parts.next()?.trim();
    if addr.is_empty() || !addr.contains(':') {
        return None;
    }
    let mut http = None;
    for extra in parts {
        if let Some(v) = extra.strip_prefix("http=") {
            if let Ok(p) = v.trim().parse::<u16>() {
                if p != 0 {
                    http = Some(p);
                }
            }
        }
    }
    Some((addr.to_string(), http))
}

/// 广播发现一次（同时发定向广播与受限广播）。
pub fn find_once(timeout: Duration) -> Option<String> {
    find_once_verbose(timeout).0
}

/// 同 `find_once`，但**把所有应答都带回来**。
///
/// 为什么要收集全部：同网段出现两个"教师端"应答，通常意味着有机器在冒充。
/// 这属于"只记录不判定"的可疑信号 —— 多网卡、老师临时换机、配置写错
/// 都会产生同样的现象，机器不下结论，交给老师看。
pub fn find_once_verbose(timeout: Duration) -> (Option<String>, Vec<String>) {
    // 教师端从一段候选端口里挑会合点，所以这里把整段都探一遍，
    // 而不是假定某一个固定端口。
    let (first, last) = cladm_proto::DISCOVER_PORT_RANGE;
    let mut targets: Vec<SocketAddr> = Vec::new();
    let mut subnet: Option<Ipv4Addr> = None;
    if let Some(ip) = crate::netinfo::primary_ipv4() {
        let mut o = ip.octets();
        o[3] = 255;
        subnet = Some(Ipv4Addr::from(o));
    }
    for port in first..=last {
        targets.push(SocketAddr::from((Ipv4Addr::BROADCAST, port)));
        if let Some(sn) = subnet {
            targets.push(SocketAddr::from((sn, port)));
        }
    }

    let answers = find_all_at(&targets, timeout);
    let chosen = answers.first().cloned();
    if let Some(a) = &chosen {
        remember(a);
        tracing::info!("广播发现教师端：{a}");
    }
    (chosen, answers)
}

/// 收集超时窗口内所有不同的应答地址（去重、保持到达顺序）。
pub fn find_all_at(targets: &[SocketAddr], timeout: Duration) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
        return out;
    };
    sock.set_broadcast(true).ok();
    if sock.set_read_timeout(Some(timeout)).is_err() {
        return out;
    }
    for t in targets {
        let _ = sock.send_to(MAGIC.as_bytes(), t);
    }

    let deadline = std::time::Instant::now() + timeout;
    let mut buf = [0u8; 256];
    loop {
        let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) else {
            break;
        };
        if left.is_zero() {
            break;
        }
        if sock.set_read_timeout(Some(left)).is_err() {
            break;
        }
        let Ok((n, from)) = sock.recv_from(&mut buf) else {
            break;
        };
        if let Some((mut addr, http)) = parse_reply_full(&buf[..n]) {
            remember_http(http);
            if addr.starts_with("0.0.0.0:") {
                let port = addr.rsplit(':').next().unwrap_or("5101");
                addr = format!("{}:{port}", from.ip());
            }
            if !out.contains(&addr) {
                out.push(addr);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_reply_accepts_our_format() {
        assert_eq!(
            parse_reply(b"CLADM_TEACHER v1 192.168.1.5:5101\n"),
            Some("192.168.1.5:5101".to_string())
        );
        assert_eq!(
            parse_reply(b"CLADM_TEACHER v1 10.0.0.2:5101"),
            Some("10.0.0.2:5101".to_string())
        );
    }

    #[test]
    fn parse_reply_full_picks_up_http_port() {
        // 带 http= 时要拿到端口；不带时为 None（兼容旧教师端）。
        assert_eq!(
            parse_reply_full(b"CLADM_TEACHER v1 10.0.0.2:5101 http=2198\n"),
            Some(("10.0.0.2:5101".to_string(), Some(2198)))
        );
        assert_eq!(
            parse_reply_full(b"CLADM_TEACHER v1 10.0.0.2:5101\n"),
            Some(("10.0.0.2:5101".to_string(), None))
        );
        // http=0 等于"没绑定"，不能当端口用。
        assert_eq!(
            parse_reply_full(b"CLADM_TEACHER v1 10.0.0.2:5101 http=0"),
            Some(("10.0.0.2:5101".to_string(), None))
        );
        // 乱写的字段忽略掉，不影响地址解析。
        assert_eq!(
            parse_reply_full(b"CLADM_TEACHER v1 10.0.0.2:5101 http=abc"),
            Some(("10.0.0.2:5101".to_string(), None))
        );
    }

    #[test]
    fn parse_reply_rejects_foreign_and_malformed() {
        assert!(parse_reply(b"HTTP/1.1 200 OK").is_none());
        assert!(parse_reply(b"CLADM_TEACHER v1").is_none(), "缺地址");
        assert!(parse_reply(b"CLADM_TEACHER v1 192.168.1.5").is_none(), "缺端口");
        assert!(parse_reply(b"").is_none());
    }

    #[test]
    fn cache_roundtrip() {
        clear();
        assert!(cached().is_none());
        remember("1.2.3.4:5101");
        assert_eq!(cached().as_deref(), Some("1.2.3.4:5101"));
        clear();
    }

    /// 单播到本机，验证"问—答"协议真的能跑通。
    #[test]
    fn responder_and_finder_talk_to_each_other() {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = sock.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            if let Ok((n, from)) = sock.recv_from(&mut buf) {
                if String::from_utf8_lossy(&buf[..n]).starts_with(MAGIC) {
                    let _ = sock.send_to(b"CLADM_TEACHER v1 127.0.0.1:5101\n", from);
                }
            }
        });

        let target = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let got = find_at(&[target], Duration::from_millis(1500));
        assert_eq!(got.as_deref(), Some("127.0.0.1:5101"));
    }

    /// 没有应答时必须按时返回 None，而不是挂住。
    #[test]
    fn timeout_returns_none_quickly() {
        // 用一个几乎肯定没人监听的端口
        let target = SocketAddr::from((Ipv4Addr::LOCALHOST, 1));
        let t0 = std::time::Instant::now();
        let got = find_at(&[target], Duration::from_millis(200));
        assert!(got.is_none());
        assert!(t0.elapsed() < Duration::from_secs(2), "应快速超时");
    }
}
