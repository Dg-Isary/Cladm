//! 界面进程与服务之间的桥：占用命名管道，收策略、送卡键事件。

use std::collections::HashMap;
use std::fs::File;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cladm_proto::ipc::{encode, ClientToService, ServiceToClient};
use cladm_proto::{AppearancePolicy, DismissMode, KeyPolicy, OverlayPolicy, RollMode, SeatInfo};

/// 下课提示的当前状态（窗口晚于事件就绪时用来补状态）。
#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DismissalInfo {
    pub session_id: u64,
    pub ordinal: u32,
    pub total: u32,
    pub seconds: u32,
    pub reason: String,
    pub mode: DismissMode,
    /// 提示种类：空/`dismissal` = 下课；`netdown` = 断网重启警告；`uninstall` = 卸载重启警告。
    pub kind: String,
}
use cladm_win::pipe;
use tauri::{AppHandle, Emitter, Manager};


type Writer = Arc<Mutex<File>>;

/// 是否已经收到过服务配置（诊断用）。
static GOT_CONFIG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// 解析失败只记一次（避免每行都刷）。
static PARSE_FAIL_LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub struct Bridge {
    app: AppHandle,
    /// 与服务的连接写端。未连接时为 None，事件直接丢弃（钩子不能阻塞）。
    writer: Mutex<Option<Writer>>,
    /// 当前卡键策略，用于本地聚合"疑似硬件故障"。
    key_policy: Mutex<KeyPolicy>,
    /// 每个键最近的卡键时间点。
    /// 卡键"疑似故障"计数（真正的判定在 cladm-guard，这里保留结构给以后的面板用）。
    #[allow(dead_code)]
    suspect: Mutex<HashMap<String, Vec<Instant>>>,
    connected: Mutex<bool>,
    /// 当前未结束的点名场次：界面窗口晚于事件创建时靠它补状态。
    pending_rollcall: Mutex<Option<(u64, RollMode, Vec<String>)>>,
    /// 正在显示的下课提示。
    pending_dismissal: Mutex<Option<DismissalInfo>>,
    /// 下课期间持续抢回焦点的开关。
    focus_guard: Mutex<Option<Arc<std::sync::atomic::AtomicBool>>>,
    /// 最后一次收到的座位与悬浮策略。
    ///
    /// 为什么要缓存：服务在管道连上的一瞬间就推 Config，而 WebView 页面那时
    /// 还没执行到 `listen("overlay")` —— 事件直接丢掉，悬浮条就永远显示 `--`。
    /// 窗口加载完后主动问一次这里，把状态补上。
    last_overlay: Mutex<Option<serde_json::Value>>,
    /// 最后一次收到的姓名（`None` 表示明确清除）。
    last_name: Mutex<Option<Option<String>>>,
    /// 最后一次收到的信息条文字外观（教师端策略）。
    last_appearance: Mutex<Option<serde_json::Value>>,
}

impl Bridge {
    /// 建立桥并启动后台连接线程。
    pub fn start(app: AppHandle) -> Arc<Self> {
        // 先用本机信息把界面点亮：座位号 / IP / 主机名本来就能在本机算出来，
        // 不该等服务的 Config 推送。姓名（点名结果）必须等服务推，不在这里。
        // 服务 Config 到了以后会覆盖这份（那里可能有 seat_id_override 等）。
        let local = local_seat_info();
        let seeded = serde_json::json!({
            "seat": local,
            "shortId": short_seat_id(&local),
            "overlay": OverlayPolicy::default(),
            "appearance": serde_json::to_value(AppearancePolicy::default()).unwrap_or(serde_json::Value::Null),
            "local": true,
        });
        let b = Arc::new(Self {
            app,
            writer: Mutex::new(None),
            key_policy: Mutex::new(KeyPolicy::default()),
            suspect: Mutex::new(HashMap::new()),
            connected: Mutex::new(false),
            pending_rollcall: Mutex::new(None),
            pending_dismissal: Mutex::new(None),
            focus_guard: Mutex::new(None),
            last_overlay: Mutex::new(Some(seeded)),
            last_name: Mutex::new(None),
            last_appearance: Mutex::new(Some(serde_json::to_value(AppearancePolicy::default()).unwrap_or(serde_json::Value::Null))),
        });

        let inner = b.clone();
        std::thread::Builder::new()
            .name("cladm-client-ipc".into())
            .spawn(move || inner.connect_loop())
            .ok();

        // 主动拉取配置：服务端「连上就推」不可靠 —— 真机 60 台里只有 4 台
        // 显示了机号/IP/主机名，说明那一下推送丢了就是永久 "--"。
        // 没拿到配置时每 2 秒拉一次；拿到后每 20 秒刷新一次（IP 可能变）。
        let poller = b.clone();
        std::thread::Builder::new()
            .name("cladm-client-cfgpoll".into())
            .spawn(move || poller.config_poll_loop())
            .ok();

        b
    }

    fn config_poll_loop(self: Arc<Self>) {
        let mut ticks: u32 = 0;
        loop {
            std::thread::sleep(Duration::from_secs(2));
            let online = *self
                .connected
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if !online {
                ticks = 0;
                continue;
            }
            let got = GOT_CONFIG.load(std::sync::atomic::Ordering::Relaxed);
            ticks += 1;
            if got && ticks < 10 {
                continue; // 拿到之后每 20 秒拉一次刷新
            }
            ticks = 0;
            let _ = self.send_raw(&encode(&ClientToService::RequestConfig));
        }
    }

    fn connect_loop(self: Arc<Self>) {
        let mut attempts: u32 = 0;

        // 6 秒内没收到服务配置就记一条：界面此时会一直显示 "--"。
        let watchdog = self.clone();
        std::thread::Builder::new()
            .name("cladm-client-cfgwatch".into())
            .spawn(move || {
                std::thread::sleep(Duration::from_secs(6));
                if !GOT_CONFIG.load(std::sync::atomic::Ordering::Relaxed) {
                    crate::diag_global("6 秒内未收到服务配置（界面会显示 --）");
                }
                let _ = &watchdog;
            })
            .ok();

        loop {
            // 服务可能还没起来（开机顺序），带重试。
            match pipe::connect(
                cladm_proto::ipc::PIPE_NAME,
                3,
                Duration::from_millis(400),
            ) {
                Ok(mut conn) => {
                    {
                        let mut w = self.writer.lock().unwrap_or_else(|p| p.into_inner());
                        *w = Some(conn.writer());
                    }
                    *self.connected.lock().unwrap_or_else(|p| p.into_inner()) = true;
                    tracing::info!("已连接服务 IPC");
                    crate::diag_global("IPC 已连接服务");

                    let hello = ClientToService::Hello {
                        pid: Some(std::process::id()),
                        version: Some(env!("CARGO_PKG_VERSION").to_string()),
                        session: None,
                    };
                    let _ = self.send_raw(&encode(&hello));

                    loop {
                        match conn.read_line() {
                            Ok(Some(line)) => {
                                if line.trim().is_empty() {
                                    continue;
                                }
                                match serde_json::from_str::<ServiceToClient>(&line) {
                                    Ok(msg) => self.handle(msg),
                                    Err(e) => {
                                        // 以前是 debug：真机上"连上了却一直显示 --"时
                                        // 完全看不出是**解析失败**（新旧版本 proto 不一致、
                                        // 或消息被截断）还是**根本没收到**。
                                        // 只在第一次失败时记，避免每行都刷。
                                        if !PARSE_FAIL_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                                            tracing::warn!("无法解析服务消息: {e}；原文前 200 字: {}", &line.chars().take(200).collect::<String>());
                                        }
                                    }
                                }
                            }
                            Ok(None) => {
                                tracing::info!("服务端关闭 IPC");
                                break;
                            }
                            Err(e) => {
                                tracing::warn!("IPC 读取出错: {e}");
                                break;
                            }
                        }
                    }

                    {
                        let mut w = self.writer.lock().unwrap_or_else(|p| p.into_inner());
                        *w = None;
                    }
                    *self.connected.lock().unwrap_or_else(|p| p.into_inner()) = false;
                }
                Err(e) => {
                    // 连不上**不能静默**：界面会一直显示 "--"，
                    // 老师只看到"机号不显示"，看不到原因。
                    // 第 1 次与之后每 10 次记一条，避免刷日志。
                    attempts += 1;
                    if attempts == 1 || attempts % 10 == 0 {
                        crate::diag_global(&format!("IPC 连接失败（第 {attempts} 次）：{e}"));
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
            std::thread::sleep(Duration::from_millis(800));
        }
    }

    fn send_raw(&self, line: &str) -> bool {
        let guard = self.writer.lock().unwrap_or_else(|p| p.into_inner());
        match guard.as_ref() {
            Some(w) => pipe::write_shared(w, line).is_ok(),
            None => false,
        }
    }

    /// 发一条消息（点名选择等由命令调用）。
    pub fn send(&self, msg: &ClientToService) {
        let _ = self.send_raw(&encode(msg));
    }

    fn handle(&self, msg: ServiceToClient) {
        match msg {
            ServiceToClient::Config {
                seat,
                overlay,
                key,
                appearance,
            } => {
                if !GOT_CONFIG.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    crate::diag_global(&format!(
                        "收到服务配置：seat_id={} hostname={}",
                        seat.seat_id, seat.hostname
                    ));
                }
                // 策略里的悬浮条偏移已不再生效：两个窗口的位置由 main.rs 按
                // 固定规则摆放（右上角 / 托盘左侧），常驻且不可关。
                // 卡键阈值下发到 keymon 进程由它自己消费；界面进程只保留一份用于展示。
                *self.key_policy.lock().unwrap_or_else(|p| p.into_inner()) = key;

                self.emit_overlay(&seat, &overlay);
                // 信息条文字外观：教师端策略 → 广播给两个信息条窗口
                if let Ok(ap) = serde_json::to_value(&appearance) {
                    *self
                        .last_appearance
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) = Some(ap.clone());
                    let _ = self.app.emit("appearance-changed", ap);
                }
            }
            ServiceToClient::Message {
                text,
                timeout_secs,
            } => {
                tracing::info!("教师端消息: {text}（{timeout_secs}s）");
                let _ = self.app.emit(
                    "teacher-message",
                    serde_json::json!({ "text": text, "timeoutSecs": timeout_secs }),
                );
            }
            ServiceToClient::LockScreen { on } => {
                // 界面在用户会话，这里 LockWorkStation 才真的锁得掉。
                // 服务在 session 0 调必然失败（以前就是这么坏的）。
                if on {
                    match cladm_win::sys::lock_workstation() {
                        Ok(()) => tracing::info!("已按教师要求锁定工作站"),
                        Err(e) => tracing::warn!("锁屏失败: {e}"),
                    }
                }
            }
            ServiceToClient::DisplayName { name } => {
                // 同样缓存：页面晚加载时靠快照补。
                *self.last_name.lock().unwrap_or_else(|p| p.into_inner()) = Some(name.clone());
                let _ = self.app.emit("display-name", serde_json::json!({ "name": name }));
            }
            ServiceToClient::RollCallStart {
                session_id,
                names,
                mode,
            } => {
                *self
                    .pending_rollcall
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) =
                    Some((session_id, mode, names.clone()));
                crate::diag_global(&format!(
                    "收到点名开始：场次 {session_id}，{} 个名字，模式 {:?}",
                    names.len(),
                    mode
                ));
                self.show_rollcall_window();
                let _ = self.app.emit(
                    "rollcall-start",
                    serde_json::json!({
                        "sessionId": session_id,
                        "names": names,
                        "mode": mode,
                    }),
                );
            }
            ServiceToClient::RollCallStop { session_id } => {
                *self
                    .pending_rollcall
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = None;
                if let Some(w) = self.app.get_webview_window("rollcall") {
                    let _ = w.hide();
                }
                let _ = self.app.emit(
                    "rollcall-stop",
                    serde_json::json!({ "sessionId": session_id }),
                );
            }
            ServiceToClient::Dismissal {
                session_id,
                ordinal,
                total,
                seconds,
                reason,
                mode,
                kind,
            } => {
                self.show_dismissal(DismissalInfo {
                    session_id,
                    ordinal,
                    total,
                    seconds,
                    reason,
                    mode,
                    kind,
                });
            }
            ServiceToClient::DismissalCancelled { session_id } => {
                // 只关闭对应场次，避免把新一场误关掉。
                let current = self.pending_dismissal().map(|d| d.session_id);
                if current == Some(session_id) {
                    self.hide_dismissal();
                }
            }
            ServiceToClient::RollReject {
                session_id,
                name,
                reason,
                remaining,
            } => {
                // 代点被拒：服务端已经把本地姓名撤掉并推了新 config，
                // 这里只负责用"剩余名单"重开弹窗，让这台机器立刻能改选。
                if let Some(slot) = self
                    .pending_rollcall
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_mut()
                {
                    slot.2 = remaining.clone();
                }
                self.show_rollcall_window();
                let _ = self.app.emit(
                    "roll-reject",
                    serde_json::json!({
                        "sessionId": session_id,
                        "name": name,
                        "reason": reason,
                    }),
                );
                let _ = self.app.emit(
                    "rollcall-start",
                    serde_json::json!({
                        "sessionId": session_id,
                        "names": remaining,
                        "mode": RollMode::Pick,
                        "reason": reason,
                    }),
                );
            }
            ServiceToClient::Ping => {
                let _ = self.app.emit("service-ping", ());
            }
            ServiceToClient::RollConfirm {
                session_id,
                name,
                ok,
                reason,
            } => {
                // 老师对学生的选择作出了决定：确认 → 清掉待办（界面显示已确认）；
                // 退回 → 保留待办，界面回到可重选的状态。
                if ok {
                    self.clear_pending_rollcall();
                    // 老师确认后，学生端点名窗口**自动退出**：
                    // 先让「已确认」提示显示一会儿，再把窗口藏起来（不再占着屏幕）。
                    let app = self.app.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(1500));
                        if let Some(w) = app.get_webview_window("rollcall") {
                            let _ = w.hide();
                        }
                    });
                }
                let _ = self.app.emit(
                    "roll-confirm",
                    serde_json::json!({
                        "sessionId": session_id,
                        "name": name,
                        "ok": ok,
                        "reason": reason,
                    }),
                );
            }
        }
    }

    /// 处理下课提示：显示全屏窗、持续抢焦点。
    fn show_dismissal(&self, info: DismissalInfo) {
        let payload = serde_json::json!({
            "sessionId": info.session_id,
            "ordinal": info.ordinal,
            "total": info.total,
            "seconds": info.seconds,
            "reason": info.reason,
            "mode": info.mode,
            "kind": if info.kind.is_empty() { "dismissal" } else { info.kind.as_str() },
        });
        *self
            .pending_dismissal
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(info);

        if let Some(w) = self.app.get_webview_window("dismissal") {
            let _ = w.show();
            let _ = w.set_focus();
            let _ = w.set_always_on_top(true);
        }
        let _ = self.app.emit("dismissal", payload);

        // 持续抢回焦点：学生 Alt+Tab 切走也能被拉回来。
        // 服务端的关机计时不受此影响，这只是让提示真的"挡住"。
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
        {
            let mut slot = self.focus_guard.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(old) = slot.take() {
                old.store(false, std::sync::atomic::Ordering::SeqCst);
            }
            *slot = Some(flag.clone());
        }
        let app = self.app.clone();
        std::thread::Builder::new()
            .name("cladm-dismiss-focus".into())
            .spawn(move || {
                while flag.load(std::sync::atomic::Ordering::SeqCst) {
                    if let Some(w) = app.get_webview_window("dismissal") {
                        let _ = w.set_focus();
                    }
                    std::thread::sleep(Duration::from_millis(800));
                }
            })
            .ok();
    }

    fn hide_dismissal(&self) {
        if let Some(flag) = self
            .focus_guard
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            flag.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        *self
            .pending_dismissal
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        if let Some(w) = self.app.get_webview_window("dismissal") {
            let _ = w.hide();
        }
        let _ = self.app.emit("dismissal-cancelled", ());
    }

    /// 文件标记触发的整机重启警告（卸载学生端时服务可能已停）：
    /// 复用下课全屏倒计时窗，kind 为 `uninstall`（界面文案换成“正在卸载 / 即将重启”）。
    pub fn show_reboot_notice(&self, kind: &str, seconds: u32, reason: &str) {
        self.show_dismissal(DismissalInfo {
            // 合成场次号：与真实下课场次（小整数）不冲突，DismissalCancelled 不会误关。
            session_id: 0x5245_424F_4F54_0001,
            ordinal: 0,
            total: 0,
            seconds,
            reason: reason.to_string(),
            mode: DismissMode::Restart,
            kind: kind.to_string(),
        });
    }

    /// 下课窗口晚于事件就绪时，问一次当前状态。
    pub fn pending_dismissal(&self) -> Option<DismissalInfo> {
        self.pending_dismissal
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 点名窗口加载完后主动问一次当前状态，避免错过启动时的事件。
    pub fn pending_rollcall(&self) -> Option<(u64, RollMode, Vec<String>)> {
        self.pending_rollcall
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 学生选完/取消后清掉待办，避免重复弹窗。
    pub fn clear_pending_rollcall(&self) {
        *self
            .pending_rollcall
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// 弹出点名名单窗口。**任何一步失败都要留一条日志** ——
    /// 之前这里是 `let _ = w.show();`：窗口找不到或显示失败都静默，
    /// 老师端只知道"学生端没弹窗"，查不出是哪个环节断的。
    fn show_rollcall_window(&self) {
        match self.app.get_webview_window("rollcall") {
            Some(w) => {
                if let Err(e) = w.show() {
                    tracing::warn!("点名窗口显示失败: {e}");
                    crate::diag_global(&format!("点名窗口显示失败: {e}"));
                }
                if let Err(e) = w.set_focus() {
                    tracing::warn!("点名窗口置前失败: {e}");
                }
            }
            None => {
                tracing::warn!("找不到点名窗口 rollcall —— 学生端弹不出名单");
                crate::diag_global("找不到点名窗口 rollcall —— 学生端弹不出名单");
            }
        }
    }

    fn emit_overlay(&self, seat: &SeatInfo, overlay: &OverlayPolicy) {
        let payload = serde_json::json!({
            "seat": seat,
            "shortId": short_seat_id(seat),
            "overlay": overlay,
        });
        // 先存再发：晚加载的窗口靠快照补，不依赖它有没有赶上这次广播。
        *self.last_overlay.lock().unwrap_or_else(|p| p.into_inner()) = Some(payload.clone());
        let _ = self.app.emit("overlay", payload);
    }

    /// 当前缓存的座位/策略快照（窗口加载完后主动问一次）。
    pub fn overlay_snapshot(&self) -> Option<serde_json::Value> {
        self.last_overlay
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 当前缓存的姓名快照。
    pub fn name_snapshot(&self) -> Option<Option<String>> {
        self.last_name
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 当前缓存的信息条外观快照（教师端策略下发；还没收到就是 None）。
    pub fn appearance_snapshot(&self) -> Option<serde_json::Value> {
        self.last_appearance
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 收到一次卡键判定。
    #[allow(dead_code)]
    pub fn on_key_stuck(&self, ev: &cladm_win::keyboard::KeyEvent) {
        self.send(&ClientToService::KeyStuck {
            vk: ev.vk,
            key: ev.key_name.clone(),
            held_ms: ev.held_ms,
            repeats: ev.repeats,
            title: ev.foreground_title.clone(),
        });

        // 本地聚合：同一按键在窗口内反复卡键 → 大概率是硬件问题。
        let (window_ms, threshold) = {
            let p = self.key_policy.lock().unwrap_or_else(|p| p.into_inner());
            (p.suspect_window_ms.max(60_000), p.suspect_count.max(2))
        };
        let window = Duration::from_millis(window_ms as u64);
        let mut map = self.suspect.lock().unwrap_or_else(|p| p.into_inner());
        let entry = map.entry(ev.key_name.clone()).or_default();
        entry.retain(|t| t.elapsed() <= window);
        entry.push(Instant::now());
        if entry.len() as u32 == threshold {
            let occurrences = entry.len() as u32;
            drop(map);
            tracing::warn!("{} 在窗口内卡键 {occurrences} 次，上报疑似故障", ev.key_name);
            self.send(&ClientToService::KeySuspect {
                key: ev.key_name.clone(),
                occurrences,
                window_ms,
            });
        }
    }

    #[allow(dead_code)]
    pub fn is_connected(&self) -> bool {
        *self.connected.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// 本机自己算一份座位信息（座位号 / 主机名 / IP / MAC / 用户 / 系统 / 版本）。
///
/// 与服务端 `Hub::resolve_seat` 用同一套规则（`seat_id_from_hostname` 已搬到
/// cladm-proto）。本机没有 seat_id_override 的信息，等服务 Config 到了以服务为准。
pub fn local_seat_info() -> SeatInfo {
    let hostname = cladm_win::sys::computer_name();
    let seat_id = cladm_proto::seat_id_from_hostname(&hostname);
    SeatInfo {
        seat_id,
        hostname,
        ip: cladm_win::netinfo::primary_ipv4()
            .map(|i| i.to_string())
            .unwrap_or_default(),
        mac: cladm_win::netinfo::primary_mac(),
        user: cladm_win::sys::user_name(),
        os: cladm_win::sys::os_description(),
        agent_version: env!("CARGO_PKG_VERSION").to_string(),
    }
}

/// 机号的"大字显示"。
///
/// 老师的要求：数字座位号显示 **st60 → 60** 这种两位数字，字号最大；
/// 但**没有数字的名字（如主机名 Master）要原样显示，不能截成 er**。
/// 规则：末段有数字就取最后两位数字；没有数字就返回整个 seat_id。
pub fn short_seat_id(seat: &SeatInfo) -> String {
    let raw = if seat.seat_id.trim().is_empty() {
        seat.hostname.trim()
    } else {
        seat.seat_id.trim()
    };
    if raw.is_empty() {
        return "--".to_string();
    }
    let digits: String = raw
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<Vec<char>>()
        .into_iter()
        .rev()
        .collect();
    if !digits.is_empty() {
        let n = digits.len();
        return digits[n.saturating_sub(2)..].to_string();
    }
    // 末尾不是数字（例如主机名 "Master"）：整段显示。
    raw.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seat(id: &str) -> SeatInfo {
        SeatInfo {
            seat_id: id.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn short_id_takes_last_two_digits() {
        assert_eq!(short_seat_id(&seat("st60")), "60");
        assert_eq!(short_seat_id(&seat("st01")), "01");
        assert_eq!(short_seat_id(&seat("jf07")), "07");
        assert_eq!(short_seat_id(&seat("room-105")), "05");
    }

    #[test]
    fn short_id_keeps_full_name_when_no_digits() {
        // 主机名 Master 这类没有数字的：显示完整名字，不能截成 "er"。
        assert_eq!(short_seat_id(&seat("Master")), "Master");
        assert_eq!(short_seat_id(&seat("abc")), "abc");
        assert_eq!(short_seat_id(&seat("x")), "x");
        assert_eq!(short_seat_id(&seat("")), "--");
        // seat_id 为空时退回 hostname，同样整段显示。
        let s = SeatInfo {
            seat_id: String::new(),
            hostname: "Master".into(),
            ..Default::default()
        };
        assert_eq!(short_seat_id(&s), "Master");
    }
}
