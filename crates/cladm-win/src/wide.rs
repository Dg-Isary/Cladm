//! 宽字符与 UTF-8 之间的转换小工具。

/// 转成以 NUL 结尾的 UTF-16 序列，供 `*const u16` 参数使用。
pub fn to_wide(s: &str) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_utf16().collect();
    v.push(0);
    v
}

/// 省略结尾 NUL 的宽字符串。
pub fn from_wide(s: &[u16]) -> String {
    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..end])
}

/// 定长宽缓冲区，用于 `[u16; N]` 字段的写入。
pub fn wide_buf(s: &str, len: usize) -> Vec<u16> {
    let mut v = vec![0u16; len];
    for (i, c) in s.encode_utf16().take(len.saturating_sub(1)).enumerate() {
        v[i] = c;
    }
    v
}

/// 读取定长宽缓冲区。
pub fn wide_to_string(buf: &[u16]) -> String {
    from_wide(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_chinese() {
        let s = "极域-学生机01";
        let w = to_wide(s);
        assert_eq!(w.last(), Some(&0));
        assert_eq!(from_wide(&w), s);
    }

    #[test]
    fn truncates_safely() {
        let b = wide_buf("abcdef", 4);
        assert_eq!(b.len(), 4);
        assert_eq!(from_wide(&b), "abc");
    }
}
