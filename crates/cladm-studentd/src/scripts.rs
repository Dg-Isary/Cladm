//! 教师端下发脚本的执行（手动触发 / 定时任务 / 每次开机触发）。
//!
//! 脚本内容随 `AgentConfig.scripts` 下发（`ScriptDef`）；教师端只发 `Command::RunScript { script_id }`。
//! 学生端把内容写到数据目录 `scripts/run-<ms>.cmd` 后用 `cmd.exe /D /C` 执行（最长 120 秒），
//! 结果用 `Event::ScriptRan` 上报（走 hub.record → spool，离线时重新联网后补传）。

use std::process::{Command as Proc, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cladm_proto::{Event, ScriptDef};

use crate::hub::Hub;

static BOOT_RUN_DONE: AtomicBool = AtomicBool::new(false);

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn report(hub: &Arc<Hub>, script_id: &str, name: &str, ok: bool, exit_code: i32, detail: String) {
    hub.record(Event::ScriptRan {
        script_id: script_id.to_string(),
        name: name.to_string(),
        ok,
        exit_code,
        detail,
    });
}

/// 在独立线程里执行一个脚本 id（触发后立即返回；结果通过事件上报）。
pub fn spawn_run(hub: Arc<Hub>, script_id: String) {
    let trigger_hub = hub.clone();
    let id_for_thread = script_id.clone();
    let spawned = std::thread::Builder::new()
        .name("cladm-script".into())
        .spawn(move || run_now(trigger_hub, id_for_thread));
    if let Err(e) = spawned {
        tracing::warn!("脚本 {script_id} 启动线程失败: {e}");
    }
}

fn run_now(hub: Arc<Hub>, script_id: String) {
    let found: Option<ScriptDef> = hub
        .config()
        .scripts
        .into_iter()
        .find(|s| s.id == script_id);
    let Some(def) = found else {
        tracing::warn!("脚本执行：当前配置里找不到脚本 {script_id}");
        report(&hub, &script_id, &script_id, false, -1, "当前配置里找不到该脚本".into());
        return;
    };
    tracing::info!("脚本执行开始：{}（{}）", def.name, def.id);
    let dir = hub.paths.root.join("scripts");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("run-{}-{}.cmd", std::process::id(), now_ms()));
    // 开头切 UTF-8 代码页，尽量让脚本里的中文提示不乱码；其余内容由老师负责。
    let body = format!("@echo off\r\nchcp 65001 >nul\r\n{}\r\n", def.content);
    if let Err(e) = std::fs::write(&path, body.as_bytes()) {
        report(&hub, &def.id, &def.name, false, -1, format!("写临时脚本失败: {e}"));
        return;
    }
    let child = Proc::new("cmd.exe")
        .arg("/D")
        .arg("/C")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_file(&path);
            report(&hub, &def.id, &def.name, false, -1, format!("启动 cmd.exe 失败: {e}"));
            return;
        }
    };
    let started = Instant::now();
    let mut timeout = false;
    let mut exit_code = -1i32;
    let mut ok = false;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                exit_code = st.code().unwrap_or(-1);
                ok = st.success();
                break;
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!("脚本 {} try_wait 失败: {e}", def.id);
                break;
            }
        }
        if started.elapsed() > Duration::from_secs(120) {
            timeout = true;
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = std::fs::remove_file(&path);
    let detail = if timeout {
        "执行超时（120 秒）已终止".to_string()
    } else if ok {
        format!("退出码 {exit_code}")
    } else {
        format!("退出码 {exit_code}（非 0）")
    };
    tracing::info!("脚本执行结束：{} ok={ok} code={exit_code} timeout={timeout}", def.name);
    report(&hub, &def.id, &def.name, ok, exit_code, detail);
}

/// 每次学生端服务启动后只触发一轮「run_on_boot」脚本（配置来自本地持久化 / 教师端首次下发）。
pub fn boot_run(hub: &Arc<Hub>) {
    if BOOT_RUN_DONE.swap(true, Ordering::SeqCst) {
        return;
    }
    let scripts: Vec<ScriptDef> = hub
        .config()
        .scripts
        .into_iter()
        .filter(|s| s.run_on_boot)
        .collect();
    if scripts.is_empty() {
        BOOT_RUN_DONE.store(false, Ordering::SeqCst);
        return;
    }
    tracing::info!("开机触发脚本：{} 个", scripts.len());
    for s in scripts {
        spawn_run(hub.clone(), s.id);
    }
}

/// 收到新的 Config 后调用：如果开机时配置还没有脚本、现在才有了 run_on_boot，也补触发一次。
pub fn after_config(hub: &Arc<Hub>) {
    if BOOT_RUN_DONE.load(Ordering::SeqCst) {
        return;
    }
    boot_run(hub);
}
