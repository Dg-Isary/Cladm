//! 本地路径、配置持久化与日志落盘。
//!
//! 关键背景：**学生机有还原保护**，重启后系统盘回到基线。因此这里的 `root`
//! 只是"易失缓冲 + 本地配置"，真正的记录在教师端。`spool_dir` 允许指向不受
//! 还原保护的分区，让断网期间的事件能撑过重启。
//!
//! 日志实现本身在 `cladm_win::logging`，两个程序共用同一套策略。

use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;

use cladm_proto::{AgentConfig, DEFAULT_TEACHER_PORT};


/// 本地数据目录布局。
#[derive(Clone, Debug)]
pub struct Paths {
    pub root: PathBuf,
}

impl Paths {
    /// 默认根目录：`%ProgramData%\cladm`。
    ///
    /// 用 ProgramData 而不是 Program Files，是因为服务要在这里写 spool 和日志，
    /// 而 Program Files 受 WRP 保护。
    pub fn default_root() -> PathBuf {
        let base = std::env::var("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(r"C:\ProgramData"));
        base.join("cladm")
    }

    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn ensure(&self) -> std::io::Result<()> {
        fs::create_dir_all(&self.root)?;
        fs::create_dir_all(self.log_dir())?;
        // control 目录：`cladm-client.exe -exit` 的标记写在这里（需要学生可写）。
        fs::create_dir_all(self.root.join(cladm_win::sys::CONTROL_DIR))?;
        Ok(())
    }

    pub fn config_file(&self) -> PathBuf {
        self.root.join("config.json")
    }

    /// 保留给排查与测试用；主流程直接用 spool 目录。
    #[allow(dead_code)]
    pub fn spool_file(&self) -> PathBuf {
        self.root.join("spool.ndjson")
    }

    /// 策略里指定了 spool 目录时用它（当前版本主流程走默认目录，保留给测试与后续切换）。
    #[allow(dead_code)]
    pub fn spool_dir(&self, cfg: &AgentConfig) -> PathBuf {
        cfg.spool_dir
            .as_deref()
            .map(|s| PathBuf::from(s.trim()))
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| self.root.clone())
    }

    pub fn log_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    pub fn client_exe(&self) -> PathBuf {
        self.root.join("cladm-client.exe")
    }

    /// 程序所在目录（服务与互锁副本的落地处）。
    ///
    /// 与 `root` 分开是有意的：程序目录要配成"学生只能读、不能改"，
    /// 而 `root`（日志、spool、配置）必须对学生可写。混在一起就等于
    /// 让学生能删掉互锁进程的二进制。
    pub fn exe_dir(&self) -> PathBuf {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| self.root.clone())
    }

    /// 备份目录：只有 SYSTEM/管理员可写，供服务还原被篡改的副本。
    pub fn backup_dir(&self) -> PathBuf {
        self.root.join("backup")
    }

    /// 读取本地缓存的策略；不存在或损坏时返回默认值。
    ///
    /// 容忍 BOM：`config.json` 可能被老师用记事本改过。
    pub fn load_config(&self) -> AgentConfig {
        let path = self.config_file();
        match fs::read_to_string(&path) {
            Ok(s) => match cladm_proto::parse_json_tolerant::<AgentConfig>(&s) {
                Some(c) => c.normalized(),
                None => {
                    tracing::warn!("配置文件解析失败，改用默认策略");
                    default_config()
                }
            },
            Err(_) => default_config(),
        }
    }

    /// 原子写入策略（先写临时文件再改名），避免掉电留下半截 JSON。
    pub fn save_config(&self, cfg: &AgentConfig) -> std::io::Result<()> {
        let path = self.config_file();
        let tmp = path.with_extension("json.tmp");
        let body = serde_json::to_vec_pretty(cfg)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        {
            let mut f = File::create(&tmp)?;
            f.write_all(&body)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &path)?;
        Ok(())
    }
}

/// 默认策略：安全、可用的初始值。
///
/// **不写死教师端地址**：`teacher_addr` 默认是 `None`，学生端启动后靠
/// UDP 广播自动发现教师端，由教师端应答里带上它**实际监听的地址与端口**。
/// 写死地址会同时带来两个问题：换网段就静默失联，而且配置一有值就再也不会
/// 走发现流程 —— 等于把自动发现废掉了。
pub fn default_config() -> AgentConfig {
    AgentConfig::default().normalized()
}

/// 把教师端地址拆成 `(host, port)`。接受 `host:port`、裸 `host`、`[v6]:port`。
pub fn parse_addr(addr: &str) -> (String, u16) {
    let addr = addr.trim();
    match addr.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => (
            h.trim_matches(['[', ']']).to_string(),
            p.parse().unwrap_or(DEFAULT_TEACHER_PORT),
        ),
        _ => (addr.to_string(), DEFAULT_TEACHER_PORT),
    }
}

/// 当前 Unix 毫秒时间戳。
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 初始化服务日志。
pub fn init_logging(log_dir: PathBuf, also_stderr: bool, verbose: bool) {
    cladm_win::logging::init_logging(log_dir, "service", also_stderr, verbose, "info");
}

#[cfg(test)]
mod tests {
    use super::*;
    use cladm_win::logging::civil_from_days;

    #[test]
    fn addr_parsing() {
        assert_eq!(
            parse_addr("192.168.128.240:5101"),
            ("192.168.128.240".to_string(), 5101)
        );
        assert_eq!(
            parse_addr("10.0.0.5"),
            ("10.0.0.5".to_string(), DEFAULT_TEACHER_PORT)
        );
        assert_eq!(parse_addr("[::1]:5200"), ("::1".to_string(), 5200));
    }

    #[test]
    fn civil_dates_are_correct() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
    }

    #[test]
    fn default_config_is_normalized_and_has_no_hardcoded_teacher() {
        let c = default_config();
        // 关键：默认必须没有教师端地址，否则发现流程永远轮不到。
        assert_eq!(
            c.teacher_addr, None,
            "默认配置不得写死教师端地址，否则自动发现形同虚设"
        );
        assert_eq!(c.key.stuck_ms, 3000);
    }

    #[test]
    fn save_and_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("cladm-cfg-{}", std::process::id()));
        let p = Paths::new(&dir);
        p.ensure().unwrap();
        let mut c = default_config();
        c.key.stuck_ms = 4500;
        p.save_config(&c).unwrap();
        let back = p.load_config();
        assert_eq!(back.key.stuck_ms, 4500);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn spool_dir_override_is_respected() {
        let p = Paths::new(r"C:\ProgramData\cladm");
        let mut c = default_config();
        assert_eq!(p.spool_dir(&c), PathBuf::from(r"C:\ProgramData\cladm"));
        c.spool_dir = Some(r"D:\cladm-data".into());
        assert_eq!(p.spool_dir(&c), PathBuf::from(r"D:\cladm-data"));
    }
}
