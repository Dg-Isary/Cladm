//! 学生端 / 教师端共享的线上协议与配置模型。
//!
//! 设计要点：
//! * 线上格式是“一行一个 JSON 对象”（NDJSON over WebSocket），因此任何一端收到
//!   无法解析的行都只会丢弃该行，不会污染后续消息。
//! * 所有枚举都用 `snake_case` 标签，前后端与扩展三处命名保持一致。
//! * 配置结构由教师端下发，字段全部可选/带默认值，方便后续零客户端升级地加策略。

use serde::{Deserialize, Serialize};

pub mod roster;

pub const PROTO_VERSION: u32 = 1;

/// 手工配置 `teacher_addr` 时只写了主机、没写端口的兜底端口。
///
/// 正常情况下用不到：端口由教师端协商，并通过发现应答告诉学生端。
/// 这个值只在老师手工填地址又漏了端口时生效。
pub const DEFAULT_TEACHER_PORT: u16 = 5100;
/// 教师端发现端口（UDP）。学生端广播询问，教师端应答。
pub const DEFAULT_DISCOVER_PORT: u16 = 5102;
/// 发现请求的固定开头（两端共用，避免字符串各写一份）。
pub const DISCOVER_MAGIC: &str = "CLADM_DISCOVER v1";
/// 发现端口的候选范围。教师端从这段里挑一个可用的，学生端把整段都探一遍 ——
/// 这样"会合点"也不必写死成某一个数字。
pub const DISCOVER_PORT_RANGE: (u16, u16) = (5102, 5112);
/// 本地"扩展配置端点"的端口范围（只绑 127.0.0.1）。
///
/// 学生端服务在这个范围里挑一个空闲端口起一个极小的 HTTP 服务，
/// 浏览器扩展启动后轮询它，拿到教师端上报地址与本机机号 ——
/// 这样扩展**完全不需要手填任何地址**（教师端口是协商出来的，手填必然对不上）。
/// 扩展按同样的范围逐个尝试。
pub const EXT_CONFIG_PORT_RANGE: (u16, u16) = (5120, 5129);
/// 扩展配置端点的路径。
pub const EXT_CONFIG_PATH: &str = "/cladm/ext-config";
/// 扩展上报浏览记录的路径（POST）。记录由学生端服务转进统一信道。
pub const EXT_BROWSE_PATH: &str = "/cladm/browse";

// ---------------------------------------------------------------------------
// 座位身份
// ---------------------------------------------------------------------------

/// 学生机的身份。`seat_id` 就是对外展示的“主机号”，来源优先级：
/// 配置文件覆盖 > 主机名（如 `st01`）。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SeatInfo {
    pub seat_id: String,
    pub hostname: String,
    pub ip: String,
    pub mac: String,
    pub user: String,
    pub os: String,
    pub agent_version: String,
}

impl Default for SeatInfo {
    fn default() -> Self {
        Self {
            seat_id: String::new(),
            hostname: String::new(),
            ip: String::new(),
            mac: String::new(),
            user: String::new(),
            os: String::new(),
            agent_version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

// ---------------------------------------------------------------------------
// 连通性
// ---------------------------------------------------------------------------

/// 学生端对自身网络状况的判定结果。故意把“拔网线”和“线插着但上游断了”分开，
/// 这样教师端看到的告警是可行动的，而不是笼统的“离线”。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LinkState {
    /// 一切正常。
    Up,
    /// 网卡报告介质断开 —— 拔网线 / 网卡被禁用 / 交换机口被关。
    NoCable,
    /// 介质在，但默认网关不可达 —— 上游断了、VLAN 错、交换机故障。
    NoGateway,
    /// 本机网络正常，但连不上教师端 —— 教师机故障或端口被拦。
    NoTeacher,
}

impl LinkState {
    pub fn is_healthy(self) -> bool {
        matches!(self, LinkState::Up)
    }

    /// 给教师端看的短说明。
    pub fn label(self) -> &'static str {
        match self {
            LinkState::Up => "正常",
            // 拔线/网卡禁用：确定性事件。
            LinkState::NoCable => "网线断开",
            // 涵盖"没有默认路由"和"网关无应答"两种情况 ——
            // 不少机房本来就不配网关，写死"网关不可达"会误导。
            LinkState::NoGateway => "网络不通（无路由或网关无应答）",
            LinkState::NoTeacher => "连不上教师端",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Heartbeat {
    pub ts_ms: i64,
    pub seq: u64,
    pub link: LinkState,
    pub uptime_secs: u64,
    pub eclass_alive: bool,
    /// 教师下发的游戏拦截是否处于启用状态。
    pub block_enabled: bool,
    /// 本地 spool 里还没上传成功的事件条数。
    pub pending_spool: usize,
    /// 悬浮 UI 进程是否存活（服务侧观察）。
    pub client_alive: bool,
    /// 当前下发的配置版本，教师端据此判断是否有学生没收到新策略。
    pub config_rev: u64,
}

// ---------------------------------------------------------------------------
// 事件（学生端 -> 教师端）
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    // ---- 网络 ----
    NetDown {
        reason: LinkState,
        since_ms: i64,
    },
    NetRestored {
        reason: LinkState,
        since_ms: i64,
        duration_ms: i64,
    },
    /// 断网超时后按规定动作重启。这条要在重启前尽量写进 spool。
    NetRestart {
        reason: LinkState,
        down_duration_ms: i64,
    },
    /// 教师端心跳超时但本机网络正常。
    TeacherLost {
        since_ms: i64,
        duration_ms: i64,
    },

    // ---- 极域 ----
    EclassMissing {
        since_ms: i64,
        poll_count: u32,
    },
    EclassRestarted {
        path: String,
        ok: bool,
        err: Option<String>,
        attempt: u32,
    },
    /// 极域反复被杀的累计告警。
    EclassTamper {
        kills: u32,
        window_ms: i64,
    },

    // ---- 键盘 ----
    KeyStuck {
        vk: u32,
        key_name: String,
        held_ms: i64,
        /// 判定为该键“卡住”期间重复触发次数，用来区分物理卡键和长按。
        repeats: u32,
        foreground_title: String,
    },
    /// 同一物理键在短时间反复卡键，倾向硬件故障。
    KeySuspectFault {
        key_name: String,
        occurrences: u32,
        window_ms: i64,
    },

    // ---- 游戏拦截 ----
    GameBlocked {
        exe: String,
        pid: u32,
        /// `kill`（进程查杀）或 `deny`（注册表拒绝启动）。
        method: String,
    },
    /// 检测到注册表拦截项被删除/改写后已自动写回。
    GameBlockRestored {
        entry: String,
        entries: usize,
    },
    GamePolicyChanged {
        blocked: Vec<String>,
        enabled: bool,
    },

    // ---- 自保护 ----
    /// 悬浮 UI 进程异常退出后被服务重新拉起。
    ClientRestarted {
        count: u32,
        reason: String,
    },
    Tamper {
        what: String,
        detail: String,
    },

    // ---- 输入设备 ----
    /// 键盘/鼠标被拔出或插入。
    ///
    /// 为什么需要：拔掉键鼠是学生逃避监测的常见手段 ——
    /// 卡键监测靠键盘钩子，鼠标不在就没人操作，看起来"一切正常"。
    /// 由**服务**注册设备通知接收（不依赖界面进程），所以界面被关掉也照报。
    InputDeviceChanged {
        /// `true` = 插入，`false` = 拔出。
        arrived: bool,
        /// `true` = 键盘，`false` = 鼠标。
        keyboard: bool,
        /// 系统给的设备实例名（可能为空；只用于核对，不做判定）。
        #[serde(default)]
        name: String,
    },

    // ---- 自检 ----
    HealthCheckStart {
        total: usize,
    },
    HealthCheck {
        name: String,
        path: String,
        ok: bool,
        detail: String,
        elapsed_ms: u64,
    },

    // ---- 点名 ----
    /// 学生提交了姓名（点选或手写）。
    RollPicked {
        session_id: u64,
        name: String,
        mode: RollMode,
        /// 手写时是否命中教师名单；`Pick` 模式恒为 true。
        ///
        /// 这一位让老师能一眼看出"插班生/打错字"与"本班学生"的区别。
        matched: bool,
    },
    /// 学生选中了一个名字（或手写了姓名），**等老师确认** —— 还没算签到。
    RollSelected {
        session_id: u64,
        name: String,
        mode: RollMode,
        matched: bool,
    },
    /// 老师确认前，学生又点了一次：取消这次选择。
    RollUnselected {
        session_id: u64,
    },
    /// 教师直接指定/清空了该座位的姓名。
    /// 教师端下发的重启/关机。
    ///
    /// 这是**老师自己做的**，不是篡改 —— 之前记成 `Tamper` 会污染"24h 告警"。
    TeacherPower {
        /// "restart" 或 "shutdown"。
        action: String,
        delay_secs: u32,
    },
    NameAssigned {
        name: Option<String>,
    },
    /// 学生端弹窗被学生关闭而未选择（迟到/旷课线索）。
    RollDismissed {
        session_id: u64,
    },
    /// 代点被拒绝：该名字已被别的机器占住。
    ///
    /// 这条记录很关键 —— 它说明"有人试图替别人点"，属于需要老师知道的行为。
    RollConflict {
        session_id: u64,
        name: String,
        /// 试图代点的机器。
        by_seat: String,
    },
    /// 发现了已知"极域杀手"工具在运行。
    EclassKiller {
        exe: String,
        pid: u32,
    },
    /// 可疑的教师端信号（**只记录，不下结论**）。
    ///
    /// `kind` 取值：`multi_answer`（广播发现收到多个不同教师端应答）、
    /// `addr_mismatch`（实际连上的地址与配置指定不符）、
    /// `rev_regress`（策略版本号倒退）。
    ///
    /// 为什么不自动判定成"伪造"：同网段多个网卡、老师临时换了机器、
    /// 配置写错都会产生同样的信号。把事实记下来交给老师判断，比机器下结论可靠。
    ForgeSuspected {
        kind: String,
        detail: String,
    },

    // ---- 下课（冒泡式关机/重启）----
    /// 本机已排进队列，`fire_in_ms` 是它真正执行动作的倒计时。
    DismissalScheduled {
        session_id: u64,
        ordinal: u32,
        total: u32,
        fire_in_ms: u64,
        mode: DismissMode,
    },
    /// 到点执行了关机/重启。
    DismissalFired {
        session_id: u64,
        mode: DismissMode,
        ok: bool,
        method: String,
        err: Option<String>,
    },
    /// 教师取消（点错了 / 临时改主意）。
    DismissalCancelled {
        session_id: u64,
        /// `teacher` 表示教师取消；`timeout` 等其他原因明确写出来。
        by: String,
    },

    // ---- 生命周期 ----
    AgentStarted {
        version: String,
        seat_id: String,
    },
    ConfigApplied {
        rev: u64,
    },
    /// 教师端下发脚本的执行结果（手动触发 / 定时任务 / 开机触发）。
    ScriptRan {
        script_id: String,
        name: String,
        ok: bool,
        exit_code: i32,
        detail: String,
    },
    /// 学生机网络配置不在教师端期望的 CIDR 网段内（重新联网后由 spool 补传）。
    NetConfigChanged {
        expected: String,
        actual: String,
        action: String,
    },
}

impl Event {
    /// 事件分类，用于教师端存储分文件与 UI 过滤。
    pub fn category(&self) -> &'static str {
        match self {
            Event::NetDown { .. }
            | Event::NetRestored { .. }
            | Event::NetRestart { .. }
            | Event::TeacherLost { .. } => "net",
            Event::EclassMissing { .. } | Event::EclassRestarted { .. } | Event::EclassTamper { .. } => {
                "eclass"
            }
            Event::EclassKiller { .. } => "eclass",
            Event::ForgeSuspected { .. } => "forge",
            Event::KeyStuck { .. } | Event::KeySuspectFault { .. } => "keyboard",
            Event::GameBlocked { .. }
            | Event::GameBlockRestored { .. }
            | Event::GamePolicyChanged { .. } => "game",
            Event::ClientRestarted { .. } | Event::Tamper { .. } => "tamper",
            Event::InputDeviceChanged { .. } => "input",
            Event::HealthCheckStart { .. } | Event::HealthCheck { .. } => "health",
            Event::RollPicked { .. }
            | Event::NameAssigned { .. }
            | Event::RollDismissed { .. }
            | Event::RollSelected { .. }
            | Event::RollUnselected { .. } => "rollcall",
            Event::RollConflict { .. } => "rollcall",
            Event::DismissalScheduled { .. }
            | Event::DismissalFired { .. }
            | Event::DismissalCancelled { .. } => "dismissal",
            Event::AgentStarted { .. }
            | Event::ConfigApplied { .. }
            | Event::TeacherPower { .. } => "lifecycle",
            Event::ScriptRan { .. } => "script",
            Event::NetConfigChanged { .. } => "netcfg",
        }
    }

    /// 需要在教师端看板上高亮的严重事件。
    pub fn is_alert(&self) -> bool {
        matches!(
            self,
            Event::NetDown { .. }
                | Event::NetRestart { .. }
                | Event::TeacherLost { .. }
                | Event::EclassTamper { .. }
                | Event::KeySuspectFault { .. }
                | Event::GameBlockRestored { .. }
                | Event::Tamper { .. }
                // 杀手工具在跑：需要老师立刻知道，但它不是"伪造"那种需要判断的事。
                | Event::EclassKiller { .. }
                // 拔键鼠：学生逃避监测的典型动作，老师要知道。
                | Event::InputDeviceChanged { arrived: false, .. }
                | Event::NetConfigChanged { .. }
        )
    }

    /// 一行人类可读摘要。
    pub fn summary(&self) -> String {
        match self {
            Event::NetDown { reason, .. } => format!("断网：{}", reason.label()),
            Event::NetRestored {
                reason,
                duration_ms,
                ..
            } => format!("网络恢复：{}，中断 {} 秒", reason.label(), duration_ms / 1000),
            Event::NetRestart {
                reason,
                down_duration_ms,
            } => format!(
                "断网 {} 秒触发重启（{}）",
                down_duration_ms / 1000,
                reason.label()
            ),
            Event::TeacherLost { duration_ms, .. } => {
                format!("与教师端失联 {} 秒", duration_ms / 1000)
            }
            Event::EclassMissing {
                since_ms,
                poll_count,
            } => format!("极域学生端消失（已 {} 次轮询未发现，起点 {}）", poll_count, since_ms),
            Event::EclassRestarted {
                ok, attempt, err, ..
            } => {
                if *ok {
                    format!("已重新拉起极域（第 {} 次尝试）", attempt)
                } else {
                    format!(
                        "拉起极域失败（第 {} 次尝试）：{}",
                        attempt,
                        err.as_deref().unwrap_or("未知错误")
                    )
                }
            }
            Event::EclassTamper { kills, window_ms } => format!(
                "极域在 {} 分钟内被结束 {} 次",
                (*window_ms / 60000).max(1),
                kills
            ),
            Event::KeyStuck {
                key_name,
                held_ms,
                repeats,
                ..
            } => format!(
                "卡键 {}：持续 {} ms，重复 {} 次",
                key_name, held_ms, repeats
            ),
            Event::KeySuspectFault {
                key_name,
                occurrences,
                window_ms,
            } => format!(
                "疑似键盘故障：{} 在 {} 秒内卡键 {} 次",
                key_name,
                window_ms / 1000,
                occurrences
            ),
            Event::GameBlocked { exe, pid, method } => {
                format!("拦截游戏 {}（pid {}，方式 {}）", exe, pid, method)
            }
            Event::GameBlockRestored { entries, .. } => {
                format!("游戏拦截策略被篡改，已写回 {} 条", entries)
            }
            Event::GamePolicyChanged { blocked, enabled } => {
                if *enabled {
                    format!("游戏拦截已启用，共 {} 条", blocked.len())
                } else {
                    "游戏拦截已停用".to_string()
                }
            }
            Event::ClientRestarted { count, reason } => {
                format!("悬浮界面被重启第 {} 次（{}）", count, reason)
            }
            Event::Tamper { what, detail } => format!("篡改：{} — {}", what, detail),
            Event::InputDeviceChanged {
                arrived,
                keyboard,
                name,
            } => {
                let what = if *keyboard { "键盘" } else { "鼠标" };
                let act = if *arrived { "已插入" } else { "已拔出" };
                if name.trim().is_empty() {
                    format!("{what}{act}")
                } else {
                    format!("{what}{act}（{}）", name.trim())
                }
            }
            Event::TeacherPower { action, delay_secs } => {
                let what = if action == "restart" { "重启" } else { "关机" };
                format!("教师远程{what} — {delay_secs} 秒后执行")
            }
            Event::HealthCheckStart { total } => format!("开始启动自检，共 {} 项", total),
            Event::HealthCheck {
                name, ok, detail, ..
            } => {
                if *ok {
                    format!("自检通过：{}", name)
                } else {
                    format!("自检失败：{} — {}", name, detail)
                }
            }
            Event::RollPicked {
                session_id,
                name,
                mode,
                matched,
            } => {
                let tag = if *matched { "" } else { "（不在名单）" };
                format!(
                    "点名：学生{}「{}」{}（场次 {}）",
                    if *mode == RollMode::Typed { "手写" } else { "点选" },
                    name,
                    tag,
                    session_id
                )
            }
            Event::NameAssigned { name } => match name {
                Some(n) => format!("点名：教师指定姓名「{}」", n),
                None => "点名：已清除本机姓名".to_string(),
            },
            Event::RollSelected {
                session_id,
                name,
                mode,
                matched,
            } => {
                let tag = if *matched { "" } else { "（不在名单）" };
                format!(
                    "点名：学生{}「{}」{}，等老师确认（场次 {}）",
                    if *mode == RollMode::Typed { "手写" } else { "点选" },
                    name,
                    tag,
                    session_id
                )
            }
            Event::RollUnselected { session_id } => {
                format!("点名：学生取消了选择（场次 {}）", session_id)
            }
            Event::RollDismissed { session_id } => {
                format!("点名：学生关闭了弹窗未选择（场次 {}）", session_id)
            }
            Event::RollConflict {
                name, by_seat, ..
            } => format!("点名：「{}」已被占用，{} 的代点被拒绝", name, by_seat),
            Event::EclassKiller { exe, pid } => {
                format!("发现极域杀手工具：{}（pid {}）", exe, pid)
            }
            Event::ForgeSuspected { kind, detail } => {
                format!("可疑教师端信号（{}）：{}", kind, detail)
            }
            Event::DismissalScheduled {
                session_id: _,
                ordinal,
                total,
                fire_in_ms,
                mode,
            } => format!(
                "下课：第 {}/{} 位，{} {} 秒后执行",
                ordinal + 1,
                total,
                mode.label(),
                fire_in_ms / 1000
            ),
            Event::DismissalFired {
                mode,
                ok,
                method,
                err,
                ..
            } => {
                if *ok {
                    format!("{}已执行（{}）", mode.label(), method)
                } else {
                    format!(
                        "{}失败：{}",
                        mode.label(),
                        err.as_deref().unwrap_or("未知原因")
                    )
                }
            }
            Event::DismissalCancelled { session_id, by } => {
                format!("下课已取消（{}，场次 {}）", by, session_id)
            }
            Event::AgentStarted { version, seat_id } => {
                format!("学生端启动 v{}（{}）", version, seat_id)
            }
            Event::ConfigApplied { rev } => format!("已应用配置 r{}", rev),
            Event::ScriptRan { name, ok, exit_code, .. } => {
                if *ok {
                    format!("脚本「{name}」执行完成（退出码 {exit_code}）")
                } else {
                    format!("脚本「{name}」执行失败（退出码 {exit_code}）")
                }
            }
            Event::NetConfigChanged { expected, actual, action } => {
                format!("网络配置已变更：期望 {expected}，当前 {actual}（处置：{action}）")
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 浏览记录（扩展 / 历史库 -> 教师端）
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct BrowseRecord {
    #[serde(default)]
    pub ts_ms: i64,
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub referrer: String,
    #[serde(default)]
    pub browser: String,
    #[serde(default)]
    pub seat_id: String,
    #[serde(default)]
    pub hostname: String,
    #[serde(default)]
    pub tab_id: i64,
    /// 扩展侧生成的去重键，教师端可用于合并重传。
    #[serde(default)]
    pub record_id: String,
}

/// 从主机名推导座位号：**从末尾往前取连续数字**，不足两位补零。
///
/// 末尾不是数字（纯字母 / 字母结尾）就直接用主机名。
///
/// | 主机名 | 座位号 | 说明 |
/// |---|---|---|
/// | `st01` / `st1` | `01` | 末尾数字，补零到两位 |
/// | `PC5` | `05` | 同上 |
/// | `st100` | `100` | 超过两位原样，不截断 |
/// | `ISARY-5A3AC6` | `06` | 前面无论多长都只看末尾数字 |
/// | `A3-05` | `05` | 教室号-座位号这种写法也行 |
/// | `st` / `Master` | `st` / `Master` | 末尾不是数字：用整个主机名 |
/// | `st01a` | `st01a` | 字母结尾：用主机名 |
///
/// 服务端（Hub 的座位号）与客户端（界面未连上服务时的本地兜底显示）共用这一份规则。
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

/// 座位号的自然排序键：末尾数字按**数值**比，没有数字的排在后面。
///
/// 纯字符串排序会把 `01,02,…,09,10,11` 排成 `01,10,11,02`，
/// 座位页看起来顺序乱跳。这里把末尾数字取出来当数值键：
///
/// | 座位号 | 键 |
/// |---|---|
/// | `01` / `1` | `(0, 1, "01")` / `(0, 1, "1")` |
/// | `10` / `100` | `(0, 10, "10")` / `(0, 100, "100")` |
/// | `st`（纯字母） | `(1, 0, "st")` —— 排在所有数字号之后 |
pub fn seat_sort_key(id: &str) -> (u8, u64, String) {
    let t = id.trim();
    let digits: String = t
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<Vec<char>>()
        .into_iter()
        .rev()
        .collect();
    if digits.is_empty() {
        (1, 0, t.to_string())
    } else {
        (0, digits.parse().unwrap_or(0), t.to_string())
    }
}
impl BrowseRecord {
    /// 提取裸主机名，教师端统计高频站点时用。
    pub fn host(&self) -> String {
        let rest = self
            .url
            .split_once("://")
            .map(|(_, r)| r)
            .unwrap_or(&self.url);
        let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        let host = host.rsplit('@').next().unwrap_or(host);
        let host = host.split(':').next().unwrap_or(host);
        host.to_ascii_lowercase()
    }
}

// ---------------------------------------------------------------------------
// 策略配置（教师端下发）
// ---------------------------------------------------------------------------

fn default_true() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct NetPolicy {
    pub enabled: bool,
    /// 链路/网关采样周期（毫秒）。
    pub sample_ms: u64,
    /// 网关探测周期（毫秒）。比采样慢，避免每轮都发包。
    /// 是否对网关做 ARP 探测。
    ///
    /// **默认关闭**，原因有三：
    /// 1. 教师端心跳已经是最强的"网络可用"证据（链路通就一定通），
    ///    ARP 探测是冗余信息；
    /// 2. `SendARP` 对不存在的地址会**阻塞到超时**，把采样线程拖慢，
    ///    反过来影响判定节奏；
    /// 3. 多客户端场景下不想再引入任何额外的网络动作。
    ///
    /// 只有"教师端不可达、又想单独判断网关"的特殊部署才需要打开。
    #[serde(default)]
    pub gateway_probe: bool,
    /// 网关探测间隔（仅在 `gateway_probe` 打开时生效）。
    pub gateway_probe_ms: u64,
    /// 连续多少次判定不健康才确认“断网”，用于抑制抖动。
    pub confirm_failures: u32,
    /// 断网持续多久后执行处置动作（毫秒）。
    pub restart_after_ms: i64,
    /// 处置动作：`none` / `restart`。
    pub action: NetAction,
    /// 是否额外探测教师端心跳（作为第三路交叉证据）。
    pub probe_teacher: bool,
    /// 允许覆盖网关地址；留空则自动取默认网关。
    pub gateway_override: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NetAction {
    None,
    Restart,
}

impl Default for NetPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            sample_ms: 1000,
            // 默认不做网关探测：教师链路已经覆盖"网络可用"，ARP 只会添乱。
            gateway_probe: false,
            gateway_probe_ms: 3000,
            confirm_failures: 3,
            // 拔网线/禁网卡是学生逃避监控的确定性行为：教师端此时只能看到
            // "离线"，拿不到真实状态。所以**默认就重启**，不需要老师配置。
            // 重启后网络恢复，spool 里的 NetDown / NetRestart 才补传得出去。
            restart_after_ms: 45_000,
            action: NetAction::Restart,
            probe_teacher: true,
            gateway_override: None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct EclassPolicy {
    pub enabled: bool,
    /// 极域学生端可执行文件路径，支持多个候选，取第一个存在的。
    pub exe_paths: Vec<String>,
    /// 进程名（不含路径），用于判断存活。
    pub process_name: String,
    pub poll_ms: u64,
    /// 确认消失多少次才判定“被杀”，抑制极域自身重启窗口。
    pub confirm_misses: u32,
    /// 是否自动重新拉起。
    pub auto_restart: bool,
    /// 两次拉起之间的最小间隔（毫秒），避免疯狂拉起。
    pub restart_cooldown_ms: u64,
    /// 已知"极域杀手"工具的可执行文件名（不含路径）。
    ///
    /// 学生端**不内置**任何名字，全部由教师端下发 —— 不同学校的杀手工具不一样，
    /// 写死只会漏。命中后只记录 + 告警，不自动结束，避免误杀关键程序。
    #[serde(default)]
    pub killer_exes: Vec<String>,
}

impl Default for EclassPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            // 学生端出厂不假定极域装在哪、进程叫什么 —— 那是教师端按本校版本决定的。
            exe_paths: Vec::new(),
            process_name: String::new(),
            killer_exes: Vec::new(),
            poll_ms: 3000,
            confirm_misses: 3,
            auto_restart: true,
            restart_cooldown_ms: 15_000,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct KeyPolicy {
    pub enabled: bool,
    /// 按住多久判定为卡键（毫秒）。
    pub stuck_ms: u64,
    /// 判定后同一按键的最小告警间隔（毫秒）。
    pub alert_cooldown_ms: u64,
    /// 同一按键在该窗口内卡键多少次判为疑似硬件故障。
    pub suspect_window_ms: i64,
    pub suspect_count: u32,
    /// 需要忽略的按键（例如游戏手柄驱动常驻的虚拟键）。
    pub ignore_keys: Vec<String>,
}

impl Default for KeyPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            stuck_ms: 3000,
            alert_cooldown_ms: 10_000,
            suspect_window_ms: 600_000,
            suspect_count: 3,
            ignore_keys: vec!["Unknown".to_string()],
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct BlockPolicy {
    pub enabled: bool,
    /// 需要拦截的可执行文件名（不含路径）。**学生端出厂为空**，全部由教师端下发。
    pub exes: Vec<String>,
    /// 是否写机器级注册表策略（HKLM）。关闭后只剩进程查杀。
    pub use_registry: bool,
    /// 是否周期性扫进程并结束命中的进程。
    pub kill_running: bool,
    pub scan_ms: u64,
    /// 受保护名单：即使命中拦截名单也**不结束**、也不写进注册表。
    ///
    /// 用途：防止把关键程序（教学软件、输入法、驱动配套进程）误当成游戏杀掉。
    /// 名单完全由教师端配置，学生端不内置。
    #[serde(default)]
    pub protect: Vec<String>,
    /// 禁止安装新软件：写 Windows Installer 企业策略（DisableMSI=2、DisableUserInstalls=1），
    /// 并把常见安装器文件名并入 DisallowRun / 查杀名单（见 [`BlockPolicy::INSTALLER_EXES`]）。
    #[serde(default)]
    pub block_install: bool,
}

impl BlockPolicy {
    /// 「禁止安装新软件」开启时，额外要拦的常见安装器文件名。
    ///
    /// 只挡 Windows Installer 这条通道不够 —— 绿色版 / 自解压 EXE 安装器
    /// （setup.exe、install.exe…）不走 MSI，这里按文件名一并拦。
    pub const INSTALLER_EXES: [&'static str; 5] = [
        "msiexec.exe",
        "setup.exe",
        "install.exe",
        "installer.exe",
        "setup64.exe",
    ];

    /// 该可执行文件是否受保护（按文件名、忽略大小写与路径）。
    pub fn is_protected(&self, exe: &str) -> bool {
        let leaf = exe
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(exe)
            .trim()
            .to_ascii_lowercase();
        self.protect
            .iter()
            .map(|p| p.trim().to_ascii_lowercase())
            .any(|p| !p.is_empty() && p == leaf)
    }

    /// 真正要拦截的名单：去掉受保护项与空项。
    pub fn effective_exes(&self) -> Vec<String> {
        self.exes
            .iter()
            .map(|e| e.trim().to_string())
            .filter(|e| !e.is_empty() && !self.is_protected(e))
            .collect()
    }
}

impl Default for BlockPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            // 关键：不内置任何拦截项。规则是教师端的决定，不是客户端的默认行为。
            exes: Vec::new(),
            use_registry: true,
            kill_running: true,
            scan_ms: 5000,
            protect: Vec::new(),
            block_install: false,
        }
    }
}

/// 旧 `DIS_MC.bat` 里那 5 条，仅作为**教师端**新建策略时的初始模板。
///
/// 学生端引用它就会变成"内置规则"，因此学生端代码不得使用这个常量。
pub const LEGACY_BLOCK_TEMPLATE: [&str; 5] = [
    "Plain Craft Launcher 2.exe",
    "javaw.exe",
    "winmine.exe",
    "spider.exe",
    "PPSSPPWindows64.exe",
];

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct OverlayPolicy {
    /// **已作废**：两个悬浮条常驻，这个开关不再生效。
    /// 字段保留只为兼容已经下发的旧配置（反序列化不报错）。
    #[serde(default)]
    pub enabled: bool,
    /// 是否显示主机号。
    pub show_seat: bool,
    /// 距屏幕右下角的水平/垂直偏移（像素），用于和任务栏对齐。
    pub offset_x: i32,
    pub offset_y: i32,
    /// 常驻条不透明度 0-100。
    pub idle_opacity: u8,
    /// 悬停展开时的不透明度 0-100。
    pub hover_opacity: u8,
    /// 是否显示 IP。
    pub show_ip: bool,
    /// 教师端设的**常驻提示**（例如"本节课：自习"）。
    ///
    /// 与临时消息（`Command::Message`，到时自动消失）是两回事：
    /// 这个会一直显示在信息板上，直到教师改掉或清空。
    #[serde(default)]
    pub hint: String,
    /// 信息条总开关：任务栏「信息条」与桌面「信息条」的常驻提示文字是否显示。
    /// `true`（默认，兼容旧配置）显示；`false` 两条信息条都隐藏，其它机号/姓名/状态/临时消息不受影响。
    #[serde(default = "default_true")]
    pub hint_enabled: bool,
}

impl Default for OverlayPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            show_seat: true,
            offset_x: 12,
            offset_y: 8,
            idle_opacity: 62,
            hover_opacity: 96,
            show_ip: true,
            hint: String::new(),
            hint_enabled: true,
        }
    }
}

/// 信息条文字颜色模式（教师端策略下发）。
///
/// `dark` / `light` / `fixed` / `rainbow` —— 与前端 appearance.js 的取值一一对应。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum TextColorMode {
    /// 深色文字（浅底）
    #[default]
    Dark,
    /// 浅色文字（深底或透明条）
    Light,
    /// 固定颜色（`color` 字段）
    Fixed,
    /// 炫彩（流动渐变）
    Rainbow,
}

/// 一条信息条的文字外观。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct BarAppearance {
    pub mode: TextColorMode,
    /// `mode=Fixed` 时的颜色，`#RRGGBB`。
    pub color: String,
}

impl Default for BarAppearance {
    fn default() -> Self {
        Self {
            mode: TextColorMode::Dark,
            color: "#0f172a".into(),
        }
    }
}

/// 两条信息条（任务栏条 / 桌面信息条）的文字外观策略。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct AppearancePolicy {
    pub taskbar: BarAppearance,
    pub desktop: BarAppearance,
    /// 常驻提示横幅（任务栏横向 / 桌面纵向）的字体设置：两条信息条共用。
    pub hint: HintAppearance,
}

/// 常驻提示（滚动横幅）的字体设置。
///
/// 任务栏横幅（向左平移）与桌面提示栏（向上滚动）共用这一份 —— 老师说的
/// 「字体配置跟任务栏的一致」。默认 20px 金色（#ffd700）。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct HintAppearance {
    /// 桌面信息条提示栏字号（px），10..=72，默认 20。
    pub size: u32,
    /// 任务栏横幅字号（px），10..=72，默认 14（任务栏高度有限，字小一档）。
    pub taskbar_size: u32,
    /// 颜色 `#RRGGBB`，默认金色。
    pub color: String,
    /// 字体族（CSS font-family），空 = 默认字体。
    pub family: String,
}

impl Default for HintAppearance {
    fn default() -> Self {
        Self {
            size: 20,
            taskbar_size: 14,
            color: "#ffd700".into(),
            family: String::new(),
        }
    }
}

impl Default for AppearancePolicy {
    fn default() -> Self {
        Self {
            // 任务栏条是透明底（压在系统任务栏上）：默认浅色字 + 描边
            taskbar: BarAppearance {
                mode: TextColorMode::Light,
                color: "#ffffff".into(),
            },
            // 桌面信息条是浅色卡片：默认深色字
            desktop: BarAppearance::default(),
            hint: HintAppearance::default(),
        }
    }
}

/// 颜色是否是 `#RGB` / `#RRGGBB` / `#RRGGBBAA`。
fn valid_hex_color(s: &str) -> bool {
    let t = s.trim();
    match t.strip_prefix('#') {
        Some(h) if h.len() == 3 || h.len() == 6 || h.len() == 8 => {
            h.chars().all(|c| c.is_ascii_hexdigit())
        }
        _ => false,
    }
}

/// 扩展被停用/卸载时的惩罚动作（教师端下发）。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ExtPenaltyAction {
    /// 警告倒计时结束后重启整机（默认动作）
    #[default]
    RestartPc,
    /// 只重启被检测到扩展不可用的那个浏览器（Chrome / Edge）
    RestartBrowser,
    /// 仅全屏警告并记录 Tamper，不执行重启/关机等惩罚
    WarnOnly,
}

/// 扩展状态惩罚配置：**默认不启用**；由教师端策略页开启并下发。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ExtPenaltyPolicy {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub action: ExtPenaltyAction,
    /// 屏幕警告倒计时秒数（1..=300；0 按默认 10 处理）
    #[serde(default = "default_ext_penalty_warn_secs")]
    pub warn_secs: u32,
}

fn default_ext_penalty_warn_secs() -> u32 {
    10
}

impl Default for ExtPenaltyPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            action: ExtPenaltyAction::RestartPc,
            warn_secs: default_ext_penalty_warn_secs(),
        }
    }
}

impl ExtPenaltyPolicy {
    pub fn normalized(mut self) -> Self {
        if self.warn_secs == 0 {
            self.warn_secs = default_ext_penalty_warn_secs();
        }
        self.warn_secs = self.warn_secs.clamp(1, 300);
        self
    }
}

/// 教师端保存并下发的批处理脚本（学生端用 `cmd /C` 执行）。
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct ScriptDef {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// .cmd / .bat 文本（UTF-8；学生端写入临时文件后执行）。
    #[serde(default)]
    pub content: String,
    /// 每次学生端服务启动后，收到第一份配置时自动执行（每个开机周期只跑一次）。
    #[serde(default)]
    pub run_on_boot: bool,
}

/// 网络配置校验发现异常后的惩罚动作（教师端下发）。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum NetCfgAction {
    /// 屏幕警告后重启整机（默认）
    #[default]
    RestartPc,
    /// 仅屏幕警告 + 记事件（重新联网后上报），不重启
    WarnOnly,
}

/// 网络配置更改校验：学生机当前 IPv4 不在教师端期望的 CIDR 网段内 → 视为网络配置被改动。
/// 默认不启用；CIDR 可在教师端策略页点「自动获取学生 IP」填入。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct NetCfgPolicy {
    #[serde(default)]
    pub enabled: bool,
    /// 期望的 IPv4 CIDR，例如 `192.168.1.0/24`。
    #[serde(default)]
    pub cidr: String,
    #[serde(default)]
    pub action: NetCfgAction,
    /// 屏幕警告倒计时秒数（1..=300；0 按默认 10）。
    #[serde(default = "default_netcfg_warn_secs")]
    pub warn_secs: u32,
}

fn default_netcfg_warn_secs() -> u32 {
    10
}

impl Default for NetCfgPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            cidr: String::new(),
            action: NetCfgAction::RestartPc,
            warn_secs: default_netcfg_warn_secs(),
        }
    }
}

impl NetCfgPolicy {
    pub fn normalized(mut self) -> Self {
        self.cidr = self.cidr.trim().to_string();
        if self.warn_secs == 0 {
            self.warn_secs = default_netcfg_warn_secs();
        }
        self.warn_secs = self.warn_secs.clamp(1, 300);
        self
    }
}

/// 教师端下发给学生端的完整策略集合。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AgentConfig {
    #[serde(default)]
    pub rev: u64,
    #[serde(default = "default_true")]
    pub net_enabled: bool,
    #[serde(default)]
    pub net: NetPolicy,
    #[serde(default)]
    pub eclass: EclassPolicy,
    #[serde(default)]
    pub key: KeyPolicy,
    #[serde(default)]
    pub block: BlockPolicy,
    #[serde(default)]
    pub overlay: OverlayPolicy,
    /// 信息条的文字颜色（教师端统一下发）。
    #[serde(default)]
    pub appearance: AppearancePolicy,
    /// spool 目录。学生机有还原时，这里应指向不受还原保护的分区。
    #[serde(default)]
    pub spool_dir: Option<String>,
    /// 教师端地址，形如 `192.168.1.10:8022`（端口以教师端控制台显示的为准）。
    #[serde(default)]
    pub teacher_addr: Option<String>,
    /// 主机号覆盖；留空用主机名。
    #[serde(default)]
    pub seat_id_override: Option<String>,
    /// 点名锁定的姓名保留多久（小时）。0 = 一直保留。
    ///
    /// 姓名落盘在数据目录（不还原），所以**重启不会清空**；
    /// 只有超过这个时长才断（"保持到下次上机，超时后才断"）。
    #[serde(default = "default_name_ttl_hours")]
    pub name_ttl_hours: u32,
    /// 扩展状态惩罚（默认不启用；教师端「策略 → 扩展守护」开启后下发）。
    #[serde(default)]
    pub ext_penalty: ExtPenaltyPolicy,
    /// 教师端保存并下发的脚本（默认空）。
    #[serde(default)]
    pub scripts: Vec<ScriptDef>,
    /// 网络配置更改校验（默认不启用；教师端「策略 → 网络配置校验」开启后下发）。
    #[serde(default)]
    pub netcfg: NetCfgPolicy,
}

/// 默认保留 12 小时：够撑完一天的上机，又能在第二天上课前自动断开。
fn default_name_ttl_hours() -> u32 {
    12
}

/// 手写 `Default`（而不是 derive）：`name_ttl_hours` 的默认值必须是 12，
/// 而 serde 的 `default = "..."` 只管反序列化，管不到 `Default::default()`。
/// 其余字段与 derive 的结果保持一致，避免改变既有行为。
impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            rev: 0,
            net_enabled: false,
            net: NetPolicy::default(),
            eclass: EclassPolicy::default(),
            key: KeyPolicy::default(),
                block: BlockPolicy::default(),
                overlay: OverlayPolicy::default(),
                appearance: AppearancePolicy::default(),
                spool_dir: None,
            teacher_addr: None,
            seat_id_override: None,
            name_ttl_hours: default_name_ttl_hours(),
            ext_penalty: ExtPenaltyPolicy::default(),
            scripts: Vec::new(),
            netcfg: NetCfgPolicy::default(),
        }
    }
}

impl AgentConfig {
    /// 只做**参数合法性**兜底（0 值、空地址），不注入任何业务规则。
    ///
    /// 刻意不再补 `process_name` 之类的默认目标：学生端出厂必须是惰性的，
    /// 一切"要拦谁、要守谁"都由教师端首次下发决定。
    pub fn normalized(mut self) -> Self {
        // 关键：**绝不**在这里注入教师端地址。
        //
        // 以前这里是 `if teacher_addr 为空 → 填入写死地址`。后果是每一条配置路径
        // （默认、读盘、教师端下发）都带着地址，学生端的"广播自动发现"永远轮不到，
        // 而且那个地址的端口是写死的，而教师端端口是协商出来的。
        // 现在 `None` 就是正常状态，含义是"靠发现拿地址"。
        if let Some(addr) = self.teacher_addr.as_ref() {
            // 只做清洗：空白视为未设置。
            if addr.trim().is_empty() {
                self.teacher_addr = None;
            }
        }
        if self.net.sample_ms == 0 {
            self.net.sample_ms = 1000;
        }
        if self.eclass.poll_ms == 0 {
            self.eclass.poll_ms = 3000;
        }
        if self.block.scan_ms == 0 {
            self.block.scan_ms = 5000;
        }
        if self.key.stuck_ms == 0 {
            self.key.stuck_ms = 3000;
        }
        self.ext_penalty = self.ext_penalty.normalized();
        self.netcfg = self.netcfg.normalized();
        // 脚本收敛：最多 50 个、去空内容、id 唯一（空 / 重复自动编号）、名称回退到 id、内容最多 20000 字符。
        let mut seen = std::collections::HashSet::new();
        let mut scripts: Vec<ScriptDef> = Vec::new();
        for (i, mut s) in self.scripts.into_iter().enumerate() {
            if scripts.len() >= 50 {
                break;
            }
            s.id = s.id.trim().to_string();
            if s.id.is_empty() || !seen.insert(s.id.clone()) {
                s.id = format!("script-{}", i + 1);
                while !seen.insert(s.id.clone()) {
                    s.id.push('_');
                }
            }
            s.name = s.name.trim().to_string();
            if s.name.is_empty() {
                s.name = s.id.clone();
            }
            s.content = s.content.chars().take(20_000).collect();
            if s.content.trim().is_empty() {
                continue;
            }
            scripts.push(s);
        }
        self.scripts = scripts;
        // 外观：颜色不合法就退回该条的默认色（避免把乱码写进 CSS）
        if !valid_hex_color(&self.appearance.taskbar.color) {
            self.appearance.taskbar.color = "#ffffff".into();
        }
        if !valid_hex_color(&self.appearance.desktop.color) {
            self.appearance.desktop.color = "#0f172a".into();
        }
        // 提示横幅字体：字号夹到 10..=72，非法颜色退回金色，字体族限长并过滤控制字符。
        if !(10..=72).contains(&self.appearance.hint.size) {
            self.appearance.hint.size = 20;
        }
        if !(10..=72).contains(&self.appearance.hint.taskbar_size) {
            self.appearance.hint.taskbar_size = 14;
        }
        if !valid_hex_color(&self.appearance.hint.color) {
            self.appearance.hint.color = "#ffd700".into();
        }
        let fam = self.appearance.hint.family.trim().to_string();
        self.appearance.hint.family =
            if fam.chars().count() <= 80 && !fam.chars().any(|c| c.is_control()) {
                fam
            } else {
                String::new()
            };
        self
    }
}

// ---------------------------------------------------------------------------
// 命令（教师端 -> 学生端）
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct HealthEntry {
    pub name: String,
    pub exe: String,
    /// 启动后等待多久判定“启动成功”（毫秒）。
    #[serde(default = "HealthEntry::default_wait")]
    pub wait_ms: u64,
}

impl HealthEntry {
    fn default_wait() -> u64 {
        6000
    }
}

/// 点名弹窗的形态。由**教师发起点名时**选择，学生端据此决定弹什么。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum RollMode {
    /// 从教师录入的名单里点选自己的名字。
    #[default]
    Pick,
    /// 弹窗里给一个输入框，学生自己手写姓名。
    ///
    /// 适用于老师还没录名单、或临时点名（借班、插班生）的场合。
    Typed,
}

impl RollMode {
    pub fn label(self) -> &'static str {
        match self {
            RollMode::Pick => "从名单选择",
            RollMode::Typed => "手写姓名",
        }
    }
}

/// 下课动作。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum DismissMode {
    #[default]
    Shutdown,
    Restart,
}

impl DismissMode {
    pub fn label(self) -> &'static str {
        match self {
            DismissMode::Shutdown => "关机",
            DismissMode::Restart => "重启",
        }
    }
}

/// 冒泡式下课计划。
///
/// 设计要点：**每台机器都拿到同一个计划，只是 `ordinal` 不同**。
/// 学生端据此算出自己的时间点 `start_in_ms + ordinal * interval_ms`，
/// 所以不需要教师端逐台掐表，也不受各机时钟偏差影响（全是相对延迟）。
///
/// 为什么要间隔而不是同时：同时关机会让全班在同一秒涌向门口，
/// 也会让所有机器同时写盘/退出登录，反而更慢。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DismissPlan {
    /// 本场次的唯一编号，用于取消与去重。
    pub session_id: u64,
    /// 本机在队列里的序号（从 0 开始，由教师端随机打乱后分配）。
    pub ordinal: u32,
    /// 本场次共多少台，仅用于弹窗上显示"第 n/总数"。
    #[serde(default)]
    pub total: u32,
    /// 本机自己的起始延迟（毫秒）。教师端在这个字段里放**随机**值：
    /// 61 台机器各自一个 0..window 的随机偏移，天然形成"随机间隔 + 偶发同时"。
    #[serde(default)]
    pub start_in_ms: u64,
    /// 相邻两台的固定间隔（毫秒）。
    ///
    /// 现在默认走"随机偏移"模式，这个字段通常为 0；保留它是因为
    /// 小班（十几台）用固定间隔排队比随机更好懂。
    #[serde(default)]
    pub interval_ms: u64,
    /// 全屏弹窗出现后到执行动作的倒计时（毫秒）。
    #[serde(default = "DismissPlan::default_countdown")]
    pub countdown_ms: u64,
    #[serde(default)]
    pub mode: DismissMode,
    /// 弹窗上的说明文字。
    #[serde(default)]
    pub reason: String,
}

impl DismissPlan {
    fn default_countdown() -> u64 {
        10_000
    }

    /// 本机相对收到指令的等待时间（到弹窗出现）。
    pub fn popup_delay_ms(&self) -> u64 {
        self.start_in_ms
            .saturating_add((self.ordinal as u64).saturating_mul(self.interval_ms))
    }

    /// 本机从收到指令到真正执行动作的总时长。
    pub fn fire_delay_ms(&self) -> u64 {
        self.popup_delay_ms().saturating_add(self.countdown_ms)
    }

    /// 参数兜底：只挡真正危险的取值。
    ///
    /// `interval_ms == 0` 是**合法**的（表示"全部错峰已经由 start_in_ms 给出"），
    /// 所以这里不再把它改成默认值 —— 否则会把随机偏移模式变成 12 秒固定间隔。
    pub fn normalized(mut self) -> Self {
        if self.countdown_ms < 3_000 {
            // 少于 3 秒的提示等于没提示，学生来不及反应。
            self.countdown_ms = 3_000;
        }
        if self.total == 0 {
            self.total = self.ordinal.saturating_add(1);
        }
        self
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    /// 整体替换策略。
    Config { config: AgentConfig },
    /// 结束指定进程（按可执行文件名，不区分大小写）。
    KillProcess { exe: String },
    /// 弹窗提示，`timeout_secs` 用于 `msg * /time:` 语义。
    Message { text: String, timeout_secs: u32 },
    /// 锁定/解锁工作站。
    LockScreen { on: bool },
    Restart { delay_secs: u32 },
    Shutdown { delay_secs: u32 },
    /// 立即跑一遍启动自检（Test0 的 Rust 化）。
    HealthCheck { entries: Vec<HealthEntry> },
    /// 发起点名：学生端弹窗，`mode` 决定是"点选名单"还是"手写姓名"。
    ///
    /// `names` 在 `Typed` 模式下也可以照常下发 —— 学生端会用它提示"不在名单中"，
    /// 但不会阻止提交（插班生本来就不在名单里）。
    StartRollCall {
        session_id: u64,
        #[serde(default)]
        names: Vec<String>,
        #[serde(default)]
        mode: RollMode,
    },
    /// 结束点名并关闭学生端弹窗。
    StopRollCall { session_id: u64 },
    /// 教师更正姓名（学生手写错字、选错人时用）。这不是一种发起方式，只是纠错。
    AssignName { name: Option<String> },
    /// 清空学生端显示的姓名。
    ///
    /// 教师发起点名 = 新的一次上机，上一次锁定的姓名作废。
    ClearName,
    /// 冒泡式下课：按 `ordinal` 错峰关机/重启。
    StartDismissal { plan: DismissPlan },
    /// 取消本场下课（尚未执行的那部分）。
    CancelDismissal { session_id: u64 },
    /// 拒绝一次点名提交（代点 / 名字已被占）。
    ///
    /// 由教师端**权威判定**：学生端只是发起，最终能不能占住这个名额由教师端定。
    RollReject {
        session_id: u64,
        name: String,
        reason: String,
        /// 还剩下的可选名字，学生端直接用这份重开弹窗。
        remaining: Vec<String>,
    },
    /// 教师确认了某位学生的点名选择（只发给那一个座位）。
    ConfirmRollPick { session_id: u64, name: String },
    /// 教师退回了某位学生的点名选择。
    RejectRollPick {
        session_id: u64,
        name: String,
        reason: String,
    },
    /// 请求一条即时状态（学生端会用 Heartbeat 立即回应）。
    RequestStatus,
    /// 运行教师端下发的脚本（`script_id` 对应 `AgentConfig.scripts` 里的脚本）。
    /// 学生端执行后用 `Event::ScriptRan` 上报结果（离线时进 spool，重新联网补传）。
    RunScript { script_id: String },
}

// ---------------------------------------------------------------------------
// 线上信封
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentMsg {
    Hello { seat: SeatInfo },
    Heartbeat { hb: Heartbeat },
    Event { event: Event },
    Browse { record: BrowseRecord },
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TeacherMsg {
    /// 握手成功，附带当前策略版本，学生端据此决定是否要等待 Config。
    ///
    /// 浏览记录走学生端与教师端之间的**统一信道**（`AgentMsg::Browse`），
    /// 所以这里不再需要告诉学生端"扩展该往哪个 HTTP 端口上报"。
    Welcome {
        proto: u32,
        config_rev: u64,
        /// 教师端认定的「这个座位现在是谁」。
        ///
        /// 教师端是姓名的权威方：学生机被还原清掉本地文件后，重连就能拿回来。
        /// `None` 表示当前没有生效的姓名（学生端应清空显示）。
        #[serde(default)]
        name: Option<String>,
    },
    Config { config: AgentConfig },
    Command { command: Command },
}

/// 编解码辅助：所有线上消息都是一行 JSON。
pub fn encode_line<T: Serialize>(v: &T) -> Vec<u8> {
    let mut buf = serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec());
    buf.push(b'\n');
    buf
}

pub fn decode_line<T: for<'de> Deserialize<'de>>(line: &str) -> Option<T> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    serde_json::from_str(line).ok()
}

/// 去掉 UTF-8 BOM。
///
/// 现实里配置文件很可能是记事本 / PowerShell 写的，二者都爱加 BOM；
/// `serde_json` 遇到 BOM 会直接报错。统一在读取入口剥掉。
pub fn strip_bom(s: &str) -> &str {
    s.strip_prefix('\u{feff}').unwrap_or(s)
}

/// 从字符串解析 JSON，容忍 BOM 与前导空白。
pub fn parse_json_tolerant<T: for<'de> Deserialize<'de>>(raw: &str) -> Option<T> {
    serde_json::from_str(strip_bom(raw).trim()).ok()
}

#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
}

// ---------------------------------------------------------------------------
// 本地 IPC（服务 <-> 用户会话界面）
// ---------------------------------------------------------------------------

/// 服务与悬浮界面之间的命名管道。
///
/// 这些类型放在协议 crate 里，是为了让服务端和界面端用同一份定义 ——
/// 两边各写一份迟早会漂移。
pub mod ipc {
    use super::{AppearancePolicy, KeyPolicy, OverlayPolicy, SeatInfo};
    use serde::{Deserialize, Serialize};

    /// 管道名。服务端创建，界面端连接。
    pub const PIPE_NAME: &str = "cladm-agent-v1";

    /// 界面 -> 服务。
    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(tag = "t", rename_all = "snake_case")]
    pub enum ClientToService {
        Hello {
            #[serde(default)]
            pid: Option<u32>,
            #[serde(default)]
            version: Option<String>,
            #[serde(default)]
            session: Option<u32>,
        },
        /// 卡键：某个键被按住超过阈值。
        KeyStuck {
            vk: u32,
            key: String,
            held_ms: i64,
            #[serde(default)]
            repeats: u32,
            #[serde(default)]
            title: String,
        },
        /// 同一按键反复卡键，倾向硬件故障。
        KeySuspect {
            key: String,
            occurrences: u32,
            window_ms: i64,
        },
        /// 学生提交了姓名（点选或手写）。
        RollPick {
            session_id: u64,
            name: String,
            #[serde(default)]
            mode: super::RollMode,
            /// 手写时是否命中名单。`Pick` 模式恒为 true。
            #[serde(default)]
            matched: bool,
        },
        /// 学生选中了名字（或写了名字）：**只是申请**，要等老师确认。
        RollSelect {
            session_id: u64,
            name: String,
            #[serde(default)]
            mode: super::RollMode,
            #[serde(default)]
            matched: bool,
        },
        /// 老师确认前，学生再点一次取消了选择。
        RollUnselect { session_id: u64 },
        /// 学生关闭了点名弹窗但没有选择。
        RollDismiss { session_id: u64 },
        /// 界面主动请求重新下发一次当前信息（座位号、IP、主机名、悬浮策略）。
        ///
        /// 为什么需要：真机 60 台里只有 4 台显示了机号/IP/主机名 ——
        /// 服务端的「连上就推」不可靠（丢一次就永远 "--"）。
        /// 界面每隔几秒拉一次，丢了下一次就补上，不依赖那一下推送。
        RequestConfig,
        /// 界面正常退出前的告别，服务据此不再立刻重启。
        Bye,
    }

    /// 服务 -> 界面。
    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(tag = "t", rename_all = "snake_case")]
    pub enum ServiceToClient {
        /// 座位号、悬浮条策略与卡键阈值。
        ///
        /// 带上 `key` 是因为钩子跑在界面进程里：教师改阈值时必须能直接下发到
        /// 钩子，否则要等界面重启才生效。
        Config {
            seat: SeatInfo,
            overlay: OverlayPolicy,
            key: KeyPolicy,
            /// 信息条文字外观（教师端策略）。旧服务不带这个字段也能反序列化。
            #[serde(default)]
            appearance: AppearancePolicy,
        },
        /// 教师端弹窗。
        Message { text: String, timeout_secs: u32 },
        /// 该座位当前显示的姓名（点名结果 / 教师手写）。`None` 表示清除。
        DisplayName { name: Option<String> },
        /// 发起点名：界面弹出名单或输入框。
        RollCallStart {
            session_id: u64,
            names: Vec<String>,
            #[serde(default)]
            mode: super::RollMode,
        },
        /// 结束点名：关闭名单窗口。
        RollCallStop { session_id: u64 },
        /// 到本机的时间点了：弹全屏提示并开始倒计时。
        Dismissal {
            session_id: u64,
            ordinal: u32,
            total: u32,
            seconds: u32,
            reason: String,
            mode: super::DismissMode,
            /// 提示种类（默认空 = 下课关机/重启）：
            /// `netdown` = 断网超时即将重启；`uninstall` = 卸载学生端即将重启。
            /// 复用同一个全屏倒计时窗，界面按它换文案。
            #[serde(default)]
            kind: String,
        },
        /// 下课被取消：关掉全屏提示。
        DismissalCancelled { session_id: u64 },
        /// 锁屏：由**界面进程**在用户会话里执行。
        ///
        /// 为什么必须界面来做：服务运行在 session 0，`LockWorkStation`
        /// 只作用于调用者所在会话 —— 从服务调必然失败（以前还会顺手
        /// 记一条 Tamper，看起来像"学生篡改"）。
        LockScreen { on: bool },
        /// 点名提交被拒绝：重开弹窗，并说明原因。
        RollReject {
            session_id: u64,
            name: String,
            reason: String,
            remaining: Vec<String>,
        },
        /// 老师对学生的点名选择作出了决定：ok=true 确认，false 退回（带原因）。
        RollConfirm {
            session_id: u64,
            name: String,
            ok: bool,
            #[serde(default)]
            reason: String,
        },
        /// 让界面立刻回报一次状态。
        Ping,
    }

    /// 编码成一行。
    pub fn encode<T: Serialize>(v: &T) -> String {
        serde_json::to_string(v).unwrap_or_else(|_| "{}".to_string())
    }
}

#[cfg(test)]
mod ipc_tests {
    use super::ipc::*;
    use super::{
        decode_line, encode_line, AppearancePolicy, DismissMode, DismissPlan, Event, KeyPolicy,
        OverlayPolicy, SeatInfo,
    };

    #[test]
    fn seat_sort_key_orders_numerically() {
        // 座位页顺序：01,02,…,09,10,11,100，纯字符串排序会排成 01,10,100,11,02。
        let mut ids = vec!["st", "100", "10", "02", "11", "01", "09", "1"];
        ids.sort_by_key(|s| super::seat_sort_key(s));
        assert_eq!(ids, vec!["01", "1", "02", "09", "10", "11", "100", "st"]);
    }

    #[test]
    fn seat_sort_key_puts_non_numeric_last() {
        // 纯字母座位号排在所有数字号之后。
        assert_eq!(super::seat_sort_key("abc").0, 1);
        assert_eq!(super::seat_sort_key("01").0, 0);
        // 两侧空白不影响。
        assert_eq!(super::seat_sort_key(" 07 "), (0, 7, "07".into()));
    }

    #[test]
    fn input_device_events_are_categorized_and_alerted() {
        // 拔出键鼠是学生逃避监测的典型动作 —— 必须单独分类且算告警。
        let removed = Event::InputDeviceChanged {
            arrived: false,
            keyboard: true,
            name: "HID\\VID_1234&PID_5678".into(),
        };
        assert_eq!(removed.category(), "input");
        assert!(removed.is_alert(), "拔出应算告警");
        assert!(removed.summary().contains("键盘已拔出"), "{}", removed.summary());

        let added = Event::InputDeviceChanged {
            arrived: true,
            keyboard: false,
            name: String::new(),
        };
        assert_eq!(added.category(), "input");
        assert!(!added.is_alert(), "插入不算告警");
        assert!(added.summary().contains("鼠标已插入"), "{}", added.summary());
    }

    #[test]
    fn input_device_event_survives_json_roundtrip() {
        // 事件要能存进 spool 再补传，所以序列化必须自洽。
        let e = Event::InputDeviceChanged {
            arrived: false,
            keyboard: false,
            name: "mouse".into(),
        };
        let text = serde_json::to_string(&e).unwrap();
        let back: Event = serde_json::from_str(&text).unwrap();
        assert_eq!(back.summary(), e.summary());
        assert_eq!(back.category(), "input");
    }

    #[test]
    fn pipe_name_is_stable() {
        // 两端都引用这个常量，改名等于破坏兼容。
        assert_eq!(PIPE_NAME, "cladm-agent-v1");
    }

    #[test]
    fn client_to_service_roundtrip() {
        let m = ClientToService::KeyStuck {
            vk: 32,
            key: "Space".into(),
            held_ms: 5100,
            repeats: 30,
            title: "画图".into(),
        };
        let s = encode(&m);
        let back: ClientToService = serde_json::from_str(&s).unwrap();
        match back {
            ClientToService::KeyStuck { key, held_ms, .. } => {
                assert_eq!(key, "Space");
                assert_eq!(held_ms, 5100);
            }
            other => panic!("期望 KeyStuck，得到 {other:?}"),
        }
    }

    #[test]
    fn request_config_roundtrips() {
        // 界面轮询用：必须能序列化/反序列化，否则服务端解析失败 → 永不回推。
        let s = encode(&ClientToService::RequestConfig);
        let back: ClientToService = serde_json::from_str(&s).unwrap();
        assert!(matches!(back, ClientToService::RequestConfig));
        // 同一枚举里的其它变体不受影响。
        let h = encode(&ClientToService::Hello {
            pid: Some(1),
            version: None,
            session: None,
        });
        assert!(matches!(
            serde_json::from_str::<ClientToService>(&h).unwrap(),
            ClientToService::Hello { .. }
        ));
    }

    #[test]
    fn service_to_client_config_shape() {
        let m = ServiceToClient::Config {
            seat: SeatInfo {
                seat_id: "st09".into(),
                ..Default::default()
            },
            overlay: OverlayPolicy::default(),
            key: KeyPolicy::default(),
            appearance: AppearancePolicy::default(),
        };
        let s = encode(&m);
        assert!(s.contains("\"t\":\"config\""));
        assert!(s.contains("st09"));
    }

    /// 信息条外观：默认值、非法颜色兜底、以及给前端用的 snake_case 字段值。
    #[test]
    fn appearance_defaults_and_serialization() {
        let c = super::AgentConfig::default();
        assert_eq!(c.appearance.taskbar.mode, super::TextColorMode::Light);
        assert_eq!(c.appearance.taskbar.color, "#ffffff");
        assert_eq!(c.appearance.desktop.mode, super::TextColorMode::Dark);
        assert_eq!(c.appearance.desktop.color, "#0f172a");
        assert_eq!(c.appearance.hint.size, 20, "提示横幅默认 20px");
        assert_eq!(c.appearance.hint.taskbar_size, 14, "任务栏横幅默认 14px");
        assert_eq!(c.appearance.hint.color, "#ffd700", "提示横幅默认金色");

        let mut bad = c.clone();
        bad.appearance.taskbar.color = "red".into();
        bad.appearance.desktop.color = "#12".into();
        let fixed = bad.normalized();
        assert_eq!(fixed.appearance.taskbar.color, "#ffffff", "非法颜色退回默认");
        assert_eq!(fixed.appearance.desktop.color, "#0f172a");

        // 前端 appearance.js 的 normalize 认的就是 dark/light/fixed/rainbow
        let j = serde_json::to_value(&fixed.appearance).unwrap();
        assert_eq!(j["taskbar"]["mode"], "light");
        assert_eq!(j["desktop"]["mode"], "dark");
        assert_eq!(j["taskbar"]["color"], "#ffffff");
        assert_eq!(j["hint"]["size"], 20);

        let mut bh = c.clone();
        bh.appearance.hint.size = 999;
        bh.appearance.hint.color = "gold".into();
        let fh = bh.normalized();
        assert_eq!(fh.appearance.hint.size, 20, "字号越界退回 20");
        assert_eq!(fh.appearance.hint.color, "#ffd700", "非法颜色退回金色");
    }

    #[test]
    fn rollcall_messages_roundtrip() {
        let start = ServiceToClient::RollCallStart {
            session_id: 12,
            names: vec!["张三".into(), "李四".into()],
            mode: super::RollMode::Pick,
        };
        let s = encode(&start);
        assert!(s.contains("\"t\":\"roll_call_start\""));
        let back: ServiceToClient = serde_json::from_str(&s).unwrap();
        match back {
            ServiceToClient::RollCallStart {
                session_id,
                names,
                mode,
            } => {
                assert_eq!(session_id, 12);
                assert_eq!(names, vec!["张三", "李四"]);
                assert_eq!(mode, super::RollMode::Pick);
            }
            other => panic!("期望 RollCallStart，得到 {other:?}"),
        }

        let pick = ClientToService::RollPick {
            session_id: 12,
            name: "张三".into(),
            mode: super::RollMode::Typed,
            matched: false,
        };
        let s = encode(&pick);
        assert!(s.contains("\"t\":\"roll_pick\""));
        assert!(s.contains("\"mode\":\"typed\""));
        let back: ClientToService = serde_json::from_str(&s).unwrap();
        match back {
            ClientToService::RollPick {
                session_id,
                mode,
                matched,
                ..
            } => {
                assert_eq!(session_id, 12);
                assert_eq!(mode, super::RollMode::Typed);
                assert!(!matched);
            }
            other => panic!("期望 RollPick，得到 {other:?}"),
        }
    }

    #[test]
    fn roll_mode_defaults_to_pick() {
        // 旧版教师端不带 mode 字段时，应退化为"从名单选择"，而不是手写。
        let m: ServiceToClient =
            serde_json::from_str(r#"{"t":"roll_call_start","session_id":1,"names":[]}"#).unwrap();
        assert!(matches!(
            m,
            ServiceToClient::RollCallStart {
                mode: super::RollMode::Pick,
                ..
            }
        ));
    }

    #[test]
    fn display_name_can_be_cleared() {
        let m = ServiceToClient::DisplayName { name: None };
        let s = encode(&m);
        assert!(s.contains("\"name\":null"));
    }

    #[test]
    fn dismiss_plan_timing_is_staggered() {
        let plan = DismissPlan {
            session_id: 1,
            ordinal: 7,
            total: 60,
            start_in_ms: 5_000,
            interval_ms: 12_000,
            countdown_ms: 10_000,
            mode: DismissMode::Shutdown,
            reason: "下课".into(),
        }
        .normalized();

        // 第 8 台（ordinal 7）：5s + 7*12s = 89s 弹窗，99s 关机
        assert_eq!(plan.popup_delay_ms(), 5_000 + 7 * 12_000);
        assert_eq!(plan.fire_delay_ms(), plan.popup_delay_ms() + 10_000);

        // 相邻两台必须错开，不能同时弹
        let next = DismissPlan { ordinal: 8, ..plan.clone() };
        assert_eq!(
            next.popup_delay_ms() - plan.popup_delay_ms(),
            12_000,
            "相邻两台应恰好错开一个间隔"
        );
    }

    #[test]
    fn dismiss_plan_rejects_dangerous_zero_values() {
        // 倒计时太短会把学生打个措手不及，必须兜底；
        // 但 interval_ms = 0 是合法的（随机偏移模式）。
        let p = DismissPlan {
            session_id: 2,
            ordinal: 3,
            total: 0,
            start_in_ms: 7_000,
            interval_ms: 0,
            countdown_ms: 0,
            mode: DismissMode::Restart,
            reason: String::new(),
        }
        .normalized();
        assert_eq!(p.interval_ms, 0, "0 间隔应保留，不能偷偷改成 12 秒");
        assert!(p.countdown_ms >= 3_000, "倒计时必须够学生反应");
        assert_eq!(p.total, 4, "total 缺失时按 ordinal+1 兜底");
        // 随机偏移模式下，弹窗时间就等于本机自己的延迟
        assert_eq!(p.popup_delay_ms(), 7_000);
        assert_eq!(p.fire_delay_ms(), 7_000 + p.countdown_ms);
    }

    #[test]
    fn forge_and_killer_events_are_categorized() {
        let k = Event::EclassKiller {
            exe: "killer.exe".into(),
            pid: 42,
        };
        assert_eq!(k.category(), "eclass");
        assert!(k.is_alert(), "杀手工具在跑应该高亮");
        assert!(k.summary().contains("killer.exe"));

        let f = Event::ForgeSuspected {
            kind: "rev_regress".into(),
            detail: "r5 → r3".into(),
        };
        assert_eq!(f.category(), "forge");
        // 只记录不判定：不当作告警，避免多网卡/换机造成误报刷屏。
        assert!(!f.is_alert(), "可疑信号不该自动升级为告警");
        assert!(f.summary().contains("rev_regress"));

        // 出厂不该内置任何杀手名单
        assert!(super::EclassPolicy::default().killer_exes.is_empty());
    }

    #[test]
    fn dismiss_events_roundtrip() {
        let ev = Event::DismissalScheduled {
            session_id: 5,
            ordinal: 0,
            total: 30,
            fire_in_ms: 15_000,
            mode: DismissMode::Shutdown,
        };
        let line = String::from_utf8(encode_line(&ev)).unwrap();
        let back: Event = decode_line(&line).unwrap();
        assert_eq!(back.category(), "dismissal");
        assert!(back.summary().contains("第 1/30 位"));
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browse_host_extraction() {
        let r = BrowseRecord {
            url: "https://user:pw@Www.Bilibili.COM:443/video/BV1?p=2#t=3".into(),
            ..Default::default()
        };
        assert_eq!(r.host(), "www.bilibili.com");
        let r2 = BrowseRecord {
            url: "http://192.168.1.5:8080/x".into(),
            ..Default::default()
        };
        assert_eq!(r2.host(), "192.168.1.5");
    }

    #[test]
    fn event_roundtrip_ndjson() {
        let ev = Event::KeyStuck {
            vk: 65,
            key_name: "A".into(),
            held_ms: 4200,
            repeats: 12,
            foreground_title: "记事本".into(),
        };
        let line = String::from_utf8(encode_line(&ev)).unwrap();
        assert!(line.ends_with('\n'));
        let back: Event = decode_line(&line).unwrap();
        assert_eq!(back.category(), "keyboard");
        assert!(back.summary().contains("卡键 A"));
    }

    #[test]
    fn config_defaults_are_sane() {
        let cfg: AgentConfig = serde_json::from_str("{}").unwrap();
        assert!(cfg.net.enabled);
        assert_eq!(cfg.key.stuck_ms, 3000);
        // 归一化只兜底 0 值参数，**不注入教师端地址**，也不注入业务规则。
        let cfg = cfg.normalized();
        assert_eq!(
            cfg.teacher_addr, None,
            "归一化不得写入教师端地址，否则学生端的广播发现永远轮不到"
        );
    }

    #[test]
    fn student_side_ships_no_rules() {
        // 出厂状态必须是惰性的：没有任何拦截项、没有极域目标、没有处置动作。
        let cfg = AgentConfig::default().normalized();
        assert!(!cfg.block.enabled, "学生端默认不应启用游戏拦截");
        assert!(cfg.block.exes.is_empty(), "学生端不应内置拦截名单");
        assert!(!cfg.eclass.enabled, "学生端默认不应启用极域守护");
        assert!(
            cfg.eclass.process_name.is_empty(),
            "学生端不应内置极域进程名"
        );
        assert!(cfg.eclass.exe_paths.is_empty(), "学生端不应内置极域路径");
        // 自我保护类默认值**是开着的**，这一点区别于"业务规则"：
        // 拔网线/禁网卡时教师端只能看到"离线"，拿不到真实状态，
        // 重启是唯一能恢复上报的手段（老师可在策略页改成"仅记录"）。
        assert_eq!(
            cfg.net.action,
            NetAction::Restart,
            "拔网线/禁网卡应默认重启，不依赖老师配置"
        );
        assert!(
            cfg.net.restart_after_ms <= 60_000,
            "检测必须在 1 分钟内完成，实际 {} ms",
            cfg.net.restart_after_ms
        );
        // 参数类默认值仍要可用
        assert!(cfg.key.stuck_ms > 0);
        assert!(cfg.net.sample_ms > 0);
    }

    #[test]
    fn envelope_tags() {
        let m = TeacherMsg::Command {
            command: Command::LockScreen { on: true },
        };
        let s = serde_json::to_string(&m).unwrap();
        assert!(s.contains("\"kind\":\"command\""));
        assert!(s.contains("\"type\":\"lock_screen\""));
    }

    #[test]
    fn ext_penalty_defaults_disabled_and_normalizes() {
        let cfg = AgentConfig::default();
        assert!(!cfg.ext_penalty.enabled, "扩展状态惩罚默认不启用");
        assert_eq!(cfg.ext_penalty.action, ExtPenaltyAction::RestartPc);
        assert_eq!(cfg.ext_penalty.warn_secs, 10);
        // 老策略 JSON 没有 ext_penalty → 默认不启用
        let old: AgentConfig = serde_json::from_str("{}").unwrap();
        assert!(!old.ext_penalty.enabled);
        // 秒数收敛：0→10，超上限→300
        let p = ExtPenaltyPolicy {
            enabled: true,
            action: ExtPenaltyAction::RestartBrowser,
            warn_secs: 0,
        }
        .normalized();
        assert_eq!(p.warn_secs, 10);
        let p = ExtPenaltyPolicy {
            enabled: true,
            action: ExtPenaltyAction::WarnOnly,
            warn_secs: 999,
        }
        .normalized();
        assert_eq!(p.warn_secs, 300);
        // 序列化动作名给教师端 UI：snake_case
        assert_eq!(
            serde_json::to_value(ExtPenaltyAction::WarnOnly).unwrap(),
            "warn_only"
        );
        // 下发/解析 roundtrip：教师端改的 enabled/action/warn_secs 原样到学生端
        let saved = ExtPenaltyPolicy {
            enabled: true,
            action: ExtPenaltyAction::WarnOnly,
            warn_secs: 20,
        };
        let back: ExtPenaltyPolicy = serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
        assert_eq!(back, saved);
    }

    #[test]
    fn overlay_hint_enabled_master_switch_defaults_on_and_roundtrips() {
        assert!(OverlayPolicy::default().hint_enabled, "默认显示两条信息条");
        // 旧策略 JSON 没有 hint_enabled → 默认仍显示（不改变老配置行为）
        let old: OverlayPolicy = serde_json::from_str(
            r#"{"enabled":true,"show_seat":false,"offset_x":12,"offset_y":8,"idle_opacity":62,"hover_opacity":96,"show_ip":true,"hint":"请保持安静"}"#,
        )
        .unwrap();
        assert!(old.hint_enabled);
        // 教师端关掉总开关可随 AgentConfig roundtrip
        let mut off = OverlayPolicy::default();
        off.hint_enabled = false;
        off.hint = "这条还在但不应显示".into();
        let back: OverlayPolicy =
            serde_json::from_str(&serde_json::to_string(&off).unwrap()).unwrap();
        assert!(!back.hint_enabled);
        assert_eq!(back.hint, off.hint);
    }

    #[test]
    fn scripts_and_netcfg_policy_defaults_and_normalization() {
        let cfg = AgentConfig::default();
        assert!(cfg.scripts.is_empty());
        assert!(!cfg.netcfg.enabled, "网络配置校验默认不启用");
        assert!(cfg.netcfg.cidr.is_empty());
        assert_eq!(cfg.netcfg.action, NetCfgAction::RestartPc);
        assert_eq!(cfg.netcfg.warn_secs, 10);
        // 老策略 JSON 没有 scripts / netcfg → 默认值
        let old: AgentConfig = serde_json::from_str("{}").unwrap();
        assert!(old.scripts.is_empty());
        assert!(!old.netcfg.enabled);
        // 脚本收敛：空内容丢弃、重复 id 自动改名、空名称回退、内容截到 20000 字符、run_on_boot 保留
        let mut c = AgentConfig::default();
        c.scripts = vec![
            ScriptDef { id: "s1".into(), name: "  清理  ".into(), content: "echo 1".into(), run_on_boot: true },
            ScriptDef { id: "s1".into(), name: "".into(), content: "echo 2".into(), run_on_boot: false },
            ScriptDef { id: "".into(), name: "空内容".into(), content: "   ".into(), run_on_boot: false },
            ScriptDef { id: "long".into(), name: "长".into(), content: "x".repeat(20050), run_on_boot: false },
        ];
        let n = c.normalized();
        assert_eq!(n.scripts.len(), 3);
        assert_eq!(n.scripts[0].name, "清理");
        assert!(n.scripts[0].run_on_boot);
        assert_ne!(n.scripts[0].id, n.scripts[1].id, "重复 id 自动改名");
        assert_eq!(n.scripts[1].name, n.scripts[1].id, "空名称回退为 id");
        assert_eq!(n.scripts[2].content.chars().count(), 20000);
        assert_eq!(n.scripts[2].id, "long");
        // 网络校验：trim / warn_secs 0→10、超限→300 / snake_case roundtrip
        let p = NetCfgPolicy { enabled: true, cidr: "  192.168.1.0/24 ".into(), action: NetCfgAction::WarnOnly, warn_secs: 0 }.normalized();
        assert_eq!(p.cidr, "192.168.1.0/24");
        assert_eq!(p.warn_secs, 10);
        assert_eq!(
            serde_json::to_value(p.action).unwrap(),
            "warn_only"
        );
        let p2 = NetCfgPolicy { warn_secs: 999, ..p.clone() }.normalized();
        assert_eq!(p2.warn_secs, 300);
        let back: NetCfgPolicy = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back, p);
    }
}
