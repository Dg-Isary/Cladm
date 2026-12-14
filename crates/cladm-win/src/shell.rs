//! 调起外部程序与"另存为"对话框（教师端用）。
//!
//! 只用 Win32，不引入额外依赖：教师端本来就是 Tauri 应用，主线程 COM 已初始化。

use anyhow::{anyhow, Result};
use std::path::PathBuf;
use windows::core::PCWSTR;

/// 用默认浏览器打开一个 URL。
///
/// 只放行 http/https：`ShellExecuteW` 对 `file:`、`javascript:`、`ms-*` 之类
/// 也会照办，而 URL 来自学生机的浏览记录 —— 那是不可信输入，
/// 不能让它变成"在本机执行/打开任意东西"。
pub fn open_url(url: &str) -> Result<()> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(anyhow!("只允许打开 http/https 链接"));
    }
    if trimmed.contains('\0') {
        return Err(anyhow!("URL 含非法字符"));
    }

    let op = crate::to_wide("open");
    let file = crate::to_wide(trimmed);
    let h = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(op.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecuteW 的返回值 > 32 才算成功（文档约定）。
    if h.0 as isize > 32 {
        Ok(())
    } else {
        Err(anyhow!("打开失败（ShellExecuteW 返回 {}）", h.0 as isize))
    }
}

/// 把 (说明, 通配符) 列表编成 Win32 的 filter 字符串（NUL 分隔、双 NUL 结尾）。
///
/// 手工拼 NUL 而不是写字面量，免得源码里的转义被工具链吃掉。
fn build_filter(pairs: &[(&str, &str)]) -> Vec<u16> {
    let mut v: Vec<u16> = Vec::new();
    for (label, pattern) in pairs {
        v.extend(label.encode_utf16());
        v.push(0);
        v.extend(pattern.encode_utf16());
        v.push(0);
    }
    v.push(0); // 整个列表以双 NUL 结束
    v
}

/// 弹"另存为"对话框，返回用户选的路径；取消返回 `None`。
///
/// `default_name` 是建议文件名（不含目录），`ext` 形如 `csv`（不带点）。
/// `owner` 是父窗口句柄：不传的话对话框是桌面级的（可能被主窗口盖住）。
pub fn save_file_dialog(
    title: &str,
    default_name: &str,
    ext: &str,
    owner: Option<isize>,
) -> Option<PathBuf> {
    use windows::Win32::UI::Controls::Dialogs::{
        GetSaveFileNameW, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };

    // 对话框要 COM；Tauri 主线程已初始化，这里兜底一次（已初始化会返回错误码，忽略）。
    unsafe {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let mut file_buf = vec![0u16; 1024];
    let name: Vec<u16> = default_name.encode_utf16().collect();
    let n = name.len().min(file_buf.len() - 1);
    file_buf[..n].copy_from_slice(&name[..n]);

    let filter = build_filter(&[
        ("CSV 文件", "*.csv"),
        ("所有文件", "*.*"),
    ]);
    let title_w = crate::to_wide(title);
    let ext_w = crate::to_wide(ext);

    // 注意：lpstrFilter / lpstrTitle / lpstrDefExt 都是借用上面的 Vec，
    // 所以那几个 Vec 必须先声明、且活到调用结束（不能写成临时值 .as_ptr()）。
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: windows::Win32::Foundation::HWND(
            owner.map(|v| v as *mut std::ffi::c_void).unwrap_or(std::ptr::null_mut()),
        ),
        lpstrFilter: PCWSTR(filter.as_ptr()),
        nFilterIndex: 1,
        lpstrFile: windows::core::PWSTR(file_buf.as_mut_ptr()),
        nMaxFile: file_buf.len() as u32,
        lpstrTitle: PCWSTR(title_w.as_ptr()),
        lpstrDefExt: PCWSTR(ext_w.as_ptr()),
        Flags: OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };

    let ok = unsafe { GetSaveFileNameW(&mut ofn) };
    if !ok.as_bool() {
        return None; // 用户取消
    }
    let end = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
    let picked = crate::from_wide(&file_buf[..end]);
    if picked.trim().is_empty() {
        return None;
    }
    let mut path = PathBuf::from(picked);
    // 用户可能把扩展名删了：补回去，别生成一个没有后缀的文件。
    if path.extension().is_none() && !ext.is_empty() {
        path.set_extension(ext);
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_http_urls() {
        // 浏览记录来自学生机，是不可信输入：只放行 http/https。
        assert!(open_url("file:///C:/Windows/System32/cmd.exe").is_err());
        assert!(open_url("javascript:alert(1)").is_err());
        assert!(open_url("ms-settings:network").is_err());
        assert!(open_url("").is_err());
    }

    #[test]
    fn filter_is_double_nul_terminated() {
        let f = build_filter(&[("CSV", "*.csv")]);
        // "CSV\0*.csv\0\0"
        assert_eq!(f.last(), Some(&0));
        assert_eq!(f[f.len() - 2], 0, "必须是双 NUL 结尾");
        assert!(f.len() > "CSV*.csv".len());
    }
}
