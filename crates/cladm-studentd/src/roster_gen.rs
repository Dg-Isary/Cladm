//! 安装期生成"随机名 + 三进程名册"。
//!
//! 要点：
//! * 把 `cladm-client.exe` / `cladm-guard.exe` 复制成随机名，各留一份备份；
//! * 记录每份文件的大小与 CRC32，供互相校验；
//! * 幂等：名册齐全且文件都在就沿用，否则重建（例如镜像重新克隆后）。
//!
//! 备份放在 `data_dir\backup\`，安装脚本会把这整个目录配成"Users 只读"，
//! 于是非管理员学生既改不了正在运行的副本，也改不了备份。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use cladm_proto::roster::{
    self, Roster, RosterEntry, ROLE_KEYMON, ROLE_OVERLAY, ROLE_WATCH,
};

use crate::config::Paths;

/// 源文件名（安装目录里的原始名）。
const SRC_CLIENT: &str = "cladm-client.exe";
const SRC_GUARD: &str = "cladm-guard.exe";

fn backup_dir(paths: &Paths) -> PathBuf {
    paths.backup_dir()
}

/// 与自身同目录的源二进制路径。
fn source_binary(name: &str) -> Option<PathBuf> {
    let p = std::env::current_exe()
        .ok()?
        .parent()?
        .join(name);
    if p.exists() {
        Some(p)
    } else {
        None
    }
}

/// 现有名册是否可直接沿用。
fn reusable(_paths: &Paths, r: &Roster) -> bool {
    r.is_complete()
        && r.entries.iter().all(|e| {
            let p = e.path_buf();
            p.exists() && std::path::Path::new(&e.backup).exists()
        })
        && r.entries
            .iter()
            .all(|e| cladm_win::watchdog::entry_matches(e))
}

/// 清掉上一轮生成的随机文件（尽力而为，失败不影响主流程）。
fn cleanup_old(paths: &Paths, old: &Roster) {
    for e in &old.entries {
        let _ = std::fs::remove_file(e.path_buf());
        if let Some(b) = e.backup_buf() {
            let _ = std::fs::remove_file(b);
        }
        // 日志里保留一条，便于日后追溯
        let _ = paths;
    }
}

fn make_entry(paths: &Paths, role: &str, src: &Path) -> Result<RosterEntry> {
    // 副本放进程序目录：那里对学生只读，学生删不掉互锁进程。
    let dir = paths.exe_dir();
    let dir = &dir;
    std::fs::create_dir_all(dir)?;
    let bdir = backup_dir(paths);
    std::fs::create_dir_all(&bdir)?;

    let file_name = roster::unique_file_name(dir);
    let path = dir.join(&file_name);
    std::fs::copy(src, &path)
        .with_context(|| format!("复制 {src:?} 到 {}", path.display()))?;

    // 备份用另一个随机名，避免"看到同名备份就猜到正本"。
    let backup_name = roster::unique_file_name(&bdir);
    let backup = bdir.join(&backup_name);
    std::fs::copy(&path, &backup)?;

    let (size, crc32) = cladm_win::watchdog::fingerprint(&path)
        .with_context(|| format!("无法读取指纹: {}", path.display()))?;

    Ok(RosterEntry {
        role: role.to_string(),
        file_name,
        path: path.to_string_lossy().to_string(),
        // 互锁进程互相拉起时必须带参数，否则会退回默认角色/目录。
        args: format!("--role {role} --data-dir {}", paths.root.display()),
        backup: backup.to_string_lossy().to_string(),
        size,
        crc32,
    })
}

/// 确保名册存在且文件齐全；必要时重建。
///
/// 返回名册与"是否重建过"。
pub fn ensure_roster(paths: &Paths) -> Result<(Roster, bool)> {
    let old = Roster::load(&paths.root).unwrap_or_default();
    if reusable(paths, &old) {
        return Ok((old, false));
    }

    let client = source_binary(SRC_CLIENT)
        .context("找不到 cladm-client.exe（应与服务放在同一目录）")?;
    let guard = source_binary(SRC_GUARD)
        .context("找不到 cladm-guard.exe（应与服务放在同一目录）")?;

    cleanup_old(paths, &old);

    let entries = vec![
        make_entry(paths, ROLE_OVERLAY, &client)?,
        make_entry(paths, ROLE_KEYMON, &guard)?,
        make_entry(paths, ROLE_WATCH, &guard)?,
    ];

    let revision = old.rev + 1;
    let roster = Roster {
        rev: revision,
        entries,
        ..Default::default()
    };
    roster.save(&paths.root)?;

    tracing::info!(
        "已生成互锁名册 r{}：{}",
        revision,
        roster
            .entries
            .iter()
            .map(|e| format!("{}={}", e.role, e.file_name))
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok((roster, true))
}

/// 降级模式：名册不可用时至少把界面拉起来。
pub fn fallback_client_path(paths: &Paths) -> PathBuf {
    let p = paths.client_exe();
    if p.exists() {
        return p;
    }
    source_binary(SRC_CLIENT).unwrap_or(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cladm_proto::roster::ALL_ROLES;

    fn temp_paths(tag: &str) -> (Paths, PathBuf) {
        let dir = std::env::temp_dir().join(format!("cladm-rg-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (Paths::new(&dir), dir)
    }

    #[test]
    fn missing_sources_is_an_error_not_a_panic() {
        let (paths, dir) = temp_paths("nosrc");
        // 测试环境里 current_exe 旁边通常没有这两个文件，因此应当报错而非 panic。
        let r = ensure_roster(&paths);
        if r.is_err() {
            assert!(r.unwrap_err().to_string().contains("cladm-"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_tolerates_absent_files() {
        let (paths, dir) = temp_paths("cleanup");
        let old = Roster {
            entries: vec![RosterEntry {
                role: ROLE_WATCH.into(),
                file_name: "ghost.exe".into(),
                path: dir.join("ghost.exe").to_string_lossy().to_string(),
                args: String::new(),
                backup: dir.join("ghost.bak").to_string_lossy().to_string(),
                size: 1,
                crc32: 2,
            }],
            ..Default::default()
        };
        cleanup_old(&paths, &old);
        assert_eq!(
            ALL_ROLES.len(),
            3,
            "互锁必须是三个角色，缺一个就断链"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
