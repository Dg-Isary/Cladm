//! 目录 ACL 加固（原生 Win32，不经过 `icacls`）。
//!
//! 为什么必须做：互锁副本、策略文件、事件日志都在这些目录里。如果学生能写，
//! 删掉 `roster.json` 就能让界面退化、往 `spool` 里塞假记录。
//!
//! 为什么用 Win32 而不是脚本：安装流程已经全部交给 Rust + Inno，
//! 这里用 `SetEntriesInAclW` + `SetNamedSecurityInfoW` 直接写 DACL。
//!
//! 关键点：`PROTECTED_DACL_SECURITY_INFORMATION` 会**切断继承**。
//! 数据目录常放在 `D:\`，而 `D:\` 根目录通常给 Users 授了修改权限 ——
//! 不切断继承的话，下面怎么设都挡不住。

use std::path::Path;

use anyhow::{anyhow, Result};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Authorization::{
    SetEntriesInAclW, SetNamedSecurityInfoW, EXPLICIT_ACCESS_W, GRANT_ACCESS, SE_FILE_OBJECT,
    TRUSTEE_IS_SID, TRUSTEE_IS_WELL_KNOWN_GROUP, TRUSTEE_W,
};
use windows::Win32::Security::{
    CreateWellKnownSid, ACL, ACE_FLAGS, CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION,
    OBJECT_INHERIT_ACE, PROTECTED_DACL_SECURITY_INFORMATION, PSID, WELL_KNOWN_SID_TYPE,
    WinBuiltinAdministratorsSid, WinBuiltinUsersSid, WinLocalSystemSid,
};

/// 完全控制（SYSTEM / Administrators）。
pub const MASK_FULL: u32 = 0x001F_01FF;
/// 读取 + 执行（学生读程序目录）。
pub const MASK_READ_EXECUTE: u32 = 0x0012_00A9;
/// 只读（学生读备份目录）。
pub const MASK_READ: u32 = 0x0012_0089;
/// 修改（学生写日志目录 —— 互锁进程以学生身份跑时要写日志）。
pub const MASK_MODIFY: u32 = 0x0012_01BF;

/// 学生能拿到的权限（写死在代码里，别处不要另算一份）。
pub const USERS_PROGRAM: u32 = MASK_READ_EXECUTE;
pub const USERS_DATA: u32 = MASK_READ_EXECUTE;
pub const USERS_LOGS: u32 = MASK_MODIFY;
pub const USERS_BACKUP: u32 = MASK_READ;

/// 造一个 SID 缓冲区。返回的 `Vec<u8>` 必须活到 ACL 写完为止 —— ACE 里存的是指针。
fn well_known_sid(kind: WELL_KNOWN_SID_TYPE) -> Result<Vec<u8>> {
    // SECURITY_MAX_SID_SIZE = 68，留一点余量。
    let mut buf = vec![0u8; 96];
    let mut cb = buf.len() as u32;
    unsafe { CreateWellKnownSid(kind, None, Some(PSID(buf.as_mut_ptr() as *mut _)), &mut cb) }
        .map_err(|e| anyhow!("CreateWellKnownSid 失败: {e}"))?;
    buf.truncate(cb as usize);
    Ok(buf)
}

fn entry(sid: &Vec<u8>, mask: u32, inherit: ACE_FLAGS) -> EXPLICIT_ACCESS_W {
    EXPLICIT_ACCESS_W {
        grfAccessPermissions: mask,
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: inherit,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: std::ptr::null_mut(),
            MultipleTrusteeOperation: windows::Win32::Security::Authorization::NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_WELL_KNOWN_GROUP,
            ptstrName: PWSTR(sid.as_ptr() as *mut u16),
        },
    }
}

/// 把一个目录的 DACL 整个换掉：SYSTEM/Administrators 完全控制，Users 只给 `users_mask`，
/// 并且**切断继承**。子目录与文件继承这条 DACL。
///
/// 需要管理员权限；非管理员会拿到 `ERROR_ACCESS_DENIED`。
pub fn harden_dir(path: &Path, users_mask: u32) -> Result<()> {
    if !path.exists() {
        return Err(anyhow!("目录不存在: {}", path.display()));
    }
    let sys = well_known_sid(WinLocalSystemSid)?;
    let adm = well_known_sid(WinBuiltinAdministratorsSid)?;
    let usr = well_known_sid(WinBuiltinUsersSid)?;

    // 目录 + 文件都要继承（OBJECT 继承给文件，CONTAINER 继承给子目录）。
    let inherit = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
    let entries = [
        entry(&sys, MASK_FULL, inherit),
        entry(&adm, MASK_FULL, inherit),
        entry(&usr, users_mask, inherit),
    ];

    let mut acl: *mut ACL = std::ptr::null_mut();
    let err = unsafe { SetEntriesInAclW(Some(&entries), None, &mut acl) };
    if err.0 != 0 {
        return Err(anyhow!("SetEntriesInAclW 失败: Win32 {:#x}", err.0));
    }

    let path_w = crate::to_wide(&path.to_string_lossy());
    let info = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
    let set = unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(path_w.as_ptr()),
            SE_FILE_OBJECT,
            info,
            None,
            None,
            Some(acl),
            None,
        )
    };
    // SetEntriesInAclW 分配的 ACL 要用 LocalFree 释放。
    unsafe {
        let _ = LocalFree(Some(HLOCAL(acl as *mut _)));
    }
    if set.0 != 0 {
        return Err(anyhow!(
            "SetNamedSecurityInfoW 失败（{}）: Win32 {:#x}（5 = 需要管理员）",
            path.display(),
            set.0
        ));
    }
    Ok(())
}

/// 保证 `control` 目录存在且学生可写（`-exit` 的标记写在这里）。
///
/// 服务启动时调用：**已经装好的机器**没有这个目录，也没有它的 ACL，
/// 不自愈的话 `-exit` 在老机器上依然写不进去（表现为"命令无法退出"）。
pub fn ensure_control_writable(data_dir: &std::path::Path) -> Result<()> {
    let control = data_dir.join(crate::sys::CONTROL_DIR);
    std::fs::create_dir_all(&control)?;
    harden_dir(&control, USERS_LOGS)
}

/// 安装时的整套加固：程序目录、数据目录、logs、backup。
///
/// 调用方应先建好这些目录（Inno 的 `[Dirs]` 会建）。
pub fn harden_install_layout(program_dir: &Path, data_dir: &Path) -> Result<()> {
    harden_dir(program_dir, USERS_PROGRAM)
        .map_err(|e| anyhow!("程序目录加固失败: {e}"))?;
    harden_dir(data_dir, USERS_DATA).map_err(|e| anyhow!("数据目录加固失败: {e}"))?;
    // logs / backup 必须在数据目录之后处理：它们已经继承了数据目录的 DACL，
    // 这里再单独覆盖成各自需要的权限。
    let logs = data_dir.join("logs");
    if logs.exists() {
        harden_dir(&logs, USERS_LOGS).map_err(|e| anyhow!("logs 加固失败: {e}"))?;
    }
    let backup = data_dir.join("backup");
    if backup.exists() {
        harden_dir(&backup, USERS_BACKUP).map_err(|e| anyhow!("backup 加固失败: {e}"))?;
    }
    // control 目录要可写：`-exit` 的标记文件写在这里。
    // （数据目录根是只读的，标记放根上会写不进去。）
    let control = data_dir.join(crate::sys::CONTROL_DIR);
    if control.exists() {
        harden_dir(&control, USERS_LOGS).map_err(|e| anyhow!("control 加固失败: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn users_masks_never_grant_write_dac_or_owner() {
        // 学生绝不能改 ACL 或夺所有者 —— 否则后面全白做。
        const WRITE_DAC: u32 = 0x0004_0000;
        const WRITE_OWNER: u32 = 0x0008_0000;
        for (name, mask) in [
            ("program", USERS_PROGRAM),
            ("data", USERS_DATA),
            ("logs", USERS_LOGS),
            ("backup", USERS_BACKUP),
        ] {
            assert_eq!(mask & WRITE_DAC, 0, "{name} 不应含 WRITE_DAC");
            assert_eq!(mask & WRITE_OWNER, 0, "{name} 不应含 WRITE_OWNER");
        }
    }

    #[test]
    fn logs_is_writable_but_program_is_not() {
        // logs 要能写（互锁进程以学生身份写日志），程序目录必须只读。
        const FILE_WRITE_DATA: u32 = 0x0000_0002;
        assert_ne!(USERS_LOGS & FILE_WRITE_DATA, 0, "logs 必须可写");
        assert_eq!(USERS_PROGRAM & FILE_WRITE_DATA, 0, "程序目录不可写");
        assert_eq!(USERS_DATA & FILE_WRITE_DATA, 0, "数据目录不可写");
        assert_eq!(USERS_BACKUP & FILE_WRITE_DATA, 0, "备份目录不可写");
    }

    #[test]
    fn masks_are_ordered_read_execute_read_modify() {
        // 读 ⊂ 读执行 ⊂ 修改，顺序乱了说明掩码抄错了。
        assert_eq!(MASK_READ & MASK_READ_EXECUTE, MASK_READ);
        assert_eq!(MASK_READ_EXECUTE & MASK_MODIFY, MASK_READ_EXECUTE);
        assert_ne!(MASK_READ, MASK_READ_EXECUTE);
    }

    #[test]
    fn harden_missing_dir_is_error_not_panic() {
        let p = std::env::temp_dir().join("cladm-acl-does-not-exist-xyz");
        let _ = std::fs::remove_dir_all(&p);
        assert!(harden_dir(&p, USERS_PROGRAM).is_err());
    }

    #[test]
    fn harden_call_is_safe_without_admin() {
        // 非管理员下应返回 Err（ERROR_ACCESS_DENIED），不能 panic。
        // 管理员下会成功 —— 两种结果都接受。
        let p = std::env::temp_dir().join(format!("cladm-acl-{}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        let r = harden_dir(&p, USERS_PROGRAM);
        if let Err(e) = &r {
            let msg = e.to_string();
            assert!(
                msg.contains("Win32"),
                "失败信息应带 Win32 错误码，实际: {msg}"
            );
        }
        let _ = std::fs::remove_dir_all(&p);
    }
}
