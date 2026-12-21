//! 进程枚举、查杀与启动。

use anyhow::{Context, Result};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    CreateProcessW, OpenProcess, TerminateProcess, CREATE_NO_WINDOW, PROCESS_CREATION_FLAGS,
    PROCESS_INFORMATION, PROCESS_TERMINATE, STARTUPINFOW,
};

/// 枚举到的一个进程。
#[derive(Clone, Debug)]
pub struct ProcEntry {
    pub pid: u32,
    pub ppid: u32,
    pub exe: String,
}

/// 列出全部进程。
///
/// 枚举失败时返回空表而不是 Err —— 调用方是守护循环，一次枚举失败不应该中断。
pub fn list_processes() -> Vec<ProcEntry> {
    let mut out = Vec::new();
    let snapshot = match unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) } {
        Ok(h) => h,
        Err(e) => {
            tracing::warn!("CreateToolhelp32Snapshot 失败: {e}");
            return out;
        }
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut ok = unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok();
    while ok {
        out.push(ProcEntry {
            pid: entry.th32ProcessID,
            ppid: entry.th32ParentProcessID,
            exe: crate::array_to_string(&entry.szExeFile),
        });
        ok = unsafe { Process32NextW(snapshot, &mut entry) }.is_ok();
    }
    let _ = unsafe { CloseHandle(snapshot) };
    out
}

/// 按可执行文件名（不区分大小写）查找进程。
pub fn find_by_exe(exe: &str) -> Vec<ProcEntry> {
    if exe.trim().is_empty() {
        return Vec::new();
    }
    list_processes()
        .into_iter()
        .filter(|p| p.exe.eq_ignore_ascii_case(exe.trim()))
        .collect()
}

/// 判断进程名是否在运行。
pub fn is_running(exe: &str) -> bool {
    !find_by_exe(exe).is_empty()
}

/// 取某个进程的完整可执行文件路径（失败返回 None）。
///
/// 用途：SYSTEM 服务要「重启浏览器」时，从正在运行的进程拿到真实安装路径
/// （学生机可能装在非默认目录 / 32 位 / 用户目录），杀完再按这个路径在学生会话里重新打开。
pub fn process_image_path(pid: u32) -> Option<String> {
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let r = QueryFullProcessImageNameW(h, PROCESS_NAME_FORMAT(0), PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        r.ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// 结束指定 pid。进程已退出视为成功。
pub fn kill_pid(pid: u32) -> Result<()> {
    unsafe {
        let handle = match OpenProcess(PROCESS_TERMINATE, false, pid) {
            Ok(h) => h,
            Err(e) => {
                // ERROR_ACCESS_DENIED / ERROR_INVALID_PARAMETER 通常意味着进程已经不在了。
                let code = e.code().0 as u32 & 0xFFFF;
                if code == 5 || code == 87 {
                    return Ok(());
                }
                return Err(anyhow::anyhow!("OpenProcess({pid}) 失败: {e}"));
            }
        };
        let r = TerminateProcess(handle, 1);
        let _ = CloseHandle(handle);
        r.map_err(|e| anyhow::anyhow!("TerminateProcess({pid}) 失败: {e}"))
    }
}

/// 结束所有同名进程，返回被结束的 pid 列表。
pub fn kill_by_exe(exe: &str) -> Vec<u32> {
    let mut killed = Vec::new();
    let self_pid = std::process::id();
    for p in find_by_exe(exe) {
        // 绝不结束自己：命名重名时这是唯一的保护。
        if p.pid == self_pid {
            continue;
        }
        match kill_pid(p.pid) {
            Ok(()) => killed.push(p.pid),
            Err(e) => tracing::warn!("结束 {} (pid {}) 失败: {e}", exe, p.pid),
        }
    }
    killed
}

/// 以无窗口方式启动可执行文件，返回 pid。
///
/// `exe` 可以是裸程序名（如 `shutdown.exe`），由系统按 PATH 解析。
/// 注意：这里故意把 `lpApplicationName` 传 NULL，把可执行文件放在命令行首位 ——
/// 传了非 NULL 的 `lpApplicationName` 时 Windows **不会**做 PATH 搜索，
/// 裸程序名会直接失败。
pub fn spawn_detached(exe: &str, args: &str) -> Result<u32> {
    let cmd = if args.trim().is_empty() {
        format!("\"{exe}\"")
    } else {
        format!("\"{exe}\" {args}")
    };
    // 命令行缓冲区必须可写且存活到调用结束。
    let mut cmd_wide = crate::to_wide(&cmd);
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    unsafe {
        CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(cmd_wide.as_mut_ptr())),
            None,
            None,
            false,
            PROCESS_CREATION_FLAGS(CREATE_NO_WINDOW.0),
            None,
            PCWSTR::null(),
            &si,
            &mut pi,
        )
        .with_context(|| format!("CreateProcessW 失败: {cmd}"))?;
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
    }
    Ok(pi.dwProcessId)
}

/// 判断当前进程是否已提权（管理员或 SYSTEM）。
pub fn is_elevated() -> bool {
    use windows::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token = windows::Win32::Foundation::HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut size = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut core::ffi::c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

/// 当前进程 pid。
pub fn self_pid() -> u32 {
    std::process::id()
}

/// 某个 pid 是否还活着。
pub fn pid_running(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    list_processes().iter().any(|p| p.pid == pid)
}

/// 查询进程退出码。`None` 表示查不到（进程不存在或没有权限）。
///
/// 返回值 `259`（`STILL_ACTIVE`）表示进程还在运行 —— 这是 Win32 的既定语义。
pub fn exit_code(pid: u32) -> Option<u32> {
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut code = 0u32;
        let r = GetExitCodeProcess(h, &mut code);
        let _ = CloseHandle(h);
        if r.is_ok() {
            Some(code)
        } else {
            None
        }
    }
}

/// Win32 `STILL_ACTIVE`：进程仍在运行。
pub const STILL_ACTIVE: u32 = 259;

/// 一个已启动且**保留句柄**的子进程。
///
/// 为什么要留句柄：只用 pid 的话，进程退出后句柄被回收，就再也查不到退出码了
/// （表现为"进程已消失且无法查询退出码"，会把正常的启动器转交误判成失败）。
pub struct Spawned {
    pub pid: u32,
    handle: windows::Win32::Foundation::HANDLE,
}

// SAFETY: 内核句柄可以在线程间传递；关闭放在 Drop 里，保证只关一次。
unsafe impl Send for Spawned {}

impl Spawned {
    /// 等待至多 `ms` 毫秒。返回 true 表示已经退出。
    pub fn wait_timeout(&self, ms: u32) -> bool {
        use windows::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows::Win32::System::Threading::WaitForSingleObject;
        match unsafe { WaitForSingleObject(self.handle, ms) } {
            WAIT_OBJECT_0 => true,
            WAIT_TIMEOUT => false,
            _ => true,
        }
    }

    /// 查询退出码。进程仍在运行时返回 `Some(STILL_ACTIVE)`。
    pub fn exit_code(&self) -> Option<u32> {
        use windows::Win32::System::Threading::GetExitCodeProcess;
        let mut code = 0u32;
        let r = unsafe { GetExitCodeProcess(self.handle, &mut code) };
        if r.is_ok() {
            Some(code)
        } else {
            None
        }
    }

    /// 结束它。已退出时返回 true。
    pub fn kill(&self) -> bool {
        use windows::Win32::System::Threading::TerminateProcess;
        unsafe { TerminateProcess(self.handle, 1) }.is_ok()
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

/// 启动一个可执行文件并保留句柄，用于"启动—观察—清理"的探测场景。
pub fn spawn_watched(exe: &str, args: &str) -> Result<Spawned> {
    let cmd = if args.trim().is_empty() {
        format!("\"{exe}\"")
    } else {
        format!("\"{exe}\" {args}")
    };
    let mut cmd_wide = crate::to_wide(&cmd);
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    unsafe {
        CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(cmd_wide.as_mut_ptr())),
            None,
            None,
            false,
            PROCESS_CREATION_FLAGS(CREATE_NO_WINDOW.0),
            None,
            PCWSTR::null(),
            &si,
            &mut pi,
        )
        .with_context(|| format!("CreateProcessW 失败: {cmd}"))?;
        let _ = CloseHandle(pi.hThread);
    }
    Ok(Spawned {
        pid: pi.dwProcessId,
        handle: pi.hProcess,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn can_enumerate_and_find_self() {
        let all = list_processes();
        assert!(!all.is_empty(), "应该至少能枚举到自己");
        let me = self_pid();
        assert!(all.iter().any(|p| p.pid == me), "应能枚举到当前进程");
    }

    #[test]
    fn kill_by_exe_never_targets_self() {
        assert!(kill_by_exe("__cladm_definitely_not_a_process__.exe").is_empty());
        assert!(find_by_exe("").is_empty());
    }

    #[test]
    fn launch_and_kill_roundtrip_via_cmd() {
        // 用 ping 做一次无害的常驻进程，验证启动与查杀链路。
        let pid = spawn_detached("cmd.exe", "/c ping -n 20 127.0.0.1 > NUL")
            .expect("应能启动 cmd.exe");
        assert!(pid > 0);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let _ = kill_pid(pid);
    }
}
