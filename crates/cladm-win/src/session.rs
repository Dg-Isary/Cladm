//! 会话枚举与“在指定用户会话里启动进程”。
//!
//! 服务运行在 session 0，拿不到用户桌面的权限，所以悬浮界面必须由服务
//! 借用户令牌在目标会话里创建（`WTSQueryUserToken` + `CreateProcessAsUserW`）。

use anyhow::Result;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityImpersonation, TokenPrimary, TOKEN_ACCESS_MASK,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::RemoteDesktop::{
    WTSEnumerateSessionsW, WTSFreeMemory, WTSQuerySessionInformationW, WTSQueryUserToken,
    WTS_CURRENT_SERVER_HANDLE, WTS_INFO_CLASS,
};
use windows::Win32::System::Threading::{
    CreateProcessAsUserW, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, PROCESS_CREATION_FLAGS,
    PROCESS_INFORMATION, STARTUPINFOW,
};

/// WTS_INFO_CLASS::WTSUserName
const WTS_USER_NAME: i32 = 5;
/// MAXIMUM_ALLOWED
const MAXIMUM_ALLOWED: u32 = 0x0200_0000;

/// 一个登录会话。
#[derive(Clone, Debug)]
pub struct SessionInfo {
    pub id: u32,
    pub name: String,
    pub user: String,
    /// 是否处于“已连接且已登录”的活跃状态。
    pub active: bool,
    pub connected: bool,
}

/// 当前物理控制台会话 id。
pub fn active_console_session_id() -> u32 {
    use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
    unsafe { WTSGetActiveConsoleSessionId() }
}

/// 枚举所有会话。
pub fn enumerate_sessions() -> Vec<SessionInfo> {
    let mut out = Vec::new();
    let mut info: *mut windows::Win32::System::RemoteDesktop::WTS_SESSION_INFOW =
        std::ptr::null_mut();
    let mut count = 0u32;
    let ok = unsafe {
        WTSEnumerateSessionsW(Some(WTS_CURRENT_SERVER_HANDLE), 0, 1, &mut info, &mut count).is_ok()
    };
    if !ok || info.is_null() {
        return out;
    }
    unsafe {
        for i in 0..count as usize {
            let s = &*info.add(i);
            let user = query_string(s.SessionId).unwrap_or_default();
            // WTS_CONNECTSTATE_CLASS: 0=Active, 1=Connected, 4=Disconnected
            let state = s.State.0;
            out.push(SessionInfo {
                id: s.SessionId,
                name: crate::read_pwstr(s.pWinStationName),
                active: state == 0 && !user.is_empty(),
                connected: state == 0 || state == 1,
                user,
            });
        }
        WTSFreeMemory(info as *mut core::ffi::c_void);
    }
    out
}

fn query_string(session_id: u32) -> Option<String> {
    let mut buf = PWSTR::null();
    let mut bytes = 0u32;
    let ok = unsafe {
        WTSQuerySessionInformationW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            session_id,
            WTS_INFO_CLASS(WTS_USER_NAME),
            &mut buf,
            &mut bytes,
        )
        .is_ok()
    };
    if !ok || buf.is_null() {
        return None;
    }
    let s = unsafe { crate::read_pwstr(buf) };
    unsafe { WTSFreeMemory(buf.0 as *mut core::ffi::c_void) };
    Some(s)
}

/// 找一个“应当在上面显示悬浮界面”的会话。
///
/// 优先物理控制台；否则取第一个活跃且已登录的会话。
pub fn preferred_session() -> Option<u32> {
    let sessions = enumerate_sessions();
    let console = active_console_session_id();
    if let Some(s) = sessions
        .iter()
        .find(|s| s.id == console && s.active && !s.user.is_empty())
    {
        return Some(s.id);
    }
    sessions
        .iter()
        .find(|s| s.active && !s.user.is_empty())
        .map(|s| s.id)
}

/// 在指定会话里以该用户身份启动进程，返回 pid。
///
/// 需要调用方持有 `SeTcbPrivilege`（SYSTEM 默认具备）。普通进程调用会失败，
/// 调用方应准备好降级路径。
pub fn launch_in_session(
    session_id: u32,
    exe: &str,
    args: &str,
    working_dir: Option<&str>,
) -> Result<u32> {
    unsafe {
        let mut user_token = HANDLE::default();
        WTSQueryUserToken(session_id, &mut user_token)?;

        let mut dup = HANDLE::default();
        let dup_result = DuplicateTokenEx(
            user_token,
            TOKEN_ACCESS_MASK(MAXIMUM_ALLOWED),
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut dup,
        );
        let _ = CloseHandle(user_token);
        dup_result?;

        let mut env: *mut core::ffi::c_void = std::ptr::null_mut();
        let env_ok = CreateEnvironmentBlock(&mut env, Some(dup), false).is_ok();

        let exe_w = crate::to_wide(exe);
        let cmd = if args.trim().is_empty() {
            format!("\"{exe}\"")
        } else {
            format!("\"{exe}\" {args}")
        };
        // 命令行缓冲区必须可写且在整个调用期间有效。
        let mut cmd_w = crate::to_wide(&cmd);
        let wd_w = working_dir.map(crate::to_wide);
        // lpDesktop 必须指向存活到调用结束的缓冲区，所以先建再赋。
        let desktop = crate::to_wide("winsta0\\default");
        let si = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_ptr() as *mut u16),
            ..Default::default()
        };

        let mut pi = PROCESS_INFORMATION::default();
        let mut flags = PROCESS_CREATION_FLAGS(CREATE_NO_WINDOW.0);
        if env_ok {
            flags |= CREATE_UNICODE_ENVIRONMENT;
        }
        let result = CreateProcessAsUserW(
            Some(dup),
            PCWSTR(exe_w.as_ptr()),
            Some(PWSTR(cmd_w.as_mut_ptr())),
            None,
            None,
            false,
            flags,
            if env_ok { Some(env) } else { None },
            wd_w
                .as_ref()
                .map(|w| PCWSTR(w.as_ptr()))
                .unwrap_or(PCWSTR::null()),
            &si,
            &mut pi,
        );
        if env_ok {
            let _ = DestroyEnvironmentBlock(env);
        }
        let _ = CloseHandle(dup);
        result?;

        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
        Ok(pi.dwProcessId)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerate_never_panics() {
        let s = enumerate_sessions();
        for it in &s {
            assert!(it.id < 100_000);
        }
    }

    #[test]
    fn console_session_lookup_is_callable() {
        let id = active_console_session_id();
        // 无控制台会话时返回 u32::MAX。
        assert!(id == u32::MAX || id < 100_000);
    }

    #[test]
    fn bad_session_launch_fails_cleanly() {
        // 一个不存在的会话应当返回 Err，而不是 panic。
        let r = launch_in_session(9999, r"C:\Windows\System32\notepad.exe", "", None);
        assert!(r.is_err());
    }
}
