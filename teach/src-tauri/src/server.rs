//! 三个监听器（端口都由 `ports.rs` 协商，不是写死的）：
//! * **TCP** —— 学生端常连接（握手 + 心跳 + 事件 + 浏览记录；下行指令）。
//! * **UDP** —— 发现应答，把"本机 IP + 学生端接入端口"报给广播方。
//!
//! 为什么学生端走裸 TCP 而不是 WebSocket：两端都是自己写的、走受信局域网，
//! 一行一个 JSON 已经够用，还能省掉整棵依赖树。

use std::io::{BufRead, BufReader};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cladm_proto::{decode_line, encode_line, AgentMsg, TeacherMsg, PROTO_VERSION};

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
    /// 教师端绑定对外公布的 IP（多网卡时用）。`None` = 不绑定，
    /// 应答里报 `0.0.0.0`，让学生端用**回包源地址**（一定是能连通的那块网卡）。
    pub advertise_ip: Arc<std::sync::RwLock<Option<String>>>,
    /// 点名等待窗口的「自动确认」总开关：开 = 学生一选中就自动确认。
    pub auto_confirm: Arc<AtomicBool>,
}

/// 当前点名场次的状态。
#[derive(Default, Clone)]
pub struct RollSession {
    pub session_id: u64,
    pub names: Vec<String>,
    pub mode: cladm_proto::RollMode,
    /// 点名是否还在进行（点「结束点名」/ 停掉后为 false）。
    pub active: bool,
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
    // 教师端是姓名的权威方：把当前场次里这个座位占的名字告诉学生端，
    // 学生机即使被还原清掉了本地文件，重连也能把姓名拿回来。
    let name = ctx.store.current_name_of(&seat_id).ok().flatten();
    let _ = tx.try_send(encode_line(&TeacherMsg::Welcome {
        proto: PROTO_VERSION,
        config_rev: cfg.rev,
        name,
    }));
    // 座位号覆盖是每台机器自己的设置，不能广播给所有学生（否则全体抢同一个座位号）。
    let _ = tx.try_send(encode_line(&TeacherMsg::Config {
        config: strip_seat_override(cfg.clone()),
    }));
    tracing::info!("座位 {seat_id} 已接入（策略 r{}）", cfg.rev);

    // 点名进行中：新上线（或重连）的学生机也要立刻弹点名窗口。
    // 之前只在 start_rollcall 那一刻广播一次，等待期间才开机的学生机收不到，
    // 于是「人在名单里、机器在线，就是不弹窗」。
    // 已经在本场确认过（已占住名字）的座位不再补发 —— 他们的窗口在确认后已自动退出。
    {
        let roll = ctx.roll.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if roll.active && roll.session_id != 0 {
            let already = ctx
                .store
                .claim_of(roll.session_id, &seat_id)
                .ok()
                .flatten()
                .is_some();
            if already {
                tracing::info!("[{seat_id}] 点名进行中上线：本场已确认过，不再弹点名窗口");
            } else {
                let sent = tx
                    .try_send(encode_line(&TeacherMsg::Command {
                        command: cladm_proto::Command::StartRollCall {
                            session_id: roll.session_id,
                            names: roll.names.clone(),
                            mode: roll.mode,
                        },
                    }))
                    .is_ok();
                tracing::info!(
                    "[{seat_id}] 点名进行中上线：已补发点名弹窗（场次 {}，送达={sent}）",
                    roll.session_id
                );
            }
        }
    }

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
                tracing::info!(
                    "座位 {} 已连接（主机名 {}，IP {}）",
                    seat.seat_id,
                    seat.hostname,
                    seat.ip
                );
                        // 重连时可能再来一次 Hello，更新档案即可。
                        let _ = ctx.store.upsert_seat(&seat);
                        ctx.registry.touch(&seat.seat_id, None);
                    }
                    Some(AgentMsg::Heartbeat { hb }) => {
                        ctx.registry.touch(&seat_id, Some(hb));
                    }
                    Some(AgentMsg::Event { event }) => {
                        // 卡键事件不在 is_alert() 里（按着不放是"提醒"不是"告警"），
                        // 所以教师端收到时原来**一条日志都不留** —— 排查"学生端判定了
                        // 但老师没看到"时分不清是没收到还是没显示。明确记一条。
                        if let cladm_proto::Event::KeyStuck {
                            key_name, held_ms, ..
                        } = &event
                        {
                            tracing::info!(
                                "[{seat_id}] 收到卡键事件：{key_name} 按住 {held_ms} ms（将入库）"
                            );
                        }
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
                        // 学生"选中 → 等老师确认"的流程：这里只记/清"待确认"。
                        match &event {
                            cladm_proto::Event::RollSelected {
                                session_id, name, ..
                            } => {
                                if let Err(e) =
                                    ctx.store.set_roll_pending(*session_id, &seat_id, name)
                                {
                                    tracing::warn!("记待确认点名失败({seat_id}): {e}");
                                }
                                tracing::info!(
                                    "[{seat_id}] 选中「{name}」等老师确认（场次 {session_id}）"
                                );
                                // 「自动确认」总开关开着：不用老师点，直接确认（占名 + 通知学生端）。
                                if ctx.auto_confirm.load(Ordering::Relaxed) {
                                    match crate::confirm_roll_impl(
                                        &ctx.store,
                                        &ctx.registry,
                                        &ctx.roll,
                                        &seat_id,
                                    ) {
                                        Ok((n, true)) => {
                                            tracing::info!("[{seat_id}] 自动确认「{n}」");
                                        }
                                        Ok((n, false)) => {
                                            tracing::warn!("[{seat_id}] 自动确认「{n}」失败：名字已被占");
                                        }
                                        Err(e) => {
                                            tracing::warn!("[{seat_id}] 自动确认失败: {e}");
                                        }
                                    }
                                }
                            }
                            cladm_proto::Event::RollUnselected { session_id } => {
                                let _ = ctx.store.clear_roll_pending(*session_id, &seat_id);
                                tracing::info!("[{seat_id}] 取消了选择（场次 {session_id}）");
                            }
                            cladm_proto::Event::RollDismissed { session_id } => {
                                let _ = ctx.store.clear_roll_pending(*session_id, &seat_id);
                            }
                            _ => {}
                        }
                        if let Err(e) = ctx.store.insert_event(&seat_id, &event) {
                            tracing::warn!("写事件失败({seat_id}): {e}");
                        }
                        ctx.registry.touch(&seat_id, None);
                    }
                    Some(AgentMsg::Browse { record }) => {
                        // 记 INFO：这是"记录真的从学生端传到教师端了"的唯一证据。
                        // 排查链路时，学生端日志有「收到浏览记录」而这里没有，
                        // 就说明卡在中间（学生端没连上教师端）。
                        tracing::info!(
                            "浏览记录入库：{} {} 「{}」（record_id={}）",
                            seat_id,
                            record.host(),
                            record.title,
                            record.record_id
                        );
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
pub fn spawn_discovery_listener(
    agent_port: u16,
    port: u16,
    advertise_ip: Arc<std::sync::RwLock<Option<String>>>,
) -> std::io::Result<u16> {
    use std::net::UdpSocket;

    let sock = UdpSocket::bind(("0.0.0.0", port))?;
    let actual = sock.local_addr()?.port();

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
            // 多网卡的关键：默认报 0.0.0.0，让学生端用**回包源地址**连回来 ——
            // 那个地址一定属于收到广播的那块网卡，必然可达。
            // 老师显式绑定了 IP 时才用绑定的值（适用于 NAT / 只允许某个网段的情况）。
            let bound = advertise_ip
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
                .filter(|s| !s.trim().is_empty());
            let advertise = bound.unwrap_or_else(|| "0.0.0.0".to_string());
            let reply = format!("CLADM_TEACHER v1 {advertise}:{agent_port}\n");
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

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
                advertise_ip: Arc::new(std::sync::RwLock::new(None)),
                auto_confirm: Arc::new(AtomicBool::new(false)),
            }),
            dir,
        )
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
        let port =
            spawn_discovery_listener(5101, 0, Arc::new(std::sync::RwLock::new(None))).unwrap();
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
        let port =
            spawn_discovery_listener(5101, 0, Arc::new(std::sync::RwLock::new(None))).unwrap();
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.set_read_timeout(Some(Duration::from_millis(400))).unwrap();
        sock.send_to(b"HELLO?", ("127.0.0.1", port)).unwrap();
        let mut buf = [0u8; 64];
        assert!(sock.recv_from(&mut buf).is_err(), "不应应答无关报文");
    }
}

/// 下发前剥离 `seat_id_override`：它是**单台机器**的设置，广播出去会让所有学生机
/// 抢同一个座位号 —— 教师端注册表按座位号做 key，会互相顶掉，
/// 结果是点名/锁屏/消息投不进去，事件与浏览记录也一起丢。
pub fn strip_seat_override(mut cfg: cladm_proto::AgentConfig) -> cladm_proto::AgentConfig {
    if cfg.seat_id_override.is_some() {
        tracing::warn!(
            "策略里的座位号覆盖 {:?} 已剥离（不下发）",
            cfg.seat_id_override
        );
        cfg.seat_id_override = None;
    }
    cfg
}
