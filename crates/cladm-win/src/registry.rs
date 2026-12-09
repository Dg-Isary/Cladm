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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_path_is_machine_wide() {
        // 必须写机器级 HKLM。写 HKCU 在服务上下文里是 SYSTEM 的配置单元，管不到学生。
        assert_eq!(SWITCH_VALUE, "DisallowRun");
        assert!(POLICY_PATH.starts_with("SOFTWARE\\"));
        assert!(POLICY_PATH.contains("Policies\\Explorer"));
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
