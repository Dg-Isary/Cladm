//! 教师端策略：当前 `AgentConfig` 的持有、持久化与版本推进。
//!
//! 学生端出厂不带任何规则，所以"首次连接就下发"是这里的职责：
//! 学生一握手，立刻把当前策略推过去。

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use anyhow::Result;
use cladm_proto::{AgentConfig, LEGACY_BLOCK_TEMPLATE};

/// 新建策略时的初始模板。
///
/// 注意：`LEGACY_BLOCK_TEMPLATE` 只在**教师端**使用（旧 `DIS_MC.bat` 那 5 条）。
/// 学生端不得内置它 —— 那会变成"客户端自带规则"。
pub fn initial_config() -> AgentConfig {
    let mut cfg = AgentConfig::default();
    cfg.block.exes = LEGACY_BLOCK_TEMPLATE.iter().map(|s| s.to_string()).collect();
    // 名单先填好但不启用：老师看完再决定开不开，避免一上手就误拦。
    cfg.block.enabled = false;
    cfg
}

pub struct Policy {
    path: PathBuf,
    current: RwLock<AgentConfig>,
}

impl Policy {
    pub fn load(root: &Path) -> Self {
        let path = root.join("policy.json");
        let mut cfg = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| cladm_proto::parse_json_tolerant::<AgentConfig>(&s))
            .unwrap_or_else(initial_config);
        cfg = cfg.normalized();
        if cfg.rev == 0 {
            cfg.rev = 1;
        }
        Self {
            path,
            current: RwLock::new(cfg),
        }
    }

    pub fn get(&self) -> AgentConfig {
        self.current
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 应用新策略：推进版本号、落盘，返回新版本。
    ///
    /// 版本号必须单调递增且**由教师端唯一分配**：学生端靠它判断"我拿到的是不是最新"。
    pub fn apply(&self, mut cfg: AgentConfig) -> Result<AgentConfig> {
        {
            let mut cur = self.current.write().unwrap_or_else(|p| p.into_inner());
            let next_rev = cur.rev.saturating_add(1);
            cfg.rev = next_rev;
            cfg = cfg.normalized();
            *cur = cfg.clone();
        }
        self.save()?;
        Ok(cfg)
    }

    pub fn save(&self) -> Result<()> {
        let cfg = self.get();
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_vec_pretty(&cfg)?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, &body)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    /// 策略文件路径（供诊断/日志使用）。
    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cladm-policy-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn initial_config_carries_legacy_template_but_disabled() {
        let c = initial_config();
        assert!(!c.block.enabled, "不该一上手就启用拦截");
        assert_eq!(c.block.exes.len(), LEGACY_BLOCK_TEMPLATE.len());
        assert!(c.block.exes.iter().any(|e| e == "javaw.exe"));
    }

    #[test]
    fn rev_increments_on_each_apply() {
        let d = tmp("rev");
        let p = Policy::load(&d);
        let r0 = p.get().rev;
        let c1 = p.apply(AgentConfig::default()).unwrap();
        assert_eq!(c1.rev, r0 + 1);
        let c2 = p.apply(AgentConfig::default()).unwrap();
        assert_eq!(c2.rev, r0 + 2);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn policy_survives_reload() {
        let d = tmp("persist");
        {
            let p = Policy::load(&d);
            let mut cfg = AgentConfig::default();
            cfg.key.stuck_ms = 4200;
            p.apply(cfg).unwrap();
        }
        let p2 = Policy::load(&d);
        assert_eq!(p2.get().key.stuck_ms, 4200);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn config_with_bom_still_loads() {
        let d = tmp("bom");
        let path = d.join("policy.json");
        let body = serde_json::to_string_pretty(&AgentConfig::default()).unwrap();
        std::fs::write(&path, format!("\u{feff}{body}")).unwrap();
        let p = Policy::load(&d);
        assert!(p.get().rev >= 1);
        let _ = std::fs::remove_dir_all(&d);
    }
}
