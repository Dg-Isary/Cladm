//! 极域学生端存活监测与自动拉起。
//!
//! 学生"网上杀掉极域"的常见手段是结束进程、改名、或者删文件。这里覆盖前两种：
//! * 进程消失 → 按冷却时间自动从候选路径重新拉起（文件被删则需要教师端重装，
//!   但反复被杀会被累计告警）；
//! * 同一时间段被杀多次 → 额外发 `EclassTamper`，让教师端看到"有人在反复干这事"。
//!
//! 注意：极域自己也会有重启窗口，所以用 `confirm_misses` 做迟滞，避免把
//! 极域的正常自愈误报成被攻击。

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cladm_proto::Event;

use crate::config::now_ms;
use crate::hub::Hub;

/// 累计"被杀"的统计窗口。
const TAMPER_WINDOW: Duration = Duration::from_secs(600);

/// 开机宽限：服务随系统启动时，极域常常还没被登录脚本/自启拉起。
/// 这段时间里只探测、不判"消失"、不拉起 —— 否则每台机器一开机
/// 就会报一条 `eclass_missing`（看起来像学生杀了极域）并多余地重复拉起一次。
const STARTUP_GRACE: Duration = Duration::from_secs(60);

/// 启动宽限是否已过（纯函数，便于单测）。
fn boot_grace_over(elapsed: Duration) -> bool {
    elapsed >= STARTUP_GRACE
}

pub fn run(hub: Arc<Hub>) {
    let started = Instant::now();
    let mut misses: u32 = 0;
    let mut missing_since: Option<Instant> = None;
    let mut missing_reported = false;
    let mut last_restart: Option<Instant> = None;
    let mut attempt: u32 = 0;
    let mut kill_times: Vec<Instant> = Vec::new();
    // 已经告警过的杀手进程，避免每轮重复刷屏。
    let mut killer_pids: Vec<u32> = Vec::new();

    while !hub.stop.load(Ordering::SeqCst) {
        let cfg = hub.config();
        let pol = cfg.eclass.clone();

        // 杀手工具检测与极域守护**解耦**：即使没启用极域守护，
        // 只要教师端给了杀手名单，也要盯着。
        // 只记录 + 告警，不自动结束 —— 误杀关键程序比漏报更难收拾。
        if !pol.killer_exes.is_empty() {
            let mut alive: Vec<u32> = Vec::new();
            for exe in &pol.killer_exes {
                if exe.trim().is_empty() {
                    continue;
                }
                for proc in cladm_win::process::find_by_exe(exe) {
                    let pid = proc.pid;
                    alive.push(pid);
                    if !killer_pids.contains(&pid) {
                        tracing::warn!("发现极域杀手工具 {exe} (pid {pid})");
                        hub.record(Event::EclassKiller {
                            exe: exe.clone(),
                            pid,
                        });
                    }
                }
            }
            killer_pids = alive;
        }

        if !pol.enabled {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }

        // 未配置目标就跳过：学生端不内置极域进程名，教师端还没下发时什么都不做。
        if pol.process_name.trim().is_empty() {
            hub.eclass_alive.store(true, Ordering::Relaxed);
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }

        let alive = cladm_win::process::is_running(&pol.process_name);
        hub.eclass_alive.store(alive, Ordering::Relaxed);

        // 开机宽限内不判"消失"（也不计入迟滞次数）：极域还没被自启。
        if !alive && !boot_grace_over(started.elapsed()) {
            misses = 0;
            missing_since = None;
            missing_reported = false;
            std::thread::sleep(Duration::from_millis(pol.poll_ms.max(500)));
            continue;
        }

        if alive {
            if misses > 0 {
                tracing::info!("极域已恢复运行");
            }
            misses = 0;
            missing_since = None;
            missing_reported = false;
            attempt = 0;
        } else {
            misses = misses.saturating_add(1);
            if misses == 1 {
                missing_since = Some(Instant::now());
            }

            if misses >= pol.confirm_misses {
                if !missing_reported {
                    missing_reported = true;
                    kill_times.push(Instant::now());
                    kill_times.retain(|t| t.elapsed() <= TAMPER_WINDOW);
                    hub.record(Event::EclassMissing {
                        since_ms: now_ms()
                            - missing_since.map(|s| s.elapsed().as_millis() as i64).unwrap_or(0),
                        poll_count: misses,
                    });
                    tracing::warn!("极域学生端不见了（连续 {misses} 次）");

                    if kill_times.len() >= 3 {
                        hub.record(Event::EclassTamper {
                            kills: kill_times.len() as u32,
                            window_ms: TAMPER_WINDOW.as_millis() as i64,
                        });
                    }
                }

                if pol.auto_restart {
                    let cooled = last_restart
                        .map(|t| t.elapsed() >= Duration::from_millis(pol.restart_cooldown_ms))
                        .unwrap_or(true);
                    if cooled {
                        last_restart = Some(Instant::now());
                        attempt = attempt.saturating_add(1);
                        match launch_first_available(&pol.exe_paths) {
                            Ok((path, pid)) => {
                                tracing::info!("已重新拉起极域: {path} (pid {pid})");
                                hub.record(Event::EclassRestarted {
                                    path,
                                    ok: true,
                                    err: None,
                                    attempt,
                                });
                                misses = 0;
                                missing_reported = false;
                            }
                            Err(e) => {
                                tracing::error!("拉起极域失败: {e}");
                                hub.record(Event::EclassRestarted {
                                    path: pol.exe_paths.first().cloned().unwrap_or_default(),
                                    ok: false,
                                    err: Some(e.to_string()),
                                    attempt,
                                });
                            }
                        }
                    }
                }
            }
        }

        std::thread::sleep(Duration::from_millis(pol.poll_ms.max(500)));
    }
}

/// 从候选路径里挑第一个存在的并启动。
pub fn launch_first_available(paths: &[String]) -> anyhow::Result<(String, u32)> {
    let mut tried = Vec::new();
    for p in paths {
        if p.trim().is_empty() {
            continue;
        }
        if !std::path::Path::new(p).exists() {
            tried.push(format!("{p}（不存在）"));
            continue;
        }
        match cladm_win::process::spawn_detached(p, "") {
            Ok(pid) => return Ok((p.clone(), pid)),
            Err(e) => tried.push(format!("{p}（{e}）")),
        }
    }
    Err(anyhow::anyhow!(
        "候选路径都不可用: {}",
        if tried.is_empty() {
            "未配置".to_string()
        } else {
            tried.join("; ")
        }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn student_side_has_no_eclass_target() {
        let p = cladm_proto::EclassPolicy::default();
        assert!(!p.enabled, "学生端默认不启用极域守护");
        assert!(
            p.process_name.is_empty(),
            "学生端不应内置极域进程名，等教师端下发"
        );
        assert!(p.exe_paths.is_empty(), "学生端不应内置极域路径");
    }

    #[test]
    fn configured_policy_is_still_validated() {
        // 教师端下发的策略里，冷却与迟滞参数仍要有合理下限。
        let p = cladm_proto::EclassPolicy {
            enabled: true,
            process_name: "StudentMain.exe".into(),
            ..Default::default()
        };
        assert!(p.confirm_misses >= 2, "需要迟滞，避免误报");
        assert!(p.restart_cooldown_ms >= 5000);
    }

    #[test]
    fn launch_reports_all_missing_paths() {
        let r = launch_first_available(&[
            r"C:\definitely\not\here\A.exe".to_string(),
            r"C:\definitely\not\here\B.exe".to_string(),
        ]);
        assert!(r.is_err());
        let msg = r.unwrap_err().to_string();
        assert!(msg.contains("A.exe"));
        assert!(msg.contains("B.exe"));
    }

    #[test]
    fn empty_config_is_an_error_not_a_panic() {
        assert!(launch_first_available(&[]).is_err());
    }

    /// 开机宽限：刚开机极域还没被自启拉起时，不应判"消失"（否则每台机器
    /// 一开机就报一条 eclass_missing + 多余拉起一次）。宽限过后才正常判定。
    #[test]
    fn boot_grace_suppresses_post_boot_missing_alarm() {
        assert!(!boot_grace_over(Duration::from_secs(0)));
        assert!(!boot_grace_over(Duration::from_secs(30)));
        assert!(boot_grace_over(Duration::from_secs(60)));
        assert!(boot_grace_over(Duration::from_secs(90)));
    }
}
