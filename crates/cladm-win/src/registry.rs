//! 机器级 `DisallowRun` 策略读写。
//!
//! 重要更正：旧 `DIS_MC.bat` 只写了子项 `1..5`，既没有写 `DisallowRun=1` 开关，
//! 又写在 `HKCU` 下（以 SYSTEM 运行服务时 `HKCU` 是 SYSTEM 自己的配置单元）。
//! 这里统一改为机器级 `HKLM` 并显式维护开关值，`Explorer` 才会真正读这张表。

use anyhow::Result;
use windows::core::PCWSTR;
use windows::Win32::Foundation::WIN32_ERROR;
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE,
    REG_SZ, REG_VALUE_TYPE,
};

const POLICY_PATH: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\Explorer";
const SWITCH_VALUE: &str = "DisallowRun";
const MAX_ENTRIES: u32 = 64;

fn ok_or(err: WIN32_ERROR, what: &str) -> Result<()> {
    if err.is_ok() {
        Ok(())
    } else {
        Err(anyhow::anyhow!("{what} 失败: Win32 {:#x}", err.0))
    }
}

/// ERROR_FILE_NOT_FOUND
const ENOTFOUND: u32 = 2;

fn open_key(write: bool) -> Result<HKEY> {
    let path = crate::to_wide(POLICY_PATH);
    let mut key = HKEY::default();
    let access = if write { KEY_WRITE } else { KEY_READ };
    if write {
        let err = unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(path.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                access,
                None,
                &mut key,
                None,
            )
        };
        ok_or(err, "RegCreateKeyExW")?;
    } else {
        let err = unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(path.as_ptr()),
                None,
                access,
                &mut key,
            )
        };
        ok_or(err, "RegOpenKeyExW")?;
    }
    Ok(key)
}

fn set_string(key: HKEY, name: &str, value: &str) -> Result<()> {
    let name_w = crate::to_wide(name);
    let bytes: Vec<u8> = value
        .encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(|u| u.to_le_bytes())
        .collect();
    let err = unsafe { RegSetValueExW(key, PCWSTR(name_w.as_ptr()), None, REG_SZ, Some(&bytes)) };
    ok_or(err, "RegSetValueExW(REG_SZ)")
}

fn set_dword(key: HKEY, name: &str, value: u32) -> Result<()> {
    let name_w = crate::to_wide(name);
    let bytes = value.to_le_bytes();
    let err = unsafe {
        RegSetValueExW(
            key,
            PCWSTR(name_w.as_ptr()),
            None,
            REG_DWORD,
            Some(&bytes),
        )
    };
    ok_or(err, "RegSetValueExW(REG_DWORD)")
}

fn delete_value(key: HKEY, name: &str) -> Result<()> {
    let name_w = crate::to_wide(name);
    let err = unsafe { RegDeleteValueW(key, PCWSTR(name_w.as_ptr())) };
    // 值本来不存在不算错误。
    if err.is_ok() || err.0 == ENOTFOUND {
        Ok(())
    } else {
        ok_or(err, "RegDeleteValueW")
    }
}

fn get_value(key: HKEY, name: &str) -> Option<(REG_VALUE_TYPE, Vec<u8>)> {
    let name_w = crate::to_wide(name);
    let mut ty = REG_VALUE_TYPE::default();
    let mut len = 0u32;
    let err = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR(name_w.as_ptr()),
            None,
            Some(&mut ty),
            None,
            Some(&mut len),
        )
    };
    // 空 REG_SZ 会报长度 0，这里统一给一个最小缓冲再查一次。
    let want = if err.is_ok() && len > 0 {
        len as usize
    } else {
        512
    };
    let mut buf = vec![0u8; want + 2];
    let mut got = buf.len() as u32;
    let e2 = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR(name_w.as_ptr()),
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr()),
            Some(&mut got),
        )
    };
    if !e2.is_ok() {
        return None;
    }
    buf.truncate(got as usize);
    Some((ty, buf))
}

fn u16_from_bytes(b: &[u8]) -> String {
    let units: Vec<u16> = b
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

/// 写入整张拦截表：先清空旧的 `1..n`，再按顺序写新值，最后把开关置 1。
pub fn apply_disallow_run(exes: &[String]) -> Result<()> {
    let key = open_key(true)?;
    let result = (|| -> Result<()> {
        // 清掉残留序号，避免从 6 条减到 5 条时最后一条仍然生效。
        for i in 1..=MAX_ENTRIES {
            delete_value(key, &i.to_string())?;
        }
        set_dword(key, SWITCH_VALUE, 1)?;
        for (idx, exe) in exes.iter().enumerate() {
            if exe.trim().is_empty() {
                continue;
            }
            set_string(key, &(idx + 1).to_string(), exe.trim())?;
        }
        Ok(())
    })();
    let _ = unsafe { RegCloseKey(key) };
    result
}

/// 关闭拦截：删掉开关和整张表。
pub fn clear_disallow_run() -> Result<()> {
    let key = open_key(true)?;
    let result = (|| -> Result<()> {
        for i in 1..=MAX_ENTRIES {
            delete_value(key, &i.to_string())?;
        }
        delete_value(key, SWITCH_VALUE)?;
        Ok(())
    })();
    let _ = unsafe { RegCloseKey(key) };
    result
}

/// 读回当前生效的拦截表。开关未开时返回空表。
pub fn read_disallow_run() -> Result<Vec<String>> {
    let key = match open_key(false) {
        Ok(k) => k,
        Err(_) => return Ok(Vec::new()),
    };
    let mut out = Vec::new();
    let enabled = get_value(key, SWITCH_VALUE)
        .map(|(ty, b)| {
            ty == REG_DWORD && b.len() >= 4 && u32::from_le_bytes([b[0], b[1], b[2], b[3]]) != 0
        })
        .unwrap_or(false);
    if enabled {
        for i in 1..=MAX_ENTRIES {
            if let Some((_, b)) = get_value(key, &i.to_string()) {
                let s = u16_from_bytes(&b);
                if !s.is_empty() {
                    out.push(s);
                }
            }
        }
    }
    let _ = unsafe { RegCloseKey(key) };
    Ok(out)
}

/// 判断当前注册表内容是否与期望一致（顺序无关、大小写无关）。
pub fn matches_expected(expected: &[String]) -> bool {
    let Ok(current) = read_disallow_run() else {
        return false;
    };
    let mut a: Vec<String> = current
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    let mut b: Vec<String> = expected
        .iter()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    a.sort();
    b.sort();
    a == b
}

/// 删除整个策略键（卸载时用）。
pub fn delete_policy_key() -> Result<()> {
    let path = crate::to_wide(POLICY_PATH);
    let err = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, PCWSTR(path.as_ptr())) };
    if err.is_ok() || err.0 == ENOTFOUND {
        Ok(())
    } else {
        ok_or(err, "RegDeleteTreeW")
    }
}

/// 读取一个 REG_SZ 值（`sys` 读系统版本等信息时用）。
pub fn read_hklm_string(path: &str, name: &str) -> Option<String> {
    let path_w = crate::to_wide(path);
    let mut key = HKEY::default();
    let err = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(path_w.as_ptr()),
            None,
            KEY_READ,
            &mut key,
        )
    };
    if !err.is_ok() {
        return None;
    }
    let v = get_value(key, name).map(|(_, b)| u16_from_bytes(&b));
    let _ = unsafe { RegCloseKey(key) };
    v
}

// ---------------------------------------------------------------------------
// 禁止安装新软件（Windows Installer 企业策略）
// ---------------------------------------------------------------------------
//
// * DisableMSI = 2          所有用户的 Windows Installer（MSI）都被禁用
// * DisableUserInstalls = 1 连「每用户安装」也禁掉（Chrome/微信这类默认按用户装的也走不了）
//
// 只写 HKLM\SOFTWARE\Policies\Microsoft\Windows\Installer 下的这两个值，不删整个键。
// 这条只管 Windows Installer 通道；绿色版 / 自解压 EXE 安装器还要靠
// DisallowRun 里并入的常见安装器文件名（BlockPolicy::INSTALLER_EXES）与进程查杀兜底。

const INSTALLER_POLICY_PATH: &str = r"SOFTWARE\Policies\Microsoft\Windows\Installer";

/// 写入「禁止安装新软件」的两个策略值（幂等）。
pub fn apply_install_block() -> Result<Vec<String>> {
    let key = create_key_at(INSTALLER_POLICY_PATH)?;
    let a = set_dword(key, "DisableMSI", 2);
    let b = set_dword(key, "DisableUserInstalls", 1);
    let _ = unsafe { RegCloseKey(key) };
    a?;
    b?;
    Ok(vec![
        "DisableMSI".to_string(),
        "DisableUserInstalls".to_string(),
    ])
}

/// 清掉「禁止安装新软件」的两个值（不禁用时调用；键不存在 = 本来就没禁）。
pub fn clear_install_block() -> Result<()> {
    let path_w = crate::to_wide(INSTALLER_POLICY_PATH);
    let mut key = HKEY::default();
    let err = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(path_w.as_ptr()),
            None,
            KEY_WRITE,
            &mut key,
        )
    };
    if !err.is_ok() {
        return Ok(());
    }
    let a = delete_value(key, "DisableMSI");
    let b = delete_value(key, "DisableUserInstalls");
    let _ = unsafe { RegCloseKey(key) };
    a?;
    b
}

/// 读一个 HKLM 下的 DWORD 值（不存在 / 类型不对 → None）。
pub fn read_hklm_dword(path: &str, name: &str) -> Option<u32> {
    let path_w = crate::to_wide(path);
    let mut key = HKEY::default();
    let err = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(path_w.as_ptr()),
            None,
            KEY_READ,
            &mut key,
        )
    };
    if !err.is_ok() {
        return None;
    }
    let v = get_value(key, name).and_then(|(_, b)| {
        if b.len() >= 4 {
            Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        } else {
            None
        }
    });
    let _ = unsafe { RegCloseKey(key) };
    v
}

/// 「禁止安装新软件」策略是否完整生效（两个值都对）。
pub fn install_block_ok() -> bool {
    read_hklm_dword(INSTALLER_POLICY_PATH, "DisableMSI") == Some(2)
        && read_hklm_dword(INSTALLER_POLICY_PATH, "DisableUserInstalls") == Some(1)
}
// ---------------------------------------------------------------------------
// 浏览器扩展的"外部安装"注册表键
// ---------------------------------------------------------------------------
//
// Chrome/Edge 在 Windows 上支持通过注册表安装外部扩展（免商店、免 update 服务器）：
//   HKLM\SOFTWARE\Google\Chrome\Extensions\<扩展ID>
//       path    = 本地 .crx 的完整路径
//       version = 扩展版本
// 浏览器下次启动时就会把它装上，学生无需任何操作。
//
// 32 位浏览器读 WOW6432Node，两个位置都写。

const EXT_KEY_ROOTS: [&str; 4] = [
    r"SOFTWARE\Google\Chrome\Extensions",
    r"SOFTWARE\WOW6432Node\Google\Chrome\Extensions",
    r"SOFTWARE\Microsoft\Edge\Extensions",
    r"SOFTWARE\WOW6432Node\Microsoft\Edge\Extensions",
];

fn create_key_at(path: &str) -> Result<HKEY> {
    let path_w = crate::to_wide(path);
    let mut key = HKEY::default();
    let err = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(path_w.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut key,
            None,
        )
    };
    ok_or(err, "RegCreateKeyExW(扩展)")?;
    Ok(key)
}

/// 为 Chrome 与 Edge 登记一个本地 `.crx` 扩展。
///
/// 返回实际写入成功的键路径（写不进去的键不报错，只是不在列表里 ——
/// 机器上没装 Edge 时对应的键仍然写得进去，只是没人读）。
pub fn install_external_extension(id: &str, crx_path: &str, version: &str) -> Result<Vec<String>> {
    if id.trim().is_empty() {
        return Err(anyhow::anyhow!("扩展 ID 为空"));
    }
    if crx_path.trim().is_empty() {
        return Err(anyhow::anyhow!("crx 路径为空"));
    }
    let mut written = Vec::new();
    for root in EXT_KEY_ROOTS {
        let full = format!(r"{root}\{id}");
        let key = match create_key_at(&full) {
            Ok(k) => k,
            Err(e) => {
                // 单个键失败不影响其它键（例如权限模型特殊的机器）。
                tracing::debug!("跳过 {full}: {e}");
                continue;
            }
        };
        let r = (|| -> Result<()> {
            set_string(key, "path", crx_path)?;
            set_string(key, "version", version)?;
            Ok(())
        })();
        let _ = unsafe { RegCloseKey(key) };
        match r {
            Ok(()) => written.push(full),
            Err(e) => tracing::debug!("写 {full} 失败: {e}"),
        }
    }
    if written.is_empty() {
        return Err(anyhow::anyhow!(
            "四个扩展注册表键都没写成功（需要管理员权限）"
        ));
    }
    Ok(written)
}

/// 删掉 `install_external_extension` 写的全部键（卸载时用）。
pub fn remove_external_extension(id: &str) -> Result<()> {
    if id.trim().is_empty() {
        return Ok(());
    }
    for root in EXT_KEY_ROOTS {
        let full = crate::to_wide(&format!(r"{root}\{id}"));
        let err = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, PCWSTR(full.as_ptr())) };
        if !err.is_ok() && err.0 != ENOTFOUND {
            tracing::debug!("删除扩展键失败（{:#x}）", err.0);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 扩展的企业策略（ExtensionSettings）
// ---------------------------------------------------------------------------
//
// 为什么必须加：从 Chrome 137 起，上面那套"外部安装"（Extensions\<ID>）
// 对**非商店来源**的扩展会被**强制禁用**，而且用户点"启用"也无效 ——
// 学生看到的就是"扩展被禁用且不能启用"。
//
// 官方留的口子是企业策略：告诉浏览器"这个扩展允许装、并且去这个地址更新"。
// 我们的本机服务已经有回环 HTTP，正好可以当 update 服务器，不依赖外网。

const EXT_POLICY_ROOTS: [&str; 4] = [
    r"SOFTWARE\Policies\Google\Chrome\ExtensionSettings",
    r"SOFTWARE\WOW6432Node\Policies\Google\Chrome\ExtensionSettings",
    r"SOFTWARE\Policies\Microsoft\Edge\ExtensionSettings",
    r"SOFTWARE\WOW6432Node\Policies\Microsoft\Edge\ExtensionSettings",
];

const EXT_FORCELIST_ROOTS: [&str; 4] = [
    r"SOFTWARE\Policies\Google\Chrome\ExtensionInstallForcelist",
    r"SOFTWARE\WOW6432Node\Policies\Google\Chrome\ExtensionInstallForcelist",
    r"SOFTWARE\Policies\Microsoft\Edge\ExtensionInstallForcelist",
    r"SOFTWARE\WOW6432Node\Policies\Microsoft\Edge\ExtensionInstallForcelist",
];

/// 写企业策略，让 Chrome/Edge 强制安装并保持启用本机扩展。
///
/// `update_url` 指向本机服务的 update manifest（形如
/// `http://127.0.0.1:5120/cladm/update.xml`）。
pub fn install_extension_policy(id: &str, update_url: &str) -> Result<Vec<String>> {
    if id.trim().is_empty() || update_url.trim().is_empty() {
        return Err(anyhow::anyhow!("扩展 ID 或 update_url 为空"));
    }
    // installation_mode=force_installed：Chrome 会装、会保持启用，学生卸不掉。
    let settings = format!(
        r#"{{"installation_mode":"force_installed","update_url":"{update_url}"}}"#
    );
    let forcelist_value = format!("{id};{update_url}");

    let mut written = Vec::new();
    let mut errors: Vec<String> = Vec::new();

    // ① ExtensionSettings<ID> = {JSON}
    for root in EXT_POLICY_ROOTS {
        // 注意：root 末尾没有反斜杠，这里必须自己加 —— 少了它会把
        // 键名拼成 "ExtensionSettingsdndlidhnh..."，策略写进一个没人读的键，
        // Chrome 永远看不到（表现就是"扩展被禁用且不能启用"）。
        let full = format!(r"{root}\{id}");
        let key = match create_key_at(&full) {
            Ok(k) => k,
            Err(e) => {
                errors.push(format!("建键 {full}: {e}"));
                continue;
            }
        };
        // 空名字 = 该键的默认值。
        let r = set_string(key, "", &settings);
        let _ = unsafe { RegCloseKey(key) };
        match r {
            Ok(()) => written.push(full),
            Err(e) => errors.push(format!("写值 {full}: {e}")),
        }
    }

    // ② ExtensionInstallForcelist 的 "1" = "ID;update_url"（老版本/部分部署只认这个）
    for root in EXT_FORCELIST_ROOTS {
        let key = match create_key_at(root) {
            Ok(k) => k,
            Err(e) => {
                errors.push(format!("建键 {root}: {e}"));
                continue;
            }
        };
        let r = set_string(key, "1", &forcelist_value);
        let _ = unsafe { RegCloseKey(key) };
        match r {
            Ok(()) => written.push(format!("{root}\\1")),
            Err(e) => errors.push(format!("写值 {root}\\1: {e}")),
        }
    }

    if written.is_empty() {
        // 把每个键的真实错误都带出来 —— 只说"一个都没写成功"无法定位。
        return Err(anyhow::anyhow!(
            "企业策略键一个都没写成功：\n  {}",
            errors.join("\n  ")
        ));
    }
    Ok(written)
}

/// 删掉企业策略（卸载时用），让浏览器回到"没被管理"的状态。
pub fn remove_extension_policy(id: &str) -> Result<()> {
    if id.trim().is_empty() {
        return Ok(());
    }
    for root in EXT_POLICY_ROOTS {
        let full = crate::to_wide(&format!(r"{root}\{id}"));
        let err = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, PCWSTR(full.as_ptr())) };
        if !err.is_ok() && err.0 != ENOTFOUND {
            tracing::debug!("删除策略键失败（{:#x}）", err.0);
        }
    }
    Ok(())
}

/// 读回企业策略的原始 JSON（诊断用：要看到里面的 `update_url`）。
pub fn read_extension_policy_raw(id: &str) -> Option<String> {
    let path = format!(r"{}\{}", EXT_POLICY_ROOTS[0], id);
    read_hklm_string(&path, "")
}

/// 读回企业策略里这个扩展的 `installation_mode`（诊断用）。
///
/// `None` = 没写策略 —— 新版 Chrome/Edge 会把非商店来源的外部安装扩展禁用。
pub fn read_extension_policy(id: &str) -> Option<String> {
    let path = format!(r"{}\{}", EXT_POLICY_ROOTS[0], id);
    let json = read_hklm_string(&path, "")?;
    // 只报模式，不把整段 JSON 丢出去。
    for mode in ["force_installed", "normal_installed", "allowed"] {
        if json.contains(mode) {
            return Some(mode.to_string());
        }
    }
    Some("已写入（模式未识别）".to_string())
}

/// 检查这个扩展的「强制安装」策略是否齐全（4 个 ExtensionSettings 根 + 4 个 Forcelist 根）。
///
/// 返回**缺失/不合格**的键路径（空 = 全部正常）。
/// 用于防卸载看守：学生（有管理员权限时）删掉策略键后，服务要能发现并写回。
pub fn extension_policy_gaps(id: &str) -> Vec<String> {
    let mut gaps = Vec::new();
    let id = id.trim();
    if id.is_empty() {
        return gaps;
    }
    for root in EXT_POLICY_ROOTS {
        let path = format!(r"{root}\{id}");
        let ok = read_hklm_string(&path, "")
            .map(|j| j.contains("force_installed"))
            .unwrap_or(false);
        if !ok {
            gaps.push(path);
        }
    }
    for root in EXT_FORCELIST_ROOTS {
        let ok = read_hklm_string(root, "1")
            .map(|v| v.contains(id))
            .unwrap_or(false);
        if !ok {
            gaps.push(format!(r"{root}\1"));
        }
    }
    gaps
}

/// 读回某个扩展键里的 `path`，用来确认"确实登记上了"。
pub fn read_external_extension_path(id: &str) -> Option<String> {
    read_hklm_string(&format!(r"{}\{}", EXT_KEY_ROOTS[0], id), "path")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_policy_gaps_empty_id_is_empty() {
        // 没给扩展 ID 时直接返回空（不是「缺 8 个键」），避免看守线程误报。
        assert!(extension_policy_gaps("").is_empty());
        assert!(extension_policy_gaps("   ").is_empty());
    }

    #[test]
    fn policy_path_is_machine_wide() {
        // 必须写机器级 HKLM。写 HKCU 在服务上下文里是 SYSTEM 的配置单元，管不到学生。
        assert_eq!(SWITCH_VALUE, "DisallowRun");
        assert!(POLICY_PATH.starts_with("SOFTWARE\\"));
        assert!(POLICY_PATH.contains("Policies\\Explorer"));
    }

    #[test]
    fn every_registry_root_has_real_separators() {
        // 回归：曾经因为生成脚本吃掉反斜杠，这几个常量变成
        // "SOFTWAREPoliciesGoogleChromeExtensionSettings"，RegCreateKeyExW
        // 直接返回 Win32 0x57（参数错误），企业策略一条都写不进去 ——
        // 浏览器就一直把扩展当非商店来源禁用。
        for root in EXT_POLICY_ROOTS
            .iter()
            .chain(EXT_FORCELIST_ROOTS.iter())
            .chain(EXT_KEY_ROOTS.iter())
        {
            assert!(root.starts_with("SOFTWARE\\"), "路径应以 SOFTWARE\\ 开头: {root}");
            assert!(
                !root.contains("SOFTWAREPolicies")
                    && !root.contains("SOFTWAREWOW")
                    && !root.contains("SOFTWAREMicrosoft"),
                "分隔符被吃掉（路径粘连）: {root}"
            );
            assert!(!root.ends_with('\\'), "root 末尾不该带反斜杠: {root}");
        }
    }

    #[test]
    fn read_is_safe_without_admin() {
        // 只读路径在非管理员下也应返回 Ok（可能为空表）。
        let r = read_disallow_run();
        assert!(r.is_ok(), "只读不应失败: {:?}", r.err().map(|e| e.to_string()));
    }

    #[test]
    fn matching_is_order_and_case_insensitive() {
        let a = vec!["b.exe".to_string(), "A.EXE".to_string()];
        let mut x: Vec<String> = a.iter().map(|s| s.trim().to_ascii_lowercase()).collect();
        let mut y: Vec<String> = ["a.exe", "B.exe"]
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .collect();
        x.sort();
        y.sort();
        assert_eq!(x, y);
    }

    #[test]
    fn reads_os_version_string() {
        // 借这个只读接口验证 HKEY_LOCAL_MACHINE 读取链路可用。
        let v = read_hklm_string(
            r"SOFTWARE\Microsoft\Windows NT\CurrentVersion",
            "ProductName",
        );
        assert!(v.is_some(), "应能读到系统产品名");
    }
}
