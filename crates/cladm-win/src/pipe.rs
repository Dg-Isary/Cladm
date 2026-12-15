//! 服务（session 0）与用户会话进程之间的命名管道。
//!
//! 为什么不用本地 TCP：服务端监听端口 + 结束进程 + 写策略的组合在杀软眼里
//! 很像恶意行为；命名管道是 Windows 原生 IPC，行为特征更干净，也不占端口。
//!
//! 管道安全描述符必须显式指定：以 SYSTEM 创建的管道，默认 DACL 只含
//! SYSTEM 与管理员，用户会话里的界面进程会连不上。

use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, NAMED_PIPE_MODE, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    PeekNamedPipe,
};

/// 允许 SYSTEM、管理员、Everyone 完全访问；远程客户端被 `PIPE_REJECT_REMOTE_CLIENTS` 拒绝。
///
/// 为什么用 `WD`（Everyone）而不是更"精确"的 `AU`（Authenticated Users）：
/// 实测在受限令牌下（例如带沙箱或经过令牌裁剪的进程）`AU` 这一条**匹配不上**，
/// 管道建出来了却谁都连不上 —— 而且失败是静默的，界面永远拿不到策略。
/// `WD` 在任何令牌下都能命中。
///
/// 权衡：这等于本机任何进程都能连这个管道，可以伪造"卡键"事件或读到悬浮条
/// 策略。这些都是本机可见的低价值信息，而 IPC 断掉会让整套监控静默失效，
/// 因此取可靠性。真正的提权面在服务本身，不靠这个管道守。
const SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;WD)";

const PIPE_PREFIX: &str = r"\\.\pipe\";

/// 默认管道名（与 `cladm-proto::ipc::PIPE_NAME` 保持一致）。
pub const DEFAULT_PIPE_NAME: &str = "cladm-agent-v1";

fn full_path(name: &str) -> String {
    format!("{PIPE_PREFIX}{name}")
}

/// 用出厂 SDDL 构造 `SECURITY_ATTRIBUTES`。
fn security_attributes() -> Result<(SECURITY_ATTRIBUTES, PSECURITY_DESCRIPTOR)> {
    security_attributes_from(Some(SDDL))
}

/// 用给定 SDDL 构造 `SECURITY_ATTRIBUTES`；`None` 表示不指定（走默认 DACL）。
fn security_attributes_from(
    sddl: Option<&str>,
) -> Result<(SECURITY_ATTRIBUTES, PSECURITY_DESCRIPTOR)> {
    let mut sd = PSECURITY_DESCRIPTOR::default();
    if let Some(sddl) = sddl {
        let sddl_w = crate::to_wide(sddl);
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl_w.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .context("构造管道安全描述符失败")?;
        }
    }
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: BOOL::from(false),
    };
    Ok((sa, sd))
}

/// 一条已连接的管道会话，按行收发 UTF-8 文本。
///
/// 写入端是 `Arc<Mutex<File>>`：服务需要在别的线程主动推送（教师弹窗、
/// 悬浮条策略、点名名单），而读取端被会话线程独占。
pub struct Connection {
    reader: File,
    /// 已从管道读出、还没组成完整行的字节。
    pending: Vec<u8>,
    writer: Arc<Mutex<File>>,
    label: String,
}

impl Connection {
    /// 读一行。对端关闭返回 `Ok(None)`。
    ///
    /// **不能用阻塞 `ReadFile`**：Windows 上同步管道有挂起读的时候，另一线程对
    /// 同一管道实例的 `WriteFile` 会被卡住（服务端的读循环永远挂在读上，于是
    /// "推配置"落到写线程里就不回来了 —— 真机表现为连上了却一直收不到配置）。
    /// 这里改成 `PeekNamedPipe` + 短睡眠轮询：只有确认有数据才去读，绝不挂起。
    pub fn read_line(&mut self) -> Result<Option<String>> {
        loop {
            if let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.pending.drain(..=pos).collect();
                return Ok(Some(
                    String::from_utf8_lossy(&line)
                        .trim_end_matches(['\r', '\n'])
                        .to_string(),
                ));
            }
            let mut avail: u32 = 0;
            let peeked = unsafe {
                PeekNamedPipe(
                    HANDLE(self.reader.as_raw_handle()),
                    None,
                    0,
                    None,
                    Some(&mut avail),
                    None,
                )
            };
            if peeked.is_err() {
                // 管道已关（对端退出/句柄失效）——按 EOF 处理。
                return Ok(None);
            }
            if avail == 0 {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            let want = (avail as usize).min(4096);
            let mut buf = [0u8; 4096];
            let n = self
                .reader
                .read(&mut buf[..want])
                .with_context(|| format!("读取管道失败 ({})", self.label))?;
            if n == 0 {
                return Ok(None);
            }
            self.pending.extend_from_slice(&buf[..n]);
        }
    }

    pub fn write_line(&mut self, s: &str) -> Result<()> {
        write_shared(&self.writer, s).with_context(|| format!("写入管道失败 ({})", self.label))
    }

    /// 拿到可跨线程使用的写入端。
    pub fn writer(&self) -> Arc<Mutex<File>> {
        self.writer.clone()
    }

    pub fn label(&self) -> &str {
        &self.label
    }
}

/// 向任意共享写入端写一行。
pub fn write_shared(writer: &Arc<Mutex<File>>, s: &str) -> Result<()> {
    let mut f = writer.lock().unwrap_or_else(|p| p.into_inner());
    // 一次性写出，避免"内容一次 + 换行一次"两次 WriteFile 之间的中间状态
    // （测试里出现过第一次 479 字节写完、紧接着的 1 字节换行写永久阻塞）。
    let mut buf = Vec::with_capacity(s.len() + 1);
    buf.extend_from_slice(s.as_bytes());
    buf.push(b'\n');
    f.write_all(&buf)?;
    f.flush()?;
    Ok(())
}

/// 服务端：循环接受连接，每条连接交给 `handler` 在独立线程里处理。
///
/// 每轮新建一个管道实例（而不是 `DisconnectNamedPipe` 复用），避免实例状态残留。
pub fn serve<F>(name: &str, stop: Arc<AtomicBool>, handler: F)
where
    F: Fn(Connection) + Send + Sync + 'static,
{
    let path = crate::to_wide(&full_path(name));
    let (sa, _sd) = match security_attributes() {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("管道安全描述符构造失败，无法启动 IPC: {e}");
            return;
        }
    };
    // 安全描述符由系统分配，必须在整个管道生命周期内保持有效。
    let _sd_keepalive = _sd;
    let mode = NAMED_PIPE_MODE(
        PIPE_TYPE_BYTE.0 | PIPE_READMODE_BYTE.0 | PIPE_WAIT.0 | PIPE_REJECT_REMOTE_CLIENTS.0,
    );
    let handler = Arc::new(handler);
    let mut index = 0u64;

    while !stop.load(Ordering::Relaxed) {
        let handle: HANDLE = unsafe {
            CreateNamedPipeW(
                PCWSTR(path.as_ptr()),
                PIPE_ACCESS_DUPLEX,
                mode,
                PIPE_UNLIMITED_INSTANCES,
                64 * 1024,
                64 * 1024,
                1000,
                Some(&sa),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_invalid() {
            tracing::error!("CreateNamedPipeW 失败，2 秒后重试");
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }

        // 阻塞等待客户端接入。
        match unsafe { ConnectNamedPipe(handle, None) } {
            Ok(()) => {}
            Err(e) => {
                // ERROR_PIPE_CONNECTED(535)：客户端已先连上，属正常。
                let code = e.code().0 as u32 & 0xFFFF;
                if code != 535 {
                    if !stop.load(Ordering::Relaxed) {
                        tracing::warn!("ConnectNamedPipe 失败: {e}");
                    }
                    let _ = unsafe { CloseHandle(handle) };
                    std::thread::sleep(Duration::from_millis(200));
                    continue;
                }
            }
        }

        if stop.load(Ordering::Relaxed) {
            let _ = unsafe { CloseHandle(handle) };
            break;
        }

        index += 1;
        let label = format!("#{index}");
        // 句柄所有权交给 File，File 析构时自动 CloseHandle。
        let file = unsafe { File::from_raw_handle(handle.0 as *mut core::ffi::c_void) };
        let Ok(writer) = file.try_clone() else {
            tracing::warn!("管道 {label} 复制句柄失败，丢弃本次连接");
            continue;
        };
        let conn = Connection {
            reader: file,
            pending: Vec::new(),
            writer: Arc::new(Mutex::new(writer)),
            label,
        };
        let h = handler.clone();
        std::thread::spawn(move || {
            tracing::info!("IPC 客户端接入 ({})", conn.label());
            h(conn);
        });
    }
}

/// 客户端：连上服务端管道。内部带重试（服务可能还没起来）。
pub fn connect(name: &str, attempts: u32, gap: Duration) -> Result<Connection> {
    let path = full_path(name);
    let mut last_err: Option<std::io::Error> = None;
    for i in 0..attempts.max(1) {
        match std::fs::OpenOptions::new().read(true).write(true).open(&path) {
            Ok(file) => {
                let writer = file.try_clone()?;
                return Ok(Connection {
                    reader: file,
                    pending: Vec::new(),
                    writer: Arc::new(Mutex::new(writer)),
                    label: format!("client-{i}"),
                });
            }
            Err(e) => {
                last_err = Some(e);
                std::thread::sleep(gap);
            }
        }
    }
    Err(anyhow::anyhow!(
        "连接管道 {path} 失败（重试 {} 次）: {}",
        attempts,
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "未知".into())
    ))
}

/// 一次性探测管道是否存在（"服务是否在跑"的快速判断）。
pub fn is_available(name: &str) -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(full_path(name))
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_is_well_formed() {
        assert_eq!(full_path("x"), r"\\.\pipe\x");
        assert_eq!(DEFAULT_PIPE_NAME, "cladm-agent-v1");
    }

    #[test]
    fn sddl_is_parsable() {
        let r = security_attributes();
        assert!(
            r.is_ok(),
            "SDDL 应可被解析: {:?}",
            r.err().map(|e| e.to_string())
        );
    }

    #[test]
    fn missing_pipe_reports_unavailable() {
        assert!(!is_available("cladm-definitely-not-running-pipe"));
    }

    /// 关键回归：以出厂安全描述符创建的管道，必须能被同用户进程连上。
    ///
    /// 这条测试盯的是"管道建出来了但谁都连不上"这种故障 —— 编译期不暴露，
    /// 却会让整个 IPC 链路静默失效（界面永远拿不到策略、点名弹不出来）。
    #[test]
    fn serve_handles_multiple_clients_concurrently() {
        // 真机上 overlay/keymon/watch 三个进程同时连同一个管道。
        // 这里复现那个形状：3 个客户端并发连、各自往返若干轮。
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        let name = format!("cladm-multi-{}", std::process::id());
        let stop = Arc::new(AtomicBool::new(false));
        let accepted = Arc::new(AtomicUsize::new(0));

        let (stop_srv, acc_srv) = (stop.clone(), accepted.clone());
        let srv_name = name.clone();
        let srv = std::thread::spawn(move || {
            serve(&srv_name, stop_srv, move |mut conn| {
                acc_srv.fetch_add(1, Ordering::SeqCst);
                let _ = conn.write_line("hello");
                while let Ok(Some(line)) = conn.read_line() {
                    if line.trim() == "bye" {
                        break;
                    }
                    if conn.write_line(&format!("echo {line}")).is_err() {
                        break;
                    }
                }
            });
        });
        std::thread::sleep(Duration::from_millis(400));

        let mut clients = Vec::new();
        for i in 0..3u32 {
            let n = name.clone();
            clients.push(std::thread::spawn(move || {
                let mut c = connect(&n, 10, Duration::from_millis(200)).expect("客户端应能连上");
                // 首行是服务端的问候。
                let greet = c.read_line().expect("读问候").expect("不应 EOF");
                assert_eq!(greet, "hello");
                for j in 0..5u32 {
                    c.write_line(&format!("c{i}-{j}")).expect("写应成功");
                    let r = c.read_line().expect("读应答").expect("不应 EOF");
                    assert_eq!(r, format!("echo c{i}-{j}"), "往返内容必须一致");
                }
                c.write_line("bye").ok();
            }));
        }
        for c in clients {
            c.join().expect("客户端线程不应 panic");
        }

        stop.store(true, Ordering::SeqCst);
        // serve 阻塞在 ConnectNamedPipe，用一个连接把它唤醒以便退出。
        let _ = connect(&name, 1, Duration::from_millis(100));
        srv.join().ok();

        assert_eq!(
            accepted.load(Ordering::SeqCst),
            3,
            "三个客户端都应被独立接受，说明并发连接没问题"
        );
    }

    #[test]
    fn pipe_created_with_our_sddl_is_connectable() {
        use windows::Win32::Foundation::GetLastError;
        use windows::Win32::System::Pipes::{
            CreateNamedPipeW, NAMED_PIPE_MODE, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
        };

        let name = format!("cladm-selftest-{}", std::process::id());
        let path = full_path(&name);
        let path_w = crate::to_wide(&path);
        let (sa, _sd) = security_attributes().expect("SDDL 应可解析");

        let mode = NAMED_PIPE_MODE(PIPE_TYPE_BYTE.0 | PIPE_WAIT.0);
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(path_w.as_ptr()),
                PIPE_ACCESS_DUPLEX,
                mode,
                PIPE_UNLIMITED_INSTANCES,
                4096,
                4096,
                1000,
                Some(&sa),
            )
        };
        assert!(
            !handle.is_invalid(),
            "CreateNamedPipeW 失败，Win32 {:#x}",
            unsafe { GetLastError() }.0
        );

        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
        {
            Ok(f) => drop(f),
            Err(e) => panic!(
                "同用户无法连接自己创建的管道（{e}）；安全描述符未生效，\
                 普通用户在 DACL 里没有访问权"
            ),
        }
        unsafe {
            let _ = CloseHandle(handle);
        }
    }

    /// 回归：handler 线程阻塞在 read_line 时，另一线程仍能往同一连接写一行。
    ///
    /// Windows 同步管道上，挂起的阻塞读会把同一管道实例的 WriteFile 卡死
    /// （见 Connection::read_line 的说明）—— 服务端的读循环一直挂着，推送就发不出去。
    #[test]
    fn concurrent_read_write_does_not_block() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        for round in 0..50u32 {
            let name = format!("cladm-rw-{}-{round}", std::process::id());
            let stop = Arc::new(AtomicBool::new(false));
            let (ns, ss) = (name.clone(), stop.clone());
            let srv = std::thread::spawn(move || {
                serve(&ns, ss, |mut conn| {
                    let w = conn.writer();
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(10));
                        let _ = write_shared(&w, &"x".repeat(479));
                    });
                    let _ = conn.read_line();
                });
            });
            std::thread::sleep(Duration::from_millis(30));
            let mut c = connect(&name, 10, Duration::from_millis(50)).expect("connect");
            let got = c.read_line().expect("read").expect("not eof");
            assert_eq!(got.len(), 479, "round {round}");
            stop.store(true, Ordering::SeqCst);
            for _ in 0..50 {
                let _ = connect(&name, 1, Duration::from_millis(10));
                if srv.is_finished() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = srv.join();
        }
    }
}
