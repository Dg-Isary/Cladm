//! 与教师端的常连接（TCP + 一行一个 JSON）。
//!
//! 不用 WebSocket：两端都是我们自己写的，走的是受信局域网，NDJSON over TCP
//! 已经足够，还能省掉一整棵依赖树。
//!
//! 职责划分：
//! * 本模块只管“连上、发、收、断了就重连”；
//! * 断网期间的事件由 spool 负责，本模块连上后从游标处重放；
//! * 心跳不由 spool 承载（它只在连上时有意义）。

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use cladm_proto::{decode_line, encode_line, AgentMsg, Command, TeacherMsg};

use crate::config::parse_addr;
use crate::enforce;
use crate::hub::Hub;
use crate::health;

/// 每批最多重放多少条，避免一次灌爆教师端。
const REPLAY_BATCH: usize = 128;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

enum Inbound {
    Msg(TeacherMsg),
    Line(String),
    Closed(String),
}

/// 教师链路的常驻循环。断线后自动重连，直到 `hub.stop` 置位。
pub fn run(hub: Arc<Hub>) {
    let mut backoff = Duration::from_millis(500);
    while !hub.stop.load(Ordering::SeqCst) {
        // 解析教师端地址：配置 → 已发现缓存 → 广播发现。
        // 都不成立就等一会儿重试，绝不写死 IP —— 机房换网段时写死就是静默失联。
        let addr = match hub.config().teacher_addr.clone() {
            Some(a) if !a.trim().is_empty() => a,
            _ => {
                // 靠广播发现：把**所有**应答都收回来，多于一个就记可疑信号。
                let (chosen, answers) =
                    crate::discover::find_once_verbose(crate::discover::DEFAULT_TIMEOUT);
                if answers.len() > 1 {
                    hub.record(cladm_proto::Event::ForgeSuspected {
                        kind: "multi_answer".into(),
                        detail: answers.join(", "),
                    });
                }
                match chosen {
                    Some(a) => a,
                    None => {
                        tracing::debug!("尚未发现教师端，稍后重试");
                        std::thread::sleep(backoff);
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                        continue;
                    }
                }
            }
        };

        match connect(&addr) {
            Ok(stream) => {
                // 连上的对端与"以为的教师端"IP 不一致 → 记一条可疑信号。
                // NAT 重定向、老师临时换机、有人冒充都会出现这种情形，
                // 所以只记录、不下结论。
                if let Ok(peer) = stream.peer_addr() {
                    let (host, _port) = parse_addr(&addr);
                    if host.parse::<std::net::IpAddr>().is_ok() && host != peer.ip().to_string() {
                        hub.record(cladm_proto::Event::ForgeSuspected {
                            kind: "peer_mismatch".into(),
                            detail: format!("期望 {host}，实际连到 {}", peer.ip()),
                        });
                    }
                }
                backoff = Duration::from_millis(500);
                tracing::info!("已连上教师端 {addr}");
                hub.teacher_connected.store(true, Ordering::SeqCst);
                if let Err(e) = session(&hub, stream) {
                    tracing::warn!("教师链路中断: {e}");
                }
                hub.teacher_connected.store(false, Ordering::SeqCst);
            }
            Err(e) => {
                tracing::debug!("连接教师端 {addr} 失败: {e}");
            }
        }

        if hub.stop.load(Ordering::SeqCst) {
            break;
        }
        // 指数退避，上限 10 秒。
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(10));
    }
}

fn connect(addr: &str) -> Result<TcpStream> {
    let (host, port) = parse_addr(addr);
    let target = format!("{host}:{port}");
    let addrs: Vec<_> = target
        .to_socket_addrs()
        .with_context(|| format!("解析地址失败: {target}"))?
        .collect();
    let mut last: Option<std::io::Error> = None;
    for sa in addrs {
        match TcpStream::connect_timeout(&sa, CONNECT_TIMEOUT) {
            Ok(s) => {
                s.set_nodelay(true).ok();
                s.set_read_timeout(Some(READ_TIMEOUT)).ok();
                s.set_write_timeout(Some(WRITE_TIMEOUT)).ok();
                return Ok(s);
            }
            Err(e) => last = Some(e),
        }
    }
    Err(anyhow::anyhow!(
        "全部地址连接失败: {}",
        last.map(|e| e.to_string()).unwrap_or_else(|| "无可用地址".into())
    ))
}

/// 一次连接的生命周期。
fn session(hub: &Arc<Hub>, stream: TcpStream) -> Result<()> {
    let mut writer = stream.try_clone().context("复制 socket 句柄失败")?;
    let (tx, rx): (Sender<Inbound>, Receiver<Inbound>) = mpsc::channel();

    // 读线程：只负责把整行推给主循环，不解析业务。
    let reader_stream = stream;
    let stop = hub.stop.clone();
    std::thread::Builder::new()
        .name("cladm-link-reader".into())
        .spawn(move || read_loop(reader_stream, tx, stop))?;

    // 握手：先报身份。这条不进 spool —— 它没有重放意义。
    let hello = AgentMsg::Hello {
        seat: hub.seat_info(),
    };
    writer.write_all(&encode_line(&hello))?;
    writer.flush()?;

    let mut last_hb = Instant::now() - Duration::from_secs(60);
    let hb_interval = Duration::from_secs(5);

    loop {
        if hub.stop.load(Ordering::SeqCst) {
            return Ok(());
        }

        // 1) 处理教师端下发的消息
        loop {
            match rx.try_recv() {
                Ok(Inbound::Msg(msg)) => {
                    handle_teacher_msg(hub, msg);
                }
                Ok(Inbound::Line(line)) => {
                    // 解析失败也记一条（只作诊断，不参与任何判定）。
                    tracing::debug!("教师端发来无法解析的行: {}", truncate(&line, 200));
                }
                Ok(Inbound::Closed(reason)) => {
                    return Err(anyhow::anyhow!("对端关闭: {reason}"));
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    return Err(anyhow::anyhow!("读线程退出"));
                }
            }
        }

        // 2) 重放 spool 中未发送的事件
        let (cursor, msgs) = hub.spool.read_pending(REPLAY_BATCH)?;
        if !msgs.is_empty() {
            let mut buf = Vec::new();
            for m in &msgs {
                buf.extend_from_slice(&encode_line(m));
            }
            writer.write_all(&buf)?;
            writer.flush()?;
            hub.spool.ack(cursor)?;
            // 记一条：卡键这类"当地产生了但教师端没看到"的事件，
            // 全靠这行判断到底补传了没有。
            tracing::info!("已补传 {} 条待发消息（游标 → {cursor}）", msgs.len());
            hub.spool.maybe_compact().ok();
            continue; // 可能还有更多，立刻继续
        }

        // 3) 心跳
        if last_hb.elapsed() >= hb_interval {
            let hb = hub.heartbeat();
            writer.write_all(&encode_line(&AgentMsg::Heartbeat { hb }))?;
            writer.flush()?;
            last_hb = Instant::now();
        }

        // 4) 等新数据或超时
        hub.wait_for_work(Duration::from_millis(500));
    }
}

fn read_loop(mut stream: TcpStream, tx: Sender<Inbound>, stop: Arc<std::sync::atomic::AtomicBool>) {
    let mut reader = BufReader::new(&mut stream);
    let mut buf = String::new();
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        buf.clear();
        match reader.read_line(&mut buf) {
            Ok(0) => {
                let _ = tx.send(Inbound::Closed("EOF".into()));
                return;
            }
            Ok(_) => {
                let line = buf.trim_end_matches(['\r', '\n']).to_string();
                if line.trim().is_empty() {
                    continue;
                }
                match decode_line::<TeacherMsg>(&line) {
                    Some(msg) => {
                        if tx.send(Inbound::Msg(msg)).is_err() {
                            return;
                        }
                    }
                    None => {
                        if tx.send(Inbound::Line(line)).is_err() {
                            return;
                        }
                    }
                }
            }
            Err(e) => {
                // 读超时是正常的（长连接空闲），继续等。
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) {
                    continue;
                }
                let _ = tx.send(Inbound::Closed(e.to_string()));
                return;
            }
        }
    }
}

fn handle_teacher_msg(hub: &Arc<Hub>, msg: TeacherMsg) {
    match msg {
        TeacherMsg::Welcome {
            proto,
            config_rev,
            name,
        } => {
            tracing::info!("教师端握手成功，协议 v{proto}，策略 r{config_rev}");
            // 教师端是权威：它说有就显示，它说没有就清掉。
            // 学生机被还原清掉本地文件后，重连就能把姓名拿回来。
            if hub.set_display_name(name.clone()) {
                tracing::info!("按教师端权威更新姓名：{:?}", name);
            }
        }
        TeacherMsg::Config { config } => {
            let rev = config.rev;
            // 版本号只该单调递增。倒退说明要么教师端换了台机器（数据丢了），
            // 要么有人在冒充 —— 只记录事实，不下结论。
            let current = hub.config().rev;
            if rev < current {
                hub.record(cladm_proto::Event::ForgeSuspected {
                    kind: "rev_regress".into(),
                    detail: format!("策略版本从 r{current} 倒退到 r{rev}"),
                });
            }
            if hub.set_config(config.clone()) {
                if let Err(e) = hub.paths.save_config(&config) {
                    tracing::warn!("保存策略失败: {e}");
                }
                // 策略变化要立即反映到注册表，不等下一轮巡检。
                if let Err(e) = enforce::apply(&hub.config()) {
                    tracing::warn!("应用游戏拦截策略失败: {e}");
                }
                hub.record(cladm_proto::Event::ConfigApplied { rev });
            }
        }
        TeacherMsg::Command { command } => handle_command(hub, command),
    }
}

fn handle_command(hub: &Arc<Hub>, cmd: Command) {
    match cmd {
        Command::Config { config } => {
            let rev = config.rev;
            if hub.set_config(config.clone()) {
                let _ = hub.paths.save_config(&config);
                let _ = enforce::apply(&hub.config());
                hub.record(cladm_proto::Event::ConfigApplied { rev });
            }
            // 开机首次拿到含 run_on_boot 的配置时补触发一轮（每进程只一轮）。
            crate::scripts::after_config(hub);
        }
        Command::RunScript { script_id } => crate::scripts::spawn_run(hub.clone(), script_id),
        Command::KillProcess { exe } => {
            let killed = cladm_win::process::kill_by_exe(&exe);
            tracing::info!("教师要求结束 {exe}，实际结束 {:?}", killed);
            for pid in killed {
                hub.record(cladm_proto::Event::GameBlocked {
                    exe: exe.clone(),
                    pid,
                    method: "teacher".into(),
                });
            }
        }
        Command::Message { text, timeout_secs } => {
            // 服务在 session 0 弹不出窗口，转发给用户会话的悬浮界面。
            crate::ipc::push_message(hub, &text, timeout_secs);
        }
        Command::LockScreen { on } => {
            // 服务在 session 0，`LockWorkStation` 只作用于调用者所在会话，
            // 从服务直接调必然失败（还曾误记一条 Tamper —— 看起来像学生篡改）。
            // 推给界面，它在用户会话里调。
            crate::ipc::push_lock_screen(hub, on);
        }
        Command::Restart { delay_secs } => {
            hub.record(cladm_proto::Event::TeacherPower {
                action: "restart".into(),
                delay_secs,
            });
            // 机器马上要重启：让互锁三进程先停，别在关机过程中反复拉起界面
            // （日志里那串"悬浮界面被重启第 2/3/4 次"就是这么来的）。
            let _ = cladm_win::sys::set_stop_all(&hub.paths.root, true);
            if let Err(e) = cladm_win::sys::power_action(true, delay_secs) {
                tracing::warn!("教师远程重启失败: {e}");
                // 没关成就把标记撤掉，别让界面/互锁永远不再被拉起。
                let _ = cladm_win::sys::set_stop_all(&hub.paths.root, false);
            }
        }
        Command::Shutdown { delay_secs } => {
            hub.record(cladm_proto::Event::TeacherPower {
                action: "shutdown".into(),
                delay_secs,
            });
            let _ = cladm_win::sys::set_stop_all(&hub.paths.root, true);
            if let Err(e) = cladm_win::sys::power_action(false, delay_secs) {
                tracing::warn!("教师远程关机失败: {e}");
                let _ = cladm_win::sys::set_stop_all(&hub.paths.root, false);
            }
        }
        Command::HealthCheck { entries } => {
            let hub2 = hub.clone();
            std::thread::spawn(move || health::run_checks(&hub2, entries));
        }
        Command::StartRollCall {
            session_id,
            names,
            mode,
        } => {
            crate::ipc::push_rollcall_start(hub, session_id, names, mode);
        }
        Command::StopRollCall { session_id } => {
            crate::ipc::push_rollcall_stop(hub, session_id);
        }
        Command::ConfirmRollPick { session_id, name } => {
            crate::ipc::push_roll_confirm(hub, session_id, &name, true, "");
        }
        Command::RejectRollPick {
            session_id,
            name,
            reason,
        } => {
            crate::ipc::push_roll_confirm(hub, session_id, &name, false, &reason);
        }
        Command::ClearName => {
            // 教师发起了下一次点名：上一次锁定的姓名作废。
            if hub.set_display_name(None) {
                tracing::info!("教师端要求清空姓名（新的一次上机）");
            }
        }
        Command::AssignName { name } => {
            // 教师更正姓名：直接改显示姓名，不需要学生操作。
            if hub.set_display_name(name.clone()) {
                crate::ipc::push_config(hub);
                hub.record(cladm_proto::Event::NameAssigned { name });
            }
        }
        Command::StartDismissal { plan } => {
            crate::dismissal::start(hub, plan);
        }
        Command::CancelDismissal { session_id } => {
            crate::dismissal::cancel(hub, session_id, "teacher");
        }
        Command::RollReject {
            session_id,
            name,
            reason,
            remaining,
        } => {
            // 教师端是权威方：被拒就得把本地姓名撤掉，并让学生重选。
            if hub.display_name().as_deref() == Some(name.as_str()) {
                hub.set_display_name(None);
                crate::ipc::push_config(hub);
            }
            hub.end_rollcall();
            crate::ipc::push_roll_reject(hub, session_id, &name, &reason, remaining);
        }
        Command::RequestStatus => {
            hub.wake_link();
        }
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n).collect::<String>() + "…"
    }
}

/// 便于测试：把一段原始字节解析成 teacher 消息序列。
/// 仅供测试解析多行输入；运行时不走这条路径。
#[cfg(test)]
pub fn parse_all(input: &[u8]) -> Vec<TeacherMsg> {
    let mut out = Vec::new();
    let mut buf = Vec::new();
    let mut r = std::io::Cursor::new(input);
    while r.read_until(b'\n', &mut buf).unwrap_or(0) > 0 {
        if let Some(m) = decode_line::<TeacherMsg>(&String::from_utf8_lossy(&buf)) {
            out.push(m);
        }
        buf.clear();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use cladm_proto::{AgentConfig, LinkState};

    #[test]
    fn parses_multiple_messages() {
        let cfg = AgentConfig::default();
        let mut data = Vec::new();
        data.extend_from_slice(&encode_line(&TeacherMsg::Welcome {
            proto: 1,
            config_rev: 3,
            name: Some("张三".into()),
        }));
        data.extend_from_slice(&encode_line(&TeacherMsg::Config {
            config: cfg.clone(),
        }));
        data.extend_from_slice(&encode_line(&TeacherMsg::Command {
            command: Command::LockScreen { on: true },
        }));
        let msgs = parse_all(&data);
        assert_eq!(msgs.len(), 3);
        match &msgs[0] {
            TeacherMsg::Welcome {
                proto,
                config_rev,
                name,
            } => {
                assert_eq!(*proto, 1);
                assert_eq!(*config_rev, 3);
                assert_eq!(name.as_deref(), Some("张三"));
            }
            other => panic!("期望 Welcome，得到 {other:?}"),
        }
    }

    #[test]
    fn garbage_lines_are_tolerated() {
        let mut data = b"not json\n".to_vec();
        data.extend_from_slice(&encode_line(&TeacherMsg::Command {
            command: Command::RequestStatus,
        }));
        let msgs = parse_all(&data);
        assert_eq!(msgs.len(), 1);
    }

    #[test]
    fn truncate_is_char_safe() {
        let s = "中文测试内容";
        assert_eq!(truncate(s, 2), "中文…");
        assert_eq!(truncate("ab", 5), "ab");
    }

    #[test]
    fn link_state_up_when_no_problem() {
        // 直接验证枚举语义，避免依赖真实网络。
        assert!(LinkState::Up.is_healthy());
        assert!(!LinkState::NoCable.is_healthy());
        assert_eq!(LinkState::NoCable.label(), "网线断开");
    }
}
