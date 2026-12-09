//! 教师端端口协商。
//!
//! 设计原则：**没有任何"必须占用"的固定端口**。
//!
//! * 学生端回传通道（TCP）由系统分配空闲端口，教师端把**实际**端口放进
//!   发现应答里告诉学生端 —— 学生端从不需要知道 5101 这种数字。
//! * 扩展上报通道（HTTP）同理，实际地址显示在控制台上，老师照着填进扩展。
//! * 发现应答（UDP）是唯一必须"双方事先说好"的会合点，所以优先复用上次成功的
//!   端口，占用就从一段小范围里挑一个；学生端把整段都探一遍。
//!
//! 上次用过的端口记在 `ports.json`，重启后优先复用，避免扩展/学生端因为
//! 端口天天变而失联。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::server;

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct Ports {
    pub agent: Option<u16>,
    pub http: Option<u16>,
    pub discover: Option<u16>,
}

/// 绑定结果与失败原因（失败要显示在控制台上，而不是静默降级）。
pub struct Bound {
    pub agent: Option<u16>,
    pub http: Option<u16>,
    pub discover: Option<u16>,
    pub errors: Vec<String>,
}

fn path(root: &Path) -> PathBuf {
    root.join("ports.json")
}

fn load(root: &Path) -> Ports {
    std::fs::read_to_string(path(root))
        .ok()
        .and_then(|s| cladm_proto::parse_json_tolerant::<Ports>(&s))
        .unwrap_or_default()
}

fn save(root: &Path, p: &Ports) {
    if let Ok(body) = serde_json::to_vec_pretty(p) {
        let _ = std::fs::create_dir_all(root);
        let _ = std::fs::write(path(root), body);
    }
}

/// 发现端口的候选序列：上次成功的 → 默认起点 → 起点之后的一小段。
fn discover_candidates(saved: Option<u16>) -> Vec<u16> {
    let (first, last) = cladm_proto::DISCOVER_PORT_RANGE;
    let mut v: Vec<u16> = Vec::new();
    // 注意：Vec::dedup 只去掉**相邻**重复，所以这里按"是否已存在"逐个判重。
    if let Some(p) = saved {
        if p != 0 {
            v.push(p);
        }
    }
    for p in first..=last {
        if !v.contains(&p) {
            v.push(p);
        }
    }
    v
}

/// 依次尝试绑定三个监听器。任何一步失败都不 panic，记录原因继续。
pub fn bind(ctx: Arc<server::Ctx>, root: &Path) -> Bound {
    let saved = load(root);
    let mut errors = Vec::new();

    // 1) 学生端回传通道：先试上次端口，失败就让系统分配。
    let agent = match server::spawn_agent_listener(ctx.clone(), saved.agent.unwrap_or(0)) {
        Ok(p) => Some(p),
        Err(e) => {
            errors.push(format!("学生端端口 {} 绑定失败（{e}），改由系统分配", saved.agent.unwrap_or(0)));
            match server::spawn_agent_listener(ctx.clone(), 0) {
                Ok(p) => Some(p),
                Err(e2) => {
                    errors.push(format!("学生端端口分配失败：{e2}"));
                    None
                }
            }
        }
    };
    let agent_port = agent.unwrap_or(0);

    // 2) 扩展上报通道：同样协商。
    let http = match server::spawn_http_listener(ctx.clone(), saved.http.unwrap_or(0)) {
        Ok(p) => Some(p),
        Err(e) => {
            errors.push(format!("扩展端口绑定失败（{e}），改由系统分配"));
            match server::spawn_http_listener(ctx.clone(), 0) {
                Ok(p) => Some(p),
                Err(e2) => {
                    errors.push(format!("扩展端口分配失败：{e2}"));
                    None
                }
            }
        }
    };
    // HTTP 端口回填进 Ctx：握手时要把它发给学生端，扩展靠它自动找上报地址。
    ctx.http_port
        .store(http.unwrap_or(0), std::sync::atomic::Ordering::Relaxed);

    // 3) 发现应答：会合点，必须挑一个能用的。
    let mut discover = None;
    for cand in discover_candidates(saved.discover) {
        match server::spawn_discovery_listener(agent_port, http.unwrap_or(0), cand) {
            Ok(p) => {
                discover = Some(p);
                break;
            }
            Err(e) => {
                // 只记最后一次，避免刷屏；这一段通常只会有一次冲突。
                errors.push(format!("发现端口 {cand} 不可用（{e}）"));
            }
        }
    }

    save(
        root,
        &Ports {
            agent,
            http,
            discover,
        },
    );
    Bound {
        agent,
        http,
        discover,
        errors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_put_saved_first_and_dedup() {
        let v = discover_candidates(Some(5105));
        assert_eq!(v[0], 5105);
        assert!(v.contains(&5102) && v.contains(&5112));
        let mut sorted = v.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), v.len(), "不应有重复候选");

        let none = discover_candidates(None);
        assert_eq!(none.first().copied(), Some(5102));
    }

    #[test]
    fn ports_roundtrip() {
        let dir = std::env::temp_dir().join(format!("cladm-ports-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        save(
            &dir,
            &Ports {
                agent: Some(40001),
                http: Some(40002),
                discover: Some(5103),
            },
        );
        let back = load(&dir);
        assert_eq!(back.agent, Some(40001));
        assert_eq!(back.http, Some(40002));
        assert_eq!(back.discover, Some(5103));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_or_corrupt_file_yields_defaults() {
        let dir = std::env::temp_dir().join(format!("cladm-ports2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(load(&dir).agent.is_none());
        std::fs::write(path(&dir), b"{not json").unwrap();
        assert!(load(&dir).http.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
