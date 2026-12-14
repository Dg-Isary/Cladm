//! 在线座位注册表：谁连着、最后一次心跳、怎么给他发指令。
//!
//! 与教师端其它部分的边界：这里只管"连接与投递"，不碰数据库。
//! 每个已连接座位配一条写线程 + 有界队列，`broadcast` 永不阻塞 ——
//! 一个卡死的学生端不能把教师端拖住。

use std::collections::HashMap;
use std::fs::File;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use cladm_proto::{encode_line, Heartbeat, SeatInfo, TeacherMsg};
use serde_json::Value;

/// 超过这个时间没心跳就判为离线。
pub const OFFLINE_AFTER: Duration = Duration::from_secs(20);
const QUEUE_DEPTH: usize = 128;

pub struct SeatLink {
    pub seat: SeatInfo,
    tx: SyncSender<Vec<u8>>,
    pub last_seen: Instant,
    pub heartbeat: Option<Heartbeat>,
    pub connected_at: Instant,
}

pub struct Registry {
    inner: Mutex<HashMap<String, SeatLink>>,
    next_id: AtomicU64,
}

impl Registry {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        }
    }

    /// 登记一个连接，返回投递端。调用方把 `writer` 交出来即可。
    pub fn attach<F>(&self, seat: SeatInfo, write: F) -> SyncSender<Vec<u8>>
    where
        F: Fn(Vec<u8>) -> bool + Send + 'static,
    {
        let (tx, rx) = sync_channel::<Vec<u8>>(QUEUE_DEPTH);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        std::thread::Builder::new()
            .name(format!("cladm-teach-w{id}"))
            .spawn(move || {
                while let Ok(line) = rx.recv() {
                    if !write(line) {
                        break;
                    }
                }
            })
            .ok();

        let now = Instant::now();
        if let Ok(mut m) = self.inner.lock() {
            if let Some(old) = m.get(&seat.seat_id) {
                // 同名冲突：要么两台机器撞了座位号，要么同一台重连。
                // 无论哪种，被顶掉的那条连接会失效，必须让老师看得见。
                tracing::warn!(
                    "座位号 {} 冲突：已有连接（主机名 {}）将被新连接（主机名 {}）顶替",
                    seat.seat_id,
                    old.seat.hostname,
                    seat.hostname
                );
            }
            m.insert(
                seat.seat_id.clone(),
                SeatLink {
                    seat,
                    tx: tx.clone(),
                    last_seen: now,
                    heartbeat: None,
                    connected_at: now,
                },
            );
        }
        tx
    }

    pub fn detach(&self, seat_id: &str) {
        if let Ok(mut m) = self.inner.lock() {
            m.remove(seat_id);
        }
    }

    pub fn touch(&self, seat_id: &str, hb: Option<Heartbeat>) {
        if let Ok(mut m) = self.inner.lock() {
            if let Some(link) = m.get_mut(seat_id) {
                link.last_seen = Instant::now();
                if hb.is_some() {
                    link.heartbeat = hb;
                }
            }
        }
    }

    /// 给某座位发一条消息。返回是否投递成功（离线时 false）。
    pub fn send_to(&self, seat_id: &str, msg: &TeacherMsg) -> bool {
        let line = encode_line(msg);
        let tx = match self.inner.lock() {
            Ok(m) => m.get(seat_id).map(|l| l.tx.clone()),
            Err(p) => p.into_inner().get(seat_id).map(|l| l.tx.clone()),
        };
        match tx {
            Some(tx) => tx.try_send(line).is_ok(),
            None => false,
        }
    }

    /// 给所有在线座位广播。
    pub fn broadcast(&self, msg: &TeacherMsg) -> usize {
        let line = encode_line(msg);
        let targets: Vec<SyncSender<Vec<u8>>> = match self.inner.lock() {
            Ok(m) => m.values().map(|l| l.tx.clone()).collect(),
            Err(p) => p.into_inner().values().map(|l| l.tx.clone()).collect(),
        };
        let mut ok = 0;
        for tx in targets {
            if tx.try_send(line.clone()).is_ok() {
                ok += 1;
            }
        }
        ok
    }

    /// 在线座位快照，供看板渲染。
    pub fn snapshot(&self) -> Vec<Value> {
        let m = match self.inner.lock() {
            Ok(m) => m,
            Err(p) => p.into_inner(),
        };
        let mut out: Vec<Value> = m
            .values()
            .map(|l| {
                let offline = l.last_seen.elapsed() > OFFLINE_AFTER;
                let hb = l.heartbeat.as_ref();
                serde_json::json!({
                    "seatId": l.seat.seat_id,
                    "hostname": l.seat.hostname,
                    "ip": l.seat.ip,
                    "mac": l.seat.mac,
                    "user": l.seat.user,
                    "os": l.seat.os,
                    "version": l.seat.agent_version,
                    "online": !offline,
                    "lastSeenMsAgo": l.last_seen.elapsed().as_millis() as u64,
                    "uptimeSecs": l.connected_at.elapsed().as_secs(),
                    "link": hb.map(|h| h.link),
                    "eclassAlive": hb.map(|h| h.eclass_alive),
                    "blockEnabled": hb.map(|h| h.block_enabled),
                    "pendingSpool": hb.map(|h| h.pending_spool),
                    "clientAlive": hb.map(|h| h.client_alive),
                    "configRev": hb.map(|h| h.config_rev),
                })
            })
            .collect();
        // 与座位页一致：按座位号数值序（01,02,…,10,11），不是字符串序。
        out.sort_by(|a, b| {
            let ka = cladm_proto::seat_sort_key(a["seatId"].as_str().unwrap_or(""));
            let kb = cladm_proto::seat_sort_key(b["seatId"].as_str().unwrap_or(""));
            ka.cmp(&kb)
        });
        out
    }

    pub fn online_count(&self) -> usize {
        match self.inner.lock() {
            Ok(m) => m.values().filter(|l| l.last_seen.elapsed() <= OFFLINE_AFTER).count(),
            Err(p) => p
                .into_inner()
                .values()
                .filter(|l| l.last_seen.elapsed() <= OFFLINE_AFTER)
                .count(),
        }
    }

    /// 在线座位的 id 列表（用于点名/下课的定向广播）。
    pub fn online_ids(&self) -> Vec<String> {
        let m = match self.inner.lock() {
            Ok(m) => m,
            Err(p) => p.into_inner(),
        };
        let mut ids: Vec<String> = m
            .values()
            .filter(|l| l.last_seen.elapsed() <= OFFLINE_AFTER)
            .map(|l| l.seat.seat_id.clone())
            .collect();
        ids.sort();
        ids
    }
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

/// 便捷：把 `File` 包成"写一行"的闭包给 `attach` 用。
///
/// 管道/TCP 在别的模块里，这里只提供 IO 形态的适配，避免注册表依赖具体传输。
/// 把文件当写出端（当前走 TCP，保留给管道/文件两种传输的调试场景）。
#[allow(dead_code)]
pub fn file_writer(file: std::sync::Arc<Mutex<File>>) -> impl Fn(Vec<u8>) -> bool + Send + 'static {
    move |bytes: Vec<u8>| {
        use std::io::Write;
        let mut f = match file.lock() {
            Ok(f) => f,
            Err(p) => p.into_inner(),
        };
        f.write_all(&bytes).and_then(|_| f.flush()).is_ok()
    }
}

#[allow(dead_code)]
fn _unused(_: OnceLock<()>) {}

#[cfg(test)]
mod tests {
    use super::*;
    use cladm_proto::Command;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    fn seat(id: &str) -> SeatInfo {
        SeatInfo {
            seat_id: id.into(),
            hostname: id.into(),
            ..Default::default()
        }
    }

    fn reg_with_counter() -> (Arc<Registry>, Arc<AtomicUsize>, Arc<Mutex<Vec<String>>>) {
        let reg = Arc::new(Registry::new());
        let n = Arc::new(AtomicUsize::new(0));
        let got = Arc::new(Mutex::new(Vec::new()));
        let n2 = n.clone();
        let g2 = got.clone();
        reg.attach(seat("st01"), move |bytes| {
            n2.fetch_add(1, Ordering::SeqCst);
            g2.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&bytes).to_string());
            true
        });
        // 等写线程就绪
        std::thread::sleep(Duration::from_millis(50));
        (reg, n, got)
    }

    #[test]
    fn attach_and_send_delivers() {
        let (reg, n, got) = reg_with_counter();
        assert!(reg.send_to("st01", &TeacherMsg::Command { command: Command::RequestStatus }));
        for _ in 0..50 {
            if n.load(Ordering::SeqCst) > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(n.load(Ordering::SeqCst), 1);
        assert!(got.lock().unwrap()[0].contains("command"));
    }

    #[test]
    fn send_to_offline_is_false() {
        let (reg, _, _) = reg_with_counter();
        assert!(!reg.send_to("st99", &TeacherMsg::Command { command: Command::RequestStatus }));
    }

    #[test]
    fn detach_stops_delivery() {
        let (reg, _n, _got) = reg_with_counter();
        reg.detach("st01");
        assert!(!reg.send_to("st01", &TeacherMsg::Command { command: Command::RequestStatus }));
        assert_eq!(reg.online_count(), 0);
    }

    #[test]
    fn snapshot_sorted_and_flags_online() {
        let reg = Arc::new(Registry::new());
        for id in ["st03", "st01", "st02"] {
            reg.attach(seat(id), |_| true);
        }
        let snap = reg.snapshot();
        assert_eq!(snap.len(), 3);
        assert_eq!(snap[0]["seatId"], "st01");
        assert_eq!(snap[2]["seatId"], "st03");
        assert_eq!(snap[0]["online"], true);
        assert_eq!(reg.online_ids(), vec!["st01", "st02", "st03"]);
    }

    #[test]
    fn touch_updates_heartbeat() {
        let reg = Arc::new(Registry::new());
        reg.attach(seat("st05"), |_| true);
        reg.touch(
            "st05",
            Some(Heartbeat {
                ts_ms: 1,
                seq: 1,
                link: cladm_proto::LinkState::Up,
                uptime_secs: 5,
                eclass_alive: true,
                block_enabled: false,
                pending_spool: 0,
                client_alive: true,
                config_rev: 2,
            }),
        );
        let snap = reg.snapshot();
        assert_eq!(snap[0]["eclassAlive"], true);
        assert_eq!(snap[0]["configRev"], 2);
    }
}
