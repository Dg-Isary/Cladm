//! cladm 学生端互锁守护进程。
//!
//! 同一个二进制按 `--role` 承担两种职责：
//! * `keymon`：装全局键盘钩子，把卡键事件经管道报给服务；
//! * `watch`：只做互锁看门，谁不在了就把谁拉起来。
//!
//! 文件名在安装时被改成随机名（见 `cladm-proto::roster`），所以按名字查杀的
//! 脚本对它们无效。程序本身**不伪装**系统进程名。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ipcclient;
mod keymon;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cladm_proto::roster::{Roster, ROLE_KEYMON};

fn parse_args() -> (String, PathBuf) {
    let mut role = String::new();
    let mut data_dir: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--role" => {
                if let Some(v) = args.next() {
                    role = v;
                }
            }
            "--data-dir" => {
                if let Some(v) = args.next() {
                    data_dir = Some(PathBuf::from(v));
                }
            }
            other => {
                if let Some(v) = other.strip_prefix("--role=") {
                    role = v.to_string();
                } else if let Some(v) = other.strip_prefix("--data-dir=") {
                    data_dir = Some(PathBuf::from(v));
                }
            }
        }
    }
    let dir = data_dir.unwrap_or_else(|| {
        let base = std::env::var("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(r"C:\ProgramData"));
        base.join("cladm")
    });
    (role, dir)
}

fn main() {
    let (role, data_dir) = parse_args();
    let role = if role.trim().is_empty() {
        "watch".to_string()
    } else {
        role.trim().to_string()
    };

    let _ = std::fs::create_dir_all(&data_dir);
    cladm_win::logging::init_logging(
        data_dir.join("logs"),
        &format!("guard-{role}"),
        false,
        false,
        // info：卡键链路的"钩子装上了吗/判定到卡键了吗"必须看得见。
        "info",
    );

    let stop = Arc::new(AtomicBool::new(false));

    // 紧急停止监视：安装目录出现 cladm.stop 就直接结束本进程。
    // （keymon / watch 都靠这个；不做成"等 stop"是为了不改动各自的循环结构。）
    std::thread::Builder::new()
        .name("cladm-killswitch".into())
        .spawn(|| loop {
            std::thread::sleep(Duration::from_millis(1500));
            if cladm_win::sys::kill_switch_present() {
                tracing::warn!("检测到 {}，守护进程紧急停止", cladm_win::sys::KILL_SWITCH_FILE);
                std::process::exit(0);
            }
        })
        .ok();

    // 互锁：名册不全时不做（服务会重建名册再拉起我们），免得互相空转。
    match Roster::load(&data_dir) {
        Some(roster) if roster.is_complete() => {
            let r = roster.clone();
            let d = data_dir.clone();
            let s = stop.clone();
            let role_for_mesh = role.clone();
            std::thread::Builder::new()
                .name(format!("cladm-mesh-{role}"))
                .spawn(move || {
                    cladm_win::watchdog::run_mesh(r, role_for_mesh, d, s);
                })
                .ok();
        }
        _ => {
            tracing::warn!("名册缺失或不完整，本进程暂不做互锁（仅履行本职）");
        }
    }

    if role == ROLE_KEYMON {
        tracing::info!("keymon 启动 pid={}", std::process::id());
        keymon::start(stop);
        return;
    }

    // 纯看门狗：靠互锁线程维持，这里只需保持进程存活。
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(1000));
    }
}
