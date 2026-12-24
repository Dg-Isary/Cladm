//! 教师端控制台（`cladm-teach`）。
//!
//! 一个进程里同时是：
//! * **TCP** 学生端接入点（握手/心跳/事件/浏览记录上行，策略与指令下行）
//! * **UDP** 发现应答（学生端靠它找到本机，所以 IP 不写死）
//! * 本地 SQLite 归档 + Tauri 前端
//!
//! 三个端口都是**协商**出来的（见 `ports.rs`），不是固定的 5100/5101/5102；
//! 实际值显示在控制台底部，并写进 `ports.json` 供下次复用。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod browse_rank;
mod classes;
mod adguard;
mod policy;
mod settings;
mod ports;
mod registry;
mod server;
mod store;

use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};

use cladm_proto::{
    AgentConfig, Command, DismissMode, DismissPlan, Event, RollMode, ScriptDef, TeacherMsg,
};
use serde_json::Value;
use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

use crate::policy::Policy;
use crate::registry::Registry;
use crate::store::Store;

struct AppState {
    /// 教师端绑定对外公布的 IP（None = 不绑定）。
    root: PathBuf,
    store: Arc<Store>,
    registry: Arc<Registry>,
    policy: Arc<Policy>,
    listeners: Mutex<ListenerStatus>,
    /// 点名/下课场次序号（定时任务线程与命令共用）。
    session_seq: Arc<AtomicU64>,
    /// 当前点名场次（与 server::Ctx 共享同一份，拒绝代点时要用）。
    roll: Arc<Mutex<server::RollSession>>,
    /// 与 Ctx 共享：改绑定 IP 立即生效，不用重启。
    advertise_ip: Arc<std::sync::RwLock<Option<String>>>,
    /// 班级名册：点名时直接选班级，不用每次手打一列名字。
    classes: Arc<Mutex<classes::ClassBook>>,
    /// 教师端本机配置文件（teacher-settings.json）读-改-写的互斥。
    settings_gate: Arc<Mutex<()>>,
    /// 点名等待窗口的「自动确认」总开关（与配置文件同步）。
    auto_confirm: Arc<AtomicBool>,
    /// 定时任务（与配置文件同步，定时线程每秒看一次）。
    timers: Arc<Mutex<Vec<settings::TimerTask>>>,
}

#[derive(Default, Clone, serde::Serialize)]
struct ListenerStatus {
    agent_port: Option<u16>,
    discover_port: Option<u16>,
    agent_error: Option<String>,
    discover_error: Option<String>,
}

fn data_dir() -> PathBuf {
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--data-dir" {
            if let Some(v) = args.next() {
                return PathBuf::from(v);
            }
        }
        if let Some(v) = a.strip_prefix("--data-dir=") {
            return PathBuf::from(v);
        }
    }
    let base = std::env::var("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(r"C:\ProgramData"));
    base.join("cladm-teach")
}

fn st<T: serde::Serialize>(r: anyhow::Result<T>) -> Result<T, String> {
    r.map_err(|e| e.to_string())
}

/// 改教师端配置文件（teacher-settings.json）：读 → 改 → 写。
fn edit_settings<T>(
    gate: &Mutex<()>,
    root: &Path,
    f: impl FnOnce(&mut settings::TeacherSettings) -> T,
) -> Result<T, String> {
    let _g = gate.lock().unwrap_or_else(|p| p.into_inner());
    let mut s = settings::load(root);
    let out = f(&mut s);
    settings::save(root, &s).map_err(|e| e.to_string())?;
    Ok(out)
}

/// 取下一个场次号：**必须大于**数据库里已有的最大场次（教师端重启后内存计数从 0 开始，
/// 而 roll_sessions / roll_roster / roll_claims 是持久化的 —— 不这样的话新场次号
/// 会撞上上次运行留下的旧号，`latest_roll_session` 指向旧场次，待确认/名单/占用全对不上，
/// 表现为「学生选了名字老师端看不到、确认报没有待确认的选择」）。
fn next_seq(seq: &AtomicU64, latest_existing: u64) -> u64 {
    let mut cur = seq.load(Ordering::SeqCst);
    loop {
        let next = cur.max(latest_existing) + 1;
        match seq.compare_exchange(cur, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return next,
            Err(v) => cur = v,
        }
    }
}

// ---------------------------------------------------------------------------
// 查询类
// ---------------------------------------------------------------------------

/// 座位列表：**在线的在前，离线的在后**。
///
/// 离线机器来自数据库里的座位档案（连接断开后内存注册表里就没有了，
/// 但档案还在），带 `known: true` 标记，前端据此区分显示并允许删除。
/// 把「最近 N 小时」换算成时间窗口起点。
///
/// 这里踩过一个坑：以前写成 `Duration::from_secs_f64(hours)`，
/// 把**小时数**当**秒数**传了 —— 于是界面选"最近 24 小时"实际只查了 24 秒，
/// 表现为"事件明明写进库了，界面一条也看不到"。
fn window_start(hours: Option<f64>) -> i64 {
    let h = hours.unwrap_or(24.0).clamp(0.05, 24.0 * 400.0);
    store::ago(std::time::Duration::from_secs_f64(h * 3600.0))
}

#[cfg(test)]
mod window_tests {
    use super::*;

    #[test]
    fn window_start_treats_input_as_hours() {
        // 回归测试：曾经把小时当秒传，界面选"24 小时"实际只查 24 秒，
        // 表现为"事件明明在库里，界面一条都看不到"。
        let now = store::now_ms();
        for (h, want_ms) in [(1.0, 3_600_000i64), (24.0, 86_400_000), (168.0, 604_800_000)] {
            let span = now - window_start(Some(h));
            assert!(
                (span - want_ms).abs() < 5_000,
                "{h} 小时窗口应约为 {want_ms} ms，实际 {span} ms"
            );
        }
    }

    #[test]
    fn window_start_clamps_extremes() {
        let now = store::now_ms();
        // 0 或负数被夹到 0.05 小时（3 分钟），不会变成"未来时间"。
        let span = now - window_start(Some(0.0));
        assert!(span > 60_000 && span < 400_000, "下限应约 3 分钟，实际 {span}");
        // 超大的值被夹到 400 天。
        let span = now - window_start(Some(99_999.0));
        assert_eq!(span, 24 * 400 * 3_600_000, "上限应为 400 天");
    }

    #[test]
    fn window_start_defaults_to_24_hours() {
        let now = store::now_ms();
        let span = now - window_start(None);
        assert!((span - 86_400_000).abs() < 5_000, "默认应为 24 小时，实际 {span}");
    }

    #[test]
    fn timer_whitelist_means_excluded_from_shutdown_not_only_targets() {
        let online: Vec<String> = ["st01", "st02", "st03"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        // 未设白名单 → 全部在线机器都执行（不排除任何一台）
        assert_eq!(timer_targets(&online, &[]), online);
        // 白名单 = 不关机的机器：st02 不动，其余 st01/st03 执行
        assert_eq!(
            timer_targets(&online, &["st02".to_string()]),
            vec!["st01".to_string(), "st03".to_string()]
        );
        // 可多选；不在线的白名单项与空白项无害
        assert_eq!(
            timer_targets(
                &online,
                &[
                    "st01".into(),
                    " st03 ".into(),
                    "st99".into(),
                    "".into()
                ]
            ),
            vec!["st02".to_string()]
        );
        // 在线机器全在白名单里 → 没有可执行目标（调用方跳过，不误关机）
        assert!(
            timer_targets(&online, &["st01".into(), "st02".into(), "st03".into()]).is_empty()
        );
        assert_eq!(timer_targets(&online, &["".into(), "  ".into()]), online);
        assert!(timer_targets(&[], &[]).is_empty());
        assert!(timer_targets(&[], &["st01".into()]).is_empty());
    }

    #[test]
    fn timer_runs_on_uses_days_when_present_else_legacy_repeat() {
        let legacy_weekdays = settings::TimerTask {
            repeat: "weekdays".into(),
            ..Default::default()
        };
        assert!(timer_runs_on(&legacy_weekdays, 1), "旧 weekdays：周一跑");
        assert!(timer_runs_on(&legacy_weekdays, 5), "旧 weekdays：周五跑");
        assert!(!timer_runs_on(&legacy_weekdays, 6), "旧 weekdays：周六不跑");
        assert!(!timer_runs_on(&legacy_weekdays, 7), "旧 weekdays：周日不跑");
        let legacy_daily = settings::TimerTask::default();
        for d in 1..=7 {
            assert!(timer_runs_on(&legacy_daily, d), "旧 daily：周{d}也跑");
        }
        // 新 days：例如只选周三、周日
        let custom = settings::TimerTask {
            repeat: "custom".into(),
            days: vec![3, 7],
            ..Default::default()
        };
        let hit: Vec<u8> = (1..=7).filter(|d| timer_runs_on(&custom, *d)).collect();
        assert_eq!(hit, vec![3, 7]);
        // days 优先于 repeat（days 选了周六，即使 repeat=weekdays 也跑）
        let both = settings::TimerTask {
            repeat: "weekdays".into(),
            days: vec![6],
            ..Default::default()
        };
        assert!(timer_runs_on(&both, 6) && !timer_runs_on(&both, 1));
        // TimerTask::normalized：mode/roll_mode/days 收敛
        let n = settings::TimerTask {
            mode: "rollcall".into(),
            days: vec![7, 1, 1, 0, 9, 3],
            roll_mode: "typed".into(),
            roll_class: " 软件2401 ".into(),
            ..Default::default()
        }
        .normalized()
        .unwrap();
        assert_eq!(n.mode, "rollcall");
        assert_eq!(n.days, vec![1, 3, 7], "只留 1..=7、去重排序");
        assert_eq!(n.roll_mode, "typed");
        assert_eq!(n.roll_class, "软件2401");
        let n2 = settings::TimerTask {
            mode: "bogus".into(),
            roll_mode: "bogus".into(),
            roll_class: "  ".into(),
            ..Default::default()
        }
        .normalized()
        .unwrap();
        assert_eq!(n2.mode, "shutdown");
        assert_eq!(n2.roll_mode, "pick");
        assert!(n2.roll_class.is_empty());
    }
}

#[tauri::command]
fn seats(state: tauri::State<'_, AppState>) -> Value {
    let mut rows = state.registry.snapshot();
    let online_ids: std::collections::HashSet<String> = rows
        .iter()
        .filter_map(|v| v["seatId"].as_str().map(|s| s.to_string()))
        .collect();

    let now = store::now_ms();
    for k in state.store.known_seats().unwrap_or_default() {
        let id = k["seatId"].as_str().unwrap_or("").to_string();
        if id.is_empty() || online_ids.contains(&id) {
            continue;
        }
        let last = k["lastSeen"].as_i64().unwrap_or(0);
        rows.push(serde_json::json!({
            "seatId": id,
            "hostname": k["hostname"],
            "ip": k["ip"],
            "mac": k["mac"],
            "os": k["os"],
            "version": Value::Null,
            "online": false,
            "known": true,
            "lastSeenMsAgo": (now - last).max(0) as u64,
            "uptimeSecs": 0,
            "link": Value::Null,
            "eclassAlive": Value::Null,
            "blockEnabled": Value::Null,
            "pendingSpool": Value::Null,
            "clientAlive": Value::Null,
            "configRev": Value::Null,
        }));
    }

    // 按座位号**数值**排序：01,02,…,09,10,11,100。
    //
    // 以前是"在线优先 + 字符串比较"，两个毛病：
    //   1. 字符串序把 01,02,…,10 排成 01,10,11,02，座位页顺序乱跳；
    //   2. 离线机器全被甩到最后，机器一掉线就换了位置。
    // 座位表就该像座位表：机器在不在线不影响它坐在哪一排。
    rows.sort_by(|a, b| {
        let ka = cladm_proto::seat_sort_key(a["seatId"].as_str().unwrap_or(""));
        let kb = cladm_proto::seat_sort_key(b["seatId"].as_str().unwrap_or(""));
        ka.cmp(&kb)
    });
    Value::Array(rows)
}

/// 删除一台**离线**机器的档案。在线的不允许删（否则会把活着的连接一起踢掉）。
#[tauri::command]
fn forget_seat(state: tauri::State<'_, AppState>, seat_id: String) -> Result<usize, String> {
    if state
        .registry
        .snapshot()
        .iter()
        .any(|v| v["seatId"].as_str() == Some(seat_id.as_str()))
    {
        return Err("这台机器还在线，不能删除".into());
    }
    let n = st(state.store.forget_seat(&seat_id))?;
    tracing::info!("已从档案删除离线机器 {seat_id}（{n} 行）");
    Ok(n)
}

#[tauri::command]
fn stats(state: tauri::State<'_, AppState>) -> Value {
    let mut v = state.store.stats().unwrap_or_else(|_| Value::Null);
    if let Value::Object(ref mut m) = v {
        m.insert("online".into(), Value::from(state.registry.online_count()));
        m.insert("agentPort".into(), Value::from(state.listeners_hint().agent_port));
        m.insert(
            "retentionDays".into(),
            Value::from(store::retention_days()),
        );
    }
    v
}

impl AppState {
    fn listeners_hint(&self) -> ListenerStatus {
        self.listeners
            .lock()
            .map(|l| l.clone())
            .unwrap_or_default()
    }
}

#[tauri::command]
fn events(
    state: tauri::State<'_, AppState>,
    seat: Option<String>,
    category: Option<String>,
    level: Option<String>,
    hours: Option<f64>,
    limit: Option<i64>,
) -> Result<Value, String> {
    let from = window_start(hours);
    let rows = st(state.store.query_events(
        seat.as_deref(),
        category.as_deref(),
        level.as_deref(),
        from,
        limit.unwrap_or(300),
    ))?;
    Ok(Value::Array(rows))
}

#[tauri::command]
fn browse_log(
    state: tauri::State<'_, AppState>,
    seat: Option<String>,
    host: Option<String>,
    hosts: Option<Vec<String>>,
    keyword: Option<String>,
    hours: Option<f64>,
    limit: Option<i64>,
) -> Result<Value, String> {
    let from = window_start(hours);
    // 多选域名（排行页联动）优先；没传 hosts 时退回旧的单 host。
    let mut host_list: Vec<String> = hosts
        .unwrap_or_default()
        .into_iter()
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .collect();
    if host_list.is_empty() {
        if let Some(h) = host.as_deref().map(str::trim).filter(|h| !h.is_empty()) {
            host_list.push(h.to_string());
        }
    }
    host_list.sort();
    host_list.dedup();
    let rows = st(state.store.query_browse_hosts(
        seat.as_deref(),
        &host_list,
        keyword.as_deref(),
        from,
        limit.unwrap_or(300),
    ))?;
    Ok(Value::Array(rows))
}

#[tauri::command]
fn top_hosts(
    state: tauri::State<'_, AppState>,
    hours: Option<f64>,
    limit: Option<i64>,
) -> Result<Value, String> {
    let from = window_start(hours);
    Ok(Value::Array(st(
        state.store.top_hosts(from, limit.unwrap_or(30))
    )?))
}

/// 浏览记录 IDF 排行（多粒度：域名 + URL 形态；DF 按 seat 去重）。
///
/// * `since_ms`：毫秒下界；不传时用 `hours`（默认 24h）滑窗
/// * `limit`：`None` / `<= 0` → 不截断，返回全部
/// * `allowlist_hosts`：非空只统计这些域名（空 = 全部）
#[tauri::command]
fn top_browse_idf(
    state: tauri::State<'_, AppState>,
    since_ms: Option<i64>,
    hours: Option<f64>,
    limit: Option<i64>,
    allowlist_hosts: Option<Vec<String>>,
) -> Result<Value, String> {
    let since = since_ms.unwrap_or_else(|| window_start(hours));
    let allow = allowlist_hosts.unwrap_or_default();
    let items = st(browse_rank::top_browse_idf(&state.store, since, limit, &allow))?;
    serde_json::to_value(items).map_err(|e| e.to_string())
}

/// 浏览排行「降权」：每点一次综合分 ×0.8（百分比降权，持久化；可多次点）。返回累计次数与系数。
#[tauri::command]
fn browse_downweight(state: tauri::State<'_, AppState>, shape: String) -> Result<Value, String> {
    if shape.trim().is_empty() {
        return Err("shape 为空".into());
    }
    if shape.len() > 4096 {
        return Err("shape 过长".into());
    }
    let clicks = st(state.store.bump_browse_downweight(&shape))?;
    Ok(serde_json::json!({
        "shape": shape,
        "clicks": clicks,
        "factor": browse_rank::DOWNWEIGHT_FACTOR,
    }))
}

/// 撤销最近一次「降权」修改（LIFO；恢复上一个点击数，不丢其它权重）。没有可撤销项时 `undone:false`。
#[tauri::command]
fn browse_undo_downweight(state: tauri::State<'_, AppState>) -> Result<Value, String> {
    match st(state.store.undo_browse_downweight())? {
        Some((shape, clicks)) => Ok(serde_json::json!({
            "undone": true,
            "shape": shape,
            "clicks": clicks,
        })),
        None => Ok(serde_json::json!({ "undone": false })),
    }
}

/// 重置全部浏览排行权重（会丢失所有降权修改，设置页里的危险操作；恢复原始综合分并清空撤销历史）。
#[tauri::command]
fn browse_reset_downweights(state: tauri::State<'_, AppState>) -> Result<Value, String> {
    let cleared = st(state.store.reset_browse_downweights())?;
    Ok(serde_json::json!({ "cleared": cleared }))
}

// ---------------------------------------------------------------------------
// AdGuard Home DNS 查询审计
// ---------------------------------------------------------------------------

#[tauri::command]
fn get_adguard(state: tauri::State<'_, AppState>) -> Value {
    let s = settings::load(&state.root);
    serde_json::to_value(s.adguard).unwrap_or(Value::Null)
}

#[tauri::command]
fn save_adguard(
    state: tauri::State<'_, AppState>,
    adguard: settings::AdGuardSettings,
) -> Result<Value, String> {
    let saved = adguard.clone().normalized();
    if !saved.url.is_empty()
        && !saved.url.to_ascii_lowercase().starts_with("http://")
    {
        return Err("AdGuard Home 地址请填 http:// 开头（暂不支持 HTTPS）".into());
    }
    if saved.url.len() > 300 || saved.username.len() > 200 || saved.password.len() > 300 {
        return Err("AdGuard 设置内容过长".into());
    }
    edit_settings(&state.settings_gate, &state.root, |s| {
        s.adguard = saved.clone();
    })?;
    tracing::info!(
        "AdGuard DNS 审计设置已保存：url={:?} user={:?} limit={}",
        saved.url,
        saved.username,
        saved.limit
    );
    serde_json::to_value(saved).map_err(|e| e.to_string())
}

/// 测试连接：用表单里当前填的地址/账号直接拉 5 条，不落库。
#[tauri::command]
fn adguard_test(url: String, username: String, password: String) -> Result<Value, String> {
    if url.trim().is_empty() {
        return Err("先填 AdGuard Home 地址".into());
    }
    let q = adguard::fetch_queries(&url, &username, &password, 5)?;
    Ok(serde_json::json!({
        "ok": true,
        "count": q.len(),
        "sample": q.first().map(|x| x.domain.clone()).unwrap_or_default(),
    }))
}

/// 从 AdGuard Home 拉最近 `limit` 条查询日志进本地库（uid 去重），返回数量。
#[tauri::command]
fn adguard_sync(state: tauri::State<'_, AppState>) -> Result<Value, String> {
    let a = settings::load(&state.root).adguard;
    if a.url.trim().is_empty() {
        return Err("还没配置 AdGuard Home 地址：到「策略 → AdGuard DNS 审计」里填写并保存".into());
    }
    let q = adguard::fetch_queries(&a.url, &a.username, &a.password, a.limit)?;
    let fetched = q.len();
    let rows: Vec<(String, i64, String, String, String)> = q
        .into_iter()
        .map(|x| (x.uid, x.ts, x.client, x.domain, x.qtype))
        .collect();
    let inserted = st(state.store.insert_dns_queries(&rows))?;
    let total = st(state.store.dns_count())?;
    tracing::info!("AdGuard DNS 审计同步：拉取 {fetched} 条，新增 {inserted} 条，库里共 {total} 条");
    Ok(serde_json::json!({ "fetched": fetched, "inserted": inserted, "total": total }))
}

/// DNS 查询明细（时间窗 + 关键词 + 已选域名 OR）。
#[tauri::command]
fn adguard_log(
    state: tauri::State<'_, AppState>,
    hours: Option<f64>,
    keyword: Option<String>,
    hosts: Option<Vec<String>>,
    limit: Option<i64>,
) -> Result<Value, String> {
    let from = window_start(hours);
    let rows = st(state.store.query_dns_queries(
        from,
        keyword.as_deref(),
        hosts.as_deref().unwrap_or(&[]),
        limit.unwrap_or(500),
    ))?;
    Ok(Value::Array(rows))
}

/// DNS 域名 IDF 排行（全量历史算 IDF，时间只筛显示行；与浏览排行同一套公式）。
#[tauri::command]
fn adguard_idf(
    state: tauri::State<'_, AppState>,
    hours: Option<f64>,
    limit: Option<i64>,
) -> Result<Value, String> {
    let from = window_start(hours);
    let items = st(adguard::dns_idf(&state.store, from, limit))?;
    serde_json::to_value(items).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// 策略
// ---------------------------------------------------------------------------

#[tauri::command]
fn get_config(state: tauri::State<'_, AppState>) -> Value {
    serde_json::to_value(state.policy.get()).unwrap_or(Value::Null)
}

#[tauri::command]
fn apply_config(state: tauri::State<'_, AppState>, config: AgentConfig) -> Result<u64, String> {
    let cfg = st(state.policy.apply(config))?;
    // 立即推给所有在线座位（离线座位会在下次握手时拿到）。
    let sent = state.registry.broadcast(&TeacherMsg::Config {
        config: server::strip_seat_override(cfg.clone()),
    });
    tracing::info!("策略 r{} 已下发到 {sent} 台在线座位", cfg.rev);
    Ok(cfg.rev)
}

// ---------------------------------------------------------------------------
// 指令
// ---------------------------------------------------------------------------

#[tauri::command]
fn send_command(
    state: tauri::State<'_, AppState>,
    seats: Vec<String>,
    command: Command,
) -> Result<usize, String> {
    let msg = TeacherMsg::Command {
        command: command.clone(),
    };
    let mut ok = 0;
    if seats.is_empty() {
        ok = state.registry.broadcast(&msg);
    } else {
        for s in &seats {
            if state.registry.send_to(s, &msg) {
                ok += 1;
            }
        }
    }
    Ok(ok)
}

/// 脚本页：读取当前已保存并随策略下发的脚本列表。
#[tauri::command]
fn get_scripts(state: tauri::State<'_, AppState>) -> Value {
    let cfg = state.policy.get();
    serde_json::json!({ "scripts": cfg.scripts, "rev": cfg.rev })
}

/// 脚本页：把脚本列表写进策略（`AgentConfig.scripts`），推进版本并立即下发所有在线学生机。
#[tauri::command]
fn save_scripts(
    state: tauri::State<'_, AppState>,
    scripts: Vec<ScriptDef>,
) -> Result<Value, String> {
    let mut cfg = state.policy.get();
    cfg.scripts = scripts;
    let cfg = st(state.policy.apply(cfg))?;
    let sent = state.registry.broadcast(&TeacherMsg::Config {
        config: server::strip_seat_override(cfg.clone()),
    });
    tracing::info!(
        "脚本已保存并下发：{} 个脚本，策略 r{}，在线 {} 台",
        cfg.scripts.len(),
        cfg.rev,
        sent
    );
    Ok(serde_json::json!({
        "rev": cfg.rev,
        "sent": sent,
        "scripts": cfg.scripts,
    }))
}

/// 脚本页：立即在全部在线学生机上手动触发指定脚本（学生端执行结果走 `Event::ScriptRan` 回来）。
#[tauri::command]
fn run_script(state: tauri::State<'_, AppState>, script_id: String) -> Result<Value, String> {
    let id = script_id.trim().to_string();
    if id.is_empty() {
        return Err("脚本 id 为空".into());
    }
    let scripts = state.policy.get().scripts;
    let Some(def) = scripts.into_iter().find(|s| s.id == id) else {
        return Err("脚本不存在（可能刚被删除或还没保存下发）".into());
    };
    let online = state.registry.online_ids();
    let msg = TeacherMsg::Command {
        command: Command::RunScript {
            script_id: def.id.clone(),
        },
    };
    let mut sent = 0usize;
    for seat in &online {
        if state.registry.send_to(seat, &msg) {
            sent += 1;
        }
    }
    tracing::info!(
        "手动触发脚本：{}（{}），已下发 {}/{} 台在线座位",
        def.name,
        def.id,
        sent,
        online.len()
    );
    Ok(serde_json::json!({
        "scriptId": def.id,
        "name": def.name,
        "sent": sent,
        "online": online.len(),
    }))
}

/// 策略页「网络配置校验」：从在线学生机 IP 推导 /24 网段（多网段取出现最多者），供老师填入 CIDR。
#[tauri::command]
fn auto_netcfg_cidr(state: tauri::State<'_, AppState>) -> Result<Value, String> {
    let snaps = state.registry.snapshot();
    let mut counts: std::collections::HashMap<String, (usize, String, String)> =
        std::collections::HashMap::new();
    let mut online = 0usize;
    for s in &snaps {
        if s["online"].as_bool() != Some(true) {
            continue;
        }
        let ip_s = s["ip"].as_str().unwrap_or("").trim();
        let Ok(ip) = ip_s.parse::<std::net::Ipv4Addr>() else {
            continue;
        };
        if ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() {
            continue;
        }
        online += 1;
        let o = ip.octets();
        let cidr = format!("{}.{}.{}.0/24", o[0], o[1], o[2]);
        let entry = counts
            .entry(cidr.clone())
            .or_insert((0, ip_s.to_string(), s["seatId"].as_str().unwrap_or("").to_string()));
        entry.0 += 1;
    }
    let Some((best_cidr, (_count, sample_ip, sample_seat))) = counts
        .into_iter()
        .max_by_key(|(_cidr, (count, _, _))| *count)
    else {
        return Err("当前没有在线学生机（或上报的 IP 无效），无法自动填入 CIDR".into());
    };
    Ok(serde_json::json!({
        "cidr": best_cidr,
        "ip": sample_ip,
        "seatId": sample_seat,
        "online": online,
    }))
}

/// 发起点名的核心（界面命令与定时「点名」共用）：登记场次/名单/目标座位并下发 StartRollCall。
///
/// 不碰窗口（`show_roll_wait_window` 由调用方在非主线程里自己调）。
#[allow(clippy::too_many_arguments)]
fn start_rollcall_core(
    store: &crate::store::Store,
    registry: &crate::registry::Registry,
    roll: &std::sync::Arc<std::sync::Mutex<crate::server::RollSession>>,
    session_seq: &std::sync::atomic::AtomicU64,
    names: Vec<String>,
    mode: RollMode,
    class_name: Option<String>,
    seats: Option<Vec<String>>,
) -> Result<serde_json::Value, String> {
    // 场次号必须大于库里已有的最大场次（见 next_seq 的说明）。
    let latest = st(store.latest_roll_session())?.unwrap_or(0);
    let session = next_seq(session_seq, latest);
    // 记下本场名单：拒绝代点时要用它算"剩余可选"。
    {
        let mut roll = roll.lock().unwrap_or_else(|p| p.into_inner());
        roll.session_id = session;
        roll.names = names.clone();
        roll.mode = mode;
        roll.active = true;
    }
    // 登记场次（= 新的一次上机），并让所有学生端清空上一次锁定的姓名。
    if let Err(e) = store.start_roll_session(session) {
        tracing::warn!("登记点名场次失败: {e}");
    }
    // 记下应到名单（姓名 + 班级）：点名结束后要能导出「已签到 / 未签到」。
    let class_name = class_name.unwrap_or_default().trim().to_string();
    let roster: Vec<(String, String)> = names
        .iter()
        .map(|n| (n.clone(), class_name.clone()))
        .collect();
    if let Err(e) = store.set_roll_roster(session, &roster) {
        tracing::warn!("记录点名应到名单失败: {e}");
    }
    // 座位页里勾选的座位 = 「只对这些人点名」（例如给还没点名/还没确认的座位单独发一次）。
    // 不传或空 = 全部在线座位。
    let targets: Option<Vec<String>> = seats
        .map(|v| {
            v.into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty());

    let cleared = match &targets {
        Some(list) => list
            .iter()
            .filter(|seat| {
                registry.send_to(
                    seat,
                    &TeacherMsg::Command {
                        command: Command::ClearName,
                    },
                )
            })
            .count(),
        None => registry.broadcast(&TeacherMsg::Command {
            command: Command::ClearName,
        }),
    };
    tracing::info!(
        "新的一次上机：已通知 {cleared} 台清空旧姓名{}",
        if targets.is_some() { "（仅选中座位）" } else { "" }
    );

    let start_cmd = TeacherMsg::Command {
        command: Command::StartRollCall {
            session_id: session,
            names,
            mode,
        },
    };
    let sent = match &targets {
        Some(list) => list
            .iter()
            .filter(|seat| registry.send_to(seat, &start_cmd))
            .count(),
        None => registry.broadcast(&start_cmd),
    };
    if sent == 0 {
        // 老师点了"发起点名"却毫无反应，绝大多数情况就是这里：
        // 一台在线的学生机都没有。必须说清楚，否则会以为功能没做。
        tracing::warn!("点名场次 {session} 已发起，但没有在线学生机收到（0 台）");
    } else {
        tracing::info!(
            "点名场次 {session} 已下发到 {sent} 台{}",
            if targets.is_some() { "（仅选中座位）" } else { "" }
        );
    }
    Ok(serde_json::json!({ "session": session, "sent": sent }))
}

#[tauri::command]
async fn start_rollcall(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    names: Vec<String>,
    mode: RollMode,
    class_name: Option<String>,
    seats: Option<Vec<String>>,
) -> Result<serde_json::Value, String> {
    let res = start_rollcall_core(
        &state.store,
        &state.registry,
        &state.roll,
        &state.session_seq,
        names,
        mode,
        class_name,
        seats,
    )?;
    // 老师点「点名」→ 显示「等待签到」窗口（学生一选中就亮起，显示座位号）。
    //
    // 注意：本命令是 **async**（跑在异步线程，不在主线程）。Windows 上
    // 在主线程的 sync 命令里建 WebView2 窗口会重入死锁（窗口空白、整个界面卡死）。
    // 窗口平时在 setup 里已预建好（隐藏），这里只是 show；万一窗口被老师关掉过，
    // 异步线程里重建是安全的（Tauri 文档要求 async 命令/独立线程里建窗）。
    show_roll_wait_window(&app);
    Ok(res)
}
// ---------------------------------------------------------------------------
// 班级名册
// ---------------------------------------------------------------------------

/// 列出所有班级（只给名字和人数，名单本身按需取）。
#[tauri::command]
fn classes_list(state: tauri::State<'_, AppState>) -> serde_json::Value {
    let book = state
        .classes
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    serde_json::json!(book
        .classes
        .iter()
        .map(|c| serde_json::json!({
            "name": c.name,
            "count": c.names.len(),
            "names": c.names.clone(),
        }))
        .collect::<Vec<_>>())
}

/// 取一个班级的名单（点名时填进文本框）。
#[tauri::command]
fn class_names(state: tauri::State<'_, AppState>, name: String) -> Vec<String> {
    let book = state.classes.lock().unwrap_or_else(|p| p.into_inner());
    book.find(&name).map(|c| c.names.clone()).unwrap_or_default()
}

/// 新增/覆盖一个班级（"存为班级"用）。
#[tauri::command]
fn class_save(
    state: tauri::State<'_, AppState>,
    name: String,
    names: Vec<String>,
) -> Result<usize, String> {
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err("班级名不能为空".into());
    }
    let names: Vec<String> = names
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if names.is_empty() {
        return Err("名单是空的，先填名字或从别处粘贴".into());
    }
    let path = state.root.clone();
    let mut book = state.classes.lock().unwrap_or_else(|p| p.into_inner());
    book.upsert(classes::Class {
        name: name.clone(),
        names: names.clone(),
    });
    book.save(&path).map_err(|e| e.to_string())?;
    tracing::info!("已保存班级 {name}（{} 人）", names.len());
    Ok(names.len())
}

/// 删除一个班级。
#[tauri::command]
fn class_delete(state: tauri::State<'_, AppState>, name: String) -> Result<bool, String> {
    let path = state.root.clone();
    let mut book = state.classes.lock().unwrap_or_else(|p| p.into_inner());
    let removed = book.remove(&name);
    if removed {
        book.save(&path).map_err(|e| e.to_string())?;
        tracing::info!("已删除班级 {name}");
    }
    Ok(removed)
}

#[tauri::command]
fn stop_rollcall(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    session_id: u64,
) -> Result<usize, String> {
    {
        let mut roll = state.roll.lock().unwrap_or_else(|p| p.into_inner());
        if roll.session_id == session_id {
            roll.active = false;
        }
    }
    {
        let app2 = app.clone();
        let _ = app.run_on_main_thread(move || {
            if let Some(w) = app2.get_webview_window("rollwait") {
                let _ = w.hide();
            }
        });
    }
    Ok(state.registry.broadcast(&TeacherMsg::Command {
        command: Command::StopRollCall { session_id },
    }))
}

/// 点名「等待签到」窗口：拉起（已存在就显示并置前）。
fn show_roll_wait_window(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("rollwait") {
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    // 窗口被老师关掉过（destroy 了）：重建。调用方在 async 命令线程里 → 安全。
    match build_roll_wait_window(app) {
        Ok(w) => {
            let _ = w.show();
            let _ = w.set_focus();
        }
        Err(e) => {
            tracing::warn!("打开等待签到窗口失败: {e}");
        }
    }
}

/// 建「等待签到」窗口（默认隐藏；页面加载好，点名时直接 show）。
///
/// **只能在 setup 或 async 命令 / 独立线程里调用** —— 在 sync 命令（主线程）里
/// 会触发 WebView2 重入死锁（空白窗口 + 界面卡死）。
fn build_roll_wait_window(app: &tauri::AppHandle) -> tauri::Result<tauri::WebviewWindow> {
    WebviewWindowBuilder::new(app, "rollwait", WebviewUrl::App(PathBuf::from("rollwait.html")))
        .title("点名 · 等待签到")
        .inner_size(820.0, 640.0)
        .min_inner_size(520.0, 360.0)
        .visible(false)
        .on_page_load(|_w, p| {
            tracing::info!("等待签到窗口页面事件：{:?} {}", p.event(), p.url());
        })
        .build()
}

/// 等待签到窗口的 JS 诊断（脚本异常/命令调不通时写进 teach 日志，排障用）。
#[tauri::command]
fn rollwait_diag(msg: String) {
    tracing::warn!("等待签到窗口: {msg}");
}

/// 等待签到窗口轮询的状态：名单 + 待确认（已选中、还没确认）+ 已签到。
#[tauri::command]
async fn roll_wait_state(state: tauri::State<'_, AppState>) -> Result<serde_json::Value, String> {
    let (roll_sid, active, mode) = {
        let r = state.roll.lock().unwrap_or_else(|p| p.into_inner());
        (r.session_id, r.active, r.mode)
    };
    let latest = st(state.store.latest_roll_session())?.unwrap_or(0);
    let sid = if roll_sid != 0 { roll_sid } else { latest };
    let roster = if sid != 0 {
        st(state.store.roll_roster(sid))?
    } else {
        Vec::new()
    };
    let pending = if sid != 0 {
        st(state.store.roll_pending(sid))?
    } else {
        Vec::new()
    };
    let signed = if sid != 0 {
        st(state.store.roll_signed(sid))?
    } else {
        Vec::new()
    };
    let pending_json: Vec<Value> = pending
        .iter()
        .map(|(seat, name, ts)| serde_json::json!({ "seat": seat, "name": name, "ts": ts }))
        .collect();
    let signed_json: Vec<Value> = signed
        .iter()
        .map(|(name, seat, ts)| serde_json::json!({ "name": name, "seat": seat, "ts": ts }))
        .collect();
    let online_seats = state.registry.online_ids();
    Ok(serde_json::json!({
        "sessionId": sid,
        "active": active && sid == latest,
        "mode": mode,
        "autoConfirm": state.auto_confirm.load(Ordering::Relaxed),
        "online": online_seats.len(),
        // 在线座位号列表：等待窗口用它算「未点名机器」= 在线 −（待确认 ∪ 已签到），
        // 供「重新点名未点名机器」显示数量并提示。
        "onlineSeats": online_seats,
        "roster": roster.iter().map(|(name, class)| serde_json::json!({ "name": name, "class": class })).collect::<Vec<_>>(),
        "pending": pending_json,
        "signed": signed_json,
    }))
}

/// 等待签到窗口的「确认总开关」：一键确认全部待确认的选择。
#[tauri::command]
fn confirm_all_roll(state: tauri::State<'_, AppState>) -> Result<serde_json::Value, String> {
    let sid = st(state.store.latest_roll_session())?.unwrap_or(0);
    let pending = st(state.store.roll_pending(sid))?;
    let mut confirmed = 0u32;
    let mut failed: Vec<String> = Vec::new();
    for (seat, _name, _ts) in pending {
        match confirm_roll_impl(&state.store, &state.registry, &state.roll, &seat) {
            Ok((_, true)) => confirmed += 1,
            Ok((_, false)) => failed.push(seat),
            Err(e) => failed.push(format!("{seat}: {e}")),
        }
    }
    tracing::info!("一键确认全部：成功 {confirmed}，失败 {}", failed.len());
    Ok(serde_json::json!({ "confirmed": confirmed, "failed": failed }))
}

/// 未点名的在线座位 = 在线座位 −（待确认 pending 的座位 ∪ 已签到 signed 的座位）。
fn unfinished_seats(
    online: &[String],
    pending: &[(String, String, i64)],
    signed: &[(String, String, i64)],
) -> Vec<String> {
    let mut done: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for (seat, _, _) in pending {
        done.insert(seat.as_str());
    }
    for (_, seat, _) in signed {
        done.insert(seat.as_str());
    }
    online
        .iter()
        .filter(|seat| !done.contains(seat.as_str()))
        .cloned()
        .collect()
}

/// 单独对「未点名的机器」重新弹点名窗口（沿用当前场次，不开新场次）：
/// 目标 = 当前在线座位 −（已选中待确认 pending）−（已确认/已签到 signed）。
///
/// 已选中待确认的机器只差老师点确认，不该重弹；已确认的更不打扰。
/// 不新建 session：继续用当前 `roll` 的 session_id / 名单 / 形态，把 StartRollCall 只发给目标座位
/// （新上线错过最初广播、或没选名字/选完被退回的机器会重新弹出名单窗口）。
#[tauri::command]
fn reroll_unfinished(state: tauri::State<'_, AppState>) -> Result<serde_json::Value, String> {
    let (sid, active, names, mode) = {
        let r = state.roll.lock().unwrap_or_else(|p| p.into_inner());
        (
            r.session_id,
            r.active,
            r.names.clone(),
            r.mode,
        )
    };
    if !active || sid == 0 {
        return Err("当前没有进行中的点名".into());
    }
    let online = state.registry.online_ids();
    let pending = st(state.store.roll_pending(sid))?;
    let signed = st(state.store.roll_signed(sid))?;
    let targets = unfinished_seats(&online, &pending, &signed);
    let cmd = TeacherMsg::Command {
        command: Command::StartRollCall {
            session_id: sid,
            names,
            mode,
        },
    };
    // 与首次发起点名一致：先让目标座位清掉可能残留的旧姓名显示（真正的本场占用由
    // pending/signed 判定，目标里没有已确认的人，清掉不会误伤）。
    let clear = TeacherMsg::Command {
        command: Command::ClearName,
    };
    let cleared = targets
        .iter()
        .filter(|seat| state.registry.send_to(seat, &clear))
        .count();
    let sent = targets
        .iter()
        .filter(|seat| state.registry.send_to(seat, &cmd))
        .count();
    tracing::info!(
        "重新点名未点名机器（场次 {sid}）：在线 {} 台，待确认 {}、已签到 {}、目标 {} 台，已下发 {sent} 台",
        online.len(),
        pending.len(),
        signed.len(),
        targets.len()
    );
    Ok(serde_json::json!({
        "targets": targets,
        "sent": sent,
        "cleared": cleared,
        "online": online.len(),
        "pending": pending.len(),
        "signed": signed.len(),
    }))
}

/// 等待签到窗口的「自动确认」总开关（写配置文件 + 立即生效）。
#[tauri::command]
fn set_roll_auto_confirm(
    state: tauri::State<'_, AppState>,
    on: bool,
) -> Result<serde_json::Value, String> {
    edit_settings(&state.settings_gate, &state.root, |s| {
        s.auto_confirm_roll = on;
    })?;
    state.auto_confirm.store(on, Ordering::SeqCst);
    tracing::info!("点名自动确认总开关：{}", if on { "开" } else { "关" });
    Ok(serde_json::json!({ "autoConfirm": on }))
}

/// 关掉「等待签到」窗口（稍后在座位页逐一确认）。
#[tauri::command]
fn hide_roll_wait(app: tauri::AppHandle) {
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(w) = app2.get_webview_window("rollwait") {
            let _ = w.hide();
        }
    });
}

/// 主界面「等待签到」按钮：等待窗口被关掉后，从这里重新打开。
/// 返回是否真的有点名在跑（没有就不开窗，界面提示"当前没有进行中的点名"）。
#[tauri::command]
async fn open_roll_wait(app: tauri::AppHandle, state: tauri::State<'_, AppState>) -> Result<bool, String> {
    let active = {
        let r = state.roll.lock().unwrap_or_else(|p| p.into_inner());
        r.active && r.session_id != 0
    };
    if active {
        show_roll_wait_window(&app);
    }
    Ok(active)
}

/// 主界面「结束点名」：结束当前场次，所有学生端点名窗口关闭。
/// （等待签到窗口里不再放结束按钮 —— 那里只负责确认。）
#[tauri::command]
fn end_rollcall(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<serde_json::Value, String> {
    let (sid, active) = {
        let mut r = state.roll.lock().unwrap_or_else(|p| p.into_inner());
        let sid = r.session_id;
        let active = r.active;
        r.active = false;
        (sid, active)
    };
    if !active || sid == 0 {
        return Ok(serde_json::json!({ "ended": false, "sent": 0 }));
    }
    {
        let app2 = app.clone();
        let _ = app.run_on_main_thread(move || {
            if let Some(w) = app2.get_webview_window("rollwait") {
                let _ = w.hide();
            }
        });
    }
    let sent = state.registry.broadcast(&TeacherMsg::Command {
        command: Command::StopRollCall { session_id: sid },
    });
    tracing::info!("老师结束点名（场次 {sid}）：已通知 {sent} 台关闭点名窗口");
    Ok(serde_json::json!({ "ended": true, "sent": sent, "sessionId": sid }))
}

/// 当前生效场次里每个座位占着的姓名（座位 → 姓名）。
#[tauri::command]
fn seat_names(state: tauri::State<'_, AppState>) -> Result<serde_json::Value, String> {
    let sid = st(state.store.latest_roll_session())?.unwrap_or(0);
    let rows = if sid != 0 {
        st(state.store.roll_signed(sid))?
    } else {
        Vec::new()
    };
    let mut map = serde_json::Map::new();
    for (name, seat, _ts) in rows {
        map.insert(seat, Value::String(name));
    }
    Ok(Value::Object(map))
}

/// 手动清除姓名（不用等下一次点名）：给这些座位下 AssignName{None}，
/// 并把教师端占用表里该座位的名字删掉，同时清掉它的待确认选择。
/// `seats` 为空 = 所有在线座位。
#[tauri::command]
fn clear_names(state: tauri::State<'_, AppState>, seats: Vec<String>) -> Result<usize, String> {
    let targets = if seats.is_empty() {
        state.registry.online_ids()
    } else {
        seats
    };
    let sid = st(state.store.latest_roll_session())?.unwrap_or(0);
    let mut n = 0;
    for seat in &targets {
        if sid != 0 {
            let _ = state.store.set_claim_for_seat(sid, seat, None);
            let _ = state.store.clear_roll_pending(sid, seat);
        }
        if state.registry.send_to(
            seat,
            &TeacherMsg::Command {
                command: Command::AssignName { name: None },
            },
        ) {
            n += 1;
        }
    }
    tracing::info!("手动清除姓名：{n} 台");
    Ok(n)
}

/// 保存定时任务列表（整表覆盖写配置文件 + 更新定时线程的副本）。
#[tauri::command]
fn save_timers(
    state: tauri::State<'_, AppState>,
    timers: Vec<settings::TimerTask>,
) -> Result<serde_json::Value, String> {
    let saved = edit_settings(&state.settings_gate, &state.root, |s| {
        s.timers = timers;
        s.timers.clone()
    })?;
    let normalized = settings::TeacherSettings {
        timers: saved,
        ..Default::default()
    }
    .normalized()
    .timers;
    *state.timers.lock().unwrap_or_else(|p| p.into_inner()) = normalized.clone();
    Ok(serde_json::json!({ "timers": normalized }))
}
/// 点名结果：已签到（姓名/班级/座位/时间）+ 未签到（应到但没人点）。
/// `session_id` 不传 = 最近一场。
#[tauri::command]
fn rollcall_report(
    state: tauri::State<'_, AppState>,
    session_id: Option<u64>,
) -> Result<serde_json::Value, String> {
    let sid = match session_id {
        Some(s) => s,
        None => st(state.store.latest_roll_session())?.unwrap_or(0),
    };
    let roster = st(state.store.roll_roster(sid))?;
    let signed = st(state.store.roll_signed(sid))?;

    let class_of = |name: &str| -> String {
        roster
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, c)| c.clone())
            .unwrap_or_default()
    };
    let signed_names: Vec<String> = signed.iter().map(|(n, _, _)| n.clone()).collect();
    let signed_json: Vec<serde_json::Value> = signed
        .iter()
        .map(|(name, seat, ts)| {
            serde_json::json!({
                "name": name,
                "class": class_of(name),
                "seat": seat,
                "ts": ts,
            })
        })
        .collect();
    let missing_json: Vec<serde_json::Value> = roster
        .iter()
        .filter(|(n, _)| !signed_names.contains(n))
        .map(|(name, class)| serde_json::json!({ "name": name, "class": class }))
        .collect();

    Ok(serde_json::json!({
        "sessionId": sid,
        "total": roster.len(),
        "signed": signed_json,
        "missing": missing_json,
        "hasRoster": !roster.is_empty(),
    }))
}

/// 导出点名结果 CSV：kind = signed（已签到）| missing（未签到）。
#[tauri::command]
fn export_rollcall(
    state: tauri::State<'_, AppState>,
    window: tauri::Window,
    session_id: Option<u64>,
    kind: String,
) -> Result<String, String> {
    let sid = match session_id {
        Some(s) => s,
        None => st(state.store.latest_roll_session())?.unwrap_or(0),
    };
    let roster = st(state.store.roll_roster(sid))?;
    let signed = st(state.store.roll_signed(sid))?;
    let class_of = |name: &str| -> String {
        roster
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, c)| c.clone())
            .unwrap_or_default()
    };
    let signed_names: Vec<String> = signed.iter().map(|(n, _, _)| n.clone()).collect();

    let (title, headers, rows): (&str, Vec<&str>, Vec<Vec<String>>) = match kind.as_str() {
        "signed" => (
            "已签到",
            vec!["姓名", "班级", "座位", "签到时间"],
            signed
                .iter()
                .map(|(name, seat, ts)| {
                    vec![
                        name.clone(),
                        class_of(name),
                        seat.clone(),
                        store::fmt_ts(*ts),
                    ]
                })
                .collect(),
        ),
        "missing" => (
            "未签到",
            vec!["姓名", "班级"],
            roster
                .iter()
                .filter(|(n, _)| !signed_names.contains(n))
                .map(|(name, class)| vec![name.clone(), class.clone()])
                .collect(),
        ),
        other => return Err(format!("未知导出类型: {other}")),
    };
    let body = store::to_csv(&headers, &rows);

    let suggested = format!("点名-{title}-场次{sid}.csv");
    let owner = window.hwnd().ok().map(|h| h.0 as isize);
    let Some(path) =
        cladm_win::shell::save_file_dialog(&format!("导出{title}"), &suggested, "csv", owner)
    else {
        return Ok(String::new()); // 用户取消
    };
    // Excel 认 UTF-8 BOM，否则中文会乱码。
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice(body.as_bytes());
    std::fs::write(&path, bytes).map_err(|e| format!("写文件失败: {e}"))?;
    Ok(path.to_string_lossy().to_string())
}

/// 批量把「姓名[,班级]」文本合并进班级名册（班级页的批量导入）。
#[tauri::command]
fn class_import(
    state: tauri::State<'_, AppState>,
    lines: String,
    default_class: Option<String>,
) -> Result<serde_json::Value, String> {
    let entries = classes::parse_roster_text(&lines, default_class.as_deref().unwrap_or(""));
    if entries.is_empty() {
        return Err("没有解析到任何学生（每行一个：姓名 或 姓名,班级）".into());
    }
    let path = state.root.clone();
    let mut book = state.classes.lock().unwrap_or_else(|p| p.into_inner());
    let added = book.merge_entries(&entries);
    book.save(&path).map_err(|e| e.to_string())?;
    tracing::info!("批量导入名单：解析 {} 条，新增 {added} 人", entries.len());
    Ok(serde_json::json!({ "parsed": entries.len(), "added": added }))
}

// ---------------------------------------------------------------------------
// 点名确认：学生选中 → 老师确认（或退回）
// ---------------------------------------------------------------------------

/// 待老师确认的点名选择（最近一场）。
#[tauri::command]
fn roll_pending(state: tauri::State<'_, AppState>) -> Result<serde_json::Value, String> {
    let sid = st(state.store.latest_roll_session())?.unwrap_or(0);
    let rows = st(state.store.roll_pending(sid))?;
    let roster = st(state.store.roll_roster(sid))?;
    let pending: Vec<serde_json::Value> = rows
        .iter()
        .map(|(seat, name, ts)| {
            let class = roster
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, c)| c.clone())
                .unwrap_or_default();
            serde_json::json!({
                "seat": seat,
                "name": name,
                "ts": ts,
                "class": class,
            })
        })
        .collect();
    Ok(serde_json::json!({ "sessionId": sid, "pending": pending }))
}

/// 确认某个座位的待确认选择（老师点确认 / 等待窗口的总开关 / 自动确认共用）。
pub(crate) fn confirm_roll_impl(
    store: &Store,
    registry: &Registry,
    roll: &Arc<Mutex<server::RollSession>>,
    seat: &str,
) -> Result<(String, bool), String> {
    let sid = st(store.latest_roll_session())?.unwrap_or(0);
    let pending = st(store.roll_pending(sid))?;
    let Some((_, name, _)) = pending.into_iter().find(|(s, _, _)| s == seat) else {
        return Err("这个座位没有待确认的选择".into());
    };
    let ok = st(store.try_claim(sid, &name, seat))?;
    let mode = roll.lock().unwrap_or_else(|p| p.into_inner()).mode;
    st(store.clear_roll_pending(sid, seat))?;

    if ok {
        let ev = Event::RollPicked {
            session_id: sid,
            name: name.clone(),
            mode,
            matched: true,
        };
        if let Err(e) = store.insert_event(seat, &ev) {
            tracing::warn!("写点名事件失败({seat}): {e}");
        }
        registry.send_to(
            seat,
            &TeacherMsg::Command {
                command: Command::ConfirmRollPick {
                    session_id: sid,
                    name: name.clone(),
                },
            },
        );
        tracing::info!("[{seat}] 点名「{name}」已确认");
    } else {
        // 名字被别的机器占住了：走原来的「代点被拒」流程。
        let roster = st(store.roll_roster(sid))?;
        let claimed = st(store.claimed_names(sid))?;
        let remaining: Vec<String> = roster
            .into_iter()
            .map(|(n, _)| n)
            .filter(|n| !claimed.contains(n))
            .collect();
        let reason = format!("「{name}」已被其他同学选走");
        if let Err(e) = store.insert_event(
            seat,
            &Event::RollConflict {
                session_id: sid,
                name: name.clone(),
                by_seat: seat.to_string(),
            },
        ) {
            tracing::warn!("写点名冲突事件失败({seat}): {e}");
        }
        registry.send_to(
            seat,
            &TeacherMsg::Command {
                command: Command::RollReject {
                    session_id: sid,
                    name: name.clone(),
                    reason,
                    remaining,
                },
            },
        );
        tracing::warn!("[{seat}] 点名「{name}」被拒：已被其他同学选走");
    }
    Ok((name, ok))
}

/// 老师确认某个座位的点名选择：占住名字 → 记 RollPicked → 通知学生端。
#[tauri::command]
fn confirm_roll(
    state: tauri::State<'_, AppState>,
    seat: String,
) -> Result<serde_json::Value, String> {
    let (name, ok) = confirm_roll_impl(&state.store, &state.registry, &state.roll, &seat)?;
    Ok(serde_json::json!({ "ok": ok, "name": name }))
}
/// 老师退回某个座位的点名选择（学生可重选）。
#[tauri::command]
fn reject_roll(
    state: tauri::State<'_, AppState>,
    seat: String,
    reason: Option<String>,
) -> Result<(), String> {
    let sid = st(state.store.latest_roll_session())?.unwrap_or(0);
    let pending = st(state.store.roll_pending(sid))?;
    let Some((_, name, _)) = pending.into_iter().find(|(s, _, _)| s == &seat) else {
        return Err("这个座位没有待确认的选择".into());
    };
    let reason = reason.unwrap_or_else(|| "老师未确认".to_string());
    st(state.store.clear_roll_pending(sid, &seat))?;
    state.registry.send_to(
        &seat,
        &TeacherMsg::Command {
            command: Command::RejectRollPick {
                session_id: sid,
                name: name.clone(),
                reason: reason.clone(),
            },
        },
    );
    tracing::info!("[{seat}] 点名「{name}」被退回：{reason}");
    Ok(())
}

#[tauri::command]
fn assign_name(
    state: tauri::State<'_, AppState>,
    seats: Vec<String>,
    name: Option<String>,
) -> Result<usize, String> {
    let msg = TeacherMsg::Command {
        command: Command::AssignName { name: name.clone() },
    };
    // 更正也要落到教师端的占用表，否则学生机还原后会把旧名字拿回来。
    let session = state.roll.lock().unwrap_or_else(|p| p.into_inner()).session_id;
    let mut ok = 0;
    for s in &seats {
        if session != 0 {
            if let Err(e) = state.store.set_claim_for_seat(session, s, name.as_deref()) {
                tracing::warn!("更正姓名落库失败({s}): {e}");
            }
        }
        if state.registry.send_to(s, &msg) {
            ok += 1;
        }
    }
    Ok(ok)
}

/// 冒泡式下课：把 61 台机器**分组**撒在 `window` 时间内，组内同时、组间随机。
///
/// 为什么不是"一台接一台 12 秒"：61 台 × 12 秒 = 12 分钟，走廊会堵；
/// 老师要的是"一分钟内分批走完" —— 所以这里按批次分组，批次起点均匀铺开
/// 再加随机抖动，同一批的机器**同时**收到全屏提示。
///
/// 界面「开始下课」与「定时任务」共用这一份逻辑（定时任务用配置文件里的参数）。
fn do_start_dismissal(
    registry: &Registry,
    seq: &AtomicU64,
    mode: DismissMode,
    window_secs: Option<u32>,
    batches: Option<u32>,
    countdown_secs: Option<u32>,
    reason: Option<String>,
    seats: Option<Vec<String>>,
) -> Result<Value, String> {
    let mut ids = match seats {
        Some(list) if !list.is_empty() => list,
        _ => registry.online_ids(),
    };
    if ids.is_empty() {
        return Err("当前没有在线座位".into());
    }
    shuffle(&mut ids);

    let session = seq.fetch_add(1, Ordering::SeqCst) + 1;
    let total = ids.len() as u32;
    let window_ms = u64::from(window_secs.unwrap_or(60).clamp(10, 600)) * 1000;
    let countdown_ms = u64::from(countdown_secs.unwrap_or(10).clamp(3, 120)) * 1000;
    // 批次不能多于机器数，也不能少于 1。
    let nb = batches.unwrap_or(6).clamp(1, total.max(1)) as u64;
    let slot = window_ms / nb;

    // 先算每台的偏移，再按偏移排序决定"第几位" —— 这样弹窗上的序号与实际顺序一致。
    let mut planned: Vec<(u64, String)> = ids
        .iter()
        .enumerate()
        .map(|(i, seat)| {
            let batch = (i as u64) % nb;
            // 组内同时：批次起点 + 半个槽位的抖动，避免每个批次严格等间距。
            let jitter = if slot > 0 { rand_below(slot / 2) } else { 0 };
            (batch * slot + jitter, seat.clone())
        })
        .collect();
    planned.sort_by_key(|(offset, _)| *offset);

    let mut queued = Vec::new();
    for (ordinal, (offset, seat)) in planned.iter().enumerate() {
        let plan = DismissPlan {
            session_id: session,
            ordinal: ordinal as u32,
            total,
            start_in_ms: *offset,
            interval_ms: 0, // 全部错峰由 start_in_ms 承担
            countdown_ms,
            mode,
            reason: reason.clone().unwrap_or_else(|| "下课".into()),
        }
        .normalized();
        let at_ms = plan.fire_delay_ms();
        if registry.send_to(
            seat,
            &TeacherMsg::Command {
                command: Command::StartDismissal { plan },
            },
        ) {
            queued.push(serde_json::json!({
                "seat": seat,
                "ordinal": ordinal + 1,
                "atMs": at_ms,
            }));
        }
    }

    let last_ms = window_ms + countdown_ms;
    tracing::info!(
        "下课场次 {session}：{}/{total} 台已排队，{nb} 批，约 {} 秒完成",
        queued.len(),
        last_ms / 1000
    );
    Ok(serde_json::json!({
        "sessionId": session,
        "total": total,
        "queued": queued.len(),
        "batches": nb,
        "windowSecs": window_ms / 1000,
        "countdownSecs": countdown_ms / 1000,
        "firstAtSecs": countdown_ms / 1000,
        "lastAtSecs": last_ms / 1000,
        "order": queued,
    }))
}


/// 冒泡式下课（界面入口）：所填参数同时写进教师端配置文件
/// （老师要求：下课关机/下课重启的内容要保存，下次对话框/定时任务沿用）。
#[tauri::command]
fn start_dismissal(
    state: tauri::State<'_, AppState>,
    mode: DismissMode,
    window_secs: Option<u32>,
    batches: Option<u32>,
    countdown_secs: Option<u32>,
    reason: Option<String>,
    seats: Option<Vec<String>>,
) -> Result<Value, String> {
    let win = window_secs.unwrap_or(60).clamp(10, 600);
    let bat = batches.unwrap_or(6).max(1);
    let cd = countdown_secs.unwrap_or(10).clamp(3, 120);
    let rs = reason.unwrap_or_else(|| "下课".into());
    let res = do_start_dismissal(
        &state.registry,
        &state.session_seq,
        mode,
        Some(win),
        Some(bat),
        Some(cd),
        Some(rs.clone()),
        seats,
    )?;
    if let Err(e) = edit_settings(&state.settings_gate, &state.root, |s| {
        let d = match mode {
            DismissMode::Shutdown => &mut s.dismiss.shutdown,
            DismissMode::Restart => &mut s.dismiss.restart,
        };
        d.window_secs = win;
        d.batches = bat;
        d.countdown_secs = cd;
        d.reason = rs;
    }) {
        tracing::warn!("保存下课默认参数失败: {e}");
    }
    Ok(res)
}
/// 无符号随机数（不需要密码学质量，只要不可预测且均匀）。
fn rand_below(n: u64) -> u64 {
    if n == 0 {
        return 0;
    }
    static SEED: AtomicU64 = AtomicU64::new(0);
    let mut s = SEED.load(Ordering::Relaxed);
    if s == 0 {
        s = store::now_ms() as u64 ^ 0x9E37_79B9_7F4A_7C15;
    }
    s ^= s >> 12;
    s ^= s << 25;
    s ^= s >> 27;
    let next = s.wrapping_mul(0x2545_F491_4F6C_DD1D);
    SEED.store(next, Ordering::Relaxed);
    next % n
}
#[tauri::command]
fn cancel_dismissal(state: tauri::State<'_, AppState>, session_id: u64) -> usize {
    state.registry.broadcast(&TeacherMsg::Command {
        command: Command::CancelDismissal { session_id },
    })
}
// ---------------------------------------------------------------------------
// 导出
// ---------------------------------------------------------------------------

/// 上机记录：点名占用的「座位 ↔ 姓名」，按 30 分钟分桶。
#[tauri::command]
fn attendance(
    state: tauri::State<'_, AppState>,
    hours: Option<f64>,
    limit: Option<i64>,
    seat: Option<String>,
    class_name: Option<String>,
) -> Result<Value, String> {
    let from = window_start(hours);
    // 机器（seat）与班级（class_name）都可选；两者同时给出取交集（AND），空 = 不过滤。
    let rows = st(state.store.attendance_filtered(
        from,
        limit.unwrap_or(500),
        seat.as_deref(),
        class_name.as_deref(),
    ))?;
    // 排查用：老师点筛选后究竟传进来什么、命中几条（写进 teach 日志）。
    tracing::info!(
        "上机记录查询：窗口 {}h，机器 {:?}，班级 {:?} → {} 条",
        hours.unwrap_or(24.0),
        seat.as_deref().unwrap_or(""),
        class_name.as_deref().unwrap_or(""),
        rows.len()
    );
    Ok(Value::Array(rows))
}

/// 上机记录筛选下拉的候选值：窗口内出现过的机器（座位）与班级。
#[tauri::command]
fn attendance_filters(
    state: tauri::State<'_, AppState>,
    hours: Option<f64>,
) -> Result<Value, String> {
    let from = window_start(hours);
    let (seats, classes) = st(state.store.attendance_filter_values(from))?;
    Ok(serde_json::json!({ "seats": seats, "classes": classes }))
}

/// 教师端本机设置（目前只有"绑定对外公布的 IP"）。
#[tauri::command]
fn get_settings(state: tauri::State<'_, AppState>) -> Value {
    let s = settings::load(&state.root);
    let ips: Vec<Value> = cladm_win::netinfo::list_adapters()
        .into_iter()
        .filter(|a| a.is_physical_candidate() && a.oper_up)
        .filter_map(|a| {
            cladm_win::netinfo::local_ipv4(a.if_index).map(|ip| {
                serde_json::json!({
                    "ip": ip.to_string(),
                    "name": a.alias,
                    "desc": a.description,
                    "wired": a.is_wired(),
                    "wireless": a.is_wireless(),
                })
            })
        })
        .collect();
    let lt = cladm_win::sys::local_time();
    let dm = |d: &settings::DismissDefaults| {
        serde_json::json!({
            "windowSecs": d.window_secs,
            "batches": d.batches,
            "countdownSecs": d.countdown_secs,
            "reason": d.reason,
        })
    };
    serde_json::json!({
        "advertiseIp": s.advertise_ip,
        "localIps": ips,
        "dismiss": {
            "shutdown": dm(&s.dismiss.shutdown),
            "restart": dm(&s.dismiss.restart),
        },
        "autoConfirmRoll": s.auto_confirm_roll,
        "timers": s.timers,
        "adguard": s.adguard,
        "now": format!("{:02}:{:02}", lt.hour, lt.minute),
        "weekday": lt.weekday,
    })
}

/// 设置绑定 IP。传空 = 不绑定（学端用回包源地址，多网卡自动适配）。
#[tauri::command]
fn apply_settings(
    state: tauri::State<'_, AppState>,
    advertise_ip: Option<String>,
) -> Result<Value, String> {
    let clean = advertise_ip
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(ip) = &clean {
        if ip.parse::<std::net::Ipv4Addr>().is_err() {
            return Err(format!("不是合法的 IPv4 地址：{ip}"));
        }
    }
    edit_settings(&state.settings_gate, &state.root, |s| {
        s.advertise_ip = clean.clone();
    })?;
    *state
        .advertise_ip
        .write()
        .unwrap_or_else(|p| p.into_inner()) = clean.clone();
    tracing::info!("教师端绑定 IP 改为：{:?}", clean);
    Ok(serde_json::json!({ "advertiseIp": clean }))
}

/// 数据库诊断：回答"数据明明在库里，界面为什么看不到"。
///
/// 一次返回：数据目录与库路径、教师端当前时间、24 小时窗口起点、
/// 事件总数与时间范围、以及按窗口过滤后的条数。
/// 界面「事件」页顶部会显示这条信息，排障时不用再开 SQLite 编辑器。
#[tauri::command]
fn db_diag(state: tauri::State<'_, AppState>, hours: Option<f64>) -> Result<Value, String> {
    let h = hours.unwrap_or(24.0).clamp(0.05, 24.0 * 400.0);
    let from = window_start(hours);
    let now = store::now_ms();
    let raw = st(state.store.raw_stats())?;
    Ok(serde_json::json!({
        "dataDir": state.root.to_string_lossy(),
        "now": now,
        "fromMs": from,
        "hours": h,
        "eventsTotal": raw["events"],
        "eventsMinTs": raw["eventsMinTs"],
        "eventsMaxTs": raw["eventsMaxTs"],
        "eventsInWindow": raw["eventsInWindow"],
        "browseTotal": raw["browse"],
        "seatsArchived": raw["seats"],
    }))
}

/// 导出 CSV：**弹保存对话框让老师选位置**，不再默认写到数据目录。
///
/// 返回选中的路径；用户取消返回空串（前端据此提示"已取消"，不报错）。
#[tauri::command]
fn export_csv(
    state: tauri::State<'_, AppState>,
    window: tauri::Window,
    kind: String,
    hours: Option<f64>,
    seat: Option<String>,
    class_name: Option<String>,
    category: Option<String>,
    level: Option<String>,
    hosts: Option<Vec<String>>,
    keyword: Option<String>,
) -> Result<String, String> {
    let from = window_start(hours);
    let (name, body) = match kind.as_str() {
        // 浏览导出跟随界面当前筛选：座位 / 多选域名（OR）/ 关键词
        "browse" => (
            "浏览记录",
            st(state.store.export_browse_csv_filtered(
                from,
                seat.as_deref(),
                hosts.as_deref().unwrap_or(&[]),
                keyword.as_deref(),
            ))?,
        ),
        // AdGuard DNS 审计导出跟随界面筛选：时间窗 / 关键词 / 已选域名
        "dns" => (
            "DNS 查询日志",
            st(state.store.export_dns_csv_filtered(
                from,
                keyword.as_deref(),
                hosts.as_deref().unwrap_or(&[]),
            ))?,
        ),
        // 事件导出跟随界面当前筛选：座位 / 类别 / 等级
        "events" => (
            "事件日志",
            st(state.store.export_events_csv_filtered(
                from,
                seat.as_deref(),
                category.as_deref(),
                level.as_deref(),
            ))?,
        ),
        // 上机记录导出跟随界面上的机器/班级筛选（班级列在 CSV 末尾）
        "attendance" => (
            "上机记录",
            st(state.store.export_attendance_csv_filtered(
                from,
                seat.as_deref(),
                class_name.as_deref(),
            ))?,
        ),
        other => return Err(format!("未知导出类型: {other}")),
    };

    // 建议文件名带本机日期时间（本地时区）：事件日志-20261219-011530.csv，一眼能看出是哪天的。
    let suggested = format!("{name}-{}.csv", store::fmt_stamp(store::now_ms()));
    let owner = window.hwnd().ok().map(|h| h.0 as isize);
    let Some(path) = cladm_win::shell::save_file_dialog(
        &format!("导出{name}"),
        &suggested,
        "csv",
        owner,
    ) else {
        return Ok(String::new()); // 用户取消
    };

    // Excel 认 UTF-8 BOM，否则中文会乱码 —— 这是老师最常踩的坑。
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice(body.as_bytes());
    std::fs::write(&path, bytes).map_err(|e| format!("写文件失败: {e}"))?;
    Ok(path.to_string_lossy().to_string())
}

/// 用默认浏览器打开一条浏览记录里的网址。
#[tauri::command]
fn open_url(url: String) -> Result<(), String> {
    cladm_win::shell::open_url(&url).map_err(|e| e.to_string())
}

/// 用时间做种子的 Fisher-Yates。教师端不需要密码学随机。
fn shuffle(items: &mut [String]) {
    let mut seed = store::now_ms() as u64 ^ 0x9E37_79B9_7F4A_7C15;
    let mut next = || {
        seed ^= seed >> 12;
        seed ^= seed << 25;
        seed ^= seed >> 27;
        seed.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };
    for i in (1..items.len()).rev() {
        let j = (next() % (i as u64 + 1)) as usize;
        items.swap(i, j);
    }
}

/// 无界面模式：起两个监听器，然后常驻。
fn run_headless(root: PathBuf) {
    let store = match Store::open(&root) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("无法打开数据库: {e}");
            return;
        }
    };
    let registry = Arc::new(Registry::new());
    let policy = Arc::new(Policy::load(&root));
    let ctx = Arc::new(server::Ctx {
        store,
        registry: registry.clone(),
        policy: policy.clone(),
        roll: Arc::new(Mutex::new(server::RollSession::default())),
        advertise_ip: Arc::new(std::sync::RwLock::new(settings::load(&root).advertise_ip)),
        auto_confirm: Arc::new(AtomicBool::new(settings::load(&root).auto_confirm_roll)),
    });

    // 端口全部靠协商：不占用任何固定端口，实际端口写进发现应答告诉学生端。
    let bound = ports::bind(ctx, &root);
    match (&bound.agent, &bound.discover) {
        (Some(a), Some(d)) => {
            println!("headless 就绪：学生端回传 TCP {a}，发现应答 UDP {d}")
        }
        _ => println!("headless 启动异常：{bound_errors:?}", bound_errors = bound.errors),
    }
    for e in &bound.errors {
        tracing::warn!("{e}");
    }
    tracing::info!(
        "无界面模式启动：学生端 {:?}，发现 {:?}，数据目录 {}",
        bound.agent,
        bound.discover,
        root.display()
    );

    // 常驻；Ctrl+C 结束。
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

/// 定时任务的执行目标：**白名单里的机器不执行**（免关机/免重启），其余在线机器全部执行。
///
/// * 白名单为空（未设置）→ 全部在线机器都执行（不排除任何一台）
/// * 白名单里有不在线的座位 → 忽略（只排除在线且在白名单里的）
/// * 结果为空（在线机器全在白名单里 / 根本没有在线机器）→ 调用方跳过本次，不会误关机
fn timer_targets(online: &[String], whitelist: &[String]) -> Vec<String> {
    let white: std::collections::HashSet<&str> = whitelist
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    online
        .iter()
        .filter(|seat| !white.contains(seat.trim()))
        .cloned()
        .collect()
}

/// 今天（ISO 周一=1 … 周日=7）要不要跑这个定时任务。
///
/// `days` 非空 → 只看 `days`（周一~周日任选）；空（旧配置）→ 兼容旧 `repeat`：
/// `weekdays` 只周一到周五，其余每天。
fn timer_runs_on(t: &settings::TimerTask, iso_day: u8) -> bool {
    if !t.days.is_empty() {
        return t.days.contains(&iso_day);
    }
    !(t.repeat == "weekdays" && (iso_day == 6 || iso_day == 7))
}

/// AdGuard DNS 审计的**后台自动同步**：教师端进程活着就按设置里的间隔从 AdGuard Home 拉查询日志，
/// 不要求「DNS 审计」页开着。每 5 秒看一次设置（settings::load 很轻）；到间隔就同步一次，
/// uid 去重后写 dns_queries；失败只记日志（同一错误不刷屏），下个间隔再试。
fn spawn_dns_autosync(root: PathBuf, store: Arc<crate::store::Store>) {
    let spawned = std::thread::Builder::new()
        .name("cladm-teach-dns-sync".into())
        .spawn(move || {
            let mut last_attempt: Option<std::time::Instant> = None;
            let mut last_err = String::new();
            loop {
                std::thread::sleep(std::time::Duration::from_secs(5));
                let a = settings::load(&root).adguard;
                if !a.auto_sync || a.url.trim().is_empty() {
                    last_attempt = None;
                    last_err.clear();
                    continue;
                }
                let due = last_attempt
                    .map(|t| t.elapsed() >= std::time::Duration::from_secs(a.sync_mins.max(1) as u64 * 60))
                    .unwrap_or(true);
                if !due {
                    continue;
                }
                last_attempt = Some(std::time::Instant::now());
                match adguard::fetch_queries(&a.url, &a.username, &a.password, a.limit) {
                    Ok(q) => {
                        let fetched = q.len();
                        let rows: Vec<(String, i64, String, String, String)> = q
                            .into_iter()
                            .map(|x| (x.uid, x.ts, x.client, x.domain, x.qtype))
                            .collect();
                        match store.insert_dns_queries(&rows) {
                            Ok(inserted) => {
                                tracing::info!(
                                    "AdGuard 后台自动同步：拉取 {fetched} 条，新增 {inserted} 条"
                                );
                                last_err.clear();
                            }
                            Err(e) => {
                                let msg = e.to_string();
                                if last_err != msg {
                                    tracing::warn!("AdGuard 后台自动同步写库失败: {msg}");
                                    last_err = msg;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        if last_err != e {
                            tracing::warn!("AdGuard 后台自动同步失败: {e}");
                            last_err = e;
                        }
                    }
                }
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("启动 AdGuard 后台自动同步线程失败: {e}");
    }
}

/// 定时任务线程：每 5 秒看一次本机时间，命中「已启用 + 时间一致 + 星期匹配」的任务：
/// * `shutdown` / `restart` → 按配置文件里该动作的下课参数发起冒泡式下课/重启；
/// * `rollcall` → 按所选班级（或学生手写）自动发起点名并弹出等待签到窗口。
/// 同一分钟内只触发一次（按 id + 当天日期时间记）。
fn spawn_timer_scheduler(
    root: PathBuf,
    store: Arc<crate::store::Store>,
    registry: Arc<Registry>,
    policy: Arc<Policy>,
    seq: Arc<AtomicU64>,
    timers: Arc<Mutex<Vec<settings::TimerTask>>>,
    roll: Arc<Mutex<server::RollSession>>,
    classes: Arc<Mutex<classes::ClassBook>>,
    app: tauri::AppHandle,
) {
    let spawned = std::thread::Builder::new()
        .name("cladm-teach-timers".into())
        .spawn(move || {
            let mut last_fired: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            loop {
                std::thread::sleep(std::time::Duration::from_secs(5));
                let lt = cladm_win::sys::local_time();
                let hm = format!("{:02}:{:02}", lt.hour, lt.minute);
                let day = format!("{:04}-{:02}-{:02}", lt.year, lt.month, lt.day);
                // Windows GetLocalTime：0=周日、1=周一 … 6=周六 → ISO：1=周一 … 7=周日
                let iso_day: u8 = if lt.weekday == 0 { 7 } else { lt.weekday as u8 };
                let tasks = timers.lock().unwrap_or_else(|p| p.into_inner()).clone();
                for t in tasks {
                    if !t.enabled || t.time != hm {
                        continue;
                    }
                    if !timer_runs_on(&t, iso_day) {
                        continue;
                    }
                    let key = format!("{day} {hm}");
                    if last_fired.get(&t.id).map(|v| v == &key).unwrap_or(false) {
                        continue;
                    }
                    last_fired.insert(t.id.clone(), key);
                    // 学生机白名单（座位号）= **不执行**的机器（免关机/免重启）；
                    // 其余在线机器全部执行；白名单留空 = 不排除，全部在线机器都执行。
                    let online = registry.online_ids();
                    let targets = timer_targets(&online, &t.seats);
                    if targets.is_empty() {
                        tracing::info!(
                            "定时任务 {}（{}）：没有可执行的在线座位（在线 {} 台，白名单排除 {} 台），跳过",
                            t.time,
                            t.mode,
                            online.len(),
                            online.len().saturating_sub(targets.len())
                        );
                        continue;
                    }

                    // ---- 定时「点名」：按班级名册取名单（手写模式不需要名单） ----
                    if t.mode == "script" {
                        let current = policy.get();
                        match current.scripts.iter().find(|s| s.id == t.script_id.trim()).cloned() {
                            Some(def) => {
                                let msg = TeacherMsg::Command {
                                    command: Command::RunScript {
                                        script_id: def.id.clone(),
                                    },
                                };
                                let sent = targets
                                    .iter()
                                    .filter(|seat| registry.send_to(seat, &msg))
                                    .count();
                                tracing::info!(
                                    "定时脚本 {}：{}（{}）已下发 {}/{} 台（策略 r{}）",
                                    t.time,
                                    def.name,
                                    def.id,
                                    sent,
                                    targets.len(),
                                    current.rev
                                );
                            }
                            None => tracing::warn!(
                                "定时脚本 {}：找不到脚本 id「{}」（可能未保存/已删除），跳过",
                                t.time,
                                t.script_id
                            ),
                        }
                        continue;
                    }
                    if t.mode == "rollcall" {
                        let roll_mode = if t.roll_mode == "typed" {
                            RollMode::Typed
                        } else {
                            RollMode::Pick
                        };
                        let class_name = t.roll_class.trim().to_string();
                        let names: Vec<String> = if class_name.is_empty() {
                            Vec::new()
                        } else {
                            classes
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .find(&class_name)
                                .map(|c| c.names.clone())
                                .unwrap_or_default()
                        };
                        if !matches!(roll_mode, RollMode::Typed) && names.is_empty() {
                            tracing::warn!(
                                "定时点名 {}：班级「{}」不存在或名单为空，跳过",
                                t.time,
                                if class_name.is_empty() { "（未选）" } else { class_name.as_str() }
                            );
                            continue;
                        }
                        match start_rollcall_core(
                            &store,
                            &registry,
                            &roll,
                            &seq,
                            names,
                            roll_mode,
                            if class_name.is_empty() { None } else { Some(class_name.clone()) },
                            Some(targets),
                        ) {
                            Ok(v) => {
                                tracing::info!(
                                    "定时点名 {}（班级 {} / {}）已发起：场次 {}，下发 {} 台",
                                    t.time,
                                    if class_name.is_empty() { "无" } else { class_name.as_str() },
                                    if matches!(roll_mode, RollMode::Typed) { "学生手写" } else { "从名单选择" },
                                    v["session"],
                                    v["sent"]
                                );
                                show_roll_wait_window(&app);
                            }
                            Err(e) => tracing::warn!("定时点名 {} 失败: {e}", t.time),
                        }
                        continue;
                    }

                    let s = settings::load(&root);
                    let (mode, d) = match t.mode.as_str() {
                        "restart" => (DismissMode::Restart, &s.dismiss.restart),
                        _ => (DismissMode::Shutdown, &s.dismiss.shutdown),
                    };
                    let reason = if t.reason.trim().is_empty() {
                        d.reason.clone()
                    } else {
                        t.reason.clone()
                    };
                    match do_start_dismissal(
                        &registry,
                        &seq,
                        mode,
                        Some(d.window_secs),
                        Some(d.batches),
                        Some(d.countdown_secs),
                        Some(reason),
                        // 白名单外的在线座位（白名单为空时 = 全部在线座位）
                        Some(targets),
                    ) {
                        Ok(v) => tracing::info!(
                            "定时任务 {}（{}）已执行：{} 台已排队",
                            t.time,
                            t.mode,
                            v["queued"]
                        ),
                        Err(e) => tracing::warn!("定时任务 {}（{}）执行失败: {e}", t.time, t.mode),
                    }
                }
                // 历史记录只保留当天的（每天换 key 自然重新触发）。
                last_fired.retain(|_, v| v.starts_with(&day));
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("启动定时任务线程失败: {e}");
    }
}

fn has_flag(name: &str) -> bool {
    std::env::args().skip(1).any(|a| a == name)
}

/// 防火墙规则的显示名（安装与卸载用同一个前缀）。
const FIREWALL_RULE_NAME: &str = "cladm-teach 入站";

/// 建托盘图标与菜单。返回是否建成（决定要不要拦关闭事件）。
///
/// 菜单两项：**显示主窗口**、**退出**。左键单击托盘图标 = 显示窗口，
/// 右键（或系统默认）弹菜单。
fn setup_tray(app: &tauri::App) -> bool {
    use tauri::menu::{MenuBuilder, MenuItemBuilder};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    fn show_main(app: &tauri::AppHandle) {
        if let Some(w) = app.get_webview_window("main") {
            let _ = w.show();
            let _ = w.unminimize();
            let _ = w.set_focus();
        }
    }

    let built = (|| -> tauri::Result<()> {
        let show = MenuItemBuilder::with_id("show", "显示主窗口").build(app)?;
        let quit = MenuItemBuilder::with_id("quit", "退出 cladm 教师端").build(app)?;
        let menu = MenuBuilder::new(app).items(&[&show, &quit]).build()?;

        let mut builder = TrayIconBuilder::with_id("cladm-teach-tray")
            .tooltip("cladm 教师端（后台收数据中）")
            .menu(&menu)
            .show_menu_on_left_click(false)
            .on_menu_event(|app, event| match event.id().as_ref() {
                "show" => show_main(app),
                "quit" => {
                    tracing::info!("托盘菜单：退出");
                    app.exit(0);
                }
                _ => {}
            })
            .on_tray_icon_event(|tray, event| {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = event
                {
                    show_main(tray.app_handle());
                }
            });

        // 托盘必须有图标；取窗口默认图标，取不到就不建托盘（宁可没有静默模式，
        // 也不要建一个看不见也点不到的托盘）。
        match app.default_window_icon().cloned() {
            Some(icon) => {
                builder = builder.icon(icon);
            }
            None => {
                tracing::warn!("拿不到窗口图标，不建托盘（教师端将无法缩到托盘运行）");
                return Ok(());
            }
        }

        builder.build(app)?;
        Ok(())
    })();

    match built {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("建托盘失败（{e}），教师端将无法缩到托盘运行");
            false
        }
    }
}

/// 安装期由 Inno 以管理员身份调用：按**程序**放行入站 TCP/UDP。
///
/// 为什么按程序：三个端口都是协商的，按端口写规则下次启动就失效。
fn install_firewall() -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    cladm_win::firewall::allow_program_inbound(&FIREWALL_RULE_NAME, &exe.to_string_lossy())?;
    println!("已按程序放行入站：{}", exe.display());
    println!("  规则名：{FIREWALL_RULE_NAME} TCP / UDP");
    Ok(())
}

fn uninstall_firewall() -> anyhow::Result<()> {
    cladm_win::firewall::remove_program_rules(FIREWALL_RULE_NAME)?;
    println!("已清除防火墙规则：{FIREWALL_RULE_NAME}");
    Ok(())
}

/// 关掉 WebView2 自带的右键菜单与开发者工具（宿主层功能，JS 的 preventDefault 无效）。
fn harden_webview(w: &tauri::WebviewWindow) {
    let _ = w.with_webview(|wv| {
        let controller = wv.controller();
        let core = match unsafe { controller.CoreWebView2() } {
            Ok(c) => c,
            Err(_) => return,
        };
        let settings = match unsafe { core.Settings() } {
            Ok(s) => s,
            Err(_) => return,
        };
        let _ = unsafe { settings.SetAreDefaultContextMenusEnabled(false) };
        let _ = unsafe { settings.SetAreDevToolsEnabled(false) };
    });
}
fn main() {
    let root = data_dir();
    let _ = std::fs::create_dir_all(&root);
    cladm_win::logging::init_logging(root.join("logs"), "teach", true, false, "info");
    tracing::info!(
        "cladm-teach 启动（build_ts={}，exe={}）",
        env!("CLADM_TEACH_BUILD_TS"),
        std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    );

    // 安装/卸载期的防火墙操作（由 Inno 以管理员身份调用），不启动任何服务。
    if has_flag("--install-firewall") {
        if let Err(e) = install_firewall() {
            eprintln!("防火墙放行失败：{e}");
            std::process::exit(1);
        }
        return;
    }
    if has_flag("--uninstall-firewall") {
        if let Err(e) = uninstall_firewall() {
            eprintln!("清除防火墙规则失败：{e}");
            std::process::exit(1);
        }
        return;
    }

    // 无界面模式：只跑采集与下发，不开窗口。
    //
    // 这样做的两个理由：
    // 1. 采集服务本来就该能独立运行（机房里可以让它常驻，界面按需开）；
    // 2. 排障时能纯用 curl 验证端口，不必先排查 WebView2。
    if has_flag("--headless") {
        run_headless(root);
        return;
    }

    // 先做启动自检：WebView2 缺失或缓存目录不可写时，给它一句能看懂的话，
    // 而不是让 Tauri 在事件循环里 panic。
    if let Err(e) = cladm_win::sys::check_webview_ready() {
        tracing::error!("{e}");
        eprintln!("无法启动界面：{e}");
        return;
    }

    let store = match Store::open(&root) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("无法打开教师端数据库: {e}");
            return;
        }
    };
    let registry = Arc::new(Registry::new());
    let policy = Arc::new(Policy::load(&root));

    let setup_root = root.clone();
    let setup_store = store.clone();
    let setup_registry = registry.clone();
    let setup_policy = policy.clone();

    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            seats,
            stats,
            events,
            browse_log,
            top_hosts,
            top_browse_idf,
            browse_downweight,
            browse_undo_downweight,
            browse_reset_downweights,
            get_adguard,
            save_adguard,
            adguard_test,
            adguard_sync,
            adguard_log,
            adguard_idf,
            get_config,
            apply_config,
            get_scripts,
            save_scripts,
            run_script,
            auto_netcfg_cidr,
            send_command,
            start_rollcall,
            stop_rollcall,
            rollcall_report,
            export_rollcall,
            roll_pending,
            confirm_roll,
            reject_roll,
            roll_wait_state,
            confirm_all_roll,
            reroll_unfinished,
            set_roll_auto_confirm,
            hide_roll_wait,
            open_roll_wait,
            end_rollcall,
            rollwait_diag,
            seat_names,
            clear_names,
            save_timers,
            classes_list,
            class_names,
            class_save,
            class_delete,
            class_import,
            assign_name,
            start_dismissal,
            cancel_dismissal,
            export_csv,
            open_url,
            attendance,
            attendance_filters,
            get_settings,
            apply_settings,
            forget_seat,
            db_diag
        ])
        .setup(move |app| {
            let boot_settings = settings::load(&setup_root);
            // 重启后场次号从库里已有的最大值续上，避免撞旧场次（见 next_seq）。
            let boot_latest = setup_store
                .latest_roll_session()
                .ok()
                .flatten()
                .unwrap_or(0);
            let session_seq = Arc::new(AtomicU64::new(boot_latest));
            let auto_confirm = Arc::new(AtomicBool::new(boot_settings.auto_confirm_roll));
            let timers = Arc::new(Mutex::new(boot_settings.timers.clone()));
            // 界面命令与服务器共用同一份点名场次状态。
            let roll = Arc::new(Mutex::new(server::RollSession::default()));
            // 绑定 IP：Ctx 与 AppState 共用同一把锁，界面改了立即生效。
            let ctx_advertise = Arc::new(std::sync::RwLock::new(
                boot_settings.advertise_ip.clone(),
            ));
            let ctx = Arc::new(server::Ctx {
                store: setup_store.clone(),
                registry: setup_registry.clone(),
                policy: setup_policy.clone(),
                roll: roll.clone(),
                advertise_ip: ctx_advertise.clone(),
                auto_confirm: auto_confirm.clone(),
            });

            let mut status = ListenerStatus::default();
            // 三个端口全部协商：不写死任何固定端口。
            let bound = ports::bind(ctx, &setup_root);
            status.agent_port = bound.agent;
            status.discover_port = bound.discover;
            for e in &bound.errors {
                tracing::warn!("{e}");
            }
            tracing::info!(
                "教师端已启动：学生端回传 {:?}，发现应答 {:?}，数据目录 {}",
                bound.agent,
                bound.discover,
                setup_root.display()
            );

            let classes_arc = Arc::new(Mutex::new(classes::ClassBook::load(&setup_root)));
            app.manage(AppState {
                root: setup_root.clone(),
                store: setup_store.clone(),
                registry: setup_registry.clone(),
                policy: setup_policy.clone(),
                listeners: Mutex::new(status),
                session_seq: session_seq.clone(),
                roll: roll.clone(),
                advertise_ip: ctx_advertise,
                classes: classes_arc.clone(),
                settings_gate: Arc::new(Mutex::new(())),
                auto_confirm,
                timers: timers.clone(),
            });

            // 定时任务：每 5 秒看一次本机时间，到点按配置文件里的参数发起下课/重启/点名。
            spawn_timer_scheduler(
                setup_root.clone(),
                setup_store.clone(),
                setup_registry.clone(),
                setup_policy.clone(),
                session_seq,
                timers,
                roll,
                classes_arc,
                app.handle().clone(),
            );
            // AdGuard DNS 审计后台自动同步（设置里勾了 auto_sync 且填了地址才真正联网）。
            spawn_dns_autosync(setup_root.clone(), setup_store.clone());

            // 把窗口拉起来（配置里 visible=true 时也会自动显示，这里只确保焦点）。
            if let Some(w) = app.get_webview_window("main") {
                harden_webview(&w);
                let _ = w.set_focus();
            }

            // 等待签到窗口：setup 是主线程上建窗的安全时机 —— 先预建（隐藏），
            // 点名时只需 show（避免在命令处理里建窗触发 WebView2 重入死锁）。
            match build_roll_wait_window(app.handle()) {
                Ok(w) => harden_webview(&w),
                Err(e) => tracing::warn!("预创建等待签到窗口失败: {e}"),
            }

            // 托盘：静默运行时教师端缩在托盘里继续收数据。
            // 托盘建不起来时**不能**拦关闭事件 —— 否则窗口关了就没法再打开。
            let tray_ok = setup_tray(app);
            if tray_ok {
                if let Some(w) = app.get_webview_window("main") {
                    let w2 = w.clone();
                    w.on_window_event(move |event| {
                        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                            // 点关闭 = 缩到托盘，不是退出。真正退出走托盘菜单。
                            api.prevent_close();
                            let _ = w2.hide();
                        }
                    });
                }
                if has_flag("--tray") {
                    if let Some(w) = app.get_webview_window("main") {
                        let _ = w.hide();
                        tracing::info!("以托盘模式启动（--tray）：窗口隐藏，后台继续收数据");
                    }
                }
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("启动教师端失败");
}

#[cfg(test)]
mod roll_confirm_tests {
    use super::*;

    /// 确认的核心逻辑：占名、清 pending、记 RollPicked；再确认同座位应报错。
    #[test]
    fn confirm_impl_claims_and_clears_pending() {
        let dir = std::env::temp_dir().join(format!("cladm-rct-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(&dir).unwrap());
        let registry = Arc::new(Registry::new());
        let roll = Arc::new(Mutex::new(server::RollSession::default()));
        store.start_roll_session(5).unwrap();
        store
            .set_roll_roster(5, &[("张三".to_string(), "".to_string())])
            .unwrap();
        store.set_roll_pending(5, "03", "张三").unwrap();

        let (name, ok) = confirm_roll_impl(&store, &registry, &roll, "03").unwrap();
        assert!(ok, "没被占的名字应占成功");
        assert_eq!(name, "张三");
        assert!(
            store.roll_pending(5).unwrap().is_empty(),
            "确认后要清掉待确认"
        );
        assert_eq!(store.claim_of(5, "03").unwrap().as_deref(), Some("张三"));

        let err = confirm_roll_impl(&store, &registry, &roll, "03").unwrap_err();
        assert!(err.contains("没有待确认"), "再确认应报没有待确认: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 重启后首场点名不能撞上库里旧场次（否则 latest_roll_session 指向旧场次）。
    #[test]
    fn next_seq_never_collides_with_existing_sessions() {
        let seq = AtomicU64::new(0);
        assert_eq!(next_seq(&seq, 5), 6);
        assert_eq!(next_seq(&seq, 5), 7);
        assert_eq!(next_seq(&seq, 10), 11);
        assert_eq!(next_seq(&seq, 0), 12);
    }

    #[test]
    fn unfinished_seats_is_online_minus_pending_and_signed() {
        let online: Vec<String> = ["st01", "st02", "st03", "st04", "st05"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        // st01 已签到（signed）；st02 选中待确认（pending）；st04 不在线但在 pending 里（离线也要排除）
        let pending = vec![
            ("st02".to_string(), "张三".to_string(), 1i64),
            ("st04".to_string(), "李四".to_string(), 2i64),
        ];
        let signed = vec![("王五".to_string(), "st01".to_string(), 3i64)];
        assert_eq!(
            unfinished_seats(&online, &pending, &signed),
            vec!["st03".to_string(), "st05".to_string()],
            "未点名机器 = 在线 −（待确认 ∪ 已签到）；已签到/待确认的不能重弹"
        );
        // 全部有结果 → 没有可重弹目标
        let all_signed: Vec<(String, String, i64)> = online
            .iter()
            .map(|s| ("某人".to_string(), s.clone(), 0i64))
            .collect();
        assert!(unfinished_seats(&online, &[], &all_signed).is_empty());
        // 没有在线座位 → 空
        assert!(unfinished_seats(&[], &pending, &signed).is_empty());
    }
}
