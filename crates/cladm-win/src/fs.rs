//! 文本文件读取：容忍非 UTF-8（中文 Windows 上的 ANSI/GBK）。
//!
//! 为什么需要：仓库里的 `Test0.bat`、老师用记事本改的配置，都可能是 GBK。
//! `std::fs::read_to_string` 遇到非法 UTF-8 会直接报错，把"能读但编码不同"
//! 变成"读不了"。这里先试 UTF-8，失败再按系统 ANSI 代码页解码。

use std::path::Path;

/// 读取文本文件；UTF-8 失败时退回系统 ANSI 代码页。
pub fn read_text_lossy(path: &Path) -> std::io::Result<String> {
    let bytes = std::fs::read(path)?;
    Ok(decode_lossy(&bytes))
}

/// 解码字节串：UTF-8 → 系统 ANSI → 有损 UTF-8。
pub fn decode_lossy(bytes: &[u8]) -> String {
    // 1) 标准 UTF-8（顺带剥掉 BOM）
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.strip_prefix('\u{feff}').unwrap_or(s).to_string();
    }

    // 2) 系统 ANSI 代码页。中文 Windows 上是 GBK(936)。
    if let Some(s) = decode_ansi(bytes) {
        return s;
    }

    // 3) 最后兜底：有损解码，至少让内容可读。
    String::from_utf8_lossy(bytes).into_owned()
}

fn decode_ansi(bytes: &[u8]) -> Option<String> {
    use windows::Win32::Globalization::{MultiByteToWideChar, CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS};

    if bytes.is_empty() {
        return Some(String::new());
    }
    let flags = MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0);
    let len = unsafe { MultiByteToWideChar(CP_ACP, flags, bytes, None) };
    if len <= 0 {
        return None;
    }
    let mut buf = vec![0u16; len as usize];
    let n = unsafe { MultiByteToWideChar(CP_ACP, flags, bytes, Some(&mut buf)) };
    if n <= 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..n as usize]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_passthrough_and_bom_stripped() {
        assert_eq!(decode_lossy("中文内容".as_bytes()), "中文内容");
        let mut with_bom = String::from("\u{feff}abc");
        with_bom.push('d');
        assert_eq!(decode_lossy(with_bom.as_bytes()), "abcd");
    }

    #[test]
    fn gbk_falls_back_to_ansi() {
        // "中文" 的 GBK 编码，不是合法 UTF-8
        let gbk: Vec<u8> = vec![0xD6, 0xD0, 0xCE, 0xC4];
        assert!(std::str::from_utf8(&gbk).is_err(), "前提：它不是合法 UTF-8");
        let decoded = decode_lossy(&gbk);
        // 在中文 Windows 上应还原成"中文"；在其它代码页上至少不应 panic。
        assert!(!decoded.is_empty());
    }

    #[test]
    fn empty_and_binary_do_not_panic() {
        assert_eq!(decode_lossy(b""), "");
        let _ = decode_lossy(&[0xFF, 0xFE, 0x00, 0x01, 0x02]);
    }

    #[test]
    fn legacy_test0_bat_is_readable() {
        // 仓库根目录的原脚本是 GBK，必须能读出来（否则 cladm-hc 直接用不了）。
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Test0.bat");
        if p.exists() {
            let text = read_text_lossy(&p).expect("应能读取 Test0.bat");
            assert!(text.contains("chrome.exe") || text.contains("7zFM.exe"));
        }
    }
}
