//! 浏览器扩展「防卸载」看守。
//!
//! `extcfg` 启动时把 Chrome/Edge 的企业策略写成
//! `ExtensionSettings\<ID> = {"installation_mode":"force_installed","update_url":...}`。
//! 这样浏览器把扩展标成「由贵单位管理」，学生点不了「移除 / 停用」。
//!
//! 但策略是写在 HKLM 注册表里的 —— 有管理员权限的学生可以把它删掉，
//! Chrome 一刷新策略扩展就又能卸载了。而 extcfg 只在服务启动时写一次，删了不会回来。
//!
//! 这个线程每 15 秒检查一遍：4 个浏览器的 ExtensionSettings / Forcelist 键是否都还在、
//! 模式是否还是 force_installed、update_url 是否指向当前端口：
//! * 少了 / 被改了 → 立刻用 SYSTEM 权限写回；
//! * 之前是好的、现在没了 → 给教师端记一条 `Tamper` 事件（「浏览器扩展企业策略被删除」）。
//!
//! 只在「正常 → 不正常」那一下记事件，不会每轮刷屏。
//!
//! 另外还看守**扩展是否被停用/卸载**：直接读 Chrome/Edge 各配置的 Secure Preferences / Preferences
//! （`extstate`，`extensions.settings.<id>.state` / `disable_reasons`）。若 Chrome/Edge 正在运行、
//! 但当前运行的浏览器配置文件里没有任何一个启用本扩展（或扩展被卸载/配置里查不到且心跳也断了）
//! → 判定扩展被停用/卸载。
//!
//! **是否惩罚、惩罚动作、警告秒数都由教师端策略下发**（`AgentConfig.ext_penalty`，
//! 策略页「扩展守护」）：`enabled` 默认 **false**（不处理、不记事件）；开启后可选择
//! `restart_pc`（警告后重启整机，默认）、`restart_browser`（警告后重启浏览器）、
//! `warn_only`（仅屏幕警告并记 Tamper）。倒计时内扩展重新启用、策略被关闭/改动、
//! 或进入下课/停止流程都会取消。每次失联只执行一次，直到扩展恢复启用。
//! 心跳（扩展 GET /cladm/ext-config）只作为配置里完全看不到本扩展时的兜底，不再是主要依据。

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cladm_proto::Event;

use crate::hub::Hub;

/// 每 15 秒检查一次（每秒看一次 stop，停机不会拖）。
const CHECK_SECS: u64 = 15;

/// 心跳兜底阈值（只在浏览器配置里完全看不到本扩展时用）：扩展（4.2 起）每 30 秒 GET 一次配置，
/// 留 3 次轮询余量 → 90 秒（旧版 4.1 是 60 秒一次，90 秒也能覆盖）。
const EXT_STALE_MS: i64 = 90_000;
/// 看到浏览器进程后先给这么久再判定（现在直接读浏览器配置，不再等第一次心跳；
/// 30 秒只用来避开浏览器刚启动、配置尚未落稳的瞬间）。
const EXT_START_GRACE_MS: u64 = 30_000;
/// 纯判定：浏览器已连续运行 `run_ms` 毫秒，扩展最后一次心跳距现在 `age_ms`（None=本进程启动后从未见过）
/// → 是否判定「浏览器在跑但扩展失联」。
///
/// 未受管机器的开发者模式手动加载版没有策略锁，学生可以停用/移除扩展；
/// 这里负责**发现**并在教师端记一条篡改事件（真正的防停用只有受管设备 force_installed）。
// 现在判定改为直接读浏览器配置（extstate）；这个纯函数只留给旧心跳兜底单测/参考。
#[allow(dead_code)]
fn ext_missing(run_ms: u64, age_ms: Option<i64>, grace_ms: u64, stale_ms: i64) -> bool {
    run_ms >= grace_ms
        && match age_ms {
            Some(a) => a > stale_ms,
            None => true,
        }
}

/// 监视的浏览器主进程名。
#[allow(dead_code)]
const BROWSER_EXES: [&str; 2] = ["chrome.exe", "msedge.exe"];

/// 一次「重启浏览器」的结果摘要。
// 2026-12 起扩展被停用/卸载的处置改为「重启整机」，这套重启浏览器的实现只留作备用。
#[derive(Debug, Default)]
#[allow(dead_code)]
struct RestartReport {
    killed: Vec<String>,
    relaunched: Vec<String>,
    errors: Vec<String>,
}

/// 结束正在运行的 Chrome / Edge 全部进程，并在已登录的交互会话里重新打开。
///
/// 只对「正在运行」的浏览器动手；可执行文件路径从正在运行的进程取（兼容非默认安装目录），
/// 再用 `WTSQueryUserToken` + `CreateProcessAsUserW` 在学生会话里启动（服务在 session 0，不能直接开）。
/// 重启后由 extguard 继续看心跳：恢复则结束本轮；仍无心跳说明扩展被停用/移除，不再反复杀浏览器。
#[allow(dead_code)]
fn restart_browsers() -> RestartReport {
    let mut report = RestartReport::default();
    let mut targets: Vec<(String, Option<String>)> = Vec::new();
    for exe in BROWSER_EXES {
        let procs = cladm_win::process::find_by_exe(exe);
        if procs.is_empty() {
            continue;
        }
        let path = procs
            .iter()
            .find_map(|p| cladm_win::process::process_image_path(p.pid));
        targets.push((exe.to_string(), path));
    }
    if targets.is_empty() {
        return report;
    }
    for (exe, _) in &targets {
        let killed = cladm_win::process::kill_by_exe(exe);
        // 等进程真正退出（最多约 2 秒）；否则紧接着重开会撞上旧实例的单例锁。
        for _ in 0..20 {
            if !cladm_win::process::is_running(exe) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if killed.is_empty() {
            report.errors.push(format!("结束 {exe} 失败（进程可能拒绝结束）"));
        } else {
            report.killed.push(format!("{exe}×{}", killed.len()));
        }
    }
    std::thread::sleep(Duration::from_millis(500));
    let Some(session) = cladm_win::session::preferred_session() else {
        report
            .errors
            .push("找不到已登录的交互会话，无法重新打开浏览器".into());
        return report;
    };
    for (exe, path) in &targets {
        let Some(path) = path.as_deref() else {
            report
                .errors
                .push(format!("取不到 {exe} 的安装路径，无法重新打开"));
            continue;
        };
        match cladm_win::session::launch_in_session(session, path, "", None) {
            Ok(pid) => report.relaunched.push(format!("{exe}(pid {pid})")),
            Err(e) => report.errors.push(format!("重新打开 {exe} 失败: {e}")),
        }
    }
    report
}

pub fn run(hub: Arc<Hub>) {
    // 是否见过「策略齐全」的状态：只有见过之后又变缺，才算被学生删了（记 Tamper）。
    let mut ever_ok = false;
    // 同一次被删只记一条事件；恢复正常后重置。
    let mut reported = false;
    let mut missing_pkg_logged = false;
    // 补装扫描每 ~30 秒一次（2 轮 × 15 秒）；浏览器在跑时函数只做一次进程名检查就返回。
    let mut tick: u64 = 0;
    // 上一次补装见过的错误，避免每 30 秒重复刷日志。
    let mut last_rearm_err = String::new();
    // 扩展存活监视：第一次看到浏览器在运行的时间点；以及本轮「失联」是否已记过篡改事件。
    let mut browser_since: Option<std::time::Instant> = None;
    let mut ext_lost_reported = false;
    // 定期写一条「心跳正常」的日志（约 5 分钟一次），方便排查学生端到底有没有收到扩展心跳。
    let mut last_hb_log = std::time::Instant::now();

    loop {
        if hub.stop.load(Ordering::SeqCst) {
            break;
        }
        let port = crate::extcfg::active_port();
        if port != 0 {
            if let Some((id, version, _)) = crate::extcfg::ext_package() {
                missing_pkg_logged = false;
                let gaps = cladm_win::registry::extension_policy_gaps(&id);
                let url_ok = cladm_win::registry::read_extension_policy_raw(&id)
                    .map(|j| j.contains(&format!("localhost:{port}")))
                    .unwrap_or(false);
                if gaps.is_empty() && url_ok {
                    if !ever_ok {
                        tracing::info!("扩展防卸载：企业策略齐全（{id} v{version}）");
                    }
                    ever_ok = true;
                    reported = false;
                } else {
                    let url = format!("http://localhost:{port}{}", crate::extcfg::EXT_UPDATE_PATH);
                    match cladm_win::registry::install_extension_policy(&id, &url) {
                        Ok(keys) => {
                            tracing::warn!(
                                "扩展防卸载：策略缺失或被改（{} 处），已自动写回 {} 个键",
                                gaps.len().max(1),
                                keys.len()
                            );
                            if ever_ok && !reported {
                                reported = true;
                                let what = if gaps.is_empty() {
                                    "浏览器扩展企业策略被改动"
                                } else {
                                    "浏览器扩展企业策略被删除"
                                };
                                hub.record(Event::Tamper {
                                    what: what.to_string(),
                                    detail: format!(
                                        "已自动恢复强制安装策略（扩展 {id} v{version}）"
                                    ),
                                });
                            }
                        }
                        Err(e) => tracing::warn!("扩展防卸载：写回企业策略失败: {e}"),
                    }
                }
            } else if !missing_pkg_logged {
                missing_pkg_logged = true;
                tracing::warn!(
                    "扩展防卸载：安装目录缺少 cladm-ext.id / cladm-ext.crx，跳过看守"
                );
            }
        }

        // ---- 扩展补装：只在「受管设备」上清「用户曾卸载过外部扩展」标记（extensions.external_uninstalls） ----
        // 受管（AD 域 / Chrome Enterprise Core 令牌）才接受自托管 force_installed，清标记后能按注册表装回。
        // 未受管：Chrome 137+ / Edge 会禁用非商店扩展，保留标记，避免反复装回被禁用的外部版
        // （也免得和开发者模式手动加载的 ext-unpacked 同 ID 冲突）。
        if tick % 2 == 0 && cladm_win::extrearm::device_is_managed() {
            if let Some((id, _version, _)) = crate::extcfg::ext_package() {
                let rep = cladm_win::extrearm::clear_external_uninstall_marks(&id);
                if !rep.cleared.is_empty() {
                    tracing::info!(
                        "扩展补装：已清除 {} 个浏览器配置的「曾卸载」标记，下次启动浏览器会重新装上扩展：{}",
                        rep.cleared.len(),
                        rep.cleared.join("; ")
                    );
                }
                let err = rep.errors.join("; ");
                if !err.is_empty() && err != last_rearm_err {
                    tracing::debug!("扩展补装：部分配置跳过（{err}）");
                }
                last_rearm_err = err;
            }
        }
        // ---- 扩展状态检查：直接读浏览器配置；是否惩罚 / 动作 / 警告秒数由教师端下发（默认不启用） ----
        // 读 extensions.settings.<id>.state：1=启用，0=停用；disable_reasons 非 0 也算停用。
        // 浏览器在运行、却没有任何一个正在运行的浏览器配置启用本扩展 → 判定被停用/卸载。
        // 惩罚策略来自 hub.config().ext_penalty：enabled=false（默认）时什么都不做、也不记事件。
        // 心跳（扩展 GET /cladm/ext-config）只作兜底：配置里完全看不到这个扩展时，心跳新鲜仍算活着。
        {
            let chrome_on = cladm_win::process::is_running("chrome.exe");
            let edge_on = cladm_win::process::is_running("msedge.exe");
            let running = chrome_on || edge_on;
            let pen = hub.config().ext_penalty;
            if !running || !pen.enabled {
                browser_since = None;
                ext_lost_reported = false;
            } else {
                let since = *browser_since.get_or_insert_with(std::time::Instant::now);
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                let last = crate::extcfg::last_ext_seen_ms();
                let age = if last > 0 {
                    Some((now - last).max(0))
                } else {
                    None
                };
                let hb_fresh = matches!(age, Some(a) if a <= EXT_STALE_MS);
                let ext_id = crate::extcfg::ext_package()
                    .map(|(id, _, _)| id)
                    .unwrap_or_default();
                let state = cladm_win::extstate::extension_state(&ext_id);
                let profile_seen = state.any_enabled() || state.any_disabled();
                // 直接读配置为准，而且只认「正在运行的浏览器」配置里启用的扩展：
                // Chrome 已退出、配置里残留上次的启用状态，不能当作现在正在跑的 Edge 有扩展。
                // 配置里完全没有这个扩展（例如路径没扫到）才退回心跳判断。
                let healthy = (chrome_on && state.chrome_enabled > 0)
                    || (edge_on && state.edge_enabled > 0)
                    || (!profile_seen && hb_fresh);
                let missing =
                    since.elapsed().as_millis() as u64 >= EXT_START_GRACE_MS && !healthy;
                if healthy && last_hb_log.elapsed() >= Duration::from_secs(300) {
                    tracing::info!(
                        "扩展状态正常（直接读浏览器配置）：{}；心跳最近 {} 秒前；惩罚策略：enabled={} action={:?} warn={}s",
                        state.describe(),
                        age.map(|a| a / 1000).unwrap_or(-1),
                        pen.enabled,
                        pen.action,
                        pen.warn_secs
                    );
                    last_hb_log = std::time::Instant::now();
                }
                if healthy && ext_lost_reported {
                    tracing::info!(
                        "扩展状态恢复：浏览器配置显示扩展已重新启用（{}）",
                        state.describe()
                    );
                    ext_lost_reported = false;
                } else if missing && !ext_lost_reported {
                    let why = if state.any_disabled() {
                        format!("浏览器正在运行，但扩展已被停用（{}）", state.describe())
                    } else {
                        format!(
                            "浏览器正在运行，但浏览器配置里找不到已启用的本扩展（{}）",
                            state.describe()
                        )
                    };
                    let warn_secs = pen.warn_secs.clamp(1, 300);
                    let (kind, tail) = match pen.action {
                        cladm_proto::ExtPenaltyAction::RestartPc => (
                            "extlost",
                            format!("将在 {warn_secs} 秒后自动重启电脑（恢复扩展可取消）"),
                        ),
                        cladm_proto::ExtPenaltyAction::RestartBrowser => (
                            "extlost_browser",
                            format!("将在 {warn_secs} 秒后自动重启浏览器（恢复扩展可取消）"),
                        ),
                        cladm_proto::ExtPenaltyAction::WarnOnly => (
                            "extlost_warn",
                            format!("仅屏幕警告 {warn_secs} 秒并记事件，不会自动重启（恢复扩展可取消）"),
                        ),
                    };
                    let warn_reason = format!(
                        "{why}——检测到浏览器扩展被停用或卸载，{tail}（教师端策略）"
                    );
                    tracing::warn!("扩展存活：{warn_reason}");
                    crate::ipc::push_reboot_warning(kind, warn_secs, &warn_reason);
                    // 倒计时内：浏览器配置重新显示启用 / 策略被关闭或改动 / 进入下课流程 → 取消。
                    let deadline =
                        std::time::Instant::now() + Duration::from_secs(warn_secs as u64);
                    let mut recovered = false;
                    let mut aborted = false;
                    while std::time::Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(1000));
                        if hub.stop.load(Ordering::SeqCst)
                            || cladm_win::sys::stop_all_requested(&hub.paths.root)
                            || cladm_win::sys::kill_switch_present()
                        {
                            aborted = true;
                            break;
                        }
                        let cur = hub.config().ext_penalty;
                        if !cur.enabled || cur.action != pen.action {
                            aborted = true;
                            break;
                        }
                        let s2 = cladm_win::extstate::extension_state(&ext_id);
                        if (chrome_on && s2.chrome_enabled > 0)
                            || (edge_on && s2.edge_enabled > 0)
                        {
                            recovered = true;
                            break;
                        }
                    }
                    if recovered {
                        crate::ipc::push_reboot_warning_cancel();
                        tracing::info!("扩展状态在警告倒计时内恢复（配置显示已启用），取消扩展惩罚");
                        ext_lost_reported = false;
                        browser_since = None;
                    } else if aborted {
                        crate::ipc::push_reboot_warning_cancel();
                        tracing::info!("扩展警告倒计时内策略被关闭/改动或进入下课流程，取消本次扩展惩罚");
                        ext_lost_reported = false;
                        browser_since = None;
                    } else {
                        match pen.action {
                            cladm_proto::ExtPenaltyAction::RestartPc => {
                                // 先记 Tamper（spool 先落盘），再写 stop_all 防其它监控抢动作，最后发起系统重启；
                                // 警告窗保持显示（和断网重启一致），不调 cancel。
                                let summary = format!(
                                    "{why}——可能被停用、移除或扩展后台卡死；警告 {warn_secs} 秒后已自动重启电脑"
                                );
                                tracing::warn!("扩展存活：{summary}");
                                hub.record(Event::Tamper {
                                    what: "浏览器扩展被停用或卸载，已自动重启电脑".to_string(),
                                    detail: summary,
                                });
                                let _ = cladm_win::sys::set_stop_all(&hub.paths.root, true);
                                match cladm_win::sys::power_action(true, 0) {
                                    Ok(what) => {
                                        tracing::warn!("扩展存活：已发起重启电脑（{what}）");
                                        ext_lost_reported = true;
                                        browser_since = None;
                                    }
                                    Err(e) => {
                                        tracing::warn!("扩展存活：自动重启电脑失败: {e}");
                                        ext_lost_reported = false;
                                        browser_since = None;
                                    }
                                }
                            }
                            cladm_proto::ExtPenaltyAction::RestartBrowser => {
                                let rep = restart_browsers();
                                crate::ipc::push_reboot_warning_cancel();
                                browser_since = None;
                                ext_lost_reported = true;
                                let summary = format!(
                                    "{why}——警告 {warn_secs} 秒后已自动重启浏览器：结束 [{}]，重新打开 [{}]{}",
                                    rep.killed.join("、"),
                                    rep.relaunched.join("、"),
                                    if rep.errors.is_empty() {
                                        String::new()
                                    } else {
                                        format!("；问题：{}", rep.errors.join("；"))
                                    },
                                );
                                tracing::warn!("扩展存活：{summary}");
                                hub.record(Event::Tamper {
                                    what: "浏览器扩展被停用或卸载，已自动重启浏览器".to_string(),
                                    detail: summary,
                                });
                            }
                            cladm_proto::ExtPenaltyAction::WarnOnly => {
                                crate::ipc::push_reboot_warning_cancel();
                                browser_since = None;
                                ext_lost_reported = true;
                                let summary = format!(
                                    "{why}——仅屏幕警告 {warn_secs} 秒并记事件，未执行重启/关机"
                                );
                                tracing::warn!("扩展存活：{summary}");
                                hub.record(Event::Tamper {
                                    what: "浏览器扩展被停用或卸载（仅警告）".to_string(),
                                    detail: summary,
                                });
                            }
                        }
                    }
                }
            }
        }
        tick = tick.wrapping_add(1);

        // 1 秒切片睡眠：停机时 1 秒内能退出
        for _ in 0..CHECK_SECS {
            if hub.stop.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ext_missing;

    #[test]
    fn ext_missing_needs_browser_grace_and_stale_heartbeat() {
        // 浏览器刚启动：宽限期内不报（哪怕上次心跳很旧/还没有）
        assert!(!ext_missing(10_000, None, 90_000, 150_000));
        assert!(!ext_missing(89_999, Some(999_999), 90_000, 150_000));
        // 过了宽限期：从没见过心跳 → 失联
        assert!(ext_missing(90_000, None, 90_000, 150_000));
        // 有心跳：150 秒内正常，超过才失联
        assert!(!ext_missing(600_000, Some(60_000), 90_000, 150_000));
        assert!(!ext_missing(600_000, Some(150_000), 90_000, 150_000));
        assert!(ext_missing(600_000, Some(150_001), 90_000, 150_000));
        // 宽限期内的旧心跳不报（等扩展完成首次轮询）
        assert!(!ext_missing(60_000, Some(300_000), 90_000, 150_000));
    }
}
