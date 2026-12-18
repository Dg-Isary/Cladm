//! 游戏拦截：机器级注册表策略 + 运行中进程查杀 + 策略自愈。
//!
//! 三层一起上，因为单独任何一层都容易被绕过：
//! * 注册表 `DisallowRun`：拦"启动"，但改注册表或改名就能绕；
//! * 进程查杀：拦"已经跑起来的"，但启动瞬间有窗口期；
//! * 自愈巡检：学生删了策略项，下一轮就会被写回并留下告警。

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cladm_proto::{BlockPolicy, Event};
use cladm_win::registry;

use crate::hub::Hub;

/// 当前要拦的可执行文件名：游戏名单 + （开了「禁止安装新软件」时）常见安装器名。
fn wanted_exes(block: &BlockPolicy) -> Vec<String> {
    let mut wanted = block.effective_exes();
    if block.block_install {
        for exe in BlockPolicy::INSTALLER_EXES {
            if block.is_protected(exe) {
                continue;
            }
            if !wanted.iter().any(|w| w.eq_ignore_ascii_case(exe)) {
                wanted.push(exe.to_string());
            }
        }
    }
    wanted
}

/// 应用当前策略到注册表。策略关闭、未启用注册表、或名单为空时清空拦截表。
///
/// 名单为空也走清空路径：写一张"零条目"的策略既无意义，又会无谓地动 HKLM。
pub fn apply(cfg: &cladm_proto::AgentConfig) -> anyhow::Result<()> {
    let block = &cfg.block;
    // ---- 禁止安装新软件：Windows Installer 企业策略 ----
    if block.enabled && block.block_install {
        registry::apply_install_block()?;
        tracing::info!("已写入「禁止安装新软件」策略（DisableMSI=2、DisableUserInstalls=1）");
    } else if registry::install_block_ok() {
        registry::clear_install_block()?;
        tracing::info!("「禁止安装新软件」策略已清除");
    }
    // ---- 游戏拦截 DisallowRun（含安装器名） ----
    // 去掉受保护项：它们既不该进注册表，也不该被查杀。
    let wanted = wanted_exes(block);
    let effective = block.enabled && block.use_registry && !wanted.is_empty();
    if !effective {
        if !registry::read_disallow_run().unwrap_or_default().is_empty() {
            registry::clear_disallow_run()?;
            tracing::info!("游戏拦截未生效，注册表策略已清除");
        }
        return Ok(());
    }
    registry::apply_disallow_run(&wanted)?;
    tracing::info!("已写入 {} 条拦截项（含禁止安装时并入的安装器名）", wanted.len());
    Ok(())
}

pub fn run(hub: Arc<Hub>) {
    let mut last_scan = Instant::now() - Duration::from_secs(60);
    loop {
        if hub.stop.load(Ordering::SeqCst) {
            break;
        }
        let cfg = hub.config();
        let block: BlockPolicy = cfg.block.clone();
        // 去掉受保护项：它们既不该进注册表，也不该被查杀。
        let wanted = wanted_exes(&block);

        if !block.enabled {
            if !registry::read_disallow_run().unwrap_or_default().is_empty() {
                let _ = registry::clear_disallow_run();
            }
            if registry::install_block_ok() {
                let _ = registry::clear_install_block();
                tracing::info!("「禁止安装新软件」策略已清除（拦截总开关关闭）");
            }
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }

        // ---- 禁止安装新软件：自愈 ----
        if block.block_install {
            if !registry::install_block_ok() {
                match registry::apply_install_block() {
                    Ok(_) => {
                        hub.record(Event::GameBlockRestored {
                            entry: "InstallBlock".into(),
                            entries: 2,
                        });
                        tracing::warn!("检测到「禁止安装新软件」策略被改动，已写回");
                    }
                    Err(e) => tracing::error!("写「禁止安装新软件」策略失败: {e}"),
                }
            }
        } else if registry::install_block_ok() {
            let _ = registry::clear_install_block();
        }

        // 自愈：策略被改动就写回并告警。每轮都查，代价只是一次注册表读。
        if block.use_registry && !registry::matches_expected(&wanted) {
            match registry::apply_disallow_run(&wanted) {
                Ok(()) => {
                    hub.record(Event::GameBlockRestored {
                        entry: "DisallowRun".into(),
                        entries: wanted.len(),
                    });
                    tracing::warn!("检测到拦截策略被篡改，已写回 {} 条", wanted.len());
                }
                Err(e) => tracing::error!("写回拦截策略失败: {e}"),
            }
        }

        // 查杀按自己的节奏：太频繁会拖慢低配机。
        if block.kill_running && last_scan.elapsed() >= Duration::from_millis(block.scan_ms.max(1000))
        {
            last_scan = Instant::now();
            for exe in &wanted {
                if exe.trim().is_empty() {
                    continue;
                }
                for pid in cladm_win::process::kill_by_exe(exe) {
                    hub.record(Event::GameBlocked {
                        exe: exe.clone(),
                        pid,
                        method: "kill".into(),
                    });
                    tracing::info!("已结束拦截目标 {exe} (pid {pid})");
                }
            }
        }

        std::thread::sleep(Duration::from_millis(700));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_policy_reports_no_registry_entries() {
        let mut cfg = cladm_proto::AgentConfig::default();
        cfg.block.enabled = false;
        // 只验证不 panic、不写入（关闭时若本来为空则不做任何写操作）。
        let r = apply(&cfg);
        assert!(r.is_ok(), "{:?}", r.err().map(|e| e.to_string()));
    }

    #[test]
    fn student_side_has_no_builtin_blocklist() {
        // 学生端不内置规则：默认既不该启用，也不该有任何条目。
        let d = BlockPolicy::default();
        assert!(!d.enabled);
        assert!(d.exes.is_empty(), "学生端默认名单必须为空");
    }

    #[test]
    fn legacy_template_lives_on_the_teacher_side() {
        // 旧脚本那 5 条只作为教师端模板存在，仍是可用的初始值。
        let tpl = cladm_proto::LEGACY_BLOCK_TEMPLATE;
        assert_eq!(tpl.len(), 5);
        for legacy in [
            "Plain Craft Launcher 2.exe",
            "javaw.exe",
            "winmine.exe",
            "spider.exe",
            "PPSSPPWindows64.exe",
        ] {
            assert!(tpl.contains(&legacy), "教师端模板缺少旧脚本项: {legacy}");
        }
    }

    #[test]
    fn empty_exes_apply_is_harmless() {
        let mut cfg = cladm_proto::AgentConfig::default();
        cfg.block.enabled = true;
        cfg.block.exes.clear();
        // 启用但名单为空：不应写坏注册表，也不应 panic。
        let r = apply(&cfg);
        assert!(r.is_ok(), "{:?}", r.err().map(|e| e.to_string()));
    }

    #[test]
    fn registry_flag_off_means_no_registry_write() {
        let mut cfg = cladm_proto::AgentConfig::default();
        cfg.block.enabled = true;
        cfg.block.use_registry = false;
        // use_registry=false 时不应触碰注册表；这里只要求不 panic。
        let _ = apply(&cfg);
    }

    #[test]
    fn block_install_defaults_off() {
        assert!(!BlockPolicy::default().block_install);
        assert!(!BlockPolicy::default().enabled);
    }

    #[test]
    fn block_install_merges_installer_names_but_keeps_protected() {
        let mut b = BlockPolicy::default();
        b.block_install = true;
        b.exes = vec!["game.exe".into(), "setup.exe".into()];
        let w = wanted_exes(&b);
        assert!(w.iter().any(|x| x == "game.exe"));
        assert!(w.iter().any(|x| x == "msiexec.exe"), "应并入安装器名: {w:?}");
        assert_eq!(
            w.iter().filter(|x| x.eq_ignore_ascii_case("setup.exe")).count(),
            1,
            "setup.exe 已在名单里就不重复加"
        );
        // 受保护名单优先：不能把老师保护的安装器并进来
        b.protect = vec!["msiexec.exe".into()];
        let w2 = wanted_exes(&b);
        assert!(
            !w2.iter().any(|x| x.eq_ignore_ascii_case("msiexec.exe")),
            "受保护的不能并进来: {w2:?}"
        );
        // 没开 block_install 时不并入任何安装器名
        b.block_install = false;
        let w3 = wanted_exes(&b);
        assert!(!w3.iter().any(|x| x.eq_ignore_ascii_case("msiexec.exe")));
    }
}