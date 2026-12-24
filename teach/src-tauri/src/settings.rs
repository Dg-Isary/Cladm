//! 教师端本机设置（不下发给学生端）。
//!
//! 内容：
//! * **绑定对外公布的 IP**（多网卡时用）；
//! * **下课关机 / 下课重启的默认参数**（对话框里填的值，按动作分别记住）；
//! * **定时任务**（每天/工作日到点自动发起下课关机/重启）；
//! * **点名等待窗口的自动确认总开关**。
//!
//! 存成一个文件 `teacher-settings.json`（= 老师说的"配置文件"）。

use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

fn default_window_secs() -> u32 {
    60
}
fn default_batches() -> u32 {
    6
}
fn default_countdown_secs() -> u32 {
    10
}
fn default_reason() -> String {
    "下课".into()
}
fn default_true() -> bool {
    true
}
fn default_repeat() -> String {
    "daily".into()
}
fn default_timer_time() -> String {
    "17:30".into()
}
fn default_timer_mode() -> String {
    "shutdown".into()
}

/// 一次「下课关机/下课重启」里填的参数（按动作分别记在配置文件里）。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct DismissDefaults {
    /// 总时长（秒）：把机器分成若干批撒在这段时间里。
    #[serde(default = "default_window_secs")]
    pub window_secs: u32,
    /// 分几批。
    #[serde(default = "default_batches")]
    pub batches: u32,
    /// 单台倒计时（秒）。
    #[serde(default = "default_countdown_secs")]
    pub countdown_secs: u32,
    /// 提示文字。
    #[serde(default = "default_reason")]
    pub reason: String,
}

impl Default for DismissDefaults {
    fn default() -> Self {
        Self {
            window_secs: default_window_secs(),
            batches: default_batches(),
            countdown_secs: default_countdown_secs(),
            reason: default_reason(),
        }
    }
}

impl DismissDefaults {
    /// 把值夹到界面允许的范围（保存/加载都走这里）。
    pub fn normalized(mut self) -> Self {
        self.window_secs = self.window_secs.clamp(10, 600);
        self.batches = self.batches.clamp(1, 400);
        self.countdown_secs = self.countdown_secs.clamp(3, 120);
        if self.reason.trim().is_empty() {
            self.reason = default_reason();
        }
        self
    }
}

/// 下课关机 / 下课重启 各自的默认参数。
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct DismissSettings {
    #[serde(default)]
    pub shutdown: DismissDefaults,
    #[serde(default)]
    pub restart: DismissDefaults,
}

/// 一条定时任务：到点触发一次「下课关机」或「下课重启」。
///
/// 时段参数（总时长/批数/倒计时）不在任务里单独填，而是用
/// [`DismissSettings`] 里该动作最近一次的设置 —— 老师调一次，定时任务跟着变。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TimerTask {
    #[serde(default)]
    pub id: String,
    /// `HH:MM`（24 小时制，本机时间）。
    #[serde(default = "default_timer_time")]
    pub time: String,
    /// `shutdown` = 下课关机；`restart` = 下课重启；`rollcall` = 点名（自动发起点名）。
    #[serde(default = "default_timer_mode")]
    pub mode: String,
    /// 旧字段：`daily` = 每天；`weekdays` = 工作日（周一~周五）；`custom` = 自定义。
    /// **新配置以 `days` 为准**；`days` 为空时（老配置）才回退用这个。
    #[serde(default = "default_repeat")]
    pub repeat: String,
    /// 每周哪几天执行（ISO：1=周一 … 7=周日）。空 = 回退旧 `repeat` 的语义。
    #[serde(default)]
    pub days: Vec<u8>,
    /// 学生机白名单（座位号）：**不执行**定时关机/重启的机器（免关机名单）；
    /// 其余在线机器全部执行；留空 = 不排除任何机器，全部在线机器都执行。
    #[serde(default)]
    pub seats: Vec<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 提示文字；留空 = 用该动作的默认提示（下课）。
    #[serde(default)]
    pub reason: String,
    /// `rollcall` 动作的形态：`pick`（从名单选择，默认）或 `typed`（学生手写姓名）。
    #[serde(default)]
    pub roll_mode: String,
    /// `rollcall` 动作使用的班级名（班级名册里的名字）；空 = 仅手写模式可用。
    #[serde(default)]
    pub roll_class: String,
    /// `script` 动作要运行的脚本 id（来自当前策略的 scripts；由脚本页保存下发）。
    #[serde(default)]
    pub script_id: String,
}

impl Default for TimerTask {
    fn default() -> Self {
        Self {
            id: String::new(),
            time: default_timer_time(),
            mode: default_timer_mode(),
            repeat: default_repeat(),
            days: Vec::new(),
            seats: Vec::new(),
            enabled: true,
            reason: String::new(),
            roll_mode: String::new(),
            roll_class: String::new(),
            script_id: String::new(),
        }
    }
}

/// 把 `HH:MM` 规整成 `HH:MM`；不合法返回 None。
pub fn norm_time(s: &str) -> Option<String> {
    let t = s.trim();
    let (h, m) = t.split_once(':')?;
    if h.is_empty() || h.len() > 2 || m.len() != 2 {
        return None;
    }
    let h: u32 = h.parse().ok()?;
    let m: u32 = m.parse().ok()?;
    if h > 23 || m > 59 {
        return None;
    }
    Some(format!("{h:02}:{m:02}"))
}

impl TimerTask {
    /// 校验收敛：时间不合法返回 None（丢弃这条）；其余给默认值。
    pub fn normalized(self) -> Option<Self> {
        let time = norm_time(&self.time)?;
        let mode = match self.mode.as_str() {
            "restart" => "restart",
            "rollcall" => "rollcall",
            "script" => "script",
            _ => "shutdown",
        }
        .to_string();
        let repeat = match self.repeat.as_str() {
            "weekdays" => "weekdays",
            "custom" => "custom",
            _ => "daily",
        }
        .to_string();
        // 周一~周日：只留 1..=7，去重排序；全空 = 继续用旧 repeat 语义。
        let mut days: Vec<u8> = self
            .days
            .into_iter()
            .filter(|d| (1..=7).contains(d))
            .collect();
        days.sort_unstable();
        days.dedup();
        let roll_mode = if self.roll_mode == "typed" { "typed" } else { "pick" }.to_string();
        let roll_class = self.roll_class.trim().to_string();
        let script_id = self.script_id.trim().to_string();
        let mut seats: Vec<String> = Vec::new();
        for s in self.seats {
            let s = s.trim().to_string();
            if !s.is_empty() && !seats.contains(&s) {
                seats.push(s);
            }
        }
        Some(Self {
            id: self.id.trim().to_string(),
            time,
            mode,
            repeat,
            days,
            seats,
            enabled: self.enabled,
            reason: self.reason.trim().to_string(),
            roll_mode,
            roll_class,
            script_id,
        })
    }
}

/// AdGuard Home DNS 查询审计设置（教师端本机）。
/// AdGuard 地址只支持 http://（AdGuard Home 管理界面默认端口 3000；暂不做 TLS）。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AdGuardSettings {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    /// 每次同步从 AdGuard Home 拉取最近多少条查询日志（1..=5000）。
    #[serde(default = "default_adguard_limit")]
    pub limit: u32,
    /// 是否后台自动同步（教师端进程在跑就按 sync_mins 间隔拉 AdGuard 查询日志；
    /// 手动「从 AdGuard 同步」始终可用）。
    #[serde(default)]
    pub auto_sync: bool,
    /// 自动同步间隔（分钟，1..=1440；默认 5）。
    #[serde(default = "default_adguard_sync_mins")]
    pub sync_mins: u32,
}

fn default_adguard_limit() -> u32 {
    1000
}

fn default_adguard_sync_mins() -> u32 {
    5
}

impl Default for AdGuardSettings {
    fn default() -> Self {
        Self {
            url: String::new(),
            username: String::new(),
            password: String::new(),
            limit: default_adguard_limit(),
            auto_sync: false,
            sync_mins: default_adguard_sync_mins(),
        }
    }
}

impl AdGuardSettings {
    pub fn normalized(mut self) -> Self {
        self.url = self.url.trim().trim_end_matches('/').to_string();
        self.username = self.username.trim().to_string();
        if self.limit == 0 {
            self.limit = default_adguard_limit();
        }
        self.limit = self.limit.clamp(1, 5000);
        if self.sync_mins == 0 {
            self.sync_mins = default_adguard_sync_mins();
        }
        self.sync_mins = self.sync_mins.clamp(1, 1440);
        self
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct TeacherSettings {
    /// 绑定的对外 IP；`None` 或空串表示不绑定。
    #[serde(default)]
    pub advertise_ip: Option<String>,
    /// 下课关机 / 下课重启 的参数（对话框记住上一次）。
    #[serde(default)]
    pub dismiss: DismissSettings,
    /// 点名等待窗口的「自动确认」总开关：开 = 学生一选中就自动确认。
    #[serde(default)]
    pub auto_confirm_roll: bool,
    /// 定时任务。
    #[serde(default)]
    pub timers: Vec<TimerTask>,
    /// AdGuard Home DNS 查询审计连接设置。
    #[serde(default)]
    pub adguard: AdGuardSettings,
}

impl TeacherSettings {
    /// 读盘/保存前统一收敛：IP 去空白、参数夹范围、非法定时项丢掉。
    pub fn normalized(mut self) -> Self {
        self.advertise_ip = self
            .advertise_ip
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        self.dismiss.shutdown = self.dismiss.shutdown.normalized();
        self.dismiss.restart = self.dismiss.restart.normalized();
        let mut seen = std::collections::HashSet::new();
        let mut out: Vec<TimerTask> = Vec::new();
        for t in self.timers {
            let Some(mut t) = t.normalized() else {
                continue;
            };
            if t.id.is_empty() {
                t.id = format!("t{}-{}", crate::store::now_ms(), out.len());
            }
            if seen.insert(t.id.clone()) {
                out.push(t);
            }
        }
        self.timers = out;
        self.adguard = self.adguard.normalized();
        self
    }
}

fn path(root: &Path) -> PathBuf {
    root.join("teacher-settings.json")
}

pub fn load(root: &Path) -> TeacherSettings {
    std::fs::read_to_string(path(root))
        .ok()
        .and_then(|s| cladm_proto::parse_json_tolerant::<TeacherSettings>(&s))
        .map(|s| s.normalized())
        .unwrap_or_default()
}

pub fn save(root: &Path, s: &TeacherSettings) -> Result<()> {
    std::fs::create_dir_all(root)?;
    let body = serde_json::to_vec_pretty(&s.clone().normalized())?;
    // 临时文件 + 原子替换：定时线程/界面同时读时不会读到写了一半的 JSON。
    let target = path(root);
    let tmp = target.with_extension("json.tmp");
    std::fs::write(&tmp, body)?;
    if let Err(e) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cladm-ts-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn missing_file_yields_defaults() {
        let d = tmpdir("def");
        let s = load(&d);
        assert!(s.advertise_ip.is_none());
        assert!(!s.auto_confirm_roll);
        assert_eq!(s.dismiss.shutdown.window_secs, 60);
        assert_eq!(s.dismiss.restart.batches, 6);
        assert!(s.timers.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn old_file_without_new_fields_still_loads() {
        // 只有 advertiseIp 的旧配置文件：新字段用默认值。
        let d = tmpdir("old");
        std::fs::write(d.join("teacher-settings.json"), r#"{"advertise_ip":"192.168.1.10"}"#).unwrap();
        let s = load(&d);
        assert_eq!(s.advertise_ip.as_deref(), Some("192.168.1.10"));
        assert_eq!(s.dismiss.shutdown.window_secs, 60);
        assert!(s.timers.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn roundtrip_dismiss_and_timers() {
        let d = tmpdir("rt");
        let mut s = TeacherSettings::default();
        s.advertise_ip = Some("192.168.1.10".into());
        s.dismiss.restart.window_secs = 120;
        s.dismiss.restart.batches = 4;
        s.dismiss.restart.countdown_secs = 15;
        s.dismiss.restart.reason = "晚自习下课".into();
        s.dismiss.shutdown.window_secs = 90;
        s.auto_confirm_roll = true;
        s.timers = vec![
            TimerTask { time: "17:30".into(), mode: "shutdown".into(), repeat: "daily".into(), enabled: true, ..Default::default() },
            TimerTask { time: "21:05".into(), mode: "restart".into(), repeat: "weekdays".into(), enabled: false, reason: "晚自习".into(), seats: vec!["01".into(), "07".into()], ..Default::default() },
        ];
        save(&d, &s).unwrap();
        let got = load(&d);
        assert_eq!(got.advertise_ip.as_deref(), Some("192.168.1.10"));
        assert_eq!(got.dismiss.restart.window_secs, 120);
        assert_eq!(got.dismiss.restart.reason, "晚自习下课");
        assert_eq!(got.dismiss.shutdown.window_secs, 90);
        assert!(got.auto_confirm_roll);
        assert_eq!(got.timers.len(), 2);
        assert_eq!(got.timers[0].time, "17:30");
        assert_eq!(got.timers[1].mode, "restart");
        assert_eq!(got.timers[1].repeat, "weekdays");
        assert!(!got.timers[1].enabled);
        assert_eq!(got.timers[1].seats, vec!["01".to_string(), "07".to_string()]);
        assert!(
            got.timers[0].seats.is_empty(),
            "没填白名单 = 不排除，全部在线机器都执行"
        );
        assert!(!got.timers[0].id.is_empty(), "没有 id 的定时项要补一个稳定 id");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn invalid_timer_time_and_values_are_normalized() {
        let d = tmpdir("norm");
        let s = TeacherSettings {
            dismiss: DismissSettings {
                shutdown: DismissDefaults { window_secs: 5, batches: 0, countdown_secs: 999, reason: "  ".into() },
                restart: DismissDefaults::default(),
            },
            timers: vec![
                TimerTask { time: "7:5".into(), ..Default::default() },   // 非法（分钟要两位）
                TimerTask { time: "7:05".into(), mode: "bogus".into(), ..Default::default() },
                TimerTask { time: "25:00".into(), ..Default::default() }, // 非法
            ],
            ..Default::default()
        };
        let n = s.normalized();
        assert_eq!(n.dismiss.shutdown.window_secs, 10);
        assert_eq!(n.dismiss.shutdown.batches, 1);
        assert_eq!(n.dismiss.shutdown.countdown_secs, 120);
        assert_eq!(n.dismiss.shutdown.reason, "下课");
        assert_eq!(n.timers.len(), 1);
        assert_eq!(n.timers[0].time, "07:05");
        assert_eq!(n.timers[0].mode, "shutdown");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn blank_ip_is_unbound() {
        let d = tmpdir("blank");
        let mut s = TeacherSettings::default();
        s.advertise_ip = Some("   ".into());
        save(&d, &s).unwrap();
        assert!(load(&d).advertise_ip.is_none());
        let _ = std::fs::remove_dir_all(&d);
    }
}
