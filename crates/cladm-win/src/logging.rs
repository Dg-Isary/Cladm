//! 按天滚动的日志写入器（服务与界面共用）。
//!
//! 不引入 `tracing-appender`：课堂环境要的是"能看、能查、不占空间"，
//! 一个按天切分 + 保留最近 N 天的写入器就够了。

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// 保留多少天的日志。
const KEEP_DAYS: usize = 14;

/// 一个按天滚动的日志写入器。
#[derive(Clone)]
pub struct DailyLog {
    inner: Arc<Mutex<DailyState>>,
    prefix: String,
}

struct DailyState {
    dir: PathBuf,
    day: String,
    file: Option<File>,
}

impl DailyLog {
    /// `prefix` 用于区分不同程序的日志文件，例如 `service` / `client` / `teach`。
    pub fn new(dir: impl Into<PathBuf>, prefix: impl Into<String>) -> Self {
        let dir = dir.into();
        let _ = fs::create_dir_all(&dir);
        Self {
            inner: Arc::new(Mutex::new(DailyState {
                dir,
                day: String::new(),
                file: None,
            })),
            prefix: prefix.into(),
        }
    }

    fn write_line(&self, buf: &[u8]) -> std::io::Result<usize> {
        let mut st = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let today = today_key();
        if st.day != today || st.file.is_none() {
            let path = st.dir.join(format!("{}-{today}.log", self.prefix));
            match OpenOptions::new().create(true).append(true).open(&path) {
                Ok(f) => {
                    st.file = Some(f);
                    st.day = today;
                }
                Err(e) => return Err(e),
            }
            prune_old_logs(&st.dir, KEEP_DAYS);
        }
        if let Some(f) = st.file.as_mut() {
            f.write_all(buf)?;
            f.flush()?;
        }
        Ok(buf.len())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for DailyLog {
    type Writer = DailyLog;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl Write for DailyLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.write_line(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Ok(mut st) = self.inner.lock() {
            if let Some(f) = st.file.as_mut() {
                f.flush()?;
            }
        }
        Ok(())
    }
}

/// 同时写文件和（可选）stderr 的写入器：服务模式下 stderr 没人看，前台调试时又必须能看见。
#[derive(Clone)]
pub struct TeeWriter {
    pub file: DailyLog,
    pub also_stderr: bool,
}

impl Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.file.write(buf)?;
        if self.also_stderr {
            let mut e = std::io::stderr();
            let _ = e.write_all(buf);
            let _ = e.flush();
        }
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()?;
        if self.also_stderr {
            let _ = std::io::stderr().flush();
        }
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TeeWriter {
    type Writer = TeeWriter;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// 初始化全局日志。重复调用只生效一次。
pub fn init_logging(
    log_dir: PathBuf,
    prefix: &str,
    also_stderr: bool,
    verbose: bool,
    default_level: &str,
) {
    use tracing_subscriber::filter::EnvFilter;
    let writer = TeeWriter {
        file: DailyLog::new(log_dir, prefix),
        also_stderr,
    };
    let level = if verbose { "debug" } else { default_level };
    // 注意：以前这里写死了 `cladm_win=warn`，而 keyboard / desktop / acl 都在这个
    // crate 里 —— 于是"全局键盘钩子已安装"这类关键 INFO 全被吞掉，
    // 卡键不报的时候完全没有线索。现在跟随调用方给的级别。
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("{level},cladm_win={level}")));
    let _ = tracing_subscriber::fmt()
        .with_writer(writer)
        .with_env_filter(filter)
        .with_timer(LocalTimer)
        .with_ansi(false)
        .with_target(false)
        .try_init();
}

fn now_ms_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 日志时间戳：**本机本地时间**（跟随系统时区）。
///
/// 之前用 tracing-subscriber 的默认计时器（UTC `…Z`），日志比系统时间差 8 小时；
/// 日志文件名 `prefix-YYYY-MM-DD.log` 也按 UTC 日期切，到了凌晨 8 点才换天。
struct LocalTimer;

impl tracing_subscriber::fmt::time::FormatTime for LocalTimer {
    fn format_time(
        &self,
        w: &mut tracing_subscriber::fmt::format::Writer<'_>,
    ) -> std::fmt::Result {
        let ms = now_ms_epoch();
        let lt = crate::sys::local_time_from_ms(ms);
        write!(
            w,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
            lt.year,
            lt.month,
            lt.day,
            lt.hour,
            lt.minute,
            lt.second,
            ms.rem_euclid(1000)
        )
    }
}

fn today_key() -> String {
    let lt = crate::sys::local_time_from_ms(now_ms_epoch());
    format!("{:04}-{:02}-{:02}", lt.year, lt.month, lt.day)
}

/// 由 Unix 天数换算公历年月日（Howard Hinnant 算法）。
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn prune_old_logs(dir: &Path, keep: usize) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("log"))
        .collect();
    files.sort();
    let excess = files.len().saturating_sub(keep);
    for p in files.into_iter().take(excess) {
        let _ = fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates_are_correct() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        // 2024-02-29（闰日）
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        // 2026-12-08
        assert_eq!(civil_from_days(20_795), (2026, 12, 8));
    }

    #[test]
    fn writes_and_reads_back() {
        let dir = std::env::temp_dir().join(format!("cladm-log-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let log = DailyLog::new(&dir, "service");
        let mut w = log.clone();
        w.write_all(b"hello\n").unwrap();
        w.flush().unwrap();
        let entries: Vec<_> = fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(entries.len(), 1);
        let body = fs::read_to_string(entries[0].path()).unwrap();
        assert!(body.contains("hello"));
        let name = entries[0].file_name().to_string_lossy().to_string();
        assert!(name.starts_with("service-"), "文件名应带前缀: {name}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prunes_beyond_keep_limit() {
        let dir = std::env::temp_dir().join(format!("cladm-log-prune-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for i in 0..(KEEP_DAYS + 5) {
            fs::write(dir.join(format!("service-2020-01-{i:02}.log")), b"x").unwrap();
        }
        prune_old_logs(&dir, KEEP_DAYS);
        let count = fs::read_dir(&dir).unwrap().count();
        assert_eq!(count, KEEP_DAYS);
        let _ = fs::remove_dir_all(&dir);
    }
}
