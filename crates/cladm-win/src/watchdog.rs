//! 三进程互锁看门狗。
//!
//! 拓扑是全互联而不是环形：A 盯 B、C；B 盯 A、C；C 盯 A、B。
//! 环形（A→B→C→A）在"同时杀掉 A 和 B"时会断链，全互联则只要还剩一个活口
//! 就能把另外两个都拉回来。
//!
//! 各进程的轮询间隔在名册给的区间内随机，因此三个进程的"盲区时刻"不重合；
//! 想一次性杀干净必须在极短时间内完成，而服务进程（SYSTEM）还会兜一层。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use cladm_proto::roster::{Roster, RosterEntry};

/// 连续的拉起失败不要形成风暴。
const MAX_BACKOFF: Duration = Duration::from_secs(8);

/// CRC32（IEEE 802.3）。用于判断同伴二进制是否被替换/截断。
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// 计算文件的大小与 CRC32。
pub fn fingerprint(path: &Path) -> Option<(u64, u32)> {
    let data = std::fs::read(path).ok()?;
    Some((data.len() as u64, crc32(&data)))
}

/// 该条目对应的文件是否与名册记录一致。
pub fn entry_matches(e: &RosterEntry) -> bool {
    match fingerprint(&e.path_buf()) {
        Some((size, crc)) => size == e.size && crc == e.crc32,
        None => false,
    }
}

/// 同伴是否在运行（按进程名精确匹配；名字是随机的，不会误伤）。
pub fn peer_running(e: &RosterEntry) -> bool {
    !e.file_name.trim().is_empty() && crate::process::is_running(&e.file_name)
}

/// 用备份副本还原被篡改的文件。
pub fn restore_from_backup(e: &RosterEntry) -> Result<()> {
    let Some(backup) = e.backup_buf() else {
        anyhow::bail!("{} 没有备份副本可用", e.role);
    };
    let (bsize, bcrc) = fingerprint(&backup).ok_or_else(|| {
        anyhow::anyhow!("备份副本不可读: {}", backup.display())
    })?;
    if bsize != e.size || bcrc != e.crc32 {
        anyhow::bail!("备份副本本身也已被改动，拒绝用它还原: {}", backup.display());
    }
    let target = e.path_buf();
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(&backup, &target)?;
    Ok(())
}

/// 确保某个同伴在运行；返回是否真的执行了拉起。
pub fn ensure_peer(e: &RosterEntry, data_dir: &Path) -> Result<bool> {
    if crate::sys::kill_switch_present() {
        // 紧急停止标记在：谁也不要再拉谁。
        return Ok(false);
    }
    if crate::sys::stop_all_requested(data_dir) {
        // 全局停止中：谁也不要再拉谁。
        return Ok(false);
    }
    if e.role == cladm_proto::roster::ROLE_OVERLAY && crate::sys::overlay_disabled(data_dir) {
        // 被 `-exit` 要求关闭：不要再把它拉回来
        return Ok(false);
    }
    if peer_running(e) {
        return Ok(false);
    }
    if !entry_matches(e) {
        // 文件不在或被改过：先尝试还原，还原不了再直接拉起（可能本来就是新装的）。
        match restore_from_backup(e) {
            Ok(()) => tracing::warn!("{} 的文件与指纹不符，已用备份还原", e.role),
            Err(err) => tracing::debug!("{} 无法还原（{err}），仍尝试拉起", e.role),
        }
    }
    crate::process::spawn_detached(&e.path, e.args.trim())?;
    Ok(true)
}

/// 往本地文件追加一条互锁事件，由服务进程消费后转成正式日志。
///
/// 走文件而不是 IPC：IPC 可能正好断着，而被篡改这件事本身必须留痕。
pub fn log_event(data_dir: &Path, what: &str, detail: &str) {
    let path = data_dir.join("guard-events.ndjson");
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let line = format!(
        "{{\"ts_ms\":{ts},\"what\":{},\"detail\":{}}}\n",
        json_str(what),
        json_str(detail)
    );
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 随机轮询间隔。
fn next_interval(roster: &Roster) -> Duration {
    let lo = roster.poll_min_ms.max(50);
    let hi = roster.poll_max_ms.max(lo);
    // 用当前时间做抖动源即可，不需要高质量随机。
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let span = hi - lo;
    let pick = if span == 0 { 0 } else { nanos % (span + 1) };
    Duration::from_millis(lo + pick)
}

/// 互锁主循环：一直盯住其余成员，直到 `stop` 置位。
pub fn run_mesh(roster: Roster, self_role: String, data_dir: PathBuf, stop: Arc<AtomicBool>) {
    let mut failures: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    let mut last_notice = Instant::now() - Duration::from_secs(600);

    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(next_interval(&roster));

        // 紧急停止：安装目录出现 cladm.stop。
        if crate::sys::kill_switch_present() {
            tracing::warn!("检测到 {}，{} 紧急停止", crate::sys::KILL_SWITCH_FILE, self_role);
            stop.store(true, Ordering::Relaxed);
            break;
        }

        // 全局停止：置位 stop 并退出循环 —— 本进程随之结束，
        // 这样 keymon / watch / overlay 都不会再互相拉起。
        if crate::sys::stop_all_requested(&data_dir) {
            tracing::info!("检测到全局停止标记，{self_role} 退出互锁");
            stop.store(true, Ordering::Relaxed);
            break;
        }

        for peer in roster.peers(&self_role) {
            if peer_running(peer) {
                failures.remove(&peer.role);
                continue;
            }
            // 退避：同一个同伴连续失败时降低重试频率。
            let n = failures.entry(peer.role.clone()).or_insert(0);
            *n = n.saturating_add(1);
            if *n > 1 {
                let backoff = Duration::from_millis(200u64 * (*n as u64).min(40));
                if backoff > MAX_BACKOFF {
                    if last_notice.elapsed() >= Duration::from_secs(60) {
                        last_notice = Instant::now();
                        tracing::warn!("{} 连续 {} 次拉起失败，仍在重试", peer.role, n);
                    }
                }
            }

            match ensure_peer(peer, &data_dir) {
                Ok(true) => {
                    tracing::warn!("检测到 {} 不在运行，已重新拉起", peer.role);
                    log_event(
                        &data_dir,
                        "peer_restarted",
                        &format!("{} 被结束或未启动，由 {} 拉起", peer.role, self_role),
                    );
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::debug!("拉起 {} 失败: {e}", peer.role);
                    log_event(
                        &data_dir,
                        "peer_restart_failed",
                        &format!("{} 拉起失败: {e}", peer.role),
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cladm_proto::roster;

    #[test]
    fn crc32_known_vectors() {
        // 标准测试向量
        assert_eq!(crc32(b""), 0x0000_0000);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b"a"), 0xE8B7_BE43);
    }

    #[test]
    fn fingerprint_detects_change() {
        let dir = std::env::temp_dir().join(format!("cladm-fp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.bin");
        std::fs::write(&p, b"hello").unwrap();
        let (size, crc) = fingerprint(&p).unwrap();
        assert_eq!(size, 5);
        std::fs::write(&p, b"hellO").unwrap();
        let (_, crc2) = fingerprint(&p).unwrap();
        assert_ne!(crc, crc2, "内容变化必须反映到指纹");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restored_backup_matches_roster() {
        let dir = std::env::temp_dir().join(format!("cladm-restore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("good.exe");
        std::fs::write(&good, b"MZ-fake-binary").unwrap();
        let (size, crc) = fingerprint(&good).unwrap();

        let target = dir.join("live.exe");
        std::fs::write(&target, b"tampered").unwrap();

        let entry = RosterEntry {
            role: roster::ROLE_WATCH.into(),
            file_name: "live.exe".into(),
            path: target.to_string_lossy().to_string(),
            args: "--role watch --data-dir .".into(),
            backup: good.to_string_lossy().to_string(),
            size,
            crc32: crc,
        };
        assert!(!entry_matches(&entry), "被改过的文件不该通过校验");
        restore_from_backup(&entry).unwrap();
        assert!(entry_matches(&entry), "还原后应与名册一致");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_to_restore_from_corrupt_backup() {
        let dir = std::env::temp_dir().join(format!("cladm-badbackup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let backup = dir.join("b.exe");
        std::fs::write(&backup, b"not-the-original").unwrap();
        let entry = RosterEntry {
            role: roster::ROLE_KEYMON.into(),
            file_name: "t.exe".into(),
            path: dir.join("t.exe").to_string_lossy().to_string(),
            args: String::new(),
            backup: backup.to_string_lossy().to_string(),
            size: 999,
            crc32: 12345,
        };
        assert!(restore_from_backup(&entry).is_err(), "备份本身不对时必须拒绝");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn interval_stays_within_bounds() {
        let r = Roster {
            poll_min_ms: 180,
            poll_max_ms: 420,
            ..Default::default()
        };
        for _ in 0..50 {
            let d = next_interval(&r).as_millis() as u64;
            assert!((180..=420).contains(&d), "间隔越界: {d}");
        }
    }

    #[test]
    fn zero_span_does_not_panic() {
        let r = Roster {
            poll_min_ms: 200,
            poll_max_ms: 200,
            ..Default::default()
        };
        assert_eq!(next_interval(&r).as_millis(), 200);
    }

    #[test]
    fn guard_event_log_is_valid_ndjson() {
        let dir = std::env::temp_dir().join(format!("cladm-glog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        log_event(&dir, "peer_restarted", "watch 被 \"学生\" 结束");
        let text = std::fs::read_to_string(dir.join("guard-events.ndjson")).unwrap();
        let v: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(v["what"], "peer_restarted");
        assert!(v["detail"].as_str().unwrap().contains("学生"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
