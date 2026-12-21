//! 服务与用户会话悬浮界面之间的本地 IPC。
//!
//! 方向说明：
//! * 界面 → 服务：卡键事件、客户端心跳；
//! * 服务 → 界面：座位号与悬浮条策略、教师端弹窗。
//!
//! 卡键钩子必须在用户会话里装（`WH_KEYBOARD_LL` 不出会话），所以事件是
//! "界面采集、服务记录"，而不是服务自己去钩键盘。

use std::fs::File;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use cladm_proto::ipc::{self as proto_ipc, ClientToService, ServiceToClient};
use cladm_proto::{DismissMode, Event, RollMode};
use cladm_win::pipe;

use crate::hub::Hub;

/// 管道名，客户端必须用同一个。定义在协议 crate 里，避免两端漂移。
pub const PIPE_NAME: &str = proto_ipc::PIPE_NAME;

// ---------------------------------------------------------------------------
// 消息定义（来自 cladm_proto::ipc）
// ---------------------------------------------------------------------------

type ClientMsg = ClientToService;
type ServerMsg = ServiceToClient;

// ---------------------------------------------------------------------------
// 已连接界面的写端注册表
// ---------------------------------------------------------------------------

struct WriterSlot {
    id: u64,
    tx: std::sync::mpsc::SyncSender<String>,
}

/// 每个客户端的待发队列长度。满了就丢新消息，绝不阻塞服务。
const QUEUE_DEPTH: usize = 256;

fn slots() -> &'static Mutex<Vec<WriterSlot>> {
    static S: OnceLock<Mutex<Vec<WriterSlot>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Vec::new()))
}

static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// 注册一个客户端：给它配一条独立写线程。
///
/// 关键设计：`broadcast` 只往队列里塞，**从不直接写管道**。
/// 否则任何一个"连上但不读"的客户端（现在 Everyone 都能连）就会在
/// 64KB 缓冲写满后把 `broadcast` 卡死，进而拖住整个服务。
fn register(writer: Arc<Mutex<File>>) -> u64 {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = std::sync::mpsc::sync_channel::<String>(QUEUE_DEPTH);
    std::thread::Builder::new()
        .name(format!("cladm-ipc-w{id}"))
        .spawn(move || {
            while let Ok(line) = rx.recv() {
                // 写失败必须留痕：以前这里是静默 break —— 真机上
                // "连上了却一直显示 --"时，分不清是没发出去还是没收到。
                if let Err(e) = pipe::write_shared(&writer, &line) {
                    tracing::warn!("IPC 写失败（连接 #{id}），停止向它推送: {e}");
                    break;
                }
            }
        })
        .ok();
    if let Ok(mut v) = slots().lock() {
        v.push(WriterSlot { id, tx });
    }
    id
}

fn unregister(id: u64) {
    if let Ok(mut v) = slots().lock() {
        v.retain(|s| s.id != id);
    }
}

/// 向所有已连接界面推送一条消息。没有界面连接时静默丢弃。
///
/// 永不阻塞：队列满即丢弃该客户端的这一条（心跳会带来下一次机会）。
pub fn broadcast(msg: &ServerMsg) {
    let line = match serde_json::to_string(msg) {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!("序列化 IPC 消息失败: {e}");
            return;
        }
    };
    let targets: Vec<(u64, std::sync::mpsc::SyncSender<String>)> = match slots().lock() {
        Ok(v) => v.iter().map(|s| (s.id, s.tx.clone())).collect(),
        Err(p) => p.into_inner().iter().map(|s| (s.id, s.tx.clone())).collect(),
    };
    let mut dead = Vec::new();
    let mut full = 0usize;
    for (id, tx) in targets {
        match tx.try_send(line.clone()) {
            Ok(()) => {}
            // 队列满：丢弃这一条。界面下一次收到 Config 会自我纠正。
            Err(std::sync::mpsc::TrySendError::Full(_)) => full += 1,
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => dead.push(id),
        }
    }
    if full > 0 {
        // 只在真的丢消息时说一声（正常情况下不会发生：一个连接 256 条缓冲）。
        tracing::warn!("IPC 队列已满，丢弃 {full} 个客户端的这条消息");
    }
    for id in dead {
        unregister(id);
    }
}

/// 当前连接的界面数量。
pub fn connected_clients() -> usize {
    slots().lock().map(|v| v.len()).unwrap_or(0)
}

/// 教师端要求锁屏：交给**界面**在用户会话里执行。
///
/// 服务自己在 session 0，`LockWorkStation` 只作用于调用者所在会话，
/// 从服务调必然失败（还会误记一条 Tamper，看起来像"学生篡改"）。
pub fn push_lock_screen(_hub: &Arc<Hub>, on: bool) {
    if connected_clients() == 0 {
        tracing::warn!("锁屏命令无法执行：界面进程未连接（锁屏必须在用户会话里调用）");
    } else {
        tracing::info!("推送锁屏：on={on}");
    }
    broadcast(&ServerMsg::LockScreen { on });
}

/// 教师端要求弹窗。
pub fn push_message(_hub: &Arc<Hub>, text: &str, timeout_secs: u32) {
    if connected_clients() == 0 {
        tracing::warn!("教师消息无法显示：界面进程未连接");
    }
    broadcast(&ServerMsg::Message {
        text: text.to_string(),
        timeout_secs,
    });
}

/// 推送当前的座位号、悬浮策略与显示姓名。
pub fn push_config(hub: &Arc<Hub>) {
        let cfg = hub.config();
        let n = connected_clients();
        // 常规每 10 秒会推一次，用 debug 避免刷屏；连接建立时由 handle_conn 记 info。
        tracing::debug!("推送配置：{n} 个连接，座位号 {}", hub.seat_info().seat_id);
        broadcast(&ServerMsg::Config {
            seat: hub.seat_info(),
            overlay: cfg.overlay,
            key: cfg.key,
            appearance: cfg.appearance,
        });
    broadcast(&ServerMsg::DisplayName {
        name: hub.display_name(),
    });
}

/// 推开点名弹窗。
pub fn push_rollcall_start(
    hub: &Arc<Hub>,
    session_id: u64,
    names: Vec<String>,
    mode: RollMode,
) {
    hub.begin_rollcall(session_id, mode);
    hub.set_rollcall_names(names.clone());
    // 和下课提示一样：界面不在就等于"老师点了但学生机毫无反应"，
    // 这一条必须在日志里说出来，否则完全静默、无从排查。
    let n = connected_clients();
    if n == 0 {
        tracing::warn!("点名弹窗无法显示：界面进程未连接（学生机会毫无反应）");
    } else {
        tracing::info!(
            "推送点名弹窗：场次 {session_id}，{} 个可选，已发给 {n} 个界面连接",
            names.len()
        );
    }
    broadcast(&ServerMsg::RollCallStart {
        session_id,
        names,
        mode,
    });
}

/// 关闭点名名单窗口。
pub fn push_rollcall_stop(hub: &Arc<Hub>, session_id: u64) {
    hub.end_rollcall();
    broadcast(&ServerMsg::RollCallStop { session_id });
}

/// 点名提交被拒：让界面重开弹窗并说明原因。
pub fn push_roll_reject(
    _hub: &Arc<Hub>,
    session_id: u64,
    name: &str,
    reason: &str,
    remaining: Vec<String>,
) {
    broadcast(&ServerMsg::RollReject {
        session_id,
        name: name.to_string(),
        reason: reason.to_string(),
        remaining,
    });
}

/// 老师对某位学生的点名选择作出决定：确认（落姓名、结束场次）或退回。
pub fn push_roll_confirm(
    hub: &Arc<Hub>,
    session_id: u64,
    name: &str,
    ok: bool,
    reason: &str,
) {
    if ok {
        hub.end_rollcall();
        hub.set_display_name(Some(name.to_string()));
        push_config(hub);
    }
    broadcast(&ServerMsg::RollConfirm {
        session_id,
        name: name.to_string(),
        ok,
        reason: reason.to_string(),
    });
}

/// 到本机时间点了：弹全屏下课提示。
pub fn push_dismissal(plan: &cladm_proto::DismissPlan) {
    // 全屏提示由界面进程弹；界面不在就等于"静默关机"，老师必须知道。
    if connected_clients() == 0 {
        tracing::warn!("下课提示无法显示：界面进程未连接");
    }
        broadcast(&ServerMsg::Dismissal {
            session_id: plan.session_id,
            ordinal: plan.ordinal,
            total: plan.total,
            seconds: (plan.countdown_ms / 1000) as u32,
            reason: plan.reason.clone(),
            mode: plan.mode,
            kind: "dismissal".into(),
        });
    }

    /// 下课取消：关掉全屏提示。
    pub fn push_dismissal_cancel(session_id: u64) {
        broadcast(&ServerMsg::DismissalCancelled { session_id });
    }

    /// 非教师发起的整机重启（断网超时 / 卸载学生端）前，复用下课全屏窗显示倒计时警告。
    ///
    /// 合成场次号固定 `REBOOT_WARNING_SESSION`，与真实下课场次不冲突；`kind` 决定界面文案
    /// （`netdown` / `uninstall`）。真正的重启时刻由调用方控制。
    pub const REBOOT_WARNING_SESSION: u64 = 0x5245_424F_4F54_0001;

    pub fn push_reboot_warning(kind: &str, seconds: u32, reason: &str) {
        if connected_clients() == 0 {
            tracing::warn!("整机重启警告无法显示：界面进程未连接（kind={kind}）");
        } else {
            tracing::info!("推送整机重启警告：kind={kind}，{seconds} 秒后重启");
        }
        broadcast(&ServerMsg::Dismissal {
            session_id: REBOOT_WARNING_SESSION,
            ordinal: 0,
            total: 0,
            seconds,
            reason: reason.to_string(),
            mode: DismissMode::Restart,
            kind: kind.to_string(),
        });
    }

    /// 取消整机重启警告（例如断网在倒计时内恢复 / 进入下课流程）。
    pub fn push_reboot_warning_cancel() {
        broadcast(&ServerMsg::DismissalCancelled {
            session_id: REBOOT_WARNING_SESSION,
        });
    }

// ---------------------------------------------------------------------------
// 服务端主循环
// ---------------------------------------------------------------------------

pub fn run(hub: Arc<Hub>) {
    let stop = hub.stop.clone();

    // 策略变化时主动推送：epoch 变了就说明 set_config 动过配置。
    {
        let hub2 = hub.clone();
        let stop2 = stop.clone();
        std::thread::Builder::new()
            .name("cladm-ipc-watch".into())
            .spawn(move || {
                let mut seen = hub2.ipc_epoch.load(Ordering::Relaxed);
                // 除了"变化就推"，还**定期无条件重推**一次。
                //
                // 原因：界面进程刚起来时，服务在管道连上的一瞬间就推过 Config，
                // 而 WebView 页面那时还没执行到 listen —— 事件丢掉后悬浮条会一直
                // 显示 "--"。前端加载完会主动补拉，这里再加一层兜底。
                let mut last_beat = std::time::Instant::now();
                while !stop2.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(500));
                    let now = hub2.ipc_epoch.load(Ordering::Relaxed);
                    if now != seen {
                        seen = now;
                        if connected_clients() > 0 {
                            push_config(&hub2);
                        }
                        last_beat = std::time::Instant::now();
                    } else if last_beat.elapsed() >= Duration::from_secs(10)
                        && connected_clients() > 0
                    {
                        last_beat = std::time::Instant::now();
                        push_config(&hub2);
                    }
                }
            })
            .ok();
    }

    // 管道服务本身是阻塞的，放到独立线程。
    let hub3 = hub.clone();
    std::thread::Builder::new()
        .name("cladm-ipc-server".into())
        .spawn(move || {
            pipe::serve(PIPE_NAME, stop, move |conn| handle_conn(&hub3, conn));
        })
        .ok();
}

pub(crate) fn handle_conn(hub: &Arc<Hub>, mut conn: pipe::Connection) {
    let id = register(conn.writer());
    let started = std::time::Instant::now();
    tracing::info!("IPC 客户端接入（{id}），当前在线 {} 个", connected_clients());
    // 接入即推一次配置，界面不用等下一次策略变更。
    //
    // 这一条要留痕：真机出现"连上了却显示 --"时，靠它判断服务端到底有没有
    // 把配置交出去（以及交给了几个连接）。
    push_config(hub);
    tracing::info!(
        "新连接 #{id} 的配置已入队（Config + DisplayName），当前在线 {} 个",
        connected_clients()
    );
    // 点名进行中：如果界面进程是晚于老师发起点名才连上的（刚开机/界面重启），
    // 也要把点名窗口补弹出来。只发给这个新连接 —— 不能 broadcast，
    // 否则已经弹着窗、正在选名字的其他界面会被重置。
    if let Some((session_id, mode, names)) = hub.active_rollcall_info() {
        let name_count = names.len();
        if let Ok(line) = serde_json::to_string(&ServerMsg::RollCallStart {
            session_id,
            names,
            mode,
        }) {
            fn send_one(id: u64, line: &str) -> bool {
                let sent = |v: &Vec<WriterSlot>| {
                    v.iter()
                        .find(|s| s.id == id)
                        .map(|s| s.tx.try_send(line.to_string()).is_ok())
                        .unwrap_or(false)
                };
                match slots().lock() {
                    Ok(v) => sent(&v),
                    Err(p) => sent(&p.into_inner()),
                }
            }
            let sent = send_one(id, &line);
            tracing::info!(
                "新连接 #{id} 接入时点名进行中：补发点名弹窗（场次 {session_id}，{name_count} 个名字，送达={sent}）"
            );
        }
    }

    loop {
        match conn.read_line() {
            Ok(Some(line)) => {
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<ClientMsg>(&line) {
                    Ok(msg) => {
                        if handle_client_msg(hub, msg) {
                            break;
                        }
                    }
                    Err(e) => tracing::debug!("无法解析界面消息: {e}；原文: {line}"),
                }
            }
            Ok(None) => {
                // 带上存活时长：几十毫秒就断说明是**连接问题**，
                // 存活很久再断才是正常的进程退出。
                tracing::info!(
                    "界面断开 ({})：对端关闭，存活 {} ms",
                    conn.label(),
                    started.elapsed().as_millis()
                );
                break;
            }
            Err(e) => {
                tracing::warn!(
                    "界面读取失败 ({})：{e}，存活 {} ms",
                    conn.label(),
                    started.elapsed().as_millis()
                );
                break;
            }
        }
    }
    unregister(id);
}

/// 返回 true 表示应当结束该连接。
pub(crate) fn handle_client_msg(hub: &Arc<Hub>, msg: ClientMsg) -> bool {
    match msg {
        ClientMsg::Hello {
            pid, version, session, ..
        } => {
            hub.client_alive.store(true, Ordering::Relaxed);
            tracing::info!(
                "界面已连接 pid={:?} version={:?} session={:?}",
                pid,
                version.unwrap_or_default(),
                session
            );
            // 接入时已经推过一次配置（handle_conn）；这里收到 Hello 后再推一次。
            //
            // 真机日志出现过"连上了、Hello 也到了，但界面 6 秒内没收到配置"：
            // 第一次推送若因管道瞬时问题丢了，这一次就是补偿机会。
            push_config(hub);
            false
        }
        ClientMsg::RequestConfig => {
            // 界面主动拉配置：直接回推一次当前座位号/IP/主机名/策略。
            // 界面每几秒问一次，推丢了也能在下一次补上。
            tracing::debug!("界面请求配置，回推一次");
            push_config(hub);
            false
        }
        ClientMsg::KeyStuck {
            vk,
            key,
            held_ms,
            repeats,
            title,
        } => {
            hub.client_alive.store(true, Ordering::Relaxed);
            let cfg = hub.config();
            // 忽略名单在服务侧再过滤一次：界面可能被篡改。
            if cfg
                .key
                .ignore_keys
                .iter()
                .any(|i| i.eq_ignore_ascii_case(&key))
            {
                tracing::debug!("卡键 {key} 在忽略名单里，不记录");
                return false;
            }
            // 记一条：卡键"当地判定了但教师端没看到"时，
            // 这行能立刻区分是**服务没收到**还是**发了没到**。
            tracing::info!("收到卡键事件：{key} 已按住 {held_ms} ms（重复 {repeats} 次）");
            hub.record(Event::KeyStuck {
                vk,
                key_name: key,
                held_ms,
                repeats,
                foreground_title: title,
            });
            false
        }
        ClientMsg::KeySuspect {
            key,
            occurrences,
            window_ms,
        } => {
            hub.record(Event::KeySuspectFault {
                key_name: key,
                occurrences,
                window_ms,
            });
            false
        }
        ClientMsg::RollPick {
            session_id,
            name,
            mode,
            matched,
        } => {
            // 过期场次的选择不算数：学生可能拖到下一场才点。
            if !hub.rollcall_active(session_id) {
                tracing::warn!("收到过期点名场次 {session_id} 的提交「{name}」，已忽略");
                return false;
            }
            // 以服务端记录的形态为准，避免界面传错。
            let mode = hub.rollcall_mode(session_id).unwrap_or(mode);
            hub.end_rollcall();
            hub.set_display_name(Some(name.clone()));
            push_config(hub);
            hub.record(Event::RollPicked {
                session_id,
                name,
                mode,
                matched: mode == RollMode::Pick || matched,
            });
            false
        }
        ClientMsg::RollSelect {
            session_id,
            name,
            mode,
            matched,
        } => {
            // 学生只是"选中"了名字：报给老师等确认，**不结束场次、不写姓名**。
            if !hub.rollcall_active(session_id) {
                tracing::warn!("收到过期点名场次 {session_id} 的选择「{name}」，已忽略");
                return false;
            }
            let mode = hub.rollcall_mode(session_id).unwrap_or(mode);
            hub.record(Event::RollSelected {
                session_id,
                name,
                mode,
                matched: mode == RollMode::Pick || matched,
            });
            false
        }
        ClientMsg::RollUnselect { session_id } => {
            if hub.rollcall_active(session_id) {
                hub.record(Event::RollUnselected { session_id });
            }
            false
        }
        ClientMsg::RollDismiss { session_id } => {
            if hub.rollcall_active(session_id) {
                hub.end_rollcall();
                hub.record(Event::RollDismissed { session_id });
            }
            false
        }
        ClientMsg::Bye => {
            hub.client_alive.store(false, Ordering::Relaxed);
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cladm_proto::{OverlayPolicy, SeatInfo};

    #[test]
    fn client_messages_parse() {
        let m: ClientMsg =
            serde_json::from_str(r#"{"t":"key_stuck","vk":65,"key":"A","held_ms":4200,"repeats":9,"title":"记事本"}"#)
                .unwrap();
        match m {
            ClientMsg::KeyStuck {
                vk,
                key,
                held_ms,
                repeats,
                ..
            } => {
                assert_eq!(vk, 65);
                assert_eq!(key, "A");
                assert_eq!(held_ms, 4200);
                assert_eq!(repeats, 9);
            }
            other => panic!("期望 KeyStuck，得到 {other:?}"),
        }
    }

    #[test]
    fn optional_fields_have_defaults() {
        let m: ClientMsg = serde_json::from_str(r#"{"t":"hello"}"#).unwrap();
        assert!(matches!(
            m,
            ClientMsg::Hello {
                pid: None,
                version: None,
                ..
            }
        ));
    }

    #[test]
    fn server_config_message_shape() {
        let msg = ServerMsg::Config {
            seat: SeatInfo {
                seat_id: "st01".into(),
                ..Default::default()
            },
            overlay: OverlayPolicy::default(),
            key: cladm_proto::KeyPolicy::default(),
            appearance: cladm_proto::AppearancePolicy::default(),
        };
        let s = serde_json::to_string(&msg).unwrap();
        assert!(s.contains("\"t\":\"config\""));
        assert!(s.contains("\"seat_id\":\"st01\""));
    }

    #[test]
    fn broadcast_without_clients_is_noop() {
        // 没有界面连接时不应 panic。
        broadcast(&ServerMsg::Ping);
        assert_eq!(connected_clients(), 0);
    }

    fn fixture(tag: &str) -> (Arc<Hub>, std::path::PathBuf) {
        use std::sync::atomic::AtomicBool;
        let dir = std::env::temp_dir().join(format!(
            "cladm-ipc-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paths = crate::config::Paths::new(&dir);
        paths.ensure().unwrap();
        let spool = crate::spool::Spool::open(&dir).unwrap();
        let hub = Hub::new(
            paths,
            crate::config::default_config(),
            spool,
            Arc::new(AtomicBool::new(false)),
        );
        (Arc::new(hub), dir)
    }

    /// 关掉测试里的管道服务线程。
    ///
    /// serve 线程只有在 `ConnectNamedPipe` 返回之后才会检查 stop —— 如果这一个
    /// 瞬间它还没回到 ConnectNamedPipe，单次 connect 会失败，`join()` 就永远卡住
    /// （并发跑测试时踩到过）。所以先置 stop，再**反复** connect 直到它退出。
    fn stop_pipe_server(
        name: &str,
        stop: &Arc<std::sync::atomic::AtomicBool>,
        srv: std::thread::JoinHandle<()>,
    ) {
        use std::sync::atomic::Ordering;
        stop.store(true, Ordering::SeqCst);
        for _ in 0..100 {
            let _ = cladm_win::pipe::connect(name, 1, std::time::Duration::from_millis(20));
            if srv.is_finished() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = srv.join();
    }

    /// 教师下发点名 → 服务端把它排进 IPC 队列。
    ///
    /// 用临时文件充当"写入端"，绕开命名管道的时序不确定性，但仍然走
    /// 真实的 `register` / 写线程 / `broadcast` 路径。
    #[test]
    fn client_receives_config_on_connect() {
        // 复现真机：overlay 连上 IPC、发 Hello，服务端立刻 push_config。
        // 界面必须能读到 Config —— 否则会显示 "--"（日志里正是
        // "6 秒内未收到服务配置"）。
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use std::time::Duration;

        let (hub, dir) = fixture("cfg-on-connect");
        let stop = Arc::new(AtomicBool::new(false));
        let name = format!("cladm-cfg-{}", std::process::id());
        let hub2 = hub.clone();
        let stop2 = stop.clone();
        let n = name.clone();
        let srv = std::thread::spawn(move || {
            cladm_win::pipe::serve(&n, stop2, move |conn| handle_conn(&hub2, conn));
        });
        std::thread::sleep(Duration::from_millis(300));

        let mut c = cladm_win::pipe::connect(&name, 10, Duration::from_millis(100))
            .expect("客户端应能连上");
        let hello = serde_json::to_string(&ClientToService::Hello {
            pid: Some(1),
            version: Some("test".into()),
            session: None,
        })
        .unwrap();
        c.write_line(&hello).expect("发 Hello");

        // push_config 先发 Config、再发 DisplayName；但测试并行跑时所有连接共享
        // 同一个推送列表，别的测试的广播可能先到 —— 所以不要求"第一条"，只要
        // 若干条内能读到 Config 即可。
        let mut got = None;
        for _ in 0..32 {
            let line = c.read_line().expect("读一行").expect("不应 EOF");
            let msg: ServiceToClient = serde_json::from_str(&line).expect("应是可解析的服务消息");
            if let ServiceToClient::Config { seat, .. } = msg {
                got = Some(seat.seat_id);
                break;
            }
        }
        let seat_id = got.expect("连接后应能读到 Config");
        assert!(!seat_id.is_empty(), "Config 里应带座位号");

        stop_pipe_server(&name, &stop, srv);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 界面主动拉配置（RequestConfig）必须换来一份 Config。
    ///
    /// 真机 60 台只有 4 台显示机号/IP/主机名 —— 推送不可靠，改成界面
    /// 每几秒拉一次。这里验证"拉"这一路是通的。
    #[test]
    fn request_config_replies_with_config() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use std::time::Duration;

        let (hub, dir) = fixture("request-config");
        let stop = Arc::new(AtomicBool::new(false));
        let name = format!("cladm-reqcfg-{}", std::process::id());
        let hub2 = hub.clone();
        let stop2 = stop.clone();
        let n = name.clone();
        let srv = std::thread::spawn(move || {
            cladm_win::pipe::serve(&n, stop2, move |conn| handle_conn(&hub2, conn));
        });
        std::thread::sleep(Duration::from_millis(300));

        let mut c = cladm_win::pipe::connect(&name, 10, Duration::from_millis(100))
            .expect("客户端应能连上");

        // 先把接入时推的那条 Config（以及紧随的 DisplayName）读掉。
        for _ in 0..32 {
            let line = c.read_line().expect("读").expect("不应 EOF");
            let msg: ServiceToClient = serde_json::from_str(&line).expect("可解析");
            if matches!(msg, ServiceToClient::Config { .. }) {
                break;
            }
        }

        // 发请求：应再收到一份 Config。
        let req = serde_json::to_string(&ClientToService::RequestConfig).unwrap();
        c.write_line(&req).expect("发 RequestConfig");
        let mut got = false;
        for _ in 0..32 {
            let line = c.read_line().expect("读").expect("不应 EOF");
            let msg: ServiceToClient = serde_json::from_str(&line).expect("可解析");
            if matches!(msg, ServiceToClient::Config { .. }) {
                got = true;
                break;
            }
        }
        assert!(got, "RequestConfig 应换来一份 Config");

        stop_pipe_server(&name, &stop, srv);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn push_rollcall_start_enqueues_message() {
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;

        let (hub, dir) = fixture("rc-push");
        let out = dir.join("out.ndjson");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&out)
            .unwrap();
        let id = register(Arc::new(Mutex::new(file)));

        push_rollcall_start(&hub, 7, vec!["张三".into(), "李四".into()], RollMode::Pick);

        // 写线程是异步的，等它落盘
        let mut text = String::new();
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(50));
            text = std::fs::read_to_string(&out).unwrap_or_default();
            if text.contains("roll_call_start") {
                break;
            }
        }
        unregister(id);

        assert!(
            text.contains("\"t\":\"roll_call_start\""),
            "应写入 roll_call_start，实际: {text}"
        );
        assert!(text.contains("\"session_id\":7"));
        assert!(text.contains("\"mode\":\"pick\""));
        assert!(hub.rollcall_active(7), "下发后场次应处于活跃");
        let _ = AtomicBool::new(false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 学生提交姓名：姓名落到 Hub、场次结束、事件进 spool。
    #[test]
    fn roll_pick_updates_state_and_spools_event() {
        let (hub, dir) = fixture("rc-pick");
        hub.begin_rollcall(7, RollMode::Pick);

        let ended = handle_client_msg(
            &hub,
            ClientToService::RollPick {
                session_id: 7,
                name: "张三".into(),
                mode: RollMode::Pick,
                matched: true,
            },
        );

        assert!(!ended, "提交后连接应继续");
        assert_eq!(hub.display_name().as_deref(), Some("张三"), "姓名应落到 Hub");
        assert!(!hub.rollcall_active(7), "提交后场次应结束");

        let spool = std::fs::read_to_string(dir.join("spool.ndjson")).unwrap_or_default();
        assert_eq!(
            spool.matches("roll_picked").count(),
            1,
            "应恰好一条 roll_picked，实际: {spool}"
        );
        assert!(spool.contains("张三"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 过期场次的提交必须被忽略：学生拖到下一场才点，不能算数。
    #[test]
    fn stale_roll_pick_is_ignored() {
        let (hub, dir) = fixture("rc-stale");
        hub.begin_rollcall(7, RollMode::Pick);

        handle_client_msg(
            &hub,
            ClientToService::RollPick {
                session_id: 8,
                name: "李四".into(),
                mode: RollMode::Pick,
                matched: true,
            },
        );

        assert_eq!(hub.display_name(), None, "过期提交不应写入姓名");
        assert!(hub.rollcall_active(7), "过期提交不应结束当前场次");
        let spool = std::fs::read_to_string(dir.join("spool.ndjson")).unwrap_or_default();
        assert!(
            !spool.contains("roll_picked"),
            "过期提交不应产生事件，实际: {spool}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 学生关掉弹窗没选，要留下"未点到"的痕迹，不能静默。
    #[test]
    fn roll_dismiss_records_event() {
        let (hub, dir) = fixture("rc-dismiss");
        hub.begin_rollcall(9, RollMode::Typed);

        handle_client_msg(&hub, ClientToService::RollDismiss { session_id: 9 });

        assert!(!hub.rollcall_active(9));
        assert_eq!(hub.display_name(), None);
        let spool = std::fs::read_to_string(dir.join("spool.ndjson")).unwrap_or_default();
        assert!(
            spool.contains("roll_dismissed"),
            "应记录未选择事件，实际: {spool}"
        );
        assert!(spool.contains("\"session_id\":9"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
