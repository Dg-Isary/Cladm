//! 服务内部的共享状态：策略、spool、座位身份、实时链路状态。
//!
//! 所有子系统（断网监测、极域守护、游戏拦截、IPC、教师链路）都通过这里
//! 记录事件，避免各自持有一份 spool 或互相直接调用。

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use cladm_proto::{
    encode_line, AgentConfig, AgentMsg, Event, Heartbeat, LinkState, RollMode, SeatInfo,
};
use cladm_win::netinfo::LinkSnapshot;

use crate::config::Paths;
use crate::spool::Spool;

/// 姓名落盘文件名（数据目录，**不还原**）。
const DISPLAY_NAME_FILE: &str = "display-name.json";

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 保留时长换算成毫秒；0 表示"一直保留"。
pub fn ttl_ms(hours: u32) -> i64 {
    hours as i64 * 3_600_000
}

/// 读回落盘的姓名与写入时刻。
///
/// **不再按开机时刻清空**：姓名要保持到下次上机，只有超过保留时长才断。
/// `ttl_ms` 为 0 时永不因超时而清空。
fn load_display_name(root: &std::path::Path, ttl: i64) -> Option<(String, i64)> {
    let path = root.join(DISPLAY_NAME_FILE);
    let text = std::fs::read_to_string(&path).ok()?;
    let v: serde_json::Value = cladm_proto::parse_json_tolerant(&text)?;
    let name = v.get("name")?.as_str()?.trim().to_string();
    if name.is_empty() {
        return None;
    }
    let ts = v.get("ts_ms").and_then(|x| x.as_i64()).unwrap_or(0);
    if ttl > 0 && now_ms() - ts > ttl {
        tracing::info!("姓名已超过保留时长（{} 小时），清空", ttl / 3_600_000);
        let _ = std::fs::remove_file(&path);
        return None;
    }
    Some((name, ts))
}

fn save_display_name(root: &std::path::Path, name: Option<&str>) {
    let path = root.join(DISPLAY_NAME_FILE);
    match name {
        Some(n) => {
            let body = serde_json::json!({ "name": n, "ts_ms": now_ms() });
            if let Err(e) = std::fs::write(&path, body.to_string()) {
                tracing::warn!("写姓名落盘失败: {e}");
            }
        }
        None => {
            let _ = std::fs::remove_file(&path);
        }
    }
}

pub struct Hub {
    pub paths: Paths,
    /// 当前生效策略。教师端下发后整体替换。
    pub cfg: RwLock<AgentConfig>,
    pub spool: Spool,
    /// 服务停止信号，所有循环都应该轮询它。
    pub stop: Arc<AtomicBool>,
    pub seat: RwLock<SeatInfo>,

    // ---- 实时状态（心跳用）----
    pub eclass_alive: AtomicBool,
    pub client_alive: AtomicBool,
    pub teacher_connected: AtomicBool,
    pub config_rev: AtomicU64,
    pub started_at: Instant,

    // ---- 断网判定 ----
    pub link: Mutex<LinkSnapshot>,
    /// 最近一次与教师端成功交互的时间（用于判定 NoTeacher）。
    pub last_teacher_ok: Mutex<Option<Instant>>,

    // ---- 唤醒教师链路立即发送 ----
    wake: Mutex<bool>,
    cond: Condvar,

    /// 配置版本号，IPC 用它推送「策略已更新」。
    pub ipc_epoch: AtomicU32,
    seq: AtomicU64,

    // ---- 点名 ----
    /// 本座位当前显示的姓名（点名结果或教师手写）。
    pub display_name: RwLock<Option<String>>,
    /// 姓名写入时刻（毫秒），用于按保留时长过期。
    pub display_name_ts: RwLock<i64>,
    /// 正在进行的点名场次与其弹窗形态；`None` 表示没有点名在跑。
    pub active_rollcall: Mutex<Option<(u64, RollMode)>>,
    /// 正在排队的下课场次与它的取消令牌。
    pub active_dismissal: Mutex<Option<(u64, Arc<std::sync::atomic::AtomicBool>)>>,

    // ---- 浏览记录去重 ----
    /// `标签页标识 → (上次的 URL, 收到时刻 ms)`。
    ///
    /// 扩展在同一个标签页上会反复触发同一条记录（页面根本没刷新），
    /// 不抑制的话教师端同一链接会刷出一串重复行。
    browse_seen: Mutex<std::collections::HashMap<String, (String, i64)>>,
}

/// 同一标签页、同一 URL 在这么短时间内重复上报，视为同一次浏览。
///
/// 用时间窗而不是"URL 变了才记"：学生隔一会儿重新打开同一个页面是**真实行为**，
/// 该留痕；而扩展那种几秒内的重复触发不该留。
const BROWSE_DEDUP_WINDOW_MS: i64 = 60_000;

use std::sync::Arc;

impl Hub {
    pub fn new(paths: Paths, cfg: AgentConfig, spool: Spool, stop: Arc<AtomicBool>) -> Self {
        let seat = resolve_seat(&cfg);
        let rev = cfg.rev;
        // 姓名要先读出来（paths 马上会被移进结构体）。
        let ttl = ttl_ms(cfg.name_ttl_hours);
        let (persisted_name, persisted_ts) = match load_display_name(&paths.root, ttl) {
            Some((n, ts)) => (Some(n), ts),
            None => (None, 0),
        };
        Self {
            paths,
            cfg: RwLock::new(cfg),
            spool,
            stop,
            seat: RwLock::new(seat),
            eclass_alive: AtomicBool::new(false),
            client_alive: AtomicBool::new(false),
            teacher_connected: AtomicBool::new(false),
            config_rev: AtomicU64::new(rev),
            started_at: Instant::now(),
            link: Mutex::new(LinkSnapshot::default()),
            last_teacher_ok: Mutex::new(None),
            wake: Mutex::new(false),
            cond: Condvar::new(),
            ipc_epoch: AtomicU32::new(0),
            seq: AtomicU64::new(0),
            display_name: RwLock::new(persisted_name),
            display_name_ts: RwLock::new(persisted_ts),
            active_rollcall: Mutex::new(None),
            active_dismissal: Mutex::new(None),
            browse_seen: Mutex::new(std::collections::HashMap::new()),
        }
    }


    pub fn config(&self) -> AgentConfig {
        self.cfg.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// 整体替换策略，返回是否有变化。
    ///
    /// **座位号只认本机**：教师端下发的策略里如果带了 `seat_id_override`，
    /// 那是别的机器的设置，绝不能套到本机头上 —— 否则所有学生机会抢同一个
    /// 座位号，教师端注册表按座位号做 key、互相顶掉，
    /// 结果就是点名/锁屏/消息投不进去、事件与浏览记录也一起丢。
    pub fn set_config(&self, mut new: AgentConfig) -> bool {
        let local_override = self
            .cfg
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .seat_id_override
            .clone();
        if new.seat_id_override.is_some() && new.seat_id_override != local_override {
            tracing::warn!(
                "忽略下发的座位号覆盖 {:?}（座位号只认本机配置）",
                new.seat_id_override
            );
        }
        new.seat_id_override = local_override;
        let new = new.normalized();
        let changed = {
            let cur = self.cfg.read().unwrap_or_else(|p| p.into_inner());
            serde_json::to_string(&*cur).ok() != serde_json::to_string(&new).ok()
        };
        if changed {
            *self.cfg.write().unwrap_or_else(|p| p.into_inner()) = new.clone();
            self.config_rev.store(new.rev, Ordering::SeqCst);
            // 座位号不会被下发改动，但 IP 可能变了，所以仍然重解析一次。
            let seat = resolve_seat(&new);
            *self.seat.write().unwrap_or_else(|p| p.into_inner()) = seat;
            self.ipc_epoch.fetch_add(1, Ordering::SeqCst);
            self.wake_link();
        }
        changed
    }

    pub fn seat_info(&self) -> SeatInfo {
        self.seat.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// 记录一条事件：先落 spool（断网也不丢），再唤醒链路立即发送。
    pub fn record(&self, event: Event) {
        let msg = AgentMsg::Event { event };
        if let Err(e) = self.spool.append(&msg) {
            tracing::error!("写入 spool 失败: {e}");
        }
        self.wake_link();
    }

    /// 记录非事件类消息（浏览记录等）。
    ///
    /// 浏览器扩展 POST 上来的浏览记录走这里：先进 spool（数据目录，不还原），
    /// 再由链路线程经统一信道发给教师端。
    pub fn record_msg(&self, msg: AgentMsg) {
        // 浏览记录先过一遍去重：扩展会把同一个标签页的同一条记录反复交上来。
        if let AgentMsg::Browse { record } = &msg {
            if self.browse_is_duplicate(record) {
                tracing::debug!("浏览记录重复已忽略：{}（tab {}）", record.url, record.tab_id);
                return;
            }
        }
        if let Err(e) = self.spool.append(&msg) {
            tracing::error!("写入 spool 失败: {e}");
        }
        self.wake_link();
    }

    /// 这条浏览记录是不是"同一个标签页、同一个 URL"的重复上报。
    ///
    /// 键优先用 `tab_id`（同一标签页里换页面应该各记一条）；
    /// 扩展没给 tab_id 时退化成按 URL 判断，总比不判强。
    fn browse_is_duplicate(&self, rec: &cladm_proto::BrowseRecord) -> bool {
        let key = if rec.tab_id > 0 {
            format!("tab-{}", rec.tab_id)
        } else {
            format!("url-{}", rec.url)
        };
        let now = crate::config::now_ms();
        let mut seen = self
            .browse_seen
            .lock()
            .unwrap_or_else(|p| p.into_inner());

        let dup = seen
            .get(&key)
            .map(|(prev_url, prev_ts)| {
                prev_url == &rec.url && now.saturating_sub(*prev_ts) < BROWSE_DEDUP_WINDOW_MS
            })
            .unwrap_or(false);

        if !dup {
            seen.insert(key, (rec.url.clone(), now));
            // 顺手清掉过期项，避免标签页开开关关键无限长。
            if seen.len() > 200 {
                seen.retain(|_, (_, ts)| now.saturating_sub(*ts) < BROWSE_DEDUP_WINDOW_MS);
            }
        }
        dup
    }

    /// 有人往 spool 里写了东西，通知链路线程别再等。
    pub fn wake_link(&self) {
        if let Ok(mut w) = self.wake.lock() {
            *w = true;
            self.cond.notify_all();
        }
    }

    /// 等待一次唤醒或超时。返回 true 表示有新数据。
    pub fn wait_for_work(&self, timeout: Duration) -> bool {
        let guard = self.wake.lock().unwrap_or_else(|p| p.into_inner());
        let (mut guard, _) = self
            .cond
            .wait_timeout_while(guard, timeout, |w| !*w)
            .unwrap_or_else(|p| p.into_inner());
        let had = *guard;
        *guard = false;
        had
    }

    pub fn mark_teacher_ok(&self) {
        *self.last_teacher_ok.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
    }

    /// 与教师端失联了多久；`None` 表示从未成功过。
    pub fn teacher_lost_for(&self) -> Option<Duration> {
        self.last_teacher_ok
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .map(|t| t.elapsed())
    }

    /// 综合三路证据得出对外展示的链路状态。
    ///
    /// 优先级：介质断开 > 网关不可达 > 连不上教师端 > 正常。
    /// 这个顺序反映“问题离本机多远”，越靠前越确定是学生侧问题。
    pub fn current_link_state(&self) -> LinkState {
        let snap = self.link.lock().unwrap_or_else(|p| p.into_inner()).clone();
        // **教师链路交叉验证**：教师端连着就说明网络确实可用。
        // 机房常见情况是没有默认网关（或网关不在本机路由表里），于是
        // `has_route` 永远是 false —— 只看本地证据会一直报红（教师端看到的就是
        // "网络"标签红），可学生分明在用网。遇到这种矛盾以"能连上教师端"为准。
        let teacher_ok = self.teacher_connected.load(Ordering::Relaxed);

        if !snap.media_ok() && !teacher_ok {
            if !snap.media_connected || !snap.oper_up {
                return LinkState::NoCable;
            }
            return LinkState::NoGateway;
        }
        if snap.gateway_reachable == Some(false) && !teacher_ok {
            return LinkState::NoGateway;
        }
        let cfg = self.config();
        if cfg.net.probe_teacher && !teacher_ok {
            match self.teacher_lost_for() {
                Some(d) if d > Duration::from_secs(20) => return LinkState::NoTeacher,
                _ => {}
            }
        }
        LinkState::Up
    }

    /// 采集一份心跳。
    pub fn heartbeat(&self) -> Heartbeat {
        let cfg = self.config();
        Heartbeat {
            ts_ms: crate::config::now_ms(),
            seq: self.seq.fetch_add(1, Ordering::Relaxed),
            link: self.current_link_state(),
            uptime_secs: self.started_at.elapsed().as_secs(),
            eclass_alive: self.eclass_alive.load(Ordering::Relaxed),
            block_enabled: cfg.block.enabled,
            pending_spool: self.spool.pending_records(),
            client_alive: self.client_alive.load(Ordering::Relaxed),
            config_rev: self.config_rev.load(Ordering::Relaxed),
        }
    }

    /// 编码一条消息为线上行。
    #[allow(dead_code)]
    pub fn encode(&self, msg: &AgentMsg) -> Vec<u8> {
        encode_line(msg)
    }

    // ---- 点名状态 ----

    pub fn display_name(&self) -> Option<String> {
        self.display_name
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 设置（或清除）本座位显示的姓名，返回是否真的变了。
    ///
    /// 落盘到数据目录：服务重启后仍然保留，**只有真正重启电脑才清空**
    /// （靠比对开机时刻判定，见 `load_display_name`）。
    pub fn set_display_name(&self, name: Option<String>) -> bool {
        let next = name
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty());
        let mut cur = self.display_name.write().unwrap_or_else(|p| p.into_inner());
        if *cur == next {
            return false;
        }
        *cur = next.clone();
        drop(cur);
        *self
            .display_name_ts
            .write()
            .unwrap_or_else(|p| p.into_inner()) = if next.is_some() { now_ms() } else { 0 };
        save_display_name(&self.paths.root, next.as_deref());
        self.ipc_epoch.fetch_add(1, Ordering::SeqCst);
        true
    }

    /// 姓名超过保留时长就清空。返回是否真的清了。
    ///
    /// 由守护循环定期调用；清空时 bump `ipc_epoch`，界面会自动收到新状态。
    pub fn expire_display_name(&self) -> bool {
        let ttl = ttl_ms(self.config().name_ttl_hours);
        if ttl <= 0 {
            return false; // 0 = 一直保留
        }
        if self.display_name().is_none() {
            return false;
        }
        let ts = *self
            .display_name_ts
            .read()
            .unwrap_or_else(|p| p.into_inner());
        if now_ms() - ts <= ttl {
            return false;
        }
        tracing::info!("姓名超过保留时长（{} 小时），清空", self.config().name_ttl_hours);
        *self.display_name.write().unwrap_or_else(|p| p.into_inner()) = None;
        *self
            .display_name_ts
            .write()
            .unwrap_or_else(|p| p.into_inner()) = 0;
        save_display_name(&self.paths.root, None);
        self.ipc_epoch.fetch_add(1, Ordering::SeqCst);
        true
    }

    pub fn begin_rollcall(&self, session_id: u64, mode: RollMode) {
        *self.active_rollcall.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((session_id, mode));
    }

    pub fn end_rollcall(&self) {
        *self.active_rollcall.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// 校验场次很重要：学生可能拖到下一场点名才点，迟到的选择不该算数。
    pub fn rollcall_active(&self, session_id: u64) -> bool {
        self.active_rollcall
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .map(|(id, _)| id == session_id)
            .unwrap_or(false)
    }

    /// 当前场次的弹窗形态。
    pub fn rollcall_mode(&self, session_id: u64) -> Option<RollMode> {
        self.active_rollcall
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .filter(|(id, _)| *id == session_id)
            .map(|(_, m)| m)
    }

    // ---- 下课（冒泡式关机/重启）----

    /// 登记一个新的下课场次，返回它的取消令牌。
    ///
    /// 重复下发会顶替上一场（并取消它），避免两场计时器互相干扰。
    pub fn begin_dismissal(
        &self,
        session_id: u64,
    ) -> Arc<std::sync::atomic::AtomicBool> {
        let token = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut slot = self
            .active_dismissal
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some((_, old)) = slot.take() {
            old.store(true, Ordering::SeqCst);
        }
        *slot = Some((session_id, token.clone()));
        token
    }

    pub fn dismissal_session(&self) -> Option<u64> {
        self.active_dismissal
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|(id, _)| *id)
    }

    /// 取消指定场次；返回是否确实取消了一个正在跑的场次。
    pub fn cancel_dismissal(&self, session_id: u64) -> bool {
        let mut slot = self
            .active_dismissal
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        match slot.as_ref() {
            Some((id, token)) if *id == session_id => {
                token.store(true, Ordering::SeqCst);
                *slot = None;
                true
            }
            _ => false,
        }
    }

    /// 计时器正常跑完后清理登记（仅当仍是本场）。
    pub fn clear_dismissal(&self, session_id: u64) {
        let mut slot = self
            .active_dismissal
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if slot.as_ref().map(|(id, _)| *id) == Some(session_id) {
            *slot = None;
        }
    }
}

/// 解析座位号：策略覆盖 > 主机名。
/// 从主机名推导座位号：**从末尾往前取连续数字**，补足两位。
///
/// 末尾不是数字（纯字母 / 字母结尾）就直接用主机名。
///
/// | 主机名 | 座位号 | 说明 |
/// |---|---|---|
/// | `st01` / `st1` | `01` | 末尾数字，补两位 |
/// | `PC5` | `05` | 同上 |
/// | `st100` | `100` | 超过两位原样，不截断 |
/// | `ISARY-5A3AC6` | `06` | **前面无论多长都只看末尾数字** |
/// | `A3-05` | `05` | 教室号-座位号这种写法也行 |
/// | `st` | `st` | 纯字母：用主机名 |
/// | `st01a` | `st01a` | 字母结尾：用主机名 |
///
/// 所以座位号的写法是自由的（`st01` / `PC1` / `A3-05` 都能归到 `01`、`05`），
/// 老师不用为了让程序认出来去改主机名。
pub fn seat_id_from_hostname(host: &str) -> String {
    let h = host.trim();
    if h.is_empty() {
        return String::new();
    }
    // 从末尾往前收集连续数字。
    let digits: String = h
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<Vec<char>>()
        .into_iter()
        .rev()
        .collect();
    if digits.is_empty() {
        return h.to_string(); // 末尾不是数字
    }
    let n: u64 = digits.parse().unwrap_or(0);
    format!("{n:02}")
}

fn resolve_seat(cfg: &AgentConfig) -> SeatInfo {
    let hostname = cladm_win::sys::computer_name();
    // 教师端显式指定的座位号原样用；否则**从主机名推导**。
    let seat_id = cfg
        .seat_id_override
        .as_deref()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| seat_id_from_hostname(&hostname))
        .trim()
        .to_string();
    // 座位号绝不能为空：教师端注册表按它做 key，空值会让所有机器撞在一起。
    let seat_id = if seat_id.is_empty() {
        let mac = cladm_win::netinfo::primary_mac();
        let fallback = mac.replace([':', '-'], "").to_lowercase();
        let fallback = if fallback.is_empty() {
            format!("unknown-{}", std::process::id())
        } else {
            format!("unknown-{fallback}")
        };
        tracing::warn!("座位号为空，退回 {fallback}");
        fallback
    } else {
        seat_id
    };
    tracing::info!("本机座位号 {}（主机名 {}）", seat_id, hostname);
    let ip = cladm_win::netinfo::primary_ipv4()
        .map(|i| i.to_string())
        .unwrap_or_default();
    SeatInfo {
        seat_id,
        hostname,
        ip,
        mac: cladm_win::netinfo::primary_mac(),
        user: cladm_win::sys::user_name(),
        os: cladm_win::sys::os_description(),
        agent_version: env!("CARGO_PKG_VERSION").to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::default_config;

    fn test_hub() -> (Hub, std::path::PathBuf) {
        // 每个测试用独立目录：测试默认并行跑，共用路径会互相删文件。
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "cladm-hub-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paths = Paths::new(&dir);
        paths.ensure().unwrap();
        let spool = Spool::open(&dir).unwrap();
        let hub = Hub::new(
            paths,
            default_config(),
            spool,
            Arc::new(AtomicBool::new(false)),
        );
        (hub, dir)
    }

    #[test]
    fn duplicate_browse_same_tab_is_dropped() {
        use cladm_proto::BrowseRecord;
        let (hub, dir) = test_hub();
        let rec = |tab: i64, url: &str| BrowseRecord {
            tab_id: tab,
            url: url.to_string(),
            ..Default::default()
        };
        // 同一标签页、同一 URL：第二次算重复。
        assert!(!hub.browse_is_duplicate(&rec(7, "https://a.example/1")));
        assert!(hub.browse_is_duplicate(&rec(7, "https://a.example/1")));
        // 同一标签页换了页面：不算重复（要各记一条）。
        assert!(!hub.browse_is_duplicate(&rec(7, "https://a.example/2")));
        // 另一个标签页打开同一 URL：不算重复。
        assert!(!hub.browse_is_duplicate(&rec(8, "https://a.example/2")));
        // 没有 tab_id 时退化成按 URL 判断。
        assert!(!hub.browse_is_duplicate(&rec(0, "https://b.example/")));
        assert!(hub.browse_is_duplicate(&rec(0, "https://b.example/")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn seat_id_takes_trailing_digits() {
        // 字母 + 数字：取末尾数字补两位（st01 与 st1 是同一个座位号）。
        assert_eq!(seat_id_from_hostname("st01"), "01");
        assert_eq!(seat_id_from_hostname("st1"), "01");
        assert_eq!(seat_id_from_hostname("PC5"), "05");
        assert_eq!(seat_id_from_hostname("st09"), "09");
        // 超过两位原样，不截断。
        assert_eq!(seat_id_from_hostname("st100"), "100");
        // **前面无论多长都只看末尾数字**。
        assert_eq!(seat_id_from_hostname("ISARY-5A3AC6"), "06");
        assert_eq!(seat_id_from_hostname("DESKTOP-ABC123"), "123");
        assert_eq!(seat_id_from_hostname("A3-05"), "05");
        // 纯字母 / 字母结尾：用主机名。
        assert_eq!(seat_id_from_hostname("st"), "st");
        assert_eq!(seat_id_from_hostname("COMPUTER"), "COMPUTER");
        assert_eq!(seat_id_from_hostname("st01a"), "st01a");
        // 空值不 panic。
        assert_eq!(seat_id_from_hostname(""), "");
        assert_eq!(seat_id_from_hostname("   "), "");
        // 两侧空白先清掉。
        assert_eq!(seat_id_from_hostname("  st07  "), "07");
    }

    #[test]
    fn seat_id_is_derived_from_hostname_at_runtime() {
        // 没配覆盖值时，座位号 = 从主机名推导（末尾数字补两位）；
        // 主机名末尾不是数字时就是主机名本身。
        let (hub, dir) = test_hub();
        let seat = hub.seat_info();
        assert!(!seat.seat_id.is_empty());
        assert_eq!(seat.seat_id, seat_id_from_hostname(&seat.hostname));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pushed_override_never_changes_seat_id() {
        // 教师端下发的策略里带座位号覆盖 —— 那是**别的机器**的设置，
        // 绝不能套到本机：否则所有学生机抢同一个座位号，教师端注册表互相顶掉，
        // 点名/锁屏/消息投不进去，事件与浏览记录也一起丢。
        let (hub, dir) = test_hub();
        let before = hub.seat_info().seat_id;

        let mut cfg = default_config();
        cfg.seat_id_override = Some("st07".into());
        cfg.key.stuck_ms = 4321; // 带上别的变化，确认策略确实被应用
        assert!(hub.set_config(cfg), "策略本身有变化，应报告已变更");

        assert_eq!(
            hub.seat_info().seat_id,
            before,
            "下发的座位号覆盖必须被忽略"
        );
        assert_eq!(hub.config().key.stuck_ms, 4321, "其余策略应照常生效");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_override_survives_a_push() {
        // 本机自己配的覆盖值（开机时读进 Hub）不能被下发的策略冲掉。
        let dir = std::env::temp_dir().join(format!("cladm-hub-local-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paths = Paths::new(&dir);
        paths.ensure().unwrap();
        let mut local = default_config();
        local.seat_id_override = Some("st07".into());
        let hub = Hub::new(
            paths,
            local,
            Spool::open(&dir).unwrap(),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(hub.seat_info().seat_id, "st07", "本机覆盖应生效");

        // 教师端推来的策略带了个不同的覆盖值：必须被忽略。
        let mut pushed = default_config();
        pushed.seat_id_override = Some("st99".into());
        pushed.key.stuck_ms = 1234;
        hub.set_config(pushed);
        assert_eq!(hub.seat_info().seat_id, "st07", "本机覆盖不能被下发冲掉");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_lands_in_spool() {
        let (hub, dir) = test_hub();
        hub.record(Event::AgentStarted {
            version: "0.1.0".into(),
            seat_id: "st01".into(),
        });
        assert!(hub.spool.pending_bytes() > 0);
        let (_, msgs) = hub.spool.read_pending(10).unwrap();
        assert_eq!(msgs.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn link_state_prioritises_cable_over_teacher() {
        let (hub, dir) = test_hub();
        {
            let mut l = hub.link.lock().unwrap();
            l.has_route = false;
            l.media_connected = false;
            l.oper_up = false;
        }
        assert_eq!(hub.current_link_state(), LinkState::NoCable);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_config_detects_no_change() {
        let (hub, dir) = test_hub();
        let same = default_config();
        assert!(!hub.set_config(same), "同样的策略不应报告变化");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollcall_session_lifecycle() {
        let (hub, dir) = test_hub();
        assert!(!hub.rollcall_active(1));

        hub.begin_rollcall(1, RollMode::Typed);
        assert!(hub.rollcall_active(1));
        assert_eq!(hub.rollcall_mode(1), Some(RollMode::Typed));
        // 别的场次不应被当成活跃
        assert!(!hub.rollcall_active(2));
        assert_eq!(hub.rollcall_mode(2), None);

        hub.end_rollcall();
        assert!(!hub.rollcall_active(1));
        assert_eq!(hub.rollcall_mode(1), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn display_name_survives_restart_and_expires_after_ttl() {
        let (hub, dir) = test_hub();
        assert!(hub.set_display_name(Some("张三".into())));
        let file = dir.join(DISPLAY_NAME_FILE);
        assert!(file.exists(), "姓名应落盘");

        // 重新构造 Hub（= 服务重启）：姓名还在，重启电脑也不清（不按开机时刻判断）。
        let paths = Paths::new(&dir);
        let spool = Spool::open(&dir).unwrap();
        let again = Hub::new(
            paths,
            default_config(),
            spool,
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(again.display_name().as_deref(), Some("张三"), "服务重启应保留");

        // 把落盘时间戳改成很久以前（= 超过保留时长）：必须清空。
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        v["ts_ms"] = serde_json::json!(0);
        std::fs::write(&file, v.to_string()).unwrap();
        assert_eq!(
            load_display_name(&dir, ttl_ms(12)),
            None,
            "超过保留时长应清空"
        );
        assert!(!file.exists(), "过期的落盘文件应顺手删掉");

        // 保留时长为 0 = 一直保留：再旧也不清。
        std::fs::write(
            &file,
            serde_json::json!({ "name": "李四", "ts_ms": 0 }).to_string(),
        )
        .unwrap();
        assert_eq!(
            load_display_name(&dir, ttl_ms(0)).map(|(n, _)| n).as_deref(),
            Some("李四"),
            "ttl=0 应一直保留"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expire_display_name_clears_after_ttl() {
        let (hub, dir) = test_hub();
        hub.set_display_name(Some("王五".into()));
        // 刚写入：不过期。
        assert!(!hub.expire_display_name(), "刚写入不应过期");
        // 把时间戳推到很久以前：过期并清空。
        *hub.display_name_ts.write().unwrap() = 0;
        assert!(hub.expire_display_name(), "超时后应清空");
        assert_eq!(hub.display_name(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clearing_name_removes_the_file() {
        let (hub, dir) = test_hub();
        hub.set_display_name(Some("李四".into()));
        let file = dir.join(DISPLAY_NAME_FILE);
        assert!(file.exists());
        hub.set_display_name(None);
        assert!(!file.exists(), "清除姓名应同时删掉落盘文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn display_name_set_trim_and_clear() {
        let (hub, dir) = test_hub();
        assert_eq!(hub.display_name(), None);

        assert!(hub.set_display_name(Some("  张三 ".into())));
        assert_eq!(hub.display_name().as_deref(), Some("张三"));

        // 去空白后相同：不算变化，避免重复推送
        assert!(!hub.set_display_name(Some("张三  ".into())));

        // 纯空白等同于清除
        assert!(hub.set_display_name(Some("   ".into())));
        assert_eq!(hub.display_name(), None);

        assert!(hub.set_display_name(Some("李四".into())));
        assert!(hub.set_display_name(None));
        assert_eq!(hub.display_name(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clearing_empty_name_is_not_a_change() {
        let (hub, dir) = test_hub();
        assert!(!hub.set_display_name(None), "本来就没有名字，清除不算变化");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
