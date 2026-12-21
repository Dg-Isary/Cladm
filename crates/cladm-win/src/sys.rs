//! 系统信息、提权、关机重启、锁屏等零散系统操作。

use anyhow::Result;
use std::path::PathBuf;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID};
use windows::Win32::Security::{
    AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::System::Shutdown::{
    ExitWindowsEx, LockWorkStation, EWX_FORCEIFHUNG, EWX_POWEROFF, EWX_REBOOT, EWX_SHUTDOWN,
    SHUTDOWN_REASON,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// 某个盘符是不是**可用的固定盘**（硬盘/固态）。
///
/// 为什么需要：选数据目录时不能只看"目录存不存在" —— 光驱、网络盘、
/// 某些虚拟盘也会有根目录，而真正的固定盘在某些环境下反而判断不出来。
/// 用 `GetDriveTypeW == DRIVE_FIXED` 才是准的。
pub fn is_fixed_drive(letter: char) -> bool {
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    /// DRIVE_FIXED
    const DRIVE_FIXED: u32 = 3;
    let root = crate::to_wide(&format!("{letter}:\\"));
    let kind = unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) };
    kind == DRIVE_FIXED && std::path::Path::new(&format!("{letter}:\\")).exists()
}

/// 数据目录的默认位置：优先 D/E 上的固定盘，否则 `%ProgramData%\cladm`。
///
/// 与安装脚本的 `GetDataDir` 必须保持一致，否则 `-exit` 的标记、
/// 服务的 spool 会写到两个地方。
pub fn preferred_data_root() -> std::path::PathBuf {
    for letter in ['D', 'E'] {
        if is_fixed_drive(letter) {
            return std::path::PathBuf::from(format!("{letter}:\\cladm-data"));
        }
    }
    let base = std::env::var("ProgramData")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from(r"C:\ProgramData"));
    base.join("cladm")
}

/// 用于日志：说明这个数据目录是怎么选出来的。
pub fn describe_data_root(path: &std::path::Path) -> String {
    let drive = path
        .components()
        .next()
        .and_then(|c| c.as_os_str().to_string_lossy().chars().next())
        .filter(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_ascii_uppercase());
    match drive {
        Some(letter) => {
            let kind = if is_fixed_drive(letter) {
                "固定盘"
            } else {
                "非固定盘（可能是光驱/网络盘/虚拟盘）"
            };
            format!("{} 盘（{kind}）", letter)
        }
        None => "未知盘符".into(),
    }
}

/// 当前计算机名（学生机编号的默认来源）。
pub fn computer_name() -> String {
    use windows::Win32::System::WindowsProgramming::GetComputerNameW;
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    unsafe {
        if GetComputerNameW(Some(PWSTR(buf.as_mut_ptr())), &mut len).is_ok() {
            return crate::array_to_string(&buf[..len as usize]);
        }
    }
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

/// 当前交互用户名。
pub fn user_name() -> String {
    use windows::Win32::System::WindowsProgramming::GetUserNameW;
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    unsafe {
        if GetUserNameW(Some(PWSTR(buf.as_mut_ptr())), &mut len).is_ok() {
            return crate::array_to_string(&buf[..len as usize]);
        }
    }
    std::env::var("USERNAME").unwrap_or_default()
}

/// 形如 `Windows 11 专业版 10.0.26100.1742` 的描述，用于学生端上报。
pub fn os_description() -> String {
    const WCV: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let product = crate::registry::read_hklm_string(WCV, "ProductName").unwrap_or_default();
    let display = crate::registry::read_hklm_string(WCV, "DisplayVersion").unwrap_or_default();
    let build = crate::registry::read_hklm_string(WCV, "CurrentBuild").unwrap_or_default();
    let ubr = crate::registry::read_hklm_string(WCV, "UBR").unwrap_or_default();
    let mut s = product;
    if !display.is_empty() {
        s.push(' ');
        s.push_str(&display);
    }
    if !build.is_empty() {
        s.push_str(&format!(" 10.0.{build}"));
        if !ubr.is_empty() {
            s.push_str(&format!(".{ubr}"));
        }
    }
    if s.trim().is_empty() {
        std::env::consts::OS.to_string()
    } else {
        s
    }
}

/// 为当前进程启用一个特权（SYSTEM 已具备，普通进程会失败）。
///
/// 注意 `AdjustTokenPrivileges` 的经典陷阱：即使没有任何特权被授予，它也会返回
/// 成功，真正的结果在 `GetLastError()`（`ERROR_NOT_ALL_ASSIGNED`）。必须检查。
pub fn enable_privilege(name: &str) -> Result<()> {
    const ERROR_NOT_ALL_ASSIGNED: u32 = 1300;
    let name_w = crate::to_wide(name);
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )?;
        let mut luid = LUID::default();
        LookupPrivilegeValueW(PCWSTR::null(), PCWSTR(name_w.as_ptr()), &mut luid)?;
        let tp = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        let r = AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None);
        let last = windows::Win32::Foundation::GetLastError().0;
        let _ = CloseHandle(token);
        r?;
        if last == ERROR_NOT_ALL_ASSIGNED {
            return Err(anyhow::anyhow!("特权 {name} 未被授予（权限不足）"));
        }
    }
    Ok(())
}

/// 关机/重启。返回实际生效的方式（`api` 或 `shutdown.exe`）。
pub fn power_action(restart: bool, delay_secs: u32) -> Result<&'static str> {
    let api_result = (|| -> Result<()> {
        enable_privilege("SeShutdownPrivilege")?;
        let mut flags = if restart {
            EWX_REBOOT
        } else {
            EWX_POWEROFF | EWX_SHUTDOWN
        };
        flags |= EWX_FORCEIFHUNG;
        unsafe { ExitWindowsEx(flags, SHUTDOWN_REASON(0))? };
        Ok(())
    })();

    if api_result.is_ok() {
        return Ok("api");
    }
    let err = api_result.err().map(|e| e.to_string()).unwrap_or_default();

    // 回退到 shutdown.exe：与旧脚本行为一致，在特权受限时更可靠。
    let arg = if restart { "/r" } else { "/s" };
    let cmd = format!("{arg} /f /t {delay_secs}");
    match crate::process::spawn_detached("shutdown.exe", &cmd) {
        Ok(pid) => {
            tracing::warn!("ExitWindowsEx 失败（{err}），已改用 shutdown.exe（pid {pid}）");
            Ok("shutdown.exe")
        }
        Err(e2) => Err(anyhow::anyhow!(
            "关机/重启全部失败：ExitWindowsEx={err}；shutdown.exe={e2}"
        )),
    }
}

/// 锁定当前工作站。
pub fn lock_workstation() -> Result<()> {
    match unsafe { LockWorkStation() } {
        Ok(()) => Ok(()),
        Err(e) => {
            // 回退：rundll32 调用同一个入口，规避个别环境的 API 失败。
            tracing::warn!("LockWorkStation 失败（{e}），回退 rundll32");
            crate::process::spawn_detached("rundll32.exe", "user32.dll,LockWorkStation").map(|_| ())
        }
    }
}

/// 把当前进程优先级降到最低，避免守护循环和课堂软件抢 CPU。
pub fn lower_self_priority() {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, SetPriorityClass, BELOW_NORMAL_PRIORITY_CLASS,
    };
    unsafe {
        let _ = SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS);
    }
}

/// 系统启动至今的秒数。
pub fn uptime_secs() -> u64 {
    use windows::Win32::System::SystemInformation::GetTickCount64;
    unsafe { GetTickCount64() / 1000 }
}

/// 启动前自检：WebView2 运行时是否存在、用户缓存目录是否可写。
///
/// 为什么需要：Tauri 在创建窗口时如果 WebView2 初始化失败，会直接 panic
/// （"Failed to setup app: 拒绝访问 (os error 5)"），老师完全看不懂。
/// 这里提前检查并给出一句可执行的话，让程序干净退出而不是崩在事件循环里。
pub fn check_webview_ready() -> Result<()> {
    // 1) WebView2 运行时：装在 HKLM 的这个键下，值 pv 是版本号。
    const WV2: &str = r"SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
    let version = crate::registry::read_hklm_string(WV2, "pv").filter(|v| !v.trim().is_empty());
    if version.is_none() {
        anyhow::bail!(
            "未检测到 WebView2 运行时。请先安装 Microsoft Edge WebView2 Runtime \
             （多数 Windows 10/11 已自带；缺失时界面无法创建窗口）。"
        );
    }

    // 2) WebView2 会在 %LOCALAPPDATA% 下建缓存目录，不可写就直接失败。
    let base = std::env::var("LOCALAPPDATA").unwrap_or_default();
    if base.is_empty() {
        anyhow::bail!("环境变量 LOCALAPPDATA 缺失，WebView2 无法建立缓存目录。");
    }
    let probe = PathBuf::from(&base).join(format!("cladm-prep-{}", std::process::id()));
    match std::fs::create_dir_all(&probe) {
        Ok(()) => {
            let _ = std::fs::remove_dir_all(&probe);
            Ok(())
        }
        Err(e) => Err(anyhow::anyhow!(
            "用户缓存目录不可写：{base}（{e}）。WebView2 必须在这里建立缓存，\
             请检查目录权限或磁盘空间。"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_drive_detection_is_sane() {
        // 系统盘一定是固定盘；这台机器上 C 盘必然存在。
        assert!(is_fixed_drive('C'), "C 盘应被识别为固定盘");
        // 不存在的盘符必须为假（不能因为"看起来像盘符"就当成盘）。
        assert!(!is_fixed_drive('Z'), "Z 盘不存在时应为假");
    }

    #[test]
    fn preferred_data_root_is_absolute_and_named() {
        let p = preferred_data_root();
        assert!(p.is_absolute(), "数据目录必须是绝对路径: {p:?}");
        assert_eq!(p.file_name().unwrap(), "cladm-data");
    }

    #[test]
    fn describe_data_root_names_the_drive() {
        let d = describe_data_root(&std::path::PathBuf::from(r"C:\ProgramData\cladm"));
        assert!(d.starts_with('C'), "应说明是 C 盘: {d}");
        assert!(d.contains("固定盘"), "C 盘应是固定盘: {d}");
    }

    #[test]
    fn names_are_non_empty() {
        assert!(!computer_name().is_empty());
        assert!(!user_name().is_empty());
    }

    #[test]
    fn overlay_flag_is_temporary_and_expires_after_reboot() {
        let dir = std::env::temp_dir().join(format!("cladm-ovl-flag-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let flag = overlay_flag(&dir);
        let _ = std::fs::remove_file(&flag);

        // 没标记时不算关闭。
        assert!(!overlay_disabled(&dir));

        // 刚写下：本次开机内有效。
        set_overlay_disabled(&dir, true).unwrap();
        assert!(overlay_disabled(&dir), "本次开机写的标记应生效");

        // 伪造"上一次开机"的标记：uptime 比现在还大。
        std::fs::write(&flag, format!("uptime_ms={}\n", uptime_ms() + 60_000)).unwrap();
        assert!(
            !overlay_disabled(&dir),
            "-exit 是临时开关，重启后必须自动恢复"
        );
        assert!(!flag.exists(), "过期标记应被顺手删掉");

        // 旧格式（没有时间戳）：也按临时语义清掉。
        std::fs::write(&flag, "disabled by -exit\n").unwrap();
        assert!(!overlay_disabled(&dir), "旧格式标记不该永久禁用界面");
        assert!(!flag.exists());

        // 显式清除。
        set_overlay_disabled(&dir, true).unwrap();
        assert!(overlay_disabled(&dir));
        set_overlay_disabled(&dir, false).unwrap();
        assert!(!overlay_disabled(&dir));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kill_switch_sits_next_to_the_exe() {
        let p = kill_switch_path().expect("应能取到 exe 所在目录");
        assert_eq!(p.file_name().unwrap(), KILL_SWITCH_FILE);
        let exe = std::env::current_exe().unwrap();
        assert_eq!(
            p.parent().unwrap(),
            exe.parent().unwrap(),
            "标记必须与 exe 同目录（安装目录）"
        );
    }

    #[test]
    fn kill_switch_roundtrip() {
        let p = kill_switch_path().unwrap();
        let _ = std::fs::remove_file(&p);
        assert!(!kill_switch_present(), "干净状态下不应有标记");

        std::fs::write(&p, b"stop\n").unwrap();
        assert!(kill_switch_present(), "放下标记后应能读到");

        assert!(clear_kill_switch(), "清除应返回 true（确实删掉了）");
        assert!(!kill_switch_present(), "清除后不应再有标记");
        assert!(!clear_kill_switch(), "重复清除应返回 false");
    }

    #[test]
    fn os_description_is_meaningful() {
        let d = os_description();
        assert!(d.len() > 3, "系统描述不应为空: {d}");
    }

    #[test]
    fn uptime_is_reachable() {
        assert!(uptime_secs() < u32::MAX as u64 * 4);
    }

    #[test]
    fn unknown_privilege_returns_error_not_panic() {
        // 名字不存在时必须干净地返回 Err（不 panic、不 UB）。
        // 这条与环境无关：不需要提权也不依赖令牌内容。
        let r = enable_privilege("SeDefinitelyNotAPrivilegeName");
        assert!(r.is_err(), "未知特权名应返回 Err");
    }

    #[test]
    fn shutdown_privilege_call_is_safe() {
        // 注意：SeShutdownPrivilege 默认就授予普通用户，所以"未提权必然失败"
        // 这个前提是错的（原来的测试就栽在这里）。这里只要求调用安全：
        // 成功或失败都行，但不能 panic。
        let _ = enable_privilege("SeShutdownPrivilege");
    }

    #[test]
    fn reboot_notice_roundtrip_and_clear() {
        let dir = std::env::temp_dir().join(format!("cladm-reboot-notice-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(read_reboot_notice(&dir).is_none());
        set_reboot_notice(&dir, "uninstall", 20, "检测到卸载\n即将重启").unwrap();
        let n = read_reboot_notice(&dir).expect("notice");
        assert_eq!(n.kind, "uninstall");
        assert_eq!(n.seconds, 20);
        assert!(n.reason.contains("检测到卸载"), "reason={}", n.reason);
        assert!(!n.reason.contains('\n'), "换行必须被压成空格");
        clear_reboot_notice(&dir);
        assert!(read_reboot_notice(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
/// 以管理员身份运行一个程序（弹 UAC）。
///
/// 为什么需要：学生端的服务安装、机器级注册表策略都必须提权，
/// 但界面本身是普通用户跑的。让用户自己"右键以管理员运行"很容易漏，
/// 这里直接用 `runas` 动词把 UAC 弹出来。
pub fn run_elevated(exe: &str, args: &str) -> Result<()> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let verb = crate::to_wide("runas");
    let file = crate::to_wide(exe);
    let params = crate::to_wide(args);
    let r = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR(params.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecuteW 的返回值 > 32 才算成功
    if r.0 as isize > 32 {
        Ok(())
    } else {
        anyhow::bail!(
            "提权启动失败（ShellExecuteW 返回 {}）：可能被用户取消了 UAC",
            r.0 as isize
        )
    }
}

/// 用资源管理器打开一个目录（不提权）。
pub fn open_folder(path: &str) -> Result<()> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let verb = crate::to_wide("open");
    let file = crate::to_wide(path);
    let r = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if r.0 as isize > 32 {
        Ok(())
    } else {
        anyhow::bail!("打开目录失败: {path}")
    }
}
// ---------------------------------------------------------------------------
// "界面已按要求关闭"的标记
// ---------------------------------------------------------------------------
//
// 为什么需要标记而不是直接杀进程：界面是三进程互锁的一员，服务也在定时拉它。
// 杀掉的下一秒就会被拉回来，看起来像"关不掉"。所以要求关闭时**先立标记**，
// 让服务与互锁都跳过拉起，再让正在运行的实例自己退出。

/// 标记文件所在目录名。
///
/// **为什么不能放在数据目录根**：ACL 加固后，学生/普通用户对数据目录只有读权限
/// （只有 `logs` 可写），标记写不进去 —— `-exit` 就会"杀得掉、拉得回"，
/// 表现为"命令无法退出"。所以单独给一个可写的小目录。
pub const CONTROL_DIR: &str = "control";

/// 标记文件路径（数据目录下的 `control/overlay.off`）。
pub fn overlay_flag(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join(CONTROL_DIR).join("overlay.off")
}

/// 旧版本把标记放在数据目录根；读的时候兼容一下，免得升级后旧标记失效。
fn legacy_overlay_flag(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join("overlay.off")
}

/// 紧急停止标记的文件名（放在**安装目录**，与各进程自己的 exe 同级）。
///
/// 为什么放安装目录：ACL 加固后学生只有读 + 执行权限，**造不出这个文件**
/// （造出来就能杀掉全部监控）；管理员/SYSTEM 随手就能放。
pub const KILL_SWITCH_FILE: &str = "cladm.stop";

/// 紧急停止标记的路径（本进程 exe 所在目录下的 `cladm.stop`）。
pub fn kill_switch_path() -> Option<std::path::PathBuf> {
    std::env::current_exe()
        .ok()?
        .parent()
        .map(|p| p.join(KILL_SWITCH_FILE))
}

/// 是否存在紧急停止标记 —— 存在就意味着"立刻自杀"。
pub fn kill_switch_present() -> bool {
    kill_switch_path().map(|p| p.exists()).unwrap_or(false)
}

/// 清除紧急停止标记（**只在服务正常启动时调用**）。返回是否真的删掉了一个。
///
/// 语义：管理员放下标记 = 要求全部停掉；之后重新启动服务 = 恢复正常运行，
/// 所以正常启动要先把标记清掉。
pub fn clear_kill_switch() -> bool {
    match kill_switch_path() {
        Some(p) => std::fs::remove_file(&p).is_ok(),
        None => false,
    }
}

/// **全局停止**标记：要求互锁三进程与服务守护全部自行退出。
///
/// 为什么必须有：互锁的三个进程会互相拉起，而且它们的 `stop` 标志
/// 原本没有任何地方会置位 —— 杀掉一个，另外两个立刻把它拉回来，
/// 表现就是"停不掉、卸不干净"。有了这个标记，停止/卸载时先立标记，
/// 大家看到就自己退，不再互相拉起。
///
/// 放在 `control` 目录（学生可写），三个进程都读得到。
pub fn stop_all_flag(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join(CONTROL_DIR).join("stop-all")
}

/// 是否已要求全局停止。
pub fn stop_all_requested(data_dir: &std::path::Path) -> bool {
    stop_all_flag(data_dir).exists()
}

/// 设置/清除全局停止标记。
pub fn set_stop_all(data_dir: &std::path::Path, on: bool) -> std::io::Result<()> {
    let flag = stop_all_flag(data_dir);
    if on {
        if let Some(parent) = flag.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&flag, b"stop requested\n")
    } else {
        match std::fs::remove_file(&flag) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// 整机重启警告通知（`control/reboot-notice`）。
///
/// 用于「服务/卸载程序 → 界面进程」传话：卸载学生端时服务可能已停，界面进程每 0.5 秒轮询
/// 这个文件，读到就让「下课全屏窗」显示同款倒计时警告（kind = `uninstall` / `netdown`）。
#[derive(Debug, Clone, PartialEq)]
pub struct RebootNotice {
    pub kind: String,
    pub seconds: u32,
    pub reason: String,
}

pub fn reboot_notice_path(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join(CONTROL_DIR).join("reboot-notice")
}

/// 写重启警告通知（先写临时文件再改名，界面不会读到半截）。
pub fn set_reboot_notice(
    data_dir: &std::path::Path,
    kind: &str,
    seconds: u32,
    reason: &str,
) -> std::io::Result<()> {
    let p = reboot_notice_path(data_dir);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let reason = reason.replace(['\r', '\n'], " ");
    let body = format!(
        "kind={}\nseconds={}\nreason={}\n",
        kind.trim(),
        seconds,
        reason.trim()
    );
    let tmp = p.with_extension("tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, &p)
}

/// 读重启警告通知；不存在或内容不合法返回 None。
pub fn read_reboot_notice(data_dir: &std::path::Path) -> Option<RebootNotice> {
    let text = std::fs::read_to_string(reboot_notice_path(data_dir)).ok()?;
    let mut kind = String::new();
    let mut seconds: u32 = 0;
    let mut reason = String::new();
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("kind=") {
            kind = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("seconds=") {
            seconds = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("reason=") {
            reason = v.trim().to_string();
        }
    }
    if kind.is_empty() || seconds == 0 {
        return None;
    }
    Some(RebootNotice {
        kind,
        seconds,
        reason,
    })
}

/// 清掉重启警告通知（卸载流程收尾 / 下次安装开始时调用，避免陈旧通知再弹窗）。
pub fn clear_reboot_notice(data_dir: &std::path::Path) {
    let p = reboot_notice_path(data_dir);
    let _ = std::fs::remove_file(&p);
    let _ = std::fs::remove_file(p.with_extension("tmp"));
}

/// 界面是否被要求关闭。
/// 界面关闭标记里记录的键名：写入时的**开机时长**（毫秒）。
///
/// 判断"是不是上一次开机写的"不需要知道开机时刻，只要比大小：
/// 重启后 uptime 会从小重新计，必然**小于**标记里记的值。
const OVERLAY_FLAG_PREFIX: &str = "uptime_ms=";

/// 开机至今的毫秒数。
pub fn uptime_ms() -> u64 {
    use windows::Win32::System::SystemInformation::GetTickCount64;
    unsafe { GetTickCount64() }
}

fn read_flag_uptime(path: &std::path::Path) -> Option<u64> {
    let text = std::fs::read_to_string(path).ok()?;
    for line in text.lines() {
        if let Some(v) = line.trim().strip_prefix(OVERLAY_FLAG_PREFIX) {
            return v.trim().parse::<u64>().ok();
        }
    }
    None
}

pub fn overlay_disabled(data_dir: &std::path::Path) -> bool {
    for p in [overlay_flag(data_dir), legacy_overlay_flag(data_dir)] {
        if !p.exists() {
            continue;
        }
        match read_flag_uptime(&p) {
            Some(written) => {
                if uptime_ms() >= written {
                    return true; // 本次开机写的，仍然有效
                }
                // 标记里的 uptime 比现在还大 → 上一次开机留下的。
                // `-exit` 是**临时**开关，重启后应当自动恢复。
                tracing::info!(
                    "界面关闭标记来自上一次开机，自动失效（-exit 只在本次开机内有效）"
                );
                let _ = std::fs::remove_file(&p);
            }
            None => {
                // 旧格式（只有一句说明、没有时间戳）。按临时语义清掉，
                // 否则升级后的机器会一直不显示界面，看起来像坏了。
                tracing::info!("清除旧格式的界面关闭标记（-exit 现在只在本次开机内有效）");
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    false
}

/// 设置/清除"关闭界面"标记。
///
/// **这是临时开关**：标记里带上开机时长，重启后自动失效。
/// 要长期关闭用安装目录里的 `cladm.stop`，不是这个。
pub fn set_overlay_disabled(data_dir: &std::path::Path, off: bool) -> std::io::Result<()> {
    let flag = overlay_flag(data_dir);
    if off {
        if let Some(parent) = flag.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(
            &flag,
            format!("{OVERLAY_FLAG_PREFIX}{}\ndisabled by -exit\n", uptime_ms()),
        )
    } else {
        for p in [flag, legacy_overlay_flag(data_dir)] {
            match std::fs::remove_file(&p) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// 本机本地时间（系统时区），用于教师端定时任务（"每天 17:30" 这类）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalTime {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    /// 0 = 周日 … 6 = 周六
    pub weekday: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
}

/// 读一次本机本地时间（`GetLocalTime`）。
pub fn local_time() -> LocalTime {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    let st = unsafe { GetLocalTime() };
    LocalTime {
        year: st.wYear,
        month: st.wMonth,
        day: st.wDay,
        weekday: st.wDayOfWeek,
        hour: st.wHour,
        minute: st.wMinute,
        second: st.wSecond,
    }
}

/// UTC 毫秒时间戳 → **本机本地时间**（跟随系统时区，含夏令时与历史偏移）。
///
/// 用 `SystemTimeToTzSpecificLocalTime(NULL, …)` 让 Windows 按「当前系统时区」换算 ——
/// 不是写死 +8，也不是 UTC。记录（事件/浏览/上机/点名导出）的时间显示全部经它，
/// 系统换时区后立即跟着变。极端/非法时间转换失败时退化为 UTC 视图，不 panic。
pub fn local_time_from_ms(ms: i64) -> LocalTime {
    use windows::Win32::Foundation::SYSTEMTIME;
    use windows::Win32::System::Time::SystemTimeToTzSpecificLocalTime;

    let secs = ms.div_euclid(1000);
    let (y, m, d) = crate::logging::civil_from_days(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    let utc = SYSTEMTIME {
        wYear: y as u16,
        wMonth: m as u16,
        wDay: d as u16,
        wDayOfWeek: 0,
        wHour: (rem / 3600) as u16,
        wMinute: ((rem % 3600) / 60) as u16,
        wSecond: (rem % 60) as u16,
        wMilliseconds: ms.rem_euclid(1000) as u16,
    };
    let mut local = SYSTEMTIME::default();
    let ok = unsafe { SystemTimeToTzSpecificLocalTime(None, &utc, &mut local) }.is_ok();
    if ok && local.wYear != 0 {
        LocalTime {
            year: local.wYear,
            month: local.wMonth,
            day: local.wDay,
            weekday: local.wDayOfWeek,
            hour: local.wHour,
            minute: local.wMinute,
            second: local.wSecond,
        }
    } else {
        // 退化：按 UTC 显示（总比 panic/空白好）
        LocalTime {
            year: y as u16,
            month: m as u16,
            day: d as u16,
            weekday: 0,
            hour: (rem / 3600) as u16,
            minute: ((rem % 3600) / 60) as u16,
            second: (rem % 60) as u16,
        }
    }
}
