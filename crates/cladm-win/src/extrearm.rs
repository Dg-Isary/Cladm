//! 扩展「补装」：清掉浏览器记着的「用户曾卸载过这个外部扩展」标记。
//!
//! 背景：学生机上的扩展是通过注册表外部安装（`HKLM\...\Extensions\<ID>`）装上的。
//! Chrome / Edge 有个机制：学生一旦在 `chrome://extensions` / `edge://extensions` 里
//! 点过「移除」，浏览器会把扩展 ID 记进该配置的 `Preferences`：
//!
//! ```text
//! "extensions": { "external_uninstalls": ["<ID>", ...] }
//! ```
//!
//! 之后**再装多少遍新版学生包、重写注册表键、升级扩展版本，浏览器都不会再自动装回**
//! —— 因为它认为「用户明确不要它」（Chromium `kExternalUninstalls`，见
//! `ExtensionPrefs::IsExternalExtensionUninstalled`）。企业策略 `force_installed` 在
//! 未加入 AD 域的机器上对非商店扩展又不生效，所以补装必须清掉这个标记。
//!
//! 做法：浏览器**没在运行**时（避免它退出时拿内存里的旧配置覆盖回去），把本扩展 ID 从
//! 每个 Chrome / Edge 配置的 `extensions.external_uninstalls` 列表里删掉，其余设置原样
//! 保留；下次启动浏览器，外部安装提供器就会按注册表把扩展重新装上。首次改动前在同目录
//! 留一份 `Preferences.cladm-bak` 备份。
//!
//! 浏览器正在运行时只跳过、不硬改；由学生端服务 `extguard` 每隔约 30 秒重试，等浏览器
//! 关闭后立刻清理，下次打开就补装回来。

use std::path::{Path, PathBuf};

/// (浏览器进程名, 用户数据目录在 `%LOCALAPPDATA%` 下的相对路径)
const BROWSERS: [(&str, &str); 2] = [
    ("chrome.exe", r"Google\Chrome\User Data"),
    ("msedge.exe", r"Microsoft\Edge\User Data"),
];

/// 一次补装扫描的结果。
#[derive(Debug, Default, Clone)]
pub struct RearmReport {
    /// 实际清除了标记的 `Preferences` 文件路径。
    pub cleared: Vec<String>,
    /// 因进程还在运行而跳过的浏览器（exe 名）。
    pub skipped_running: Vec<String>,
    /// 读写出错的配置（路径: 原因）。
    pub errors: Vec<String>,
}

fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

/// 这台电脑是否属于「受管设备」：决定 Chrome 137+ / Edge 新版是否接受非商店扩展的
/// `force_installed`（未受管时浏览器会丢弃/禁用，注册表写得再对也没用）。
///
/// 目前识别两种判据（任一满足 = 受管）：
/// * 已加入 AD 域：`HKLM\SYSTEM\CurrentControlSet\Services\Tcpip\Parameters\Domain` 非空；
/// * 写了 Chrome / Edge 的云管理注册令牌 `CloudManagementEnrollmentToken`。
///
/// （Azure AD 加入的设备由 `dsregcmd /status` 的 `AzureAdJoined` 体现；这里未识别，
///  这类机器 `--doctor` 会显示「否」，需人工按 docs/enterprise-management.md 判断。）
pub fn device_is_managed() -> bool {
    let domain = crate::registry::read_hklm_string(
        r"SYSTEM\CurrentControlSet\Services\Tcpip\Parameters",
        "Domain",
    );
    let tokens = [
        crate::registry::read_hklm_string(
            r"SOFTWARE\Policies\Google\Chrome",
            "CloudManagementEnrollmentToken",
        ),
        crate::registry::read_hklm_string(
            r"SOFTWARE\Policies\Microsoft\Edge",
            "CloudManagementEnrollmentToken",
        ),
    ];
    managed_from_values(domain.as_deref(), &[tokens[0].as_deref(), tokens[1].as_deref()])
}

/// 纯判据（方便单测）：AD 域名字非空，或任一浏览器有非空的云管理注册令牌。
fn managed_from_values(domain: Option<&str>, tokens: &[Option<&str>]) -> bool {
    if domain.map(|d| !d.trim().is_empty()).unwrap_or(false) {
        return true;
    }
    tokens
        .iter()
        .any(|t| t.map(|x| !x.trim().is_empty()).unwrap_or(false))
}

/// 所有用户的 `%LOCALAPPDATA%` 候选：当前进程环境的 + `%SystemDrive%\Users\*\AppData\Local`。
///
/// 服务以 SYSTEM 跑在 session 0 时自己的 `LOCALAPPDATA` 是 SYSTEM 的，必须去扫真实用户目录。
fn local_appdata_dirs() -> Vec<PathBuf> {
    let mut locals: Vec<PathBuf> = Vec::new();
    if let Ok(la) = std::env::var("LOCALAPPDATA") {
        if !la.trim().is_empty() {
            locals.push(PathBuf::from(la));
        }
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(sd) = std::env::var("SystemDrive") {
        let sd = sd.trim().trim_end_matches('\\');
        if !sd.is_empty() {
            roots.push(PathBuf::from(format!(r"{sd}\Users")));
        }
    }
    if roots.is_empty() {
        roots.push(PathBuf::from(r"C:\Users"));
    }
    for users in roots {
        if let Ok(rd) = std::fs::read_dir(&users) {
            for e in rd.flatten() {
                let local = e.path().join("AppData").join("Local");
                if local.is_dir() {
                    locals.push(local);
                }
            }
        }
    }
    locals.sort();
    locals.dedup();
    locals
}

/// 某个浏览器（用户数据相对路径）下所有配置的 `Preferences` 文件。
fn profile_preferences(relative_user_data: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for local in local_appdata_dirs() {
        let user_data = local.join(relative_user_data);
        let Ok(rd) = std::fs::read_dir(&user_data) else {
            continue;
        };
        for e in rd.flatten() {
            let dir = e.path();
            if !dir.is_dir() {
                continue;
            }
            let pref = dir.join("Preferences");
            if pref.is_file() {
                out.push(pref);
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// 从配置 JSON 里删掉 `extensions.external_uninstalls` 中的本扩展 ID；返回是否有改动。
///
/// 只碰这一个数组里的这一个值：别的 ID、`extensions.settings`、其它浏览器设置一律不动。
/// 字段缺失或形状不对（不是数组）→ 返回 false，不报错。
pub fn strip_external_uninstalls(v: &mut serde_json::Value, id: &str) -> bool {
    let Some(list) = v
        .get_mut("extensions")
        .and_then(|e| e.get_mut("external_uninstalls"))
        .and_then(|x| x.as_array_mut())
    else {
        return false;
    };
    let before = list.len();
    list.retain(|x| x.as_str() != Some(id));
    list.len() != before
}

/// 处理一个 `Preferences` 文件：只有真的带着本扩展的「曾卸载」标记才改写并返回 true。
fn clear_in_file(path: &Path, id: &str) -> anyhow::Result<bool> {
    let text = std::fs::read_to_string(path)?;
    if !text.contains(id) {
        return Ok(false);
    }
    let mut v: serde_json::Value = serde_json::from_str(&text)?;
    if !strip_external_uninstalls(&mut v, id) {
        return Ok(false);
    }
    // 首次改动前留一份同目录备份（Preferences.cladm-bak），需要时手工恢复。
    let bak = path.with_extension("cladm-bak");
    if !bak.exists() {
        let _ = std::fs::copy(path, &bak);
    }
    let out = serde_json::to_vec(&v)?;
    std::fs::write(path, out)?;
    Ok(true)
}

/// 尝试清掉所有 Chrome / Edge 配置里本扩展的「曾卸载」记忆。
///
/// 对应浏览器正在运行 → 跳过该浏览器（退出时它会用内存里的旧配置覆盖，白改）。
/// 由调用方（`--install` 与 `extguard`）在浏览器关闭后重试。
pub fn clear_external_uninstall_marks(id: &str) -> RearmReport {
    let mut report = RearmReport::default();
    let id = id.trim();
    if !valid_id(id) {
        return report;
    }
    for (exe, rel) in BROWSERS {
        if crate::process::is_running(exe) {
            report.skipped_running.push(exe.to_string());
            continue;
        }
        for pref in profile_preferences(rel) {
            match clear_in_file(&pref, id) {
                Ok(true) => report.cleared.push(pref.display().to_string()),
                Ok(false) => {}
                Err(e) => report.errors.push(format!("{}: {e}", pref.display())),
            }
        }
    }
    report
}

/// 只读检查：哪些浏览器配置里还带着本扩展的「曾卸载」记忆（`--doctor` 诊断用）。
pub fn pending_uninstall_marks(id: &str) -> Vec<String> {
    let mut out = Vec::new();
    let id = id.trim();
    if !valid_id(id) {
        return out;
    }
    for (_exe, rel) in BROWSERS {
        for pref in profile_preferences(rel) {
            let Ok(text) = std::fs::read_to_string(&pref) else {
                continue;
            };
            if !text.contains(id) {
                continue;
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            let marked = v
                .pointer("/extensions/external_uninstalls")
                .and_then(|x| x.as_array())
                .map(|a| a.iter().any(|e| e.as_str() == Some(id)))
                .unwrap_or(false);
            if marked {
                out.push(pref.display().to_string());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "dndlidhnhbjljgchkomhhojpfpgncgii";

    #[test]
    fn managed_detection_requires_domain_or_cloud_token() {
        assert!(!managed_from_values(None, &[None, None]));
        assert!(!managed_from_values(Some(""), &[Some("  "), None]));
        // 工作组电脑：无域、无令牌 → 未受管（Chrome 159 会禁用非商店扩展）
        assert!(!managed_from_values(Some(""), &[None, None]));
        // AD 入域（或本地域名残留）→ 受管
        assert!(managed_from_values(Some("school.edu.cn"), &[None, None]));
        // Chrome Enterprise Core 注册令牌 → 受管
        assert!(managed_from_values(None, &[Some("tok-abc"), None]));
        assert!(managed_from_values(Some(""), &[None, Some("edge-tok")]));
    }

    #[test]
    fn strip_removes_only_our_id_and_keeps_other_settings() {
        let mut v = serde_json::json!({
            "browser": {"last_known_google_url": "https://www.google.com"},
            "extensions": {
                "external_uninstalls": [
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    ID,
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                ],
                "settings": {ID: {"state": 9}, "keep": {"state": 1}}
            }
        });
        assert!(strip_external_uninstalls(&mut v, ID));
        assert_eq!(
            v["extensions"]["external_uninstalls"],
            serde_json::json!([
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            ]),
            "只删本扩展，其它 ID 保留"
        );
        assert_eq!(v["extensions"]["settings"]["keep"]["state"], 1, "其它设置不动");
        assert_eq!(v["browser"]["last_known_google_url"], "https://www.google.com");
        // 再清一次：已经没有了 → 无改动
        assert!(!strip_external_uninstalls(&mut v, ID));
    }

    #[test]
    fn strip_is_noop_for_missing_or_odd_shapes() {
        for mut v in [
            serde_json::json!({}),
            serde_json::json!({"extensions": {}}),
            serde_json::json!({"extensions": {"external_uninstalls": ID}}),
            serde_json::json!({"extensions": {"external_uninstalls": []}}),
            serde_json::json!({"extensions": {"external_uninstalls": [1, null, {"x": 1}]}}),
            serde_json::json!({"extensions": {"external_uninstalls": ["other"]}}),
        ] {
            assert!(!strip_external_uninstalls(&mut v, ID), "{v}");
        }
    }

    #[test]
    fn clear_in_file_edits_only_preferences_with_the_mark_and_makes_a_backup() {
        let dir = std::env::temp_dir().join(format!("cladm-extrearm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pref = dir.join("Preferences");
        let original = serde_json::json!({
            "extensions": {"external_uninstalls": [ID, "other"], "settings": {"k": 1}},
            "homepage": "https://example.test/"
        });
        std::fs::write(&pref, serde_json::to_vec(&original).unwrap()).unwrap();
        assert!(clear_in_file(&pref, ID).unwrap(), "有标记 → 清掉并返回 true");
        let after: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&pref).unwrap()).unwrap();
        assert_eq!(
            after["extensions"]["external_uninstalls"],
            serde_json::json!(["other"])
        );
        assert_eq!(after["extensions"]["settings"]["k"], 1);
        assert_eq!(after["homepage"], "https://example.test/");
        let bak = dir.join("Preferences.cladm-bak");
        assert!(bak.is_file(), "首次改动应留备份");
        let bak_v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&bak).unwrap()).unwrap();
        assert_eq!(
            bak_v["extensions"]["external_uninstalls"],
            serde_json::json!([ID, "other"])
        );
        // 第二次：没有标记了 → false，不再改
        assert!(!clear_in_file(&pref, ID).unwrap());

        // 没有标记的配置不动、不建备份
        let pref2 = dir.join("Preferences2");
        std::fs::write(
            &pref2,
            serde_json::to_vec(&serde_json::json!({"extensions": {"external_uninstalls": ["other"]}}))
                .unwrap(),
        )
        .unwrap();
        assert!(!clear_in_file(&pref2, ID).unwrap());
        assert!(!dir.join("Preferences2.cladm-bak").exists());

        // 坏 JSON：报错且不改文件
        let bad = dir.join("BadPrefs");
        std::fs::write(&bad, format!("{{not json {ID}")).unwrap();
        assert!(clear_in_file(&bad, ID).is_err());
        assert_eq!(std::fs::read_to_string(&bad).unwrap(), format!("{{not json {ID}"));

        // 非法 ID 直接跳过（不会去扫真实用户配置）
        let r = clear_external_uninstall_marks("not-an-id");
        assert!(r.cleared.is_empty() && r.errors.is_empty() && r.skipped_running.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
