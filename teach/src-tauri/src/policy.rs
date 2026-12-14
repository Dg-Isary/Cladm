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
/// 极域电子教室学生端的常见进程名。
///
/// 内置在教师端（而不是让老师手打）：老师第一次打开就能直接开守护，
/// 不用去查极域到底叫什么 —— 手打还很容易拼错，导致"开了却抓不到"。
/// 极域学生端的默认进程名。
///
/// v6.0（2021 豪华版）里叫 `StudentMain.exe`；更老的版本有 `Student.exe`。
/// 这个值只用于**判断存活**，配错就会一直报"极域不见了"，所以要给对。
pub const DEFAULT_ECLASS_PROCESS: &str = "StudentMain.exe";

/// 极域学生端的默认安装路径（老师机器上实测的 v6.0 2021 豪华版位置）。
///
/// 只用于**自动拉起**：路径不存在就跳过，不会误启动别的东西。
pub const DEFAULT_ECLASS_PATH: &str =
    r"C:\Program Files (x86)\Mythware\极域课堂管理系统软件v6.0 2021豪华版\StudentMain.exe";

pub fn initial_config() -> AgentConfig {
    let mut cfg = AgentConfig::default();
    cfg.block.exes = LEGACY_BLOCK_TEMPLATE.iter().map(|s| s.to_string()).collect();
    // 名单先填好但不启用：老师看完再决定开不开，避免一上手就误拦。
    cfg.block.enabled = false;
    // 极域进程名与安装路径都内置，但守护功能本身仍然默认关闭。
    cfg.eclass.process_name = DEFAULT_ECLASS_PROCESS.to_string();
    cfg.eclass.exe_paths = vec![DEFAULT_ECLASS_PATH.to_string()];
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
        // 老配置迁移：以前极域进程名要老师手打，多数人留空 →
        // 结果是"开了守护但抓不到"。这里给空值补上内置默认。
        if cfg.eclass.process_name.trim().is_empty() {
            cfg.eclass.process_name = DEFAULT_ECLASS_PROCESS.to_string();
        }
        // 同理：老配置里程序路径是空的，等于"只能告警不能拉起"。
        // 补上内置路径（不存在也没关系，拉起时本来就会跳过）。
        if cfg.eclass.exe_paths.iter().all(|p| p.trim().is_empty()) {
            cfg.eclass.exe_paths = vec![DEFAULT_ECLASS_PATH.to_string()];
        }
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
    fn eclass_process_defaults_to_builtin() {
        // 老师不用手打极域进程名。
        assert_eq!(initial_config().eclass.process_name, DEFAULT_ECLASS_PROCESS);
        assert!(!DEFAULT_ECLASS_PROCESS.is_empty());
    }

    #[test]
    fn eclass_path_defaults_to_builtin() {
        // 老师不该手打极域路径：v6.0 2021 豪华版的默认位置直接内置。
        let c = initial_config();
        assert_eq!(c.eclass.exe_paths.len(), 1);
        assert!(c.eclass.exe_paths[0].ends_with("StudentMain.exe"));
        assert!(c.eclass.exe_paths[0].contains("Mythware"));
    }

    #[test]
    fn blank_eclass_process_is_migrated_on_load() {
        let d = tmp("eclass-migrate");
        // 模拟老配置：进程名为空。
        let mut cfg = AgentConfig::default();
        cfg.eclass.process_name = String::new();
        std::fs::write(
            d.join("policy.json"),
            serde_json::to_vec_pretty(&cfg).unwrap(),
        )
        .unwrap();
        let p = Policy::load(&d);
        assert_eq!(p.get().eclass.process_name, DEFAULT_ECLASS_PROCESS);
        let _ = std::fs::remove_dir_all(&d);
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
