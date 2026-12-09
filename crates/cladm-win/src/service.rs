//! Windows 服务注册、控制分发与安装/卸载。
//!
//! 服务以 LOCAL SYSTEM 运行，因此学生无法在任务管理器里结束核心逻辑，
//! 也拿不到 session 0 的令牌。界面部分由服务借用户令牌在用户会话里拉起。

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::System::RemoteDesktop::WTSSESSION_NOTIFICATION;
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, CloseServiceHandle, ControlService, CreateServiceW, DeleteService,
    OpenSCManagerW, OpenServiceW, QueryServiceStatus, RegisterServiceCtrlHandlerExW,
    SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW, SERVICE_ACCEPT_PRESHUTDOWN,
    SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS,
    SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION, SERVICE_CONTROL_CONTINUE,
    SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_PAUSE, SERVICE_CONTROL_POWEREVENT,
    SERVICE_CONTROL_PRESHUTDOWN, SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN,
    SERVICE_CONTROL_STOP, SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_RUNNING,
    SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE,
    SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
    SC_MANAGER_ALL_ACCESS,
};

/// 服务内部名（`sc.exe` 与注册表里看到的）。
pub const SERVICE_NAME: &str = "cladm-studentd";
/// 服务显示名。
pub const SERVICE_DISPLAY_NAME: &str = "cladm 学生机守护";

/// SCM 发来的控制事件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServiceEvent {
    Start(Vec<String>),
    Stop,
    Shutdown,
    Preshutdown,
    Interrogate,
    SessionChange { reason: u32, session_id: u32 },
    PowerEvent { event: u32 },
    Pause,
    Continue,
    Other(u32),
}

static STATUS_HANDLE: AtomicIsize = AtomicIsize::new(0);
static EVENT_TX: OnceLock<Mutex<Option<Sender<ServiceEvent>>>> = OnceLock::new();
static STOP_FLAG: AtomicBool = AtomicBool::new(false);
static CHECKPOINT: AtomicU32 = AtomicU32::new(1);

fn tx_slot() -> &'static Mutex<Option<Sender<ServiceEvent>>> {
    EVENT_TX.get_or_init(|| Mutex::new(None))
}

fn emit(ev: ServiceEvent) {
    if let Ok(guard) = tx_slot().lock() {
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(ev);
        }
    }
}

fn status_handle() -> Option<SERVICE_STATUS_HANDLE> {
    let v = STATUS_HANDLE.load(Ordering::Relaxed);
    if v == 0 {
        None
    } else {
        Some(SERVICE_STATUS_HANDLE(v as *mut c_void))
    }
}

/// 更新服务状态。
fn report(state: SERVICE_STATUS_CURRENT_STATE, accepted: u32, hint_ms: u32) {
    let Some(h) = status_handle() else { return };
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: accepted,
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: CHECKPOINT.fetch_add(1, Ordering::Relaxed),
        dwWaitHint: hint_ms,
    };
    if let Err(e) = unsafe { SetServiceStatus(h, &status) } {
        tracing::warn!("SetServiceStatus 失败: {e}");
    }
}

fn accepted_controls() -> u32 {
    SERVICE_ACCEPT_STOP
        | SERVICE_ACCEPT_SHUTDOWN
        | SERVICE_ACCEPT_PRESHUTDOWN
        | SERVICE_ACCEPT_SESSIONCHANGE
}

unsafe extern "system" fn ctl_handler(
    ctrl: u32,
    event_type: u32,
    event_data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    match ctrl {
        SERVICE_CONTROL_STOP => {
            report(SERVICE_STOP_PENDING, 0, 30_000);
            STOP_FLAG.store(true, Ordering::SeqCst);
            emit(ServiceEvent::Stop);
        }
        SERVICE_CONTROL_SHUTDOWN => {
            STOP_FLAG.store(true, Ordering::SeqCst);
            emit(ServiceEvent::Shutdown);
        }
        SERVICE_CONTROL_PRESHUTDOWN => {
            STOP_FLAG.store(true, Ordering::SeqCst);
            emit(ServiceEvent::Preshutdown);
        }
        SERVICE_CONTROL_INTERROGATE => emit(ServiceEvent::Interrogate),
        SERVICE_CONTROL_SESSIONCHANGE => {
            let mut session_id = 0u32;
            if !event_data.is_null() {
                session_id = (*(event_data as *const WTSSESSION_NOTIFICATION)).dwSessionId;
            }
            emit(ServiceEvent::SessionChange {
                reason: event_type,
                session_id,
            });
        }
        SERVICE_CONTROL_POWEREVENT => emit(ServiceEvent::PowerEvent { event: event_type }),
        SERVICE_CONTROL_PAUSE => emit(ServiceEvent::Pause),
        SERVICE_CONTROL_CONTINUE => emit(ServiceEvent::Continue),
        other => emit(ServiceEvent::Other(other)),
    }
    0
}

type BodyFn = Box<dyn Fn(Receiver<ServiceEvent>) + Send + Sync>;

fn body_slot() -> &'static Mutex<Option<BodyFn>> {
    static SLOT: OnceLock<Mutex<Option<BodyFn>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// 注册服务业务体。必须在 `run` 之前调用。
pub fn set_body(f: impl Fn(Receiver<ServiceEvent>) + Send + Sync + 'static) {
    *body_slot().lock().unwrap() = Some(Box::new(f));
}

fn take_body() -> Option<BodyFn> {
    body_slot().lock().unwrap().take()
}

/// 服务主函数：由 SCM 在独立线程里调用。
unsafe extern "system" fn service_main(argc: u32, argv: *mut PWSTR) {
    let name = crate::to_wide(SERVICE_NAME);
    let handle = match RegisterServiceCtrlHandlerExW(
        PCWSTR(name.as_ptr()),
        Some(ctl_handler),
        Some(std::ptr::null()),
    ) {
        Ok(h) => h,
        Err(e) => {
            tracing::error!("RegisterServiceCtrlHandlerExW 失败: {e}");
            return;
        }
    };
    STATUS_HANDLE.store(handle.0 as isize, Ordering::SeqCst);
    report(SERVICE_START_PENDING, 0, 10_000);

    // SCM 把 binPath 之后的参数切分出来传进来。
    let mut args = Vec::new();
    for i in 1..argc as usize {
        let p = *argv.add(i);
        args.push(crate::read_pwstr(p));
    }

    let (tx, rx) = channel();
    if let Ok(mut slot) = tx_slot().lock() {
        *slot = Some(tx);
    }
    report(SERVICE_RUNNING, accepted_controls(), 0);
    emit(ServiceEvent::Start(args));

    match take_body() {
        Some(body) => body(rx),
        None => {
            while !STOP_FLAG.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }

    report(SERVICE_STOPPED, 0, 0);
}

/// 尝试以服务身份启动。
///
/// `Ok(true)`：已被 SCM 接管并正常退出。
/// `Ok(false)`：当前不是由 SCM 启动（交互式运行），调用方可以走前台模式。
pub fn run() -> Result<bool> {
    let name = crate::to_wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_ptr() as *mut u16),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR::null(),
            lpServiceProc: None,
        },
    ];
    match unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } {
        Ok(()) => Ok(true),
        Err(e) => {
            // ERROR_FAILED_SERVICE_CONTROLLER_CONNECT = 1063
            if (e.code().0 as u32 & 0xFFFF) == 1063 {
                Ok(false)
            } else {
                Err(anyhow::anyhow!("StartServiceCtrlDispatcherW 失败: {e}"))
            }
        }
    }
}

/// 停止信号是否已置位（业务线程轮询用）。
pub fn stop_requested() -> bool {
    STOP_FLAG.load(Ordering::SeqCst)
}

// ---------------------------------------------------------------------------
// 安装 / 卸载
// ---------------------------------------------------------------------------

/// 安装服务：自动启动、带描述。已存在时先删除再重建，保证二进制路径最新。
pub fn install(exe_path: &str, description: &str) -> Result<()> {
    let name = crate::to_wide(SERVICE_NAME);
    let display = crate::to_wide(SERVICE_DISPLAY_NAME);
    let exe = crate::to_wide(&format!("\"{exe_path}\""));
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS)
            .context("打开服务管理器失败（需要管理员权限）")?;

        // 幂等：已存在则先停掉并删除。
        if let Ok(existing) = OpenServiceW(scm, PCWSTR(name.as_ptr()), SERVICE_ALL_ACCESS) {
            let _ = ControlService(existing, SERVICE_CONTROL_STOP, &mut SERVICE_STATUS::default());
            let _ = DeleteService(existing);
            let _ = CloseServiceHandle(existing);
            std::thread::sleep(Duration::from_millis(300));
        }

        let svc = CreateServiceW(
            scm,
            PCWSTR(name.as_ptr()),
            PCWSTR(display.as_ptr()),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            PCWSTR(exe.as_ptr()),
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
        )
        .context("CreateServiceW 失败")?;

        let desc = crate::to_wide(description);
        let sd = SERVICE_DESCRIPTIONW {
            lpDescription: PWSTR(desc.as_ptr() as *mut u16),
        };
        let _ = ChangeServiceConfig2W(
            svc,
            SERVICE_CONFIG_DESCRIPTION,
            Some(&sd as *const _ as *const c_void),
        );

        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
    }
    tracing::info!("服务已安装: {SERVICE_NAME}");
    Ok(())
}

/// 卸载服务。
pub fn uninstall() -> Result<()> {
    let name = crate::to_wide(SERVICE_NAME);
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS)
            .context("打开服务管理器失败（需要管理员权限）")?;
        let svc = OpenServiceW(scm, PCWSTR(name.as_ptr()), SERVICE_ALL_ACCESS)
            .context("打开服务失败（可能未安装）")?;
        let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut SERVICE_STATUS::default());
        let r = DeleteService(svc);
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
        r.context("DeleteService 失败")?;
    }
    tracing::info!("服务已卸载: {SERVICE_NAME}");
    Ok(())
}

/// 启动服务。
pub fn start() -> Result<()> {
    let name = crate::to_wide(SERVICE_NAME);
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS)
            .context("打开服务管理器失败（需要管理员权限）")?;
        let svc = OpenServiceW(scm, PCWSTR(name.as_ptr()), SERVICE_ALL_ACCESS)
            .context("打开服务失败（可能未安装）")?;
        let r = StartServiceW(svc, None);
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
        match r {
            Ok(()) => Ok(()),
            // ERROR_SERVICE_ALREADY_RUNNING(1056)
            Err(e) if (e.code().0 as u32 & 0xFFFF) == 1056 => Ok(()),
            Err(e) => Err(anyhow::anyhow!("启动服务失败: {e}")),
        }
    }
}

/// 停止服务。
pub fn stop() -> Result<()> {
    let name = crate::to_wide(SERVICE_NAME);
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS)
            .context("打开服务管理器失败（需要管理员权限）")?;
        let svc = OpenServiceW(scm, PCWSTR(name.as_ptr()), SERVICE_ALL_ACCESS)
            .context("打开服务失败（可能未安装）")?;
        let mut st = SERVICE_STATUS::default();
        let r = ControlService(svc, SERVICE_CONTROL_STOP, &mut st);
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
        r.context("停止服务失败")?;
    }
    Ok(())
}

/// 查询服务当前状态码：1=STOPPED, 2=START_PENDING, 3=STOP_PENDING, 4=RUNNING。
pub fn query_state() -> Result<u32> {
    let name = crate::to_wide(SERVICE_NAME);
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS)?;
        let svc = OpenServiceW(scm, PCWSTR(name.as_ptr()), SERVICE_ALL_ACCESS)?;
        let mut status = SERVICE_STATUS::default();
        let r = QueryServiceStatus(svc, &mut status);
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
        r?;
        Ok(status.dwCurrentState.0)
    }
}

/// 当前状态是否在运行。
pub fn is_running() -> bool {
    query_state().map(|s| s == SERVICE_RUNNING.0).unwrap_or(false)
}

/// 当前是否以 SYSTEM 身份运行（服务上下文的判据）。
pub fn running_as_system() -> bool {
    crate::sys::user_name().eq_ignore_ascii_case("SYSTEM")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_bitmask_is_nonzero() {
        assert_ne!(accepted_controls(), 0);
    }

    #[test]
    fn stop_flag_defaults_false() {
        assert!(!stop_requested());
    }

    #[test]
    fn service_name_matches_crate_intent() {
        assert_eq!(SERVICE_NAME, "cladm-studentd");
        assert!(SERVICE_DISPLAY_NAME.contains("cladm"));
    }
}
