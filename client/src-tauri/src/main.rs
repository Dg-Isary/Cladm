//! 学生端窗口层（`cladm-client`）。
//!
//! 两个窗口，位置都是老师指定的：
//!
//! * **`desktop`** —— 挂到壁纸层（WorkerW），屏幕**右上角**，在图标下面、
//!   壁纸上面；按 Win+D 不会被隐藏。显示机号、姓名、IP、连接状态，
//!   以及教师端下发的文字提示。
//! * **`taskbar`** —— 贴在任务栏**托盘左侧**，与任务栏同高。Win11 的任务栏是
//!   XAML 合成，第三方窗口无法成为它的真子窗口，所以这里做的是"贴边停靠 +
//!   持续跟随"：任务栏一动，这个条就重新对齐。
//!
//! 两者都不抢焦点、不进 Alt+Tab；点名和下课各自有独立窗口。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bridge;

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use cladm_proto::ipc::ClientToService;
use cladm_proto::roster::{Roster, ROLE_OVERLAY};
use cladm_proto::RollMode;
use tauri::Manager;

/// 桌面层信息板尺寸（右上角）。
/// 加高/加宽一点：常驻提示栏要占满下部空白区域（20px 字体、多行向上滚动）。
const DESKTOP_W: i32 = 320;
const DESKTOP_H: i32 = 230;
/// 距屏幕右/上边缘的留白。
const DESKTOP_MARGIN: i32 = 18;

/// 任务栏停靠条尺寸。
/// 机号 + 姓名（按实际宽度，不拉伸）+ 常驻提示横幅（固定 200px）+ 状态点。
const TASKBAR_W: i32 = 340;
const TASKBAR_MARGIN_RIGHT: i32 = 12;

fn arg_value(name: &str) -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == name {
            return args.next();
        }
        if let Some(v) = a.strip_prefix(&format!("{name}=")) {
            return Some(v.to_string());
        }
    }
    None
}

fn programdata_cladm() -> PathBuf {
    std::env::var("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(r"C:\ProgramData"))
        .join("cladm")
}

/// 解析数据目录。
///
/// 必须和安装脚本一致：装的时候用 `D:\cladm-data`，那 `-exit` 就必须找到同一个目录，
/// 否则标记写到别处，运行中的实例根本看不到（这就是"命令退出失败"的原因）。
fn data_dir() -> PathBuf {
    if let Some(v) = arg_value("--data-dir") {
        return PathBuf::from(v);
    }
    // 顺序必须与安装脚本/服务默认值一致：D 盘、E 盘、ProgramData。
    // 判断依据是**实际存在**（跟着真正装到的位置走），不是"有哪个盘就用哪个"。
    let candidates = [
        PathBuf::from(r"D:\cladm-data"),
        PathBuf::from(r"E:\cladm-data"),
        programdata_cladm(),
    ];
    for c in &candidates {
        if c.join("roster.json").exists()
            || c.join("config.json").exists()
            || c.join("overlay.off").exists()
        {
            return c.clone();
        }
    }
    // 都没找到（首装、还没跑过 --install）：用与服务一致的默认位置，
    // 优先固定盘 —— 不要只看 `D:\` 存不存在（光驱/虚拟盘也会有根目录）。
    cladm_win::sys::preferred_data_root()
}

/// 界面进程是否已经在跑。
///
/// **必须排除当前进程**：`-resume` 自己就叫 `cladm-client.exe`，
/// 不排除就会命中自己，判定"已经在运行"从而不去拉起 ——
/// 用户看到的就是"敲了 -resume 但界面还是不出现"。
fn overlay_running(dir: &std::path::Path) -> bool {
    // 有名册时看随机名副本（它和当前进程不同名，天然不会误判）。
    if let Some(r) = Roster::load(dir) {
        if let Some(e) = r.entry(ROLE_OVERLAY) {
            return cladm_win::watchdog::peer_running(e);
        }
    }
    let me = std::process::id();
    cladm_win::process::find_by_exe("cladm-client.exe")
        .into_iter()
        .any(|p| p.pid != me)
}

/// 悬浮条晚加载时补一次当前状态（座位、策略、姓名）。
///
/// 为什么需要：服务在管道连上的一瞬间就推送 Config，而 WebView 页面那时
/// 还没执行到 `listen("overlay")` —— 事件丢掉后，悬浮条会一直显示 `--`。
/// 窗口加载完后主动问一次这里。
#[tauri::command]
fn overlay_state(app: tauri::AppHandle) -> Option<serde_json::Value> {
    // try_state：拿不到就返回 None —— 绝不像 state() 那样 panic 把界面打死。
    let b = app.try_state::<Arc<bridge::Bridge>>()?;
    let mut snap = b.overlay_snapshot()?;
    // 只有真的收到过姓名才带上，避免把"没收到"误当成"明确清除"。
    if let (Some(name), Some(obj)) = (b.name_snapshot(), snap.as_object_mut()) {
        obj.insert("name".into(), serde_json::json!(name));
    }
    // 信息条文字外观：教师端策略下发（联上服务后会更新这份快照）。
    if let (Some(ap), Some(obj)) = (b.appearance_snapshot(), snap.as_object_mut()) {
        obj.insert("appearance".into(), ap);
    }
    Some(snap)
}

/// 点名窗口加载完后问一次当前场次，避免错过启动时的事件。
#[tauri::command]
fn rollcall_state(app: tauri::AppHandle) -> Option<serde_json::Value> {
    let b = app.try_state::<Arc<bridge::Bridge>>()?;
    b.pending_rollcall().map(|(session_id, mode, names)| {
        serde_json::json!({ "sessionId": session_id, "names": names, "mode": mode })
    })
}

/// 学生提交了姓名（点选或手写）。
#[tauri::command]
fn pick_name(app: tauri::AppHandle, session_id: u64, name: String) -> Result<(), String> {
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err("姓名不能为空".into());
    }
    // try_state：界面还没就绪时给出明确错误，而不是 panic。
    let Some(b) = app.try_state::<Arc<bridge::Bridge>>() else {
        return Err("界面尚未就绪，请稍后重试".into());
    };
    let (mode, matched) = match b.pending_rollcall() {
        Some((id, mode, names)) if id == session_id => {
            let matched = mode == RollMode::Pick || names.iter().any(|n| n == &name);
            (mode, matched)
        }
        _ => (RollMode::Pick, true),
    };
    // 只是"选中"：要等老师在教师端确认。界面保持打开，学生还可以再点一次取消。
    b.send(&ClientToService::RollSelect {
        session_id,
        name,
        mode,
        matched,
    });
    Ok(())
}

/// 学生在老师确认前再点一次：取消这次选择。
#[tauri::command]
fn unpick_name(app: tauri::AppHandle, session_id: u64) -> Result<(), String> {
    let Some(b) = app.try_state::<Arc<bridge::Bridge>>() else {
        return Err("界面尚未就绪".into());
    };
    b.send(&ClientToService::RollUnselect { session_id });
    Ok(())
}

/// 点名手写板：把画布上的笔画交给 Windows 内置手写识别，返回候选字。
///
/// `strokes`：每个笔画是一串 `[x, y]`（画布坐标，像素）。
#[tauri::command]
fn ink_recognize(strokes: Vec<Vec<[f32; 2]>>) -> Result<Vec<String>, String> {
    let strokes: Vec<Vec<(f32, f32)>> = strokes
        .into_iter()
        .map(|s| s.into_iter().map(|p| (p[0], p[1])).collect())
        .collect();
    cladm_win::ink::recognize(&strokes).map_err(|e| e.to_string())
}

/// 学生关掉了弹窗但没选 —— 这是一条"没点到"的线索，要上报。
#[tauri::command]
fn dismiss_rollcall(app: tauri::AppHandle, session_id: u64) -> Result<(), String> {
    let Some(b) = app.try_state::<Arc<bridge::Bridge>>() else {
        return Err("界面尚未就绪".into());
    };
    b.send(&ClientToService::RollDismiss { session_id });
    b.clear_pending_rollcall();
    if let Some(w) = app.get_webview_window("rollcall") {
        let _ = w.hide();
    }
    Ok(())
}

/// 老师已确认：学生端点名窗口自动退出（界面侧兜底；bridge 里 1.5s 后也会隐藏）。
#[tauri::command]
fn hide_rollcall_window(app: tauri::AppHandle) -> Result<(), String> {
    if let Some(w) = app.get_webview_window("rollcall") {
        w.hide().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 下课窗口晚于事件就绪时问一次当前状态。
#[tauri::command]
fn dismissal_state(app: tauri::AppHandle) -> Option<bridge::DismissalInfo> {
    let b = app.try_state::<Arc<bridge::Bridge>>()?;
    b.pending_dismissal()
}

/// 加入三进程互锁：本进程负责把 keymon / watch 拉回来。
fn start_interlock(dir: PathBuf) {
    let Some(roster) = Roster::load(&dir) else {
        tracing::info!("没有互锁名册，本进程不参与互锁（等待服务生成）");
        return;
    };
    if !roster.is_complete() {
        tracing::warn!("互锁名册不完整，本进程不参与互锁");
        return;
    }
    let stop = Arc::new(AtomicBool::new(false));
    std::thread::Builder::new()
        .name("cladm-mesh-overlay".into())
        .spawn(move || {
            cladm_win::watchdog::run_mesh(roster, ROLE_OVERLAY.to_string(), dir, stop);
        })
        .ok();
}

// ---------------------------------------------------------------------------
// 配置模式（手动双击时）用的命令
// ---------------------------------------------------------------------------

fn seat_id_of(cfg: &cladm_proto::AgentConfig) -> String {
    cfg.seat_id_override
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            std::env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".to_string())
        })
}

#[tauri::command]
fn cfg_state() -> serde_json::Value {
    let dir = data_dir();
    let cfg = read_local_config(&dir);
    serde_json::json!({
        "seatId": seat_id_of(&cfg),
        "dataDir": dir.to_string_lossy(),
        "configPath": dir.join("config.json").to_string_lossy(),
        "teacherAddr": cfg.teacher_addr,
        "managed": std::env::args().any(|a| a == "--role"),
    })
}

/// 广播发现教师端，返回所有应答。
#[tauri::command]
fn cfg_discover() -> Vec<String> {
    cladm_win::discover::find_once_verbose(Duration::from_millis(1500)).1
}

/// 测试能否连上教师端（不给地址就先自动发现）。
#[tauri::command]
fn cfg_test(addr: Option<String>) -> Result<String, String> {
    use std::net::{TcpStream, ToSocketAddrs};

    let target = match addr {
        Some(a) if !a.trim().is_empty() => a.trim().to_string(),
        _ => cladm_win::discover::find_once_verbose(Duration::from_millis(1500))
            .0
            .ok_or_else(|| "没有发现教师端应答".to_string())?,
    };
    let addrs: Vec<_> = target
        .to_socket_addrs()
        .map_err(|e| format!("地址解析失败 {target}: {e}"))?
        .collect();
    for a in addrs {
        if TcpStream::connect_timeout(&a, Duration::from_secs(3)).is_ok() {
            return Ok(format!("连接成功：{a}"));
        }
    }
    Err(format!("连不上 {target}（教师端没起，或不在同一网段）"))
}

#[tauri::command]
fn cfg_save(teacher_addr: Option<String>) -> Result<String, String> {
    let dir = data_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut cfg = read_local_config(&dir);
    cfg.teacher_addr = teacher_addr.and_then(|a| {
        let t = a.trim().to_string();
        if t.is_empty() {
            None
        } else {
            Some(t)
        }
    });
    let cfg = cfg.normalized();
    let path = dir.join("config.json");
    let body = serde_json::to_vec_pretty(&cfg).map_err(|e| e.to_string())?;
    std::fs::write(&path, body).map_err(|e| e.to_string())?;
    Ok(path.to_string_lossy().to_string())
}

#[tauri::command]
fn cfg_service() -> String {
    match cladm_win::service::query_state() {
        Ok(s) => format!("cladm-studentd 服务状态：{s:?}"),
        Err(e) => format!(
            "无法查询服务状态：{e}\n可能尚未安装。以管理员身份运行：\n  cladm-studentd.exe --install"
        ),
    }
}

/// 关掉 WebView2 自带的右键菜单与开发者工具。
///
/// 为什么 JS 挡不住：那个菜单是 WebView2 **宿主层**的功能（刷新/另存为/检查），
/// 不是页面里的 `contextmenu` 事件产物，页面里 `preventDefault()` 对它无效。
/// 必须通过 COM 设置 `AreDefaultContextMenusEnabled = false`。
fn harden_webview(w: &tauri::WebviewWindow) {
    let _ = w.with_webview(|wv| {
        let controller = wv.controller();
        // SAFETY: controller 由 Tauri 持有且此刻有效；只做设置读取与写入。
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
/// 找到同目录下的服务程序。
fn service_exe() -> Result<std::path::PathBuf, String> {
    let dir = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .parent()
        .map(|p| p.to_path_buf())
        .ok_or_else(|| "拿不到程序目录".to_string())?;
    let exe = dir.join("cladm-studentd.exe");
    if !exe.exists() {
        return Err(format!(
            "找不到 cladm-studentd.exe（应与本程序在同一目录：{}）",
            dir.display()
        ));
    }
    Ok(exe)
}

/// 以管理员身份安装/修复服务（弹 UAC）。
#[tauri::command]
fn cfg_service_install() -> Result<String, String> {
    let exe = service_exe()?;
    let dir = data_dir();
    let args = format!("--install --data-dir \"{}\"", dir.display());
    cladm_win::sys::run_elevated(&exe.to_string_lossy(), &args).map_err(|e| e.to_string())?;
    Ok("已发起提权安装，请在 UAC 提示里点「是」。装好后回到这里点「启动服务」。".into())
}

/// 以管理员身份启动服务（弹 UAC）。
#[tauri::command]
fn cfg_service_start() -> Result<String, String> {
    let exe = service_exe()?;
    cladm_win::sys::run_elevated(&exe.to_string_lossy(), "--start").map_err(|e| e.to_string())?;
    Ok("已发起提权启动，请在 UAC 提示里点「是」。几秒后悬浮条与任务栏条应出现。".into())
}

/// 打开数据目录（不提权）。
#[tauri::command]
fn cfg_open_data_dir() -> Result<String, String> {
    let dir = data_dir();
    cladm_win::sys::open_folder(&dir.to_string_lossy()).map_err(|e| e.to_string())?;
    Ok(dir.to_string_lossy().to_string())
}

/// 往数据目录的 logs 里追加一条诊断。
///
/// 为什么需要：真机上"界面起不来/闪一下就没了"时，窗口已经没了，
/// 只能靠文件日志事后查原因（logs 目录 ACL 上是学生可写的）。
fn diag(dir: &std::path::Path, what: &str) {
    use std::io::Write;
    let logs = dir.join("logs");
    let _ = std::fs::create_dir_all(&logs);
    let line = format!(
        "{} pid={} {}\n",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0),
        std::process::id(),
        what
    );
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs.join("client-diag.log"))
    {
        let _ = f.write_all(line.as_bytes());
    }
}

/// 诊断日志目录（启动时设一次，供 bridge 等没有 dir 的地方写日志）。
static DIAG_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// 不带目录的诊断写入（给 bridge / panic hook 用）。
pub fn diag_global(what: &str) {
    if let Some(dir) = DIAG_DIR.get() {
        diag(dir, what);
    }
}

/// 命令行开关：是否要求关闭/恢复界面。
///
/// `cladm-client.exe -exit`   → 关闭界面（并阻止服务与互锁把它拉回来）
/// `cladm-client.exe -resume` → 恢复界面
///
/// 用参数而不是 UI：界面本身是给学生看的，不该有"关掉监控"的按钮。
fn exit_request() -> Option<bool> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |name: &str| args.iter().any(|a| a == name);
    if has("-exit") || has("--exit") {
        Some(true)
    } else if has("-resume") || has("--resume") {
        Some(false)
    } else {
        None
    }
}

fn main() {
    let dir = data_dir();
    let _ = std::fs::create_dir_all(&dir);
    cladm_win::logging::init_logging(dir.join("logs"), "client", false, false, "warn");

    // 命令行关闭/恢复：不初始化 Tauri，也不弹任何窗口。
    if let Some(off) = exit_request() {
        let dir = data_dir();
        if off {
            if let Err(e) = cladm_win::sys::set_overlay_disabled(&dir, true) {
                eprintln!("写关闭标记失败（{}）：{e}", dir.display());
            }
            // 光立标记不够 —— 必须把已经在跑的进程结束掉。
            let mut killed = cladm_win::process::kill_by_exe("cladm-client.exe");
            // 互锁用的是随机名副本，名字在名册里。
            if let Some(r) = Roster::load(&dir) {
                if let Some(e) = r.entry(ROLE_OVERLAY) {
                    killed.extend(cladm_win::process::kill_by_exe(&e.file_name));
                }
            }
            killed.sort_unstable();
            killed.dedup();
            println!("已关闭界面（**临时**）。");
            println!("  数据目录：{}", dir.display());
            println!("  标记文件：{}", cladm_win::sys::overlay_flag(&dir).display());
            if killed.is_empty() {
                println!("  结束进程：无（可能本来就没在运行）");
            } else {
                println!("  结束进程：{}", killed.len());
                for pid in &killed {
                    println!("    pid {pid}");
                }
            }
            println!();
            println!("这是临时开关：**重启电脑后界面会自动恢复**。");
            println!("要立刻恢复：cladm-client.exe -resume");
            println!("要长期关闭监控：在安装目录放 cladm.stop（那是另一回事）。");
        } else {
            match cladm_win::sys::set_overlay_disabled(&dir, false) {
                Ok(()) => {
                    println!("已清除关闭标记（{}）。", dir.display());
                    // 顺手清掉全局停止标记：能跑 -resume 说明就是要恢复。
                    let _ = cladm_win::sys::set_stop_all(&dir, false);

                    // **主动拉起**，不要只打印"几秒内会被拉起"。
                    //
                    // 互锁和服务确实会周期性检查，但它们可能正在退避
                    // （尤其是 -exit 之后 overlay 连续起不来那段时间），
                    // 用户敲完 -resume 看不到窗口，只会认为"恢复不了"。
                    if overlay_running(&dir) {
                        println!("界面已经在运行，无需重复启动。");
                    } else {
                        match std::env::current_exe() {
                            Ok(exe) => {
                                let args = format!(
                                    "--role overlay --data-dir \"{}\"",
                                    dir.display()
                                );
                                match cladm_win::process::spawn_detached(
                                    &exe.to_string_lossy(),
                                    &args,
                                ) {
                                    Ok(_) => println!("界面已重新启动。"),
                                    Err(e) => {
                                        println!("启动界面失败（{e}）。");
                                        println!("  标记已清除，服务或互锁稍后也会把它拉起来；");
                                        println!("  若仍看不到，重启一次电脑。");
                                    }
                                }
                            }
                            Err(e) => println!("拿不到自身路径（{e}），请重启电脑。"),
                        }
                    }
                }
                Err(e) => eprintln!("清除标记失败：{e}"),
            }
        }
        return;
    }

    let _ = DIAG_DIR.set(dir.clone());
    diag(&dir, &format!("启动 args={:?}", std::env::args().skip(1).collect::<Vec<_>>()));

    // 崩溃也要留痕：否则真机上"界面闪退"什么都查不到。
    std::panic::set_hook(Box::new(|info| {
        diag_global(&format!("PANIC: {info}"));
    }));

    // 紧急停止：安装目录里有 cladm.stop 就直接不启动（注意：**不清除**它 ——
    // 只有服务正常启动才会清；管理员放标记就是要全部停掉）。
    if cladm_win::sys::kill_switch_present() {
        diag(&dir, "退出：存在紧急停止标记 cladm.stop");
        return;
    }

    // 被 `-exit` 关闭期间，即使是服务/互锁误拉也不启动（防止绕过标记）。
    if std::env::args().any(|a| a == "--role") && cladm_win::sys::overlay_disabled(&dir) {
        diag(&dir, "退出：存在 -exit 标记，不启动");
        eprintln!(
            "界面已被 -exit 关闭。恢复：cladm-client.exe -resume（或删除 overlay.off）"
        );
        return;
    }

    // 配置界面**只给管理员**：学生双击本程序不该看到任何窗口。
    // 平时两个悬浮条由服务带 `--role` 拉起，不走这条路径。
    // （学生如果有管理员权限，那是权限模型的边界，见文档"已知限制"。）
    if !std::env::args().any(|a| a == "--role") && !cladm_win::process::is_elevated() {
        diag(&dir, "退出：非管理员双击，不显示配置界面");
        eprintln!("cladm 学生端已在运行（右上信息板 + 任务栏条）。");
        eprintln!("配置界面需要管理员权限：右键 cladm-client.exe → 以管理员身份运行。");
        return;
    }

    // WebView2 缺失或缓存目录不可写时干净退出，而不是在事件循环里 panic。
    if let Err(e) = cladm_win::sys::check_webview_ready() {
        diag(&dir, &format!("退出：WebView2 不可用：{e}"));
        tracing::error!("{e}");
        return;
    }

    let setup_dir = dir.clone();
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            overlay_state,
            rollcall_state,
            pick_name,
            unpick_name,
            ink_recognize,
            dismiss_rollcall,
            hide_rollcall_window,
            dismissal_state,
            cfg_state,
            cfg_discover,
            cfg_test,
            cfg_save,
            cfg_service,
            cfg_service_install,
            cfg_service_start,
            cfg_open_data_dir,
        ])
        .setup(move |app| {
            let handle = app.handle().clone();
            let bridge = bridge::Bridge::start(handle);

            // **必须注册**：所有命令（rollcall_state / pick_name / overlay_state …）
            // 都用 `app.state::<Arc<Bridge>>()` 取它。少了这一行，任何一次调用都会
            // panic "state() called before manage()"，客户端启动几秒后就崩，
            // 然后被服务/互锁反复拉起 —— 表现为"不停启动死掉"、悬浮条显示 `--`。
            app.manage(bridge.clone());

            // 有 `--role` 说明是服务拉起的后台态（静默，不弹任何窗口）；
            // 没有则是管理员手动打开配置界面（非管理员在 main 里就被挡掉了）。
            let managed = std::env::args().any(|a| a == "--role");
            if managed {
                start_interlock(setup_dir.clone());
            } else {
                if let Some(w) = app.get_webview_window("config") {
                    let _ = w.show();
                    let _ = w.set_focus();
                }
                tracing::info!("以配置模式启动（管理员，未带 --role）");
            }

            // 两个悬浮条**常驻**：不管谁启动本程序都摆好（策略里的开关已作废）。
            // --- 桌面层信息板：右上角 ---
            if let Some(w) = app.get_webview_window("desktop") {
                match w.hwnd() {
                    Ok(h) => {
                        let scale = w.scale_factor().unwrap_or(1.0) as f32;
                        match cladm_win::desktop::place_desktop(
                            h.0 as isize,
                            DESKTOP_W,
                            DESKTOP_H,
                            DESKTOP_MARGIN,
                            scale,
                        ) {
                            Ok(()) => tracing::info!("桌面信息板已贴到桌面层（右上角）"),
                            Err(e) => {
                                // 挂不上壁纸层是常态（Windows 的 DPI 限制），
                                // 但 place_desktop 已经按物理像素把窗口摆好了、也设了穿透，
                                // 这里**不要再定位一次** —— 之前这里用未缩放的逻辑宽度重设位置，
                                // 结果窗口溢出屏幕右边缘（实测 3536+429 > 3840）。
                                tracing::warn!("未能挂到壁纸层（{e}），按普通窗口显示");
                            }
                        }
                    }
                    Err(e) => tracing::warn!("拿不到桌面层窗口句柄: {e}"),
                }
            }

            // --- 任务栏停靠条 ---
            if let Some(w) = app.get_webview_window("taskbar") {
                match w.hwnd() {
                    Ok(h) => {
                        let scale = w.scale_factor().unwrap_or(1.0) as f32;
                        let ok = cladm_win::desktop::dock_to_taskbar(
                            h.0 as isize,
                            TASKBAR_W,
                            TASKBAR_MARGIN_RIGHT,
                            scale,
                        );
                        tracing::info!("任务栏停靠: {ok}");
                    }
                    Err(e) => tracing::warn!("拿不到任务栏窗口句柄: {e}"),
                }
            }

            // 任务栏会移动（改分辨率、改停靠边、自动隐藏），定期重新对齐；同时轮询整机重启警告标记。
            {
                let handle = app.handle().clone();
                let flag_dir = setup_dir.clone();
                std::thread::Builder::new()
                    .name("cladm-taskbar-sync".into())
                    .spawn(move || {
                        let mut tick: u32 = 0;
                        // 已显示过的警告内容（kind|seconds|reason），同一条只弹一次。
                        let mut shown_notice: Option<String> = None;
                        loop {
                            // 500ms 一轮为了及时接到卸载/断网的整机重启警告；对齐/退出检查仍 2 秒一次。
                            std::thread::sleep(Duration::from_millis(500));
                            tick = tick.wrapping_add(1);

                            // 整机重启警告（卸载学生端时由 --uninstall 写 control/reboot-notice；
                            // 服务可能已停，所以走文件而不依赖 IPC）。复用下课全屏窗。
                            let notice = cladm_win::sys::read_reboot_notice(&flag_dir);
                            match &notice {
                                Some(n) => {
                                    let key = format!("{}|{}|{}", n.kind, n.seconds, n.reason);
                                    if shown_notice.as_deref() != Some(key.as_str()) {
                                        if let Some(b) =
                                            handle.try_state::<Arc<crate::bridge::Bridge>>()
                                        {
                                            b.show_reboot_notice(&n.kind, n.seconds, &n.reason);
                                            tracing::info!(
                                                "显示整机重启警告：kind={}，{} 秒后重启（{}）",
                                                n.kind,
                                                n.seconds,
                                                n.reason
                                            );
                                        }
                                        shown_notice = Some(key);
                                    }
                                }
                                None => shown_notice = None,
                            }
                            if tick % 4 != 0 {
                                continue;
                            }

                            if let Some(w) = handle.get_webview_window("taskbar") {
                                if let Ok(h) = w.hwnd() {
                                    let scale = w.scale_factor().unwrap_or(1.0) as f32;
                                    let _ = cladm_win::desktop::dock_to_taskbar(
                                        h.0 as isize,
                                        TASKBAR_W,
                                        TASKBAR_MARGIN_RIGHT,
                                        scale,
                                    );
                                }
                            }
                            // 信息板也要跟着走：改分辨率、插拔显示器后它会跑到屏幕外。
                            if let Some(w) = handle.get_webview_window("desktop") {
                                if let Ok(h) = w.hwnd() {
                                    let scale = w.scale_factor().unwrap_or(1.0) as f32;
                                    let _ = cladm_win::desktop::reposition_desktop(
                                        h.0 as isize,
                                        DESKTOP_W,
                                        DESKTOP_H,
                                        DESKTOP_MARGIN,
                                        scale,
                                    );
                                }
                            }

                            // `-exit` 立了标记就自行退出（服务与互锁不会再拉起）。
                            if cladm_win::sys::overlay_disabled(&flag_dir) {
                                diag(&flag_dir, "退出：收到 -exit 标记");
                                tracing::info!("收到关闭标记，界面退出");
                                std::process::exit(0);
                            }
                            if cladm_win::sys::stop_all_requested(&flag_dir) {
                                diag(&flag_dir, "退出：收到全局停止标记");
                                std::process::exit(0);
                            }
                            if cladm_win::sys::kill_switch_present() {
                                diag(&flag_dir, "退出：检测到紧急停止标记 cladm.stop");
                                std::process::exit(0);
                            }
                        }
                    })
                    .ok();
            }


            // 关掉 WebView2 的宿主级右键菜单（页面里的 preventDefault 拦不住它）
            for label in ["config", "desktop", "taskbar", "rollcall", "dismissal"] {
                if let Some(w) = app.get_webview_window(label) {
                    harden_webview(&w);
                }
            }

            // 下课全屏窗不许关：Alt+F4 / 关闭按钮都拦掉。
            // 真正的关机由服务执行，这里只保证提示不会被随手点掉。
            if let Some(dw) = app.get_webview_window("dismissal") {
                let dw2 = dw.clone();
                let _ = dw2.set_always_on_top(true);
                dw.on_window_event(move |event| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();
                    }
                });
            }

            // 点名窗全屏覆盖，不许关：Alt+F4 / 关闭按钮都拦掉。
            if let Some(rw) = app.get_webview_window("rollcall") {
                let _ = rw.set_always_on_top(true);
                rw.on_window_event(move |event| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();
                    }
                });
            }

            // 注意：`app.manage(bridge)` 已经提到 setup 开头。
            // 放在这里（setup 末尾）会导致 setup 期间的命令调用 panic
            // "state() called before manage()"；而且重复 manage 同一类型也会 panic。
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("启动 Tauri 应用失败");
}

fn read_local_config(dir: &PathBuf) -> cladm_proto::AgentConfig {
    let p = dir.join("config.json");
    std::fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str::<cladm_proto::AgentConfig>(&s).ok())
        .unwrap_or_default()
        .normalized()
}
