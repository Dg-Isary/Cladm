//! `cladm` 的 Windows 平台封装层。
//!
//! 这一层只做“薄封装”：把需要的 Win32 调用包成安全、可组合的 Rust API，
//! 业务逻辑不直接碰原始句柄。所有模块都假定运行在 Windows 上。

pub mod acl;
pub mod desktop;
pub mod discover;
pub mod extrearm;
pub mod extstate;
pub mod firewall;
pub mod fs;
pub mod ink;
pub mod keyboard;
pub mod logging;
pub mod netinfo;
pub mod pipe;
pub mod probe;
pub mod process;
pub mod registry;
pub mod service;
pub mod session;
pub mod shell;
pub mod sys;
pub mod watchdog;
pub mod window;
mod wide;

pub use wide::{from_wide, to_wide, wide_buf, wide_to_string};

/// 把 Win32 的 `[u16; N]` 固定缓冲区转成字符串（遇到 NUL 截断）。
pub fn array_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// 读取一个以 NUL 结尾的 `PWSTR`。
///
/// # Safety
/// `p` 必须指向一段有效的、以 NUL 结尾的 UTF-16 数据。
pub unsafe fn read_pwstr(p: windows::core::PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *p.0.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p.0, len))
}
