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
    SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW,
    SERVICE_ACCEPT_PRESHUTDOWN, SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN,
    SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION,
    SERVICE_CONFIG_FAILURE_ACTIONS,
    SERVICE_CONTROL_CONTINUE, SERVICE_CONTROL_DEVICEEVENT, SERVICE_CONTROL_INTERROGATE,
    SERVICE_CONTROL_PAUSE, SERVICE_CONTROL_POWEREVENT,
    SERVICE_CONTROL_PRESHUTDOWN, SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN,
    SERVICE_CONTROL_STOP, SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW,
    SERVICE_RUNNING,
    SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE,
    SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
    SC_ACTION, SC_ACTION_RESTART, SC_MANAGER_ALL_ACCESS,
};

/// SERVICE_ACCEPT_DEVICEEVENT：windows crate 的 Services 模块没导出它（只到 0x800）。
const SERVICE_ACCEPT_DEVICEEVENT: u32 = 0x0000_0004;

/// 服务内部名（sc.exe 与注册表里看到的）。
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
    /// 设备接口到达/移除。
    ///
    /// 只注册键盘类与鼠标类两个接口 GUID，所以用 `keyboard` 区分即可，
    /// 不用去猜设备名。
    DeviceEvent {
        /// DBT_DEVICEARRIVAL(0x8000) / DBT_DEVICEREMOVECOMPLETE(0x8004)
        event_type: u32,
        keyboard: bool,
        /// 设备实例路径（可能为空）。
        name: String,
    },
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
        // 键鼠插入/拔出：学生拔键鼠逃避监测时要能收到。
        | SERVICE_ACCEPT_DEVICEEVENT
}

/// 键盘类设备接口 GUID `{884b96c3-56ef-11d1-bc8c-00a0c91405dd}`。
///
/// 自己声明而不是从 windows crate 引进，是为了不额外开
/// `Win32_Devices_HumanInterfaceDevice` feature（只用到两个常量）。
const GUID_DEVINTERFACE_KEYBOARD: windows::core::GUID =
    windows::core::GUID::from_u128(0x884b96c3_56ef_11d1_bc8c_00a0c91405dd);
/// 鼠标类设备接口 GUID `{378de44c-56ef-11d1-bc8c-00a0c91405dd}`。
const GUID_DEVINTERFACE_MOUSE: windows::core::GUID =
    windows::core::GUID::from_u128(0x378de44c_56ef_11d1_bc8c_00a0c91405dd);

/// DBT_DEVICEARRIVAL / DBT_DEVICEREMOVECOMPLETE
pub const DBT_DEVICEARRIVAL: u32 = 0x8000;
pub const DBT_DEVICEREMOVECOMPLETE: u32 = 0x8004;

/// 注册键鼠设备通知（服务句柄方式，不需要窗口）。
///
/// 由服务在启动时调一次。注册成功后 SCM 会通过 `SERVICE_CONTROL_DEVICEEVENT`
/// 推送插入/拔出，所以**不依赖界面进程**，界面被关掉也照报。
pub fn register_device_notifications() -> Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::{
        RegisterDeviceNotificationW, DEV_BROADCAST_DEVICEINTERFACE_W, DEVICE_NOTIFY_SERVICE_HANDLE,
        DBT_DEVTYP_DEVICEINTERFACE,
    };

    let Some(h) = status_handle() else {
        return Err(anyhow::anyhow!("服务状态句柄尚未建立，无法注册设备通知"));
    };

    let mut ok = 0;
    let mut last_err = String::new();
    for guid in [GUID_DEVINTERFACE_KEYBOARD, GUID_DEVINTERFACE_MOUSE] {
        let filter = DEV_BROADCAST_DEVICEINTERFACE_W {
            dbcc_size: std::mem::size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32,
            dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE.0 as u32,
            dbcc_reserved: 0,
            dbcc_classguid: guid,
            dbcc_name: [0u16; 1],
        };
        let r = unsafe {
            RegisterDeviceNotificationW(
                windows::Win32::Foundation::HANDLE(h.0),
                &filter as *const _ as *const c_void,
                DEVICE_NOTIFY_SERVICE_HANDLE,
            )
        };
        if r.is_ok() {
            ok += 1;
        } else {
            last_err = format!("引导 {guid:?} 注册失败");
        }
    }
    if ok == 0 {
        return Err(anyhow::anyhow!("键盘/鼠标设备通知都注册失败：{last_err}"));
    }
    tracing::info!("设备通知已注册：{ok}/2（键盘、鼠标）");
    Ok(())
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
        SERVICE_CONTROL_DEVICEEVENT => {
            // event_data 是 DEV_BROADCAST_DEVICEINTERFACE_W：
            // 先看 classguid 判断这次是键盘类还是鼠标类，再取设备实例名。
            let mut keyboard = false;
            let mut name = String::new();
            if !event_data.is_null() {
                unsafe {
                    let db = event_data as *const windows::Win32::UI::WindowsAndMessaging::DEV_BROADCAST_DEVICEINTERFACE_W;
                    keyboard = (*db).dbcc_classguid == GUID_DEVINTERFACE_KEYBOARD;
                    let chars = (*db).dbcc_name.as_ptr();
                    let mut len = 0usize;
                    while len < 1024 && *chars.add(len) != 0 {
                        len += 1;
                    }
                    name = String::from_utf16_lossy(std::slice::from_raw_parts(chars, len));
                }
            }
            emit(ServiceEvent::DeviceEvent {
                event_type,
                keyboard,
                name,
            });
        }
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

        // 失败恢复动作：服务异常退出后由 SCM 自动拉起（5s / 15s / 60s）。
        //
        // 之前只设了 SERVICE_AUTO_START（开机自启），**没有失败恢复** ——
        // 服务一旦 panic/被杀就彻底没了，SCM 不会重启它，学生机界面随之失联
        // （st46 的日志：服务日志到某一行突然结束、之后没有"收到停止指令"，
        //  而且没有人再把它拉起来）。
        let mut actions = [
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 5_000,
            },
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 15_000,
            },
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 60_000,
            },
        ];
        let failure = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 3600,
            lpRebootMsg: PWSTR::null(),
            lpCommand: PWSTR::null(),
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
        };
        let _ = ChangeServiceConfig2W(
            svc,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            Some(&failure as *const _ as *const c_void),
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
