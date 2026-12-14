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
            // 策略里的开关必须真的生效 —— 以前这里完全没看 key.enabled，
            // 老师关掉卡键监测照样会收到上报。
            keyboard::set_enabled(key.enabled);
            if !key.enabled {
                tracing::info!("策略已关闭卡键判定");
            }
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

    tracing::info!(
        "键盘采集启动：阈值 {} ms，忽略 {:?}",
        cfg.stuck_ms,
        cfg.ignore_keys
    );
    if keyboard::is_running() {
        tracing::debug!("键盘钩子此前已在运行");
    }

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
    } else {
        // 钩子是在内部线程里异步安装的，这里等一下再判，避免误报"未就绪"。
        std::thread::sleep(Duration::from_millis(300));
        if keyboard::is_running() {
            tracing::info!("键盘钩子已就绪");
        } else {
            // spawn 成功但钩子没装上：这是"卡键永远不报"的典型原因。
            tracing::error!("键盘钩子未就绪（SetWindowsHookEx 可能失败）");
        }
    }

    // 保持进程存活；钩子本身在 cladm-win 内部线程里跑消息循环。
    // 每 60 秒记一条心跳：能一眼看出钩子在不在工作、当前按着哪些键。
    let mut last_beat = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(500));
        if last_beat.elapsed() >= Duration::from_secs(60) {
            last_beat = Instant::now();
            let down = keyboard::currently_down_keys();
            tracing::info!(
                "键盘采集心跳：钩子{}，判定{}，当前按下 {}，IPC 待补发 {} 条",
                if keyboard::is_running() { "正常" } else { "未运行" },
                if keyboard::is_enabled() { "开启" } else { "已关闭" },
                if down.is_empty() {
                    "无".to_string()
                } else {
                    down.join("+")
                },
                // 这个数长期大于 0 就说明连不上服务，"判定卡键却没上报"就是它。
                client.pending_count()
            );
        }
    }
}
