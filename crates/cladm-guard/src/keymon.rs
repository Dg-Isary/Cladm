//! 键盘采集职责（`role=keymon`）。
//!
//! 放在独立进程里而不是界面进程里，是为了让"学生结束那个看得见的悬浮条"
//! 不再等于"关掉了卡键监测"。

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cladm_proto::ipc::{ClientToService, ServiceToClient};
use cladm_win::keyboard::{self, KeyEvent, WatchConfig};

use crate::ipcclient::IpcClient;

/// 卡键阈值，随策略更新。
static STUCK_MS: AtomicI64 = AtomicI64::new(3000);
/// 疑似硬件故障的统计窗口与次数阈值。
static SUSPECT_WINDOW_MS: AtomicI64 = AtomicI64::new(600_000);
static SUSPECT_COUNT: AtomicU32 = AtomicU32::new(3);

pub fn start(stop: Arc<std::sync::atomic::AtomicBool>) {
    let client = IpcClient::start("keymon", |msg| {
        if let ServiceToClient::Config { key, .. } = msg {
            STUCK_MS.store(key.stuck_ms as i64, Ordering::Relaxed);
            SUSPECT_WINDOW_MS.store(key.suspect_window_ms, Ordering::Relaxed);
            SUSPECT_COUNT.store(key.suspect_count.max(2), Ordering::Relaxed);
            keyboard::set_config(WatchConfig {
                stuck_ms: key.stuck_ms,
                ignore_keys: key.ignore_keys,
            });
        }
    });

    let suspects: Arc<Mutex<HashMap<String, Vec<Instant>>>> = Arc::new(Mutex::new(HashMap::new()));
    let sink_client = client.clone();
    let sink_suspects = suspects.clone();

    let cfg = WatchConfig {
        stuck_ms: STUCK_MS.load(Ordering::Relaxed).max(500) as u64,
        ignore_keys: vec!["Unknown".to_string()],
    };

    if let Err(e) = keyboard::start(cfg, move |ev: KeyEvent| {
        sink_client.send(&ClientToService::KeyStuck {
            vk: ev.vk,
            key: ev.key_name.clone(),
            held_ms: ev.held_ms,
            repeats: ev.repeats,
            title: ev.foreground_title.clone(),
        });

        let window = Duration::from_millis(
            SUSPECT_WINDOW_MS.load(Ordering::Relaxed).max(60_000) as u64
        );
        let threshold = SUSPECT_COUNT.load(Ordering::Relaxed);
        let mut map = sink_suspects.lock().unwrap_or_else(|p| p.into_inner());
        let entry = map.entry(ev.key_name.clone()).or_default();
        entry.retain(|t| t.elapsed() <= window);
        entry.push(Instant::now());
        if entry.len() as u32 == threshold {
            let occurrences = entry.len() as u32;
            drop(map);
            sink_client.send(&ClientToService::KeySuspect {
                key: ev.key_name.clone(),
                occurrences,
                window_ms: window.as_millis() as i64,
            });
        }
    }) {
        tracing::error!("安装键盘钩子失败: {e}");
    }

    // 保持进程存活；钩子本身在 cladm-win 内部线程里跑消息循环。
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(500));
    }
}
