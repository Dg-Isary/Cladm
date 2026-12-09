//! 互锁进程名册（服务生成、各进程共读）。
//!
//! 为什么要随机名：学生最常见的做法是按已知名字查杀（`taskkill /im cladm-client.exe`）
//! 或按名字搜文件删除。名字随机后这类脚本全部失效，学生得逐个找出三个进程才能动。
//!
//! 名册里除了路径还存了大小与 CRC32 指纹：进程在拉起同伴之前先验指纹，
//! 发现被替换/截断就用备份副本还原，于是"改名 + 换内容"这种绕过也会被拉回。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// 悬浮编号条（Tauri 界面）。
pub const ROLE_OVERLAY: &str = "overlay";
/// 键盘采集 + IPC 上报（无窗口）。
pub const ROLE_KEYMON: &str = "keymon";
/// 纯看门狗。
pub const ROLE_WATCH: &str = "watch";

/// 全部角色，按启动顺序排列。
pub const ALL_ROLES: [&str; 3] = [ROLE_OVERLAY, ROLE_KEYMON, ROLE_WATCH];

/// 名册中的一个进程。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RosterEntry {
    pub role: String,
    /// 随机后的文件名（含 `.exe`）。
    pub file_name: String,
    /// 绝对路径。
    pub path: String,
    /// 拉起时使用的命令行参数（`--role X --data-dir Y`）。
    ///
    /// 必须随名册保存：互锁进程互相拉起对方时要原样传递，
    /// 否则复活的进程会退回默认角色和默认目录。
    #[serde(default)]
    pub args: String,
    /// 备份副本路径，用于被篡改时还原。
    #[serde(default)]
    pub backup: String,
    pub size: u64,
    pub crc32: u32,
}

impl RosterEntry {
    pub fn path_buf(&self) -> PathBuf {
        PathBuf::from(&self.path)
    }

    pub fn backup_buf(&self) -> Option<PathBuf> {
        if self.backup.trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(&self.backup))
        }
    }
}

/// 一台机器上的三进程名册。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Roster {
    pub rev: u64,
    pub entries: Vec<RosterEntry>,
    /// 轮询区间的下界（毫秒）。各进程在 [min, max] 内随机取间隔，
    /// 避免三个看门狗同时盲区。
    pub poll_min_ms: u64,
    pub poll_max_ms: u64,
}

impl Default for Roster {
    fn default() -> Self {
        Self {
            rev: 0,
            entries: Vec::new(),
            poll_min_ms: 180,
            poll_max_ms: 420,
        }
    }
}

impl Roster {
    pub fn entry(&self, role: &str) -> Option<&RosterEntry> {
        self.entries.iter().find(|e| e.role == role)
    }

    /// 除自己以外的所有成员 —— 全互联：每个人盯住其余每个人。
    pub fn peers(&self, self_role: &str) -> Vec<&RosterEntry> {
        self.entries
            .iter()
            .filter(|e| !e.role.eq_ignore_ascii_case(self_role))
            .collect()
    }

    pub fn is_complete(&self) -> bool {
        ALL_ROLES.iter().all(|r| self.entry(r).is_some())
    }

    /// 名册文件路径。
    pub fn path_in(data_dir: &Path) -> PathBuf {
        data_dir.join("roster.json")
    }

    pub fn load(data_dir: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(Self::path_in(data_dir)).ok()?;
        // 容忍 BOM：安装脚本、记事本、PowerShell 都可能带上它。
        super::parse_json_tolerant::<Roster>(&text)
    }

    /// 原子写入。
    pub fn save(&self, data_dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(data_dir)?;
        let path = Self::path_in(data_dir);
        let tmp = path.with_extension("tmp");
        let body = serde_json::to_vec_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&body)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &path)
    }
}

// ---------------------------------------------------------------------------
// 随机文件名
// ---------------------------------------------------------------------------

fn entropy_seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x2545_F491_4F6C_DD1D);
    nanos
        ^ ((std::process::id() as u64) << 21)
        ^ (std::process::id() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

/// xorshift64*：不引入 rand 依赖，够用即可（不是密码学随机）。
struct Rng(u64);

impl Rng {
    fn new() -> Self {
        Self(entropy_seed() | 1)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn pick(&mut self, set: &[u8]) -> u8 {
        set[(self.next_u64() % set.len() as u64) as usize]
    }
}

/// 生成一个随机可执行文件名，形如 `k7f2mqxe.exe`。
///
/// 刻意**不**模仿系统进程名（svchost、csrss 之类）：那属于伪装成系统文件，
/// 会被杀软按恶意行为处理，也让老师日后根本无法辨认自己的进程。
pub fn random_file_name() -> String {
    const LETTERS: &[u8] = b"abcdefghijkmnopqrstuvwxyz"; // 去掉 l，避免和 1 混
    const ALNUM: &[u8] = b"abcdefghijkmnopqrstuvwxyz23456789";
    let mut rng = Rng::new();
    let mut s = String::with_capacity(12);
    s.push(rng.pick(LETTERS) as char);
    for _ in 0..7 {
        s.push(rng.pick(ALNUM) as char);
    }
    s.push_str(".exe");
    s
}

/// 在目标目录里挑一个不与现有文件冲突的随机名。
pub fn unique_file_name(dir: &Path) -> String {
    for _ in 0..64 {
        let name = random_file_name();
        if !dir.join(&name).exists() {
            return name;
        }
    }
    // 极端情况下的兜底：加时间戳。
    format!("g{}.exe", entropy_seed() % 100_000_000)
}

#[cfg(test)]
mod tests {
    /// 测试用临时目录。
    ///
    /// 优先放工作区 `target/test-tmp`：沙箱模式与完全权限模式下都可写；
    /// 系统临时目录在部分受限环境下会被拒绝（实测 code 5），所以只作兜底。
    fn test_dir(name: String) -> std::path::PathBuf {
        let base = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp");
        let p = base.join(&name);
        if std::fs::create_dir_all(&p).is_ok() {
            return p;
        }
        let p = std::env::temp_dir().join(name);
        let _ = std::fs::create_dir_all(&p);
        p
    }

    use super::*;

    #[test]
    fn random_names_have_expected_shape() {
        for _ in 0..32 {
            let n = random_file_name();
            assert!(n.ends_with(".exe"));
            assert_eq!(n.len(), 12, "8 位主干 + .exe: {n}");
            assert!(n.chars().next().unwrap().is_ascii_lowercase());
            assert!(n.chars().all(|c| c.is_ascii_alphanumeric() || c == '.'));
        }
    }

    #[test]
    fn names_are_not_constant() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..64 {
            seen.insert(random_file_name());
        }
        assert!(seen.len() > 50, "随机名重复过多: {}", seen.len());
    }

    #[test]
    fn does_not_impersonate_system_binaries() {
        let banned = ["svchost", "csrss", "lsass", "winlogon", "services", "explorer"];
        for _ in 0..64 {
            let n = random_file_name().to_ascii_lowercase();
            for b in banned {
                assert!(!n.starts_with(b), "随机名不应长得像系统进程: {n}");
            }
        }
    }

    #[test]
    fn roster_roundtrip_and_peers() {
        let dir = test_dir(format!("cladm-roster-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let r = Roster {
            rev: 3,
            entries: ALL_ROLES
                .iter()
                .map(|role| RosterEntry {
                    role: (*role).to_string(),
                    file_name: random_file_name(),
                    path: format!(r"C:\ProgramData\cladm\{role}.exe"),
                    args: format!("--role {role} --data-dir C:\\ProgramData\\cladm"),
                    backup: String::new(),
                    size: 100,
                    crc32: 7,
                })
                .collect(),
            ..Default::default()
        };
        r.save(&dir).unwrap();
        let back = Roster::load(&dir).unwrap();
        assert!(back.is_complete());
        assert_eq!(back.rev, 3);
        assert_eq!(back.peers(ROLE_WATCH).len(), 2);
        assert_eq!(back.entry(ROLE_KEYMON).unwrap().role, ROLE_KEYMON);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_roster_is_none_not_panic() {
        let dir = test_dir("cladm-roster-nonexistent-xyz".to_string()).join("__none__");
        assert!(Roster::load(&dir).is_none());
    }

    #[test]
    fn roster_with_bom_still_loads() {
        // 记事本/PowerShell 写出的文件常带 BOM，不能因此判为"名册缺失"。
        let dir = test_dir(format!("cladm-bom-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let r = Roster {
            rev: 9,
            entries: Vec::new(),
            ..Default::default()
        };
        let body = serde_json::to_string_pretty(&r).unwrap();
        let mut with_bom = String::from("\u{feff}");
        with_bom.push_str(&body);
        std::fs::write(Roster::path_in(&dir), with_bom).unwrap();
        let back = Roster::load(&dir).expect("带 BOM 的名册也应能加载");
        assert_eq!(back.rev, 9);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
