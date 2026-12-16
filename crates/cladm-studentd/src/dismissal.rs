//! 冒泡式下课：按队列序号错峰关机/重启。
//!
//! 设计取舍：
//! * **每台机算自己的时间点**（`start_in_ms + ordinal * interval_ms`），
//!   教师端不需要逐台掐表，也不受各机时钟偏差影响 —— 全是相对延迟。
//! * **先弹窗、再倒计时、最后执行**，弹窗只在本机时间点出现，而不是全场同时弹；
//!   这样学生看到提示时正好轮到自己这一批，人流是分批散开的。
//! * **执行者是服务（SYSTEM）**，不是界面进程。学生杀掉全屏窗口也拦不住关机，
//!   窗口只是"知情与威慑"。
//! * 记录先落 spool 再执行，保证账本里一定留下这一笔。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cladm_proto::{DismissMode, DismissPlan, Event};

use crate::hub::Hub;

/// 取消响应的粒度：每 100ms 检查一次取消令牌。
const TICK_MS: u64 = 100;

/// 排入一次下课。会顶替同机上尚未跑完的旧场次。
pub fn start(hub: &Arc<Hub>, plan: DismissPlan) {
    // 全屏提示由界面进程弹。界面不在就等于"静默关机"，老师必须看到。
    if crate::ipc::connected_clients() == 0 {
        hub.record(Event::Tamper {
            what: "下课提示未显示".into(),
            detail: "界面进程未连接，学生看不到全屏提示".into(),
        });
    }
    let plan = plan.normalized();
    let session_id = plan.session_id;

    // 顶替旧场次时，把旧场次的窗口也关掉，否则会留一个无主的全屏弹窗。
    if let Some(prev) = hub.dismissal_session() {
        if prev != session_id {
            hub.cancel_dismissal(prev);
            crate::ipc::push_dismissal_cancel(prev);
            hub.record(Event::DismissalCancelled {
                session_id: prev,
                by: "replaced".into(),
            });
        }
    }

    let cancel = hub.begin_dismissal(session_id);

    hub.record(Event::DismissalScheduled {
        session_id,
        ordinal: plan.ordinal,
        total: plan.total,
        fire_in_ms: plan.fire_delay_ms(),
        mode: plan.mode,
    });

    tracing::info!(
        "下课排入队列：第 {}/{} 位，{} ms 后弹窗，{} ms 后{}",
        plan.ordinal + 1,
        plan.total,
        plan.popup_delay_ms(),
        plan.fire_delay_ms(),
        plan.mode.label()
    );

    let worker_hub = hub.clone();
    std::thread::Builder::new()
        .name(format!("cladm-dismiss-{session_id}"))
        .spawn(move || run(worker_hub, plan, cancel))
        .ok();
}

/// 取消指定场次。返回是否确实取消了一个正在跑的场次。
pub fn cancel(hub: &Arc<Hub>, session_id: u64, by: &str) -> bool {
    if !hub.cancel_dismissal(session_id) {
        return false;
    }
    crate::ipc::push_dismissal_cancel(session_id);
    hub.record(Event::DismissalCancelled {
        session_id,
        by: by.to_string(),
    });
    tracing::info!("下课场次 {session_id} 已取消（{by}）");
    true
}

fn run(hub: Arc<Hub>, plan: DismissPlan, cancel: Arc<AtomicBool>) {
    // 阶段一：静默等待到本机的弹窗时间点。
    if !sleep_or_cancel(plan.popup_delay_ms(), &cancel) {
        return;
    }

    // 阶段二：全屏提示 + 倒计时。
    crate::ipc::push_dismissal(&plan);
    if plan.countdown_ms > 0 {
        tracing::info!(
            "本机进入下课倒计时：{} 秒后{}",
            plan.countdown_ms / 1000,
            plan.mode.label()
        );
        if !sleep_or_cancel(plan.countdown_ms, &cancel) {
            return;
        }
    }

    // 阶段三：执行。先落记录，再动系统。
    hub.clear_dismissal(plan.session_id);
    hub.record(Event::DismissalFired {
        session_id: plan.session_id,
        mode: plan.mode,
        ok: true,
        method: "pending".into(),
        err: None,
    });

    let result = fire_power(&hub, plan.mode);
    match &result {
        Ok(method) => {
            tracing::info!("{}已下达（{method}）", plan.mode.label());
        }
        Err(e) => {
            tracing::error!("{}失败: {e}", plan.mode.label());
            // 失败要单独记一笔，否则教师端会以为这台已经关了。
            hub.record(Event::DismissalFired {
                session_id: plan.session_id,
                mode: plan.mode,
                ok: false,
                method: String::new(),
                err: Some(e.to_string()),
            });
        }
    }
}

/// 执行电源动作：先立全局停止标记，再关机/重启；
/// 没关成就把标记撤掉（否则 supervisor 会一直不再拉起界面，等于界面失联）。
///
/// 标记的作用：supervisor 看到它就不再拉起界面/看门进程，互锁的三进程也会自行退出 ——
/// 否则关机过程中界面进程被系统结束，服务那 1.5 秒一轮的检查会把它重新拉起来，
/// 连记好几条「悬浮界面被重启第 N 次」（tamper 误报）。
fn fire_power(hub: &Arc<Hub>, mode: DismissMode) -> anyhow::Result<&'static str> {
    let _ = cladm_win::sys::set_stop_all(&hub.paths.root, true);
    let r = power(mode);
    if r.is_err() {
        let _ = cladm_win::sys::set_stop_all(&hub.paths.root, false);
    }
    r
}

/// 真正执行关机/重启。
#[cfg(not(test))]
fn power(mode: DismissMode) -> anyhow::Result<&'static str> {
    cladm_win::sys::power_action(matches!(mode, DismissMode::Restart), 0)
}

/// 测试替身：**绝不允许单元测试真的关掉开发机**。
#[cfg(test)]
fn power(_mode: DismissMode) -> anyhow::Result<&'static str> {
    Ok("dry-run")
}

/// 分片睡眠，期间可被取消。返回 true 表示睡满了。
fn sleep_or_cancel(total_ms: u64, cancel: &Arc<AtomicBool>) -> bool {
    let mut left = total_ms;
    while left > 0 {
        if cancel.load(Ordering::SeqCst) {
            return false;
        }
        let step = left.min(TICK_MS);
        std::thread::sleep(Duration::from_millis(step));
        left -= step;
    }
    !cancel.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn fixture(tag: &str) -> (Arc<Hub>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "cladm-dismiss-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paths = crate::config::Paths::new(&dir);
        paths.ensure().unwrap();
        let spool = crate::spool::Spool::open(&dir).unwrap();
        let hub = Hub::new(
            paths,
            crate::config::default_config(),
            spool,
            Arc::new(AtomicBool::new(false)),
        );
        (Arc::new(hub), dir)
    }

    fn spool_text(dir: &std::path::Path) -> String {
        std::fs::read_to_string(dir.join("spool.ndjson")).unwrap_or_default()
    }

    fn plan(session_id: u64, ordinal: u32) -> DismissPlan {
        DismissPlan {
            session_id,
            ordinal,
            total: 60,
            start_in_ms: 1_000,
            interval_ms: 2_000,
            countdown_ms: 5_000,
            mode: DismissMode::Shutdown,
            reason: "下课".into(),
        }
    }

    #[test]
    fn sleep_can_be_cancelled_promptly() {
        let flag = Arc::new(AtomicBool::new(false));
        let f2 = flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            f2.store(true, Ordering::SeqCst);
        });
        let start = std::time::Instant::now();
        let completed = sleep_or_cancel(5_000, &flag);
        assert!(!completed, "应报告被取消");
        assert!(
            start.elapsed() < Duration::from_millis(1_000),
            "取消应在 100ms 量级内生效，实际 {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn sleep_completes_when_not_cancelled() {
        let flag = Arc::new(AtomicBool::new(false));
        assert!(sleep_or_cancel(250, &flag));
    }

    #[test]
    fn zero_wait_is_immediate() {
        let flag = Arc::new(AtomicBool::new(false));
        let t = std::time::Instant::now();
        assert!(sleep_or_cancel(0, &flag));
        assert!(t.elapsed() < Duration::from_millis(50));
    }

    /// 排入队列时记录的总延迟必须与公式一致，且各台不同。
    #[test]
    fn schedule_records_staggered_delay() {
        let (hub, dir) = fixture("sched");
        // ordinal 4：1000 + 4*2000 + 5000 = 14000ms
        start(&hub, plan(3, 4));

        let text = spool_text(&dir);
        assert!(text.contains("dismissal_scheduled"), "应记录排入事件: {text}");
        assert!(
            text.contains("\"fire_in_ms\":14000"),
            "延迟应为 14000ms，实际: {text}"
        );
        assert_eq!(hub.dismissal_session(), Some(3));

        // 立刻取消，避免真的等到执行
        assert!(cancel(&hub, 3, "test"));
        std::thread::sleep(Duration::from_millis(300));
        let text = spool_text(&dir);
        assert!(text.contains("dismissal_cancelled"), "应记录取消: {text}");
        assert!(
            !text.contains("\"dismissal_fired\""),
            "取消后不应执行动作: {text}"
        );
        assert_eq!(hub.dismissal_session(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 两台机器（不同 ordinal）拿到的延迟必须错开，这正是"冒泡"的核心。
    #[test]
    fn different_ordinals_fire_at_different_times() {
        let (hub, dir) = fixture("stagger");
        let p0 = plan(11, 0).normalized();
        let p1 = plan(11, 1).normalized();
        assert_eq!(p0.popup_delay_ms(), 1_000);
        assert_eq!(p1.popup_delay_ms(), 3_000);
        assert_eq!(p1.fire_delay_ms() - p0.fire_delay_ms(), 2_000);
        // 只是为了用掉 hub，避免未使用告警
        start(&hub, p0);
        assert!(cancel(&hub, 11, "test"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 新场次顶替旧场次时，旧的必须被取消并记录，不能留一个无主弹窗。
    #[test]
    fn new_session_replaces_previous() {
        let (hub, dir) = fixture("replace");
        start(&hub, plan(20, 0));
        std::thread::sleep(Duration::from_millis(100));
        start(&hub, plan(21, 0));

        let text = spool_text(&dir);
        assert!(
            text.contains("\"by\":\"replaced\""),
            "旧场次应记录为被顶替: {text}"
        );
        assert_eq!(hub.dismissal_session(), Some(21));
        assert!(cancel(&hub, 21, "test"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelling_unknown_session_is_noop() {
        let (hub, dir) = fixture("unknown");
        assert!(!cancel(&hub, 999, "test"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 执行电源动作前必须先立全局停止标记：supervisor 看到它就不会在关机过程中
    /// 反复拉起界面（那会记一串「悬浮界面被重启第 N 次」tamper 误报）。
    /// 测试里 `power()` 是 dry-run（总是 Ok），标记应保持为已立状态。
    #[test]
    fn firing_power_sets_stop_all_flag() {
        let (hub, dir) = fixture("stopall");
        assert!(!cladm_win::sys::stop_all_requested(&hub.paths.root));
        let r = fire_power(&hub, DismissMode::Restart);
        assert!(r.is_ok(), "测试替身应返回 Ok: {r:?}");
        assert!(
            cladm_win::sys::stop_all_requested(&hub.paths.root),
            "fail 后要立 stop-all，supervisor 才不会再拉界面"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
