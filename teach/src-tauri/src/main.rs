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

mod classes;
mod policy;
mod settings;
mod ports;
mod registry;
mod server;
mod store;

use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};

use cladm_proto::{
    AgentConfig, Command, DismissMode, DismissPlan, Event, RollMode, TeacherMsg,
};
use serde_json::Value;
use tauri::Manager;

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
    session_seq: AtomicU64,
    /// 当前点名场次（与 server::Ctx 共享同一份，拒绝代点时要用）。
    roll: Arc<Mutex<server::RollSession>>,
    /// 与 Ctx 共享：改绑定 IP 立即生效，不用重启。
    advertise_ip: Arc<std::sync::RwLock<Option<String>>>,
    /// 班级名册：点名时直接选班级，不用每次手打一列名字。
    classes: Arc<Mutex<classes::ClassBook>>,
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
    hours: Option<f64>,
    limit: Option<i64>,
) -> Result<Value, String> {
    let from = window_start(hours);
    let rows = st(state.store.query_events(
        seat.as_deref(),
        category.as_deref(),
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
    keyword: Option<String>,
    hours: Option<f64>,
    limit: Option<i64>,
) -> Result<Value, String> {
    let from = window_start(hours);
    let rows = st(state.store.query_browse(
        seat.as_deref(),
        host.as_deref(),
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

#[tauri::command]
fn start_rollcall(
    state: tauri::State<'_, AppState>,
    names: Vec<String>,
    mode: RollMode,
    class_name: Option<String>,
) -> Result<serde_json::Value, String> {
    let session = state.session_seq.fetch_add(1, Ordering::SeqCst) + 1;
    // 记下本场名单：拒绝代点时要用它算"剩余可选"。
    {
        let mut roll = state.roll.lock().unwrap_or_else(|p| p.into_inner());
        roll.session_id = session;
        roll.names = names.clone();
        roll.mode = mode;
    }
    // 登记场次（= 新的一次上机），并让所有学生端清空上一次锁定的姓名。
    if let Err(e) = state.store.start_roll_session(session) {
        tracing::warn!("登记点名场次失败: {e}");
    }
    // 记下应到名单（姓名 + 班级）：点名结束后要能导出「已签到 / 未签到」。
    let class_name = class_name.unwrap_or_default().trim().to_string();
    let roster: Vec<(String, String)> = names
        .iter()
        .map(|n| (n.clone(), class_name.clone()))
        .collect();
    if let Err(e) = state.store.set_roll_roster(session, &roster) {
        tracing::warn!("记录点名应到名单失败: {e}");
    }
    let cleared = state.registry.broadcast(&TeacherMsg::Command {
        command: Command::ClearName,
    });
    tracing::info!("新的一次上机：已通知 {cleared} 台清空旧姓名");

    let sent = state.registry.broadcast(&TeacherMsg::Command {
        command: Command::StartRollCall {
            session_id: session,
            names,
            mode,
        },
    });
    if sent == 0 {
        // 老师点了"发起点名"却毫无反应，绝大多数情况就是这里：
        // 一台在线的学生机都没有。必须说清楚，否则会以为功能没做。
        tracing::warn!("点名场次 {session} 已发起，但没有在线学生机收到（0 台）");
    } else {
        tracing::info!("点名场次 {session} 已下发到 {sent} 台");
    }
    Ok(serde_json::json!({ "session": session, "sent": sent }))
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
fn stop_rollcall(state: tauri::State<'_, AppState>, session_id: u64) -> Result<usize, String> {    Ok(state.registry.broadcast(&TeacherMsg::Command {
        command: Command::StopRollCall { session_id },
    }))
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

/// 老师确认某个座位的点名选择：占住名字 → 记 RollPicked → 通知学生端。
#[tauri::command]
fn confirm_roll(
    state: tauri::State<'_, AppState>,
    seat: String,
) -> Result<serde_json::Value, String> {
    let sid = st(state.store.latest_roll_session())?.unwrap_or(0);
    let pending = st(state.store.roll_pending(sid))?;
    let Some((_, name, _)) = pending.into_iter().find(|(s, _, _)| s == &seat) else {
        return Err("这个座位没有待确认的选择".into());
    };
    let ok = st(state.store.try_claim(sid, &name, &seat))?;
    let mode = state.roll.lock().unwrap_or_else(|p| p.into_inner()).mode;
    st(state.store.clear_roll_pending(sid, &seat))?;

    if ok {
        let ev = Event::RollPicked {
            session_id: sid,
            name: name.clone(),
            mode,
            matched: true,
        };
        if let Err(e) = state.store.insert_event(&seat, &ev) {
            tracing::warn!("写点名事件失败({seat}): {e}");
        }
        state.registry.send_to(
            &seat,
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
        let roster = st(state.store.roll_roster(sid))?;
        let claimed = st(state.store.claimed_names(sid))?;
        let remaining: Vec<String> = roster
            .into_iter()
            .map(|(n, _)| n)
            .filter(|n| !claimed.contains(n))
            .collect();
        let reason = format!("「{name}」已被其他同学选走");
        if let Err(e) = state.store.insert_event(
            &seat,
            &Event::RollConflict {
                session_id: sid,
                name: name.clone(),
                by_seat: seat.clone(),
            },
        ) {
            tracing::warn!("写点名冲突事件失败({seat}): {e}");
        }
        state.registry.send_to(
            &seat,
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
    let mut ids = match seats {
        Some(list) if !list.is_empty() => list,
        _ => state.registry.online_ids(),
    };
    if ids.is_empty() {
        return Err("当前没有在线座位".into());
    }
    shuffle(&mut ids);

    let session = state.session_seq.fetch_add(1, Ordering::SeqCst) + 1;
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
        if state.registry.send_to(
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
) -> Result<Value, String> {
    let from = window_start(hours);
    let rows = st(state.store.attendance(from, limit.unwrap_or(500)))?;
    Ok(Value::Array(rows))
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
    serde_json::json!({ "advertiseIp": s.advertise_ip, "localIps": ips })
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
    settings::save(&state.root, &settings::TeacherSettings { advertise_ip: clean.clone() })
        .map_err(|e| e.to_string())?;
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
) -> Result<String, String> {
    let from = window_start(hours);
    let (name, body) = match kind.as_str() {
        "browse" => ("浏览记录", st(state.store.export_browse_csv(from))?),
        "events" => ("事件日志", st(state.store.export_events_csv(from))?),
        "attendance" => ("上机记录", st(state.store.export_attendance_csv(from))?),
        other => return Err(format!("未知导出类型: {other}")),
    };

    // 建议文件名带日期，老师一眼能看出是哪天的。
    let stamp = store::now_ms();
    let suggested = format!("{name}-{stamp}.csv");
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
            get_config,
            apply_config,
            send_command,
            start_rollcall,
            stop_rollcall,
            rollcall_report,
            export_rollcall,
            roll_pending,
            confirm_roll,
            reject_roll,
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
            get_settings,
            apply_settings,
            forget_seat,
            db_diag
        ])
        .setup(move |app| {
            // 界面命令与服务器共用同一份点名场次状态。
            let roll = Arc::new(Mutex::new(server::RollSession::default()));
            // 绑定 IP：Ctx 与 AppState 共用同一把锁，界面改了立即生效。
            let ctx_advertise = Arc::new(std::sync::RwLock::new(
                settings::load(&setup_root).advertise_ip,
            ));
            let ctx = Arc::new(server::Ctx {
                store: setup_store.clone(),
                registry: setup_registry.clone(),
                policy: setup_policy.clone(),
                roll: roll.clone(),
                advertise_ip: ctx_advertise.clone(),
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

            app.manage(AppState {
                root: setup_root.clone(),
                store: setup_store.clone(),
                registry: setup_registry.clone(),
                policy: setup_policy.clone(),
                listeners: Mutex::new(status),
                session_seq: AtomicU64::new(0),
                roll,
                advertise_ip: ctx_advertise,
                classes: Arc::new(Mutex::new(classes::ClassBook::load(&setup_root))),
            });

            // 把窗口拉起来（配置里 visible=true 时也会自动显示，这里只确保焦点）。
            if let Some(w) = app.get_webview_window("main") {
                harden_webview(&w);
                let _ = w.set_focus();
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
