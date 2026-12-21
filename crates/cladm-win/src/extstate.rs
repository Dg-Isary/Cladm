//! 直接读 Chrome / Edge 的用户配置（Secure Preferences / Preferences），
//! 判断我们的扩展在各配置里的启用/停用状态。
//!
//! 比「扩展定时 GET 配置当心跳」可靠：
//! * 学生在 `chrome://extensions` / `edge://extensions` 点一下停用，浏览器会把
//!   `extensions.settings.<id>.state` 置 0（或写 `disable_reasons` 非 0）→ 这里直接读出来；
//! * 不依赖扩展还活着/网络是否通，也不怕「另一个浏览器还开着扩展」把心跳续上；
//! * 浏览器写盘有延迟（Chrome 的 pref 提交约 10 秒），所以调用方仍要每 15 秒轮询。

use std::path::{Path, PathBuf};

use serde_json::Value;

/// (浏览器, `%LOCALAPPDATA%` 下的相对用户数据目录)
const BROWSERS: &[(&str, &str)] = &[
    ("chrome", r"Google\Chrome\User Data"),
    ("chrome", r"Google\Chrome Beta\User Data"),
    ("chrome", r"Google\Chrome Dev\User Data"),
    ("chrome", r"Google\Chrome SxS\User Data"),
    ("edge", r"Microsoft\Edge\User Data"),
    ("edge", r"Microsoft\Edge Beta\User Data"),
    ("edge", r"Microsoft\Edge Dev\User Data"),
    ("edge", r"Microsoft\Edge SxS\User Data"),
];

/// 扫描到的扩展状态汇总（按配置计数）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtStateSummary {
    pub chrome_enabled: usize,
    pub chrome_disabled: usize,
    pub edge_enabled: usize,
    pub edge_disabled: usize,
    pub profiles_scanned: usize,
    pub errors: usize,
}

impl ExtStateSummary {
    /// 任意一个 Chrome/Edge 配置里扩展是启用状态。
    pub fn any_enabled(&self) -> bool {
        self.chrome_enabled + self.edge_enabled > 0
    }

    /// 任意一个配置里明确看到扩展被停用（state=0 或 disable_reasons 非 0）。
    pub fn any_disabled(&self) -> bool {
        self.chrome_disabled + self.edge_disabled > 0
    }

    pub fn describe(&self) -> String {
        format!(
            "Chrome 启用 {} / 停用 {}，Edge 启用 {} / 停用 {}（扫描 {} 个配置，读取失败 {}）",
            self.chrome_enabled,
            self.chrome_disabled,
            self.edge_enabled,
            self.edge_disabled,
            self.profiles_scanned,
            self.errors
        )
    }
}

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

fn disable_reasons_nonzero(s: &Value) -> bool {
    match s.get("disable_reasons") {
        Some(Value::Number(n)) => n.as_i64().map(|v| v != 0).unwrap_or(false),
        Some(Value::Array(a)) => a
            .iter()
            .any(|x| x.as_i64().map(|v| v != 0).unwrap_or(false)),
        Some(Value::Bool(b)) => *b,
        _ => false,
    }
}

/// 从一份浏览器配置 JSON 里判断扩展状态：
/// `Some(true)` = 启用；`Some(false)` = 停用；`None` = 该配置里没有这个扩展。
pub fn parse_extension_state(v: &Value, id: &str) -> Option<bool> {
    let s = v.pointer("/extensions/settings")?.get(id)?;
    if !s.is_object() {
        return None;
    }
    if disable_reasons_nonzero(s) {
        return Some(false);
    }
    let state = s.get("state").and_then(|x| x.as_i64());
    // Chromium Extension::State：1 = ENABLED，0 = DISABLED，2 = TERMINATED，3 = BLOCKED。
    Some(state.map(|x| x == 1).unwrap_or(true))
}

/// 读一个配置目录里的两份 prefs（Secure Preferences 优先；没有该扩展时看 Preferences）。
fn profile_state(dir: &Path, id: &str) -> Option<bool> {
    for name in ["Secure Preferences", "Preferences"] {
        let p = dir.join(name);
        let Ok(text) = std::fs::read_to_string(&p) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if let Some(en) = parse_extension_state(&v, id) {
            return Some(en);
        }
    }
    None
}

/// 扫描本机所有用户的 Chrome / Edge 配置，汇总扩展启用/停用状态。
pub fn extension_state(id: &str) -> ExtStateSummary {
    let mut out = ExtStateSummary::default();
    let id = id.trim();
    if id.is_empty() {
        return out;
    }
    for (browser, rel) in BROWSERS {
        for local in local_appdata_dirs() {
            let user_data = local.join(rel);
            let Ok(rd) = std::fs::read_dir(&user_data) else {
                continue;
            };
            for e in rd.flatten() {
                let dir = e.path();
                if !dir.is_dir() {
                    continue;
                }
                let has_prefs = dir.join("Secure Preferences").is_file() || dir.join("Preferences").is_file();
                if !has_prefs {
                    continue;
                }
                out.profiles_scanned += 1;
                match profile_state(&dir, id) {
                    Some(true) => {
                        if *browser == "chrome" {
                            out.chrome_enabled += 1;
                        } else {
                            out.edge_enabled += 1;
                        }
                    }
                    Some(false) => {
                        if *browser == "chrome" {
                            out.chrome_disabled += 1;
                        } else {
                            out.edge_disabled += 1;
                        }
                    }
                    None => {}
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn enabled_disabled_and_absent_states_are_distinguished() {
        let enabled = json!({"extensions":{"settings":{"abc":{"state":1}}}});
        assert_eq!(parse_extension_state(&enabled, "abc"), Some(true));
        let disabled = json!({"extensions":{"settings":{"abc":{"state":0}}}});
        assert_eq!(parse_extension_state(&disabled, "abc"), Some(false));
        let reasons = json!({"extensions":{"settings":{"abc":{"state":1,"disable_reasons":1}}}});
        assert_eq!(parse_extension_state(&reasons, "abc"), Some(false), "disable_reasons 非 0 → 停用");
        let reasons_arr = json!({"extensions":{"settings":{"abc":{"state":1,"disable_reasons":[1,0]}}}});
        assert_eq!(parse_extension_state(&reasons_arr, "abc"), Some(false));
        let other = json!({"extensions":{"settings":{"other":{"state":1}}}});
        assert_eq!(parse_extension_state(&other, "abc"), None);
        assert_eq!(parse_extension_state(&json!({}), "abc"), None);
        let enabled_no_state = json!({"extensions":{"settings":{"abc":{}}}});
        assert_eq!(parse_extension_state(&enabled_no_state, "abc"), Some(true));
    }
}
