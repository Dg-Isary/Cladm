//! 程序启动自检（`Test0.bat` 的 Rust 化底座）。
//!
//! 原脚本只是一串裸路径，双击后靠人眼看窗口有没有起来。这里把它做成可判定、
//! 可编程的结果：逐条启动、等待、用退出码 + 存活状态区分
//! "启动成功 / 启动即崩 / 文件不存在"。
//!
//! 判定语义：`STILL_ACTIVE` 说明进程还在跑 → 启动成功（随后结束它）；
//! 已退出且退出码为 0 → 视为启动器成功转交，也算通过。

use std::path::Path;
use std::time::Instant;

use serde::{Deserialize, Serialize};

/// 单个条目的自检结果。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CheckResult {
    pub name: String,
    pub path: String,
    pub ok: bool,
    pub detail: String,
    pub elapsed_ms: u64,
}

/// 一条待检查的程序。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProbeEntry {
    pub name: String,
    pub exe: String,
    #[serde(default = "ProbeEntry::default_wait")]
    pub wait_ms: u64,
}

impl ProbeEntry {
    fn default_wait() -> u64 {
        6000
    }
}

/// 检查一个程序能否正常启动。
pub fn check_one(entry: &ProbeEntry) -> CheckResult {
    let start = Instant::now();
    let path = entry.exe.trim().to_string();
    // 名字留空时用文件名主干，便于报告阅读。
    let name = if entry.name.trim().is_empty() {
        Path::new(&path)
            .file_stem()
            .and_then(|n| n.to_str())
            .unwrap_or(&path)
            .to_string()
    } else {
        entry.name.clone()
    };

    let finish = |ok: bool, detail: String| CheckResult {
        name: name.clone(),
        path: path.clone(),
        ok,
        detail,
        elapsed_ms: start.elapsed().as_millis() as u64,
    };

    if path.is_empty() {
        return finish(false, "路径为空".into());
    }
    if !Path::new(&path).exists() {
        return finish(false, "文件不存在".into());
    }

    let pid = match crate::process::spawn_watched(&path, "") {
        Ok(p) => p,
        Err(e) => return finish(false, format!("启动失败: {e}")),
    };
    let pid_num = pid.pid;

    // 给程序留初始化时间再判定；太短会把慢启动的软件误判为失败。
    let wait = entry.wait_ms.max(300) as u32;
    let exited = pid.wait_timeout(wait);

    if !exited {
        // 仍在运行：判定成功并收拾掉，避免自检把一屏程序都留着。
        let killed = pid.kill();
        return finish(
            true,
            if killed {
                format!("启动成功（pid {pid_num}，已结束）")
            } else {
                format!("启动成功（pid {pid_num}，未能结束，请手动关闭）")
            },
        );
    }

    // 已退出：句柄还在，退出码是可靠的。
    match pid.exit_code() {
        Some(0) => finish(true, "启动器已正常退出".into()),
        Some(c) => finish(false, format!("启动即退出，退出码 {c}")),
        None => finish(false, "进程已退出但无法读取退出码".into()),
    }
}

/// 把 `Test0.bat` 那样的"一行一个路径"清单解析成条目。
///
/// 兼容原文件写法：允许引号包裹、允许裸路径、忽略空行与 `#`/`::` 注释。
pub fn parse_manifest(text: &str) -> Vec<ProbeEntry> {
    let mut out = Vec::new();
    for line in text.lines() {
        let raw = line.trim();
        if raw.is_empty() || raw.starts_with('#') || raw.starts_with("::") {
            continue;
        }
        let path = raw.trim_matches('"').trim().to_string();
        if path.is_empty() {
            continue;
        }
        let name = Path::new(&path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&path)
            .to_string();
        out.push(ProbeEntry {
            name,
            exe: path,
            wait_ms: ProbeEntry::default_wait(),
        });
    }
    out
}

/// 解析 JSON 清单（`[{name, exe, wait_ms}]`），失败时退回按行解析。
pub fn parse_json_manifest(text: &str) -> Option<Vec<ProbeEntry>> {
    let t = cladm_proto::strip_bom(text).trim_start();
    if !(t.starts_with('[') || t.starts_with('{')) {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(t).ok()?;
    // 允许两种写法：裸数组，或 {"entries":[...]}
    let arr = match v {
        serde_json::Value::Array(a) => a,
        serde_json::Value::Object(o) => o
            .get("entries")
            .and_then(|e| e.as_array())
            .cloned()
            .unwrap_or_default(),
        _ => return None,
    };
    let mut out = Vec::new();
    for item in arr {
        let exe = item
            .get("exe")
            .or_else(|| item.get("path"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if exe.is_empty() {
            continue;
        }
        let name = item
            .get("name")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let wait_ms = item
            .get("wait_ms")
            .and_then(|x| x.as_u64())
            .unwrap_or_else(ProbeEntry::default_wait);
        out.push(ProbeEntry { name, exe, wait_ms });
    }
    Some(out)
}

/// 渲染成便于粘贴到聊天窗口的文本表格。
pub fn render_table(results: &[CheckResult]) -> String {
    let pass = results.iter().filter(|r| r.ok).count();
    let mut s = String::new();
    s.push_str(&format!(
        "启动自检：{} 项，通过 {}，失败 {}\n",
        results.len(),
        pass,
        results.len() - pass
    ));
    s.push_str(&format!("{:<34} {:>8}  {}\n", "程序", "耗时ms", "结果"));
    s.push_str(&"-".repeat(78));
    s.push('\n');
    for r in results {
        s.push_str(&format!(
            "{:<34} {:>8}  {}\n",
            truncate(&r.name, 34),
            r.elapsed_ms,
            if r.ok {
                "通过".to_string()
            } else {
                format!("失败 — {}", r.detail)
            }
        ));
    }
    s
}

/// 渲染成 JSON（给教师端或脚本消费）。
pub fn render_json(results: &[CheckResult]) -> String {
    serde_json::to_string_pretty(results).unwrap_or_else(|_| "[]".into())
}

fn truncate(s: &str, n: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= n {
        s.to_string()
    } else {
        chars[..n.saturating_sub(1)].iter().collect::<String>() + "…"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_parsing_matches_legacy_format() {
        let text = r#"
# 注释行
"C:\Program Files (x86)\Aegisub\aegisub32.exe"
C:\Program Files\7-Zip\7zFM.exe

:: 另一种注释
"C:\Users\Admin\AppData\Local\JianyingPro\Apps\JianyingPro.exe"
"#;
        let e = parse_manifest(text);
        assert_eq!(e.len(), 3);
        assert_eq!(e[0].exe, r"C:\Program Files (x86)\Aegisub\aegisub32.exe");
        assert_eq!(e[0].name, "aegisub32");
        assert_eq!(e[1].name, "7zFM");
        assert_eq!(e[2].name, "JianyingPro");
    }

    #[test]
    fn json_manifest_with_and_without_wrapper() {
        let bare = r#"[{"exe":"C:\\a.exe","name":"A","wait_ms":800}]"#;
        let e = parse_json_manifest(bare).unwrap();
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].name, "A");
        assert_eq!(e[0].wait_ms, 800);

        let wrapped = r#"{"entries":[{"path":"C:\\b.exe"}]}"#;
        let e2 = parse_json_manifest(wrapped).unwrap();
        assert_eq!(e2[0].exe, r"C:\b.exe");
        // 缺 name 时留空，由 check_one 回退到文件名
        assert_eq!(e2[0].name, "");
        assert_eq!(e2[0].wait_ms, 6000);
    }

    #[test]
    fn plain_text_is_not_mistaken_for_json() {
        assert!(parse_json_manifest(r"C:\a.exe").is_none());
    }

    #[test]
    fn missing_file_is_reported_not_panicked() {
        let r = check_one(&ProbeEntry {
            name: "不存在".into(),
            exe: r"C:\cladm-no-such-file.exe".into(),
            wait_ms: 300,
        });
        assert!(!r.ok);
        assert_eq!(r.detail, "文件不存在");
    }

    #[test]
    fn empty_path_is_rejected() {
        let r = check_one(&ProbeEntry {
            name: "空".into(),
            exe: "   ".into(),
            wait_ms: 300,
        });
        assert!(!r.ok);
    }

    #[test]
    fn real_program_is_probed() {
        // cmd.exe 不带参数会一直等待，属于"启动成功"分支。
        let r = check_one(&ProbeEntry {
            name: "cmd".into(),
            exe: r"C:\Windows\System32\cmd.exe".into(),
            wait_ms: 600,
        });
        assert!(r.ok, "cmd.exe 应判定为启动成功: {}", r.detail);
        assert!(r.elapsed_ms >= 300);
    }

    #[test]
    fn table_and_json_render() {
        let rs = vec![
            CheckResult {
                name: "A".into(),
                path: "a".into(),
                ok: true,
                detail: "ok".into(),
                elapsed_ms: 12,
            },
            CheckResult {
                name: "B".into(),
                path: "b".into(),
                ok: false,
                detail: "文件不存在".into(),
                elapsed_ms: 3,
            },
        ];
        let t = render_table(&rs);
        assert!(t.contains("通过 1，失败 1"));
        assert!(t.contains("文件不存在"));
        let j = render_json(&rs);
        assert!(j.contains("\"ok\": true"));
        assert!(j.contains("\"B\""));
    }
}
