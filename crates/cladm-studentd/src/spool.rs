//! 断点续传的事件 spool。
//!
//! 为什么需要它：学生拔网线之后事件无法即时上报，而学生机有还原保护 ——
//! 本地落盘只能当**缓冲**，不是账本。所以这里的语义是：
//! * 事件先追加到本地文件（立即 flush），崩溃/断网都不丢；
//! * 教师链路连上后从游标位置顺序重放，写成功才推进游标；
//! * 文件过大时按游标做一次压缩，只保留未发送部分。
//!
//! 游标是文件字节偏移。故意不存"序号"——偏移在崩溃后仍然自洽，
//! 即使最后一行被写坏也只会被跳过（`read_from` 只解析以 `\n` 结尾的完整行）。

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use cladm_proto::{decode_line, encode_line, AgentMsg};

/// 超过这个大小就做一次压缩。
const COMPACT_THRESHOLD: u64 = 4 * 1024 * 1024;

pub struct Spool {
    path: PathBuf,
    cursor_path: PathBuf,
    /// 已成功发送到的字节偏移。
    cursor: Mutex<u64>,
    /// 串行化“追加”，保证不会两行交错。
    append_lock: Mutex<()>,
}

impl Spool {
    /// 打开（或创建）spool，并恢复上次的游标。
    pub fn open(root: &Path) -> Result<Self> {
        fs::create_dir_all(root)?;
        let path = root.join("spool.ndjson");
        let cursor_path = root.join("cursor.txt");
        let cursor = fs::read_to_string(&cursor_path)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        // 游标不可能超过文件长度（文件可能被还原清空过）。
        let len = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let cursor = cursor.min(len);
        Ok(Self {
            path,
            cursor_path,
            cursor: Mutex::new(cursor),
            append_lock: Mutex::new(()),
        })
    }

    /// 当前待发送的字节数。
    pub fn pending_bytes(&self) -> u64 {
        let len = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        let cur = *self.cursor.lock().unwrap_or_else(|p| p.into_inner());
        len.saturating_sub(cur)
    }

    /// 估算待发送的事件条数（按行数近似）。
    pub fn pending_records(&self) -> usize {
        let bytes = self.pending_bytes();
        if bytes == 0 {
            return 0;
        }
        // 平均一条事件约 200 字节，只用于 UI 展示，不必精确。
        ((bytes / 200) as usize).max(1)
    }

    /// 追加一条消息。
    pub fn append(&self, msg: &AgentMsg) -> Result<()> {
        let _guard = self.append_lock.lock().unwrap_or_else(|p| p.into_inner());
        let line = encode_line(msg);
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .with_context(|| format!("打开 spool 失败: {}", self.path.display()))?;
        f.write_all(&line)?;
        // 立刻落盘：断网期间唯一可靠的手段。
        f.sync_data().ok();
        Ok(())
    }

    /// 读取游标之后最多 `max_records` 条消息。
    ///
    /// 返回 `(新的游标位置, 消息列表)`。游标只覆盖**完整行**，
    /// 末尾被写坏的行会被保留到下次再读。
    pub fn read_pending(&self, max_records: usize) -> Result<(u64, Vec<AgentMsg>)> {
        let start = *self.cursor.lock().unwrap_or_else(|p| p.into_inner());
        let mut out = Vec::new();
        let mut new_cursor = start;

        let file = match File::open(&self.path) {
            Ok(f) => f,
            Err(_) => return Ok((start, out)),
        };
        let mut reader = BufReader::new(file);
        if reader.seek(SeekFrom::Start(start)).is_err() {
            return Ok((start, out));
        }

        let mut consumed = start;
        let mut buf = Vec::new();
        loop {
            if out.len() >= max_records {
                break;
            }
            buf.clear();
            let n = reader.read_until(b'\n', &mut buf)?;
            if n == 0 {
                break;
            }
            if buf.last() != Some(&b'\n') {
                // 不完整的尾行：本轮不消费，等下次写全。
                break;
            }
            consumed += n as u64;
            let text = String::from_utf8_lossy(&buf);
            if let Some(msg) = decode_line::<AgentMsg>(&text) {
                out.push(msg);
            }
            // 解析失败的行直接跳过（仍然消费掉，避免卡住整个队列）。
            new_cursor = consumed;
            if out.len() >= max_records {
                break;
            }
        }

        Ok((new_cursor, out))
    }

    /// 确认发送成功后推进游标。
    pub fn ack(&self, new_cursor: u64) -> Result<()> {
        let mut cur = self.cursor.lock().unwrap_or_else(|p| p.into_inner());
        if new_cursor > *cur {
            *cur = new_cursor;
            drop(cur);
            let tmp = self.cursor_path.with_extension("tmp");
            let mut f = File::create(&tmp)?;
            f.write_all(new_cursor.to_string().as_bytes())?;
            f.sync_all()?;
            fs::rename(&tmp, &self.cursor_path)?;
        }
        Ok(())
    }

    /// 文件过大时丢弃已确认部分。
    ///
    /// 只保留游标之后的内容，然后把游标归零。
    pub fn maybe_compact(&self) -> Result<()> {
        let len = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        if len < COMPACT_THRESHOLD {
            return Ok(());
        }
        let start = *self.cursor.lock().unwrap_or_else(|p| p.into_inner());
        if start == 0 {
            return Ok(());
        }
        let mut rest = Vec::new();
        {
            let mut f = File::open(&self.path)?;
            f.seek(SeekFrom::Start(start))?;
            f.read_to_end(&mut rest)?;
        }
        let tmp = self.path.with_extension("compact");
        {
            let mut f = File::create(&tmp)?;
            f.write_all(&rest)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &self.path)?;
        self.ack(0)?;
        // ack 只推进不后退，这里需要显式归零。
        let mut cur = self.cursor.lock().unwrap_or_else(|p| p.into_inner());
        *cur = 0;
        drop(cur);
        let mut f = File::create(&self.cursor_path)?;
        f.write_all(b"0")?;
        tracing::info!("spool 已压缩，剩余 {} 字节", rest.len());
        Ok(())
    }

    /// 清空（卸载/重置用）。
    /// 清空 spool（当前无调用方，保留给"教师端要求清空"的后续需求）。
    #[allow(dead_code)]
    pub fn clear(&self) -> Result<()> {
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_file(&self.cursor_path);
        let mut cur = self.cursor.lock().unwrap_or_else(|p| p.into_inner());
        *cur = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cladm_proto::{Event, LinkState};

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cladm-spool-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn ev(n: i64) -> AgentMsg {
        AgentMsg::Event {
            event: Event::NetDown {
                reason: LinkState::NoCable,
                since_ms: n,
            },
        }
    }

    #[test]
    fn append_then_read_and_ack() {
        let dir = temp_dir("basic");
        let sp = Spool::open(&dir).unwrap();
        for i in 0..3 {
            sp.append(&ev(i)).unwrap();
        }
        assert!(sp.pending_bytes() > 0);

        let (cur, msgs) = sp.read_pending(10).unwrap();
        assert_eq!(msgs.len(), 3);
        assert!(cur > 0);
        sp.ack(cur).unwrap();
        assert_eq!(sp.pending_bytes(), 0);

        // 再读应该没有新内容
        let (cur2, msgs2) = sp.read_pending(10).unwrap();
        assert_eq!(msgs2.len(), 0);
        assert_eq!(cur2, cur);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cursor_survives_reopen() {
        let dir = temp_dir("cursor");
        {
            let sp = Spool::open(&dir).unwrap();
            sp.append(&ev(1)).unwrap();
            let (cur, _) = sp.read_pending(10).unwrap();
            sp.ack(cur).unwrap();
        }
        let sp2 = Spool::open(&dir).unwrap();
        assert_eq!(sp2.pending_bytes(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_trailing_line_is_not_consumed() {
        let dir = temp_dir("partial");
        let sp = Spool::open(&dir).unwrap();
        sp.append(&ev(1)).unwrap();
        // 手工追加一个没有换行结尾的半截记录，模拟掉电。
        {
            let mut f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("spool.ndjson"))
                .unwrap();
            f.write_all(b"{\"kind\":\"event\"").unwrap();
        }
        let (cur, msgs) = sp.read_pending(10).unwrap();
        assert_eq!(msgs.len(), 1, "只有完整行应被读出");
        // 游标停在第一条完整行之后
        sp.ack(cur).unwrap();
        let len = fs::metadata(dir.join("spool.ndjson")).unwrap().len();
        assert!(cur < len, "半截行应留在文件里");

        // 补齐这一行后应能被读出（这里补成合法 JSON）
        {
            let mut f = OpenOptions::new()
                .append(true)
                .open(dir.join("spool.ndjson"))
                .unwrap();
            f.write_all(b",\"event\":{\"type\":\"net_down\",\"reason\":\"no_cable\",\"since_ms\":9}}\n")
                .unwrap();
        }
        let (cur2, msgs2) = sp.read_pending(10).unwrap();
        assert_eq!(msgs2.len(), 1);
        assert!(cur2 > cur);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_lines_are_skipped_not_stuck() {
        let dir = temp_dir("corrupt");
        let sp = Spool::open(&dir).unwrap();
        {
            let mut f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("spool.ndjson"))
                .unwrap();
            f.write_all(b"not json at all\n").unwrap();
        }
        sp.append(&ev(2)).unwrap();
        let (cur, msgs) = sp.read_pending(10).unwrap();
        assert_eq!(msgs.len(), 1, "坏行被跳过，好行仍能读出");
        sp.ack(cur).unwrap();
        assert_eq!(sp.pending_bytes(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ack_never_moves_backwards() {
        let dir = temp_dir("ackback");
        let sp = Spool::open(&dir).unwrap();
        sp.append(&ev(1)).unwrap();
        sp.append(&ev(2)).unwrap();
        let (cur, _) = sp.read_pending(10).unwrap();
        sp.ack(cur).unwrap();
        sp.ack(1).unwrap();
        assert_eq!(sp.pending_bytes(), 0);
        let _ = fs::remove_dir_all(&dir);
    }
}
