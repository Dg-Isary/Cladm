//! 极简 IPC 客户端：连服务、报身份、接收策略。
//!
//! 与 `cladm-client` 里的桥不同，这里**不依赖 Tauri**，因为守护进程没有界面。

use std::collections::VecDeque;
use std::fs::File;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cladm_proto::ipc::{encode, ClientToService, ServiceToClient};
use cladm_win::pipe;

type Writer = Arc<Mutex<File>>;

/// IPC 断开期间最多暂存这么多条消息；超了丢最老的。
const MAX_PENDING: usize = 256;

pub struct IpcClient {
    writer: Mutex<Option<Writer>>,
    /// 未连上时攒下的消息，连上后立刻补发。
    ///
    /// 为什么需要：keymon 判定卡键后立刻 `send`，如果那一下管道正在重建
    /// （服务重启、界面重连），消息会**静默丢失**。学生机日志里只留了
    /// "判定卡键"，看起来像"记录了但没上报"。
    ///
    /// 键盘钩子回调**绝对不能阻塞**，所以这里只做入队，补发交给连接线程。
    pending: Mutex<VecDeque<ClientToService>>,
    /// 上次因队列满而告警的时间（节流用）。
    last_drop_log: Mutex<Option<std::time::Instant>>,
}

impl IpcClient {
    /// 启动连接线程。`on_config` 在每次收到策略时被调用。
    pub fn start<F>(tag: &'static str, on_config: F) -> Arc<Self>
    where
        F: Fn(ServiceToClient) + Send + Sync + 'static,
    {
        let client = Arc::new(Self {
            writer: Mutex::new(None),
            pending: Mutex::new(VecDeque::new()),
            last_drop_log: Mutex::new(None),
        });
        let inner = client.clone();
        std::thread::Builder::new()
            .name(format!("cladm-{tag}-ipc"))
            .spawn(move || inner.connect_loop(tag, Arc::new(on_config)))
            .ok();
        client
    }

    fn connect_loop(
        self: Arc<Self>,
        _tag: &'static str,
        on_config: Arc<dyn Fn(ServiceToClient) + Send + Sync>,
    ) {
        loop {
            match pipe::connect(cladm_proto::ipc::PIPE_NAME, 3, Duration::from_millis(400)) {
                Ok(mut conn) => {
                    {
                        let mut w = self.writer.lock().unwrap_or_else(|p| p.into_inner());
                        *w = Some(conn.writer());
                    }
                    let _ = self.raw(&encode(&ClientToService::Hello {
                        pid: Some(std::process::id()),
                        version: Some(env!("CARGO_PKG_VERSION").to_string()),
                        session: None,
                    }));

                    // 连上第一件事：把断开期间攒的补发掉。
                    self.flush_pending();

                    loop {
                        match conn.read_line() {
                            Ok(Some(line)) => {
                                if line.trim().is_empty() {
                                    continue;
                                }
                                if let Ok(msg) = serde_json::from_str::<ServiceToClient>(&line) {
                                    on_config(msg);
                                }
                            }
                            Ok(None) => break,
                            Err(_) => break,
                        }
                    }

                    {
                        let mut w = self.writer.lock().unwrap_or_else(|p| p.into_inner());
                        *w = None;
                    }
                }
                Err(_) => std::thread::sleep(Duration::from_secs(1)),
            }
            std::thread::sleep(Duration::from_millis(700));
        }
    }

    fn raw(&self, line: &str) -> bool {
        let guard = self.writer.lock().unwrap_or_else(|p| p.into_inner());
        match guard.as_ref() {
            Some(w) => pipe::write_shared(w, line).is_ok(),
            None => false,
        }
    }

    /// 发一条消息。
    ///
    /// 连不上就**入队等补发**，不再像以前那样静默丢弃 ——
    /// 钩子回调里不能等，但也不能把事件弄丢。
    pub fn send(&self, msg: &ClientToService) {
        if self.raw(&encode(msg)) {
            return;
        }
        self.enqueue(msg.clone());
    }

    fn enqueue(&self, msg: ClientToService) {
        let mut q = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        if q.len() >= MAX_PENDING {
            q.pop_front();
            let mut last = self.last_drop_log.lock().unwrap_or_else(|p| p.into_inner());
            let now = std::time::Instant::now();
            let should_log = last.map(|t| t.elapsed() >= Duration::from_secs(10)).unwrap_or(true);
            if should_log {
                *last = Some(now);
                tracing::warn!(
                    "IPC 未连接，暂存已满（{MAX_PENDING} 条），丢弃最老的一条；请检查服务是否在运行"
                );
            }
        }
        q.push_back(msg);
    }

    /// 把暂存的消息按顺序补发；中途又断就停下，剩下的留着下次。
    fn flush_pending(&self) {
        let mut sent = 0usize;
        loop {
            // 先取出（释放锁）再发送，避免和 writer 锁嵌套。
            let msg = {
                let mut q = self.pending.lock().unwrap_or_else(|p| p.into_inner());
                q.pop_front()
            };
            let Some(msg) = msg else { break };
            if !self.raw(&encode(&msg)) {
                // 又断了：放回队首，等下一次连接。
                let mut q = self.pending.lock().unwrap_or_else(|p| p.into_inner());
                q.push_front(msg);
                break;
            }
            sent += 1;
        }
        if sent > 0 {
            tracing::info!("IPC 重连后补发 {sent} 条暂存消息");
        }
    }

    /// 当前暂存条数（诊断用）。
    pub fn pending_count(&self) -> usize {
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offline() -> IpcClient {
        // 故意不起连接线程：模拟"服务没在跑 / 管道正在重建"。
        IpcClient {
            writer: Mutex::new(None),
            pending: Mutex::new(VecDeque::new()),
            last_drop_log: Mutex::new(None),
        }
    }

    fn stuck() -> ClientToService {
        ClientToService::KeyStuck {
            vk: 32,
            key: "Space".into(),
            held_ms: 5000,
            repeats: 79,
            title: "x".into(),
        }
    }

    #[test]
    fn sends_are_queued_when_disconnected() {
        // 这就是"判定卡键却没上报"的根因：以前 send 在未连接时静默丢弃。
        let c = offline();
        assert_eq!(c.pending_count(), 0);
        c.send(&stuck());
        c.send(&stuck());
        assert_eq!(c.pending_count(), 2, "未连接时必须入队，不能丢");
    }

    #[test]
    fn queue_is_bounded() {
        // 队列必须有上限：服务长期不在时不能把内存吃满。
        let c = offline();
        for _ in 0..(MAX_PENDING + 20) {
            c.send(&stuck());
        }
        assert_eq!(c.pending_count(), MAX_PENDING);
    }
}
