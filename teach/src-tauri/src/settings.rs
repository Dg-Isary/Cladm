//! 教师端本机设置（不下发给学生端）。
//!
//! 目前只有一项：**绑定对外公布的 IP**。
//!
//! 为什么需要：教师机多网卡（有线 + 无线 + 虚拟网卡）时，"我该告诉学生哪个地址"
//! 没有唯一正确答案。默认行为是**不绑定** —— 发现应答里报 `0.0.0.0`，
//! 学生端用**回包源地址**连回来，那一定是收到广播的那块网卡，必然可达。
//! 只有在 NAT / 只允许某个网段等特殊拓扑下，才需要老师显式绑定。

use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct TeacherSettings {
    /// 绑定的对外 IP；`None` 或空串表示不绑定。
    #[serde(default)]
    pub advertise_ip: Option<String>,
}

fn path(root: &Path) -> PathBuf {
    root.join("teacher-settings.json")
}

pub fn load(root: &Path) -> TeacherSettings {
    std::fs::read_to_string(path(root))
        .ok()
        .and_then(|s| cladm_proto::parse_json_tolerant::<TeacherSettings>(&s))
        .map(|mut s| {
            s.advertise_ip = s
                .advertise_ip
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty());
            s
        })
        .unwrap_or_default()
}

pub fn save(root: &Path, s: &TeacherSettings) -> Result<()> {
    std::fs::create_dir_all(root)?;
    let body = serde_json::to_vec_pretty(s)?;
    std::fs::write(path(root), body)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_yields_unbound() {
        let d = std::env::temp_dir().join(format!("cladm-ts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        assert!(load(&d).advertise_ip.is_none());
    }

    #[test]
    fn roundtrip_and_blank_is_unbound() {
        let d = std::env::temp_dir().join(format!("cladm-ts2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        save(
            &d,
            &TeacherSettings {
                advertise_ip: Some("192.168.1.10".into()),
            },
        )
        .unwrap();
        assert_eq!(load(&d).advertise_ip.as_deref(), Some("192.168.1.10"));

        // 空白等于不绑定。
        save(
            &d,
            &TeacherSettings {
                advertise_ip: Some("   ".into()),
            },
        )
        .unwrap();
        assert!(load(&d).advertise_ip.is_none());
        let _ = std::fs::remove_dir_all(&d);
    }
}
