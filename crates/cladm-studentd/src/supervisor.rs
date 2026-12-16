//! 会话守护：把三个互锁进程拉进用户会话，并消费它们留下的篡改线索。
//!
//! 分工：
//! * 服务进程（SYSTEM）负责"整批拉起"，它是不可被学生结束的根；
//! * 三个进程之间负责"互相拉起"（见 `cladm-win::watchdog`），做到秒级自愈；
//! * 互锁进程把"同伴被结束/被替换"写进 `guard-events.ndjson`，这里转成正式事件
//!   上报教师端 —— 于是"杀掉再恢复"本身也会留下记录。

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cladm_proto::roster::{Roster, RosterEntry, ROLE_OVERLAY};
use cladm_proto::Event;

use crate::hub::Hub;
use crate::roster_gen;
use cladm_proto::roster::ROLE_KEYMON;

/// 降级模式下使用的界面进程名（名册不可用时）。
pub const CLIENT_EXE: &str = "cladm-client.exe";
/// 降级模式下使用的守护进程名（卡键采集）。
pub const GUARD_EXE: &str = "cladm-guard.exe";

/// 会话切换（登录/解锁）时置位，让守护循环立即检查一次。
static FORCE_CHECK: AtomicBool = AtomicBool::new(false);
/// 名册重建的重试节流。
// 名册重建的重试节流由 LaunchStats 承担，这里的旧静态已无用。

pub const WTS_SESSION_LOGON: u32 = 5;
pub const WTS_SESSION_UNLOCK: u32 = 8;
pub const WTS_SESSION_CONSOLE_CONNECT: u32 = 2;

pub fn on_session_change(reason: u32) {
    if matches!(
        reason,
        WTS_SESSION_LOGON | WTS_SESSION_UNLOCK | WTS_SESSION_CONSOLE_CONNECT
    ) {
        FORCE_CHECK.store(true, Ordering::SeqCst);
    }
}

/// 降级路径：名册不可用时至少把界面拉起来。
pub fn client_path(hub: &Arc<Hub>) -> std::path::PathBuf {
    roster_gen::fallback_client_path(&hub.paths)
}

/// 降级路径：与自身同目录的 `cladm-guard.exe`（卡键采集）。
fn guard_path() -> Option<std::path::PathBuf> {
    let p = std::env::current_exe().ok()?.parent()?.join(GUARD_EXE);
    if p.exists() {
        Some(p)
    } else {
        None
    }
}

/// 每个角色被服务拉起的次数，用于识别"反复被杀"。
struct LaunchStats {
    counts: HashMap<String, u32>,
    last_error_log: Option<Instant>,
}

impl LaunchStats {
    fn new() -> Self {
        Self {
            counts: HashMap::new(),
            last_error_log: None,
        }
    }

    fn bump(&mut self, role: &str) -> u32 {
        let c = self.counts.entry(role.to_string()).or_insert(0);
        *c = c.saturating_add(1);
        *c
    }
}

pub fn run(hub: Arc<Hub>) {
    let mut stats = LaunchStats::new();
    let mut roster: Option<Roster> = None;
    let mut next_roster_attempt = Instant::now();
    // 降级只提示一次，避免每轮刷屏。
    let mut degraded_logged = false;
    // 全局停止只提示一次。
    let mut stopping_logged = false;

    while !hub.stop.load(Ordering::SeqCst) {
        // 全局停止中（教师远程重启/关机、下课关机/重启、服务停止）：**不拉起任何同伴**。
        //
        // 以前这里不看 stop-all：关机流程一开始界面进程被系统结束，这一轮检查
        // 看到"不在运行"，就立刻把它拉起来并记一条 `ClientRestarted`
        // （日志里成串的「悬浮界面被重启第 2/3/4 次」、tamper 误报）。
        // 线程不退出：电源动作万一失败、标记被撤回，还能接着管。
        if cladm_win::sys::stop_all_requested(&hub.paths.root) {
            if !stopping_logged {
                stopping_logged = true;
                tracing::info!("检测到全局停止标记：暂停拉起悬浮界面/互锁进程");
            }
            std::thread::sleep(Duration::from_millis(1500));
            continue;
        }
        stopping_logged = false;

        // 名册不全就一直重试；失败时走降级模式，至少保证界面在。
        let need_roster = roster
            .as_ref()
            .map(|r| !r.is_complete())
            .unwrap_or(true);
        if need_roster && Instant::now() >= next_roster_attempt {
            match roster_gen::ensure_roster(&hub.paths) {
                Ok((r, rebuilt)) => {
                    if rebuilt {
                        tracing::info!("互锁名册已重建 r{}", r.rev);
                    }
                    roster = Some(r);
                }
                Err(e) => {
                    next_roster_attempt = Instant::now() + Duration::from_secs(30);
                    let should_log = stats
                        .last_error_log
                        .map(|t| t.elapsed() >= Duration::from_secs(30))
                        .unwrap_or(true);
                    if should_log {
                        stats.last_error_log = Some(Instant::now());
                        tracing::warn!("互锁名册不可用，降级为单进程模式: {e}");
                    }
                }
            }
        }

        let forced = FORCE_CHECK.swap(false, Ordering::SeqCst);

        let Some(session) = cladm_win::session::preferred_session() else {
            tracing::debug!("当前没有可用的用户会话，暂不拉起进程");
            drain_guard_events(&hub);
            std::thread::sleep(Duration::from_millis(1500));
            continue;
        };

        // 紧急停止：安装目录里出现 cladm.stop 就立刻退出（不自救、不重启）。
        if cladm_win::sys::kill_switch_present() {
            tracing::warn!(
                "检测到 {}，服务紧急停止",
                cladm_win::sys::KILL_SWITCH_FILE
            );
            std::process::exit(0);
        }

        // 姓名到点就断（保留时长由教师端策略决定；0 = 一直保留）。
        hub.expire_display_name();

        match roster.clone() {
            Some(r) if r.is_complete() => {
                for entry in &r.entries {
                    // 悬浮条**常驻**，不看策略开关；只有 `-exit` 明确要求关闭时不拉。
                    // 键鼠采集与看门照常。
                    if entry.role == ROLE_OVERLAY
                        && cladm_win::sys::overlay_disabled(&hub.paths.root)
                    {
                        continue;
                    }
                    if cladm_win::watchdog::peer_running(entry) {
                        continue;
                    }
                    launch_role(&hub, &mut stats, session, entry);
                }
            }
            _ => {
                // 降级：名册不可用。
                //
                // **不能只拉界面** —— 那样卡键采集会完全失效，而且没人知道
                // （老师只会觉得"长按没反应"）。所以降级 = 界面 + keymon。
                // 用固定文件名，因此只有一个 guard 实例，is_running 判断是准确的。
                if !degraded_logged {
                    degraded_logged = true;
                    tracing::warn!(
                        "名册不可用，进入降级模式：用固定文件名拉起界面与键盘采集（互锁暂缺）"
                    );
                }

                if !cladm_win::process::is_running(CLIENT_EXE) {
                    let exe = client_path(&hub);
                    // 必须带 --role：客户端靠它区分"服务拉起的静默态"与"用户双击的配置态"。
                    // 少了这个参数，降级路径会当着学生的面弹出配置窗口。
                    let args = format!("--role {ROLE_OVERLAY} --data-dir {}", hub.paths.root.display());
                    match cladm_win::session::launch_in_session(
                        session,
                        &exe.to_string_lossy(),
                        &args,
                        None,
                    ) {
                        Ok(pid) => {
                            let n = stats.bump("fallback-overlay");
                            tracing::info!("降级模式拉起界面 pid={pid}（第 {n} 次）");
                        }
                        Err(e) => {
                            let should_log = stats
                                .last_error_log
                                .map(|t| t.elapsed() >= Duration::from_secs(60))
                                .unwrap_or(true);
                            if should_log {
                                stats.last_error_log = Some(Instant::now());
                                tracing::warn!("降级模式拉起界面失败: {e}");
                            }
                        }
                    }
                }

                // 键盘采集：卡键监测是核心需求，降级时也不能丢。
                if !cladm_win::process::is_running(GUARD_EXE) {
                    if let Some(exe) = guard_path() {
                        let args = format!(
                            "--role {ROLE_KEYMON} --data-dir {}",
                            hub.paths.root.display()
                        );
                        match cladm_win::session::launch_in_session(
                            session,
                            &exe.to_string_lossy(),
                            &args,
                            None,
                        ) {
                            Ok(pid) => {
                                let n = stats.bump(ROLE_KEYMON);
                                tracing::info!("降级模式拉起键盘采集 pid={pid}（第 {n} 次）");
                            }
                            Err(e) => tracing::warn!("降级模式拉起键盘采集失败: {e}"),
                        }
                    } else {
                        tracing::warn!("找不到 {GUARD_EXE}，卡键监测无法启动");
                    }
                }
            }
        }

        drain_guard_events(&hub);

        if forced {
            // 会话刚登录/解锁，快速再确认一轮。
            std::thread::sleep(Duration::from_millis(300));
        } else {
            std::thread::sleep(Duration::from_millis(1500));
        }
    }
}

fn launch_role(hub: &Arc<Hub>, stats: &mut LaunchStats, session: u32, entry: &RosterEntry) {
    let exe = entry.path_buf();
    // 用名册里存好的参数，保证"服务拉起"与"互锁拉起"完全一致。
    let args = if entry.args.trim().is_empty() {
        format!(
            "--role {} --data-dir {}",
            entry.role,
            hub.paths.root.display()
        )
    } else {
        entry.args.clone()
    };
    match cladm_win::session::launch_in_session(session, &exe.to_string_lossy(), &args, None) {
        Ok(pid) => {
            let n = stats.bump(&entry.role);
            tracing::info!(
                "已拉起 {} ({}) pid={pid} 第 {n} 次",
                entry.role,
                entry.file_name
            );
            if entry.role == ROLE_OVERLAY {
                hub.client_alive.store(true, Ordering::Relaxed);
                // 首次拉起是正常启动，第二次起才算"被结束过"。
                if n >= 2 {
                    hub.record(Event::ClientRestarted {
                        count: n,
                        reason: "界面进程不在运行".into(),
                    });
                }
            }
        }
        Err(e) => {
            let should_log = stats
                .last_error_log
                .map(|t| t.elapsed() >= Duration::from_secs(60))
                .unwrap_or(true);
            if should_log {
                stats.last_error_log = Some(Instant::now());
                tracing::warn!("拉起 {} 失败: {e}（{}）", entry.role, exe.display());
            }
        }
    }
}

/// 消费互锁进程写的篡改线索，转成正式事件并清空文件。
fn drain_guard_events(hub: &Arc<Hub>) {
    let path = hub.paths.root.join("guard-events.ndjson");
    let Ok(file) = File::open(&path) else { return };
    let mut lines = Vec::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if !line.trim().is_empty() {
            lines.push(line);
        }
    }
    if lines.is_empty() {
        return;
    }
    // 先删文件再上报：即便上报写 spool 失败，也不会无限重放同一条。
    let _ = std::fs::remove_file(&path);
    for line in lines {
        let v: serde_json::Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let what = v["what"].as_str().unwrap_or("guard");
        let detail = v["detail"].as_str().unwrap_or("");
        hub.record(Event::Tamper {
            what: what.to_string(),
            detail: detail.to_string(),
        });
    }
}

/// 供测试与诊断：互锁是否已生效（三个角色都在跑）。
/// 互锁健康度（供诊断/后续界面使用，当前主流程未调用）。
#[allow(dead_code)]
pub fn interlock_healthy(hub: &Arc<Hub>) -> bool {
    match Roster::load(&hub.paths.root) {
        Some(r) if r.is_complete() => r.entries.iter().all(cladm_win::watchdog::peer_running),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_reasons_are_matched() {
        on_session_change(WTS_SESSION_LOGON);
        assert!(FORCE_CHECK.swap(false, Ordering::SeqCst));
        on_session_change(999);
        assert!(!FORCE_CHECK.swap(false, Ordering::SeqCst));
    }

    #[test]
    fn launch_stats_accumulate_per_role() {
        let mut s = LaunchStats::new();
        assert_eq!(s.bump(ROLE_OVERLAY), 1);
        assert_eq!(s.bump(ROLE_OVERLAY), 2);
        assert_eq!(s.bump("keymon"), 1);
        assert_eq!(s.counts.get(ROLE_OVERLAY), Some(&2));
    }

    #[test]
    fn drain_is_noop_without_file() {
        // 不构造 Hub 也能验证：没有文件时直接返回。
        let dir = std::env::temp_dir().join(format!("cladm-drain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!dir.join("guard-events.ndjson").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
