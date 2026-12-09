//! 极简 IPC 客户端：连服务、报身份、接收策略。
//!
//! 与 `cladm-client` 里的桥不同，这里**不依赖 Tauri**，因为守护进程没有界面。

use std::fs::File;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cladm_proto::ipc::{encode, ClientToService, ServiceToClient};
use cladm_win::pipe;

type Writer = Arc<Mutex<File>>;

pub struct IpcClient {
    writer: Mutex<Option<Writer>>,
}

impl IpcClient {
    /// 启动连接线程。`on_config` 在每次收到策略时被调用。
    pub fn start<F>(tag: &'static str, on_config: F) -> Arc<Self>
    where
        F: Fn(ServiceToClient) + Send + Sync + 'static,
    {
        let client = Arc::new(Self {
            writer: Mutex::new(None),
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

    /// 发一条消息。未连接时直接丢弃 —— 钩子回调不能被阻塞。
    pub fn send(&self, msg: &ClientToService) {
        let _ = self.raw(&encode(msg));
    }
}
