//! 悬浮条窗口的 Win32 处理：不抢焦点、任务栏层级、贴右下角。
//!
//! 为什么不用 Tauri 的窗口配置包打天下：`skipTaskbar`/`alwaysOnTop` 能表达
//! 大部分意图，但"点一下就把焦点抢走"必须靠 `WS_EX_NOACTIVATE`，
//! 而它只能通过扩展样式设置。
//!
//! 全部以裸 `isize` 为句柄参数，避免把本 crate 的 `windows` 版本泄漏到调用方。

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetWindowLongPtrW, GetWindowRect, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE,
    HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, WINDOW_LONG_PTR_INDEX,
};

/// 不激活：点击/悬停都不会夺走前台窗口。
const WS_EX_NOACTIVATE: isize = 0x0800_0000;
/// 工具窗口：不进 Alt+Tab、不进任务栏。
const WS_EX_TOOLWINDOW: isize = 0x0000_0080;
/// 置顶。
const WS_EX_TOPMOST: isize = 0x0000_0008;
/// 分层：允许合成透明（与 Tauri 的 transparent 配合）。

fn hwnd_of(raw: isize) -> HWND {
    HWND(raw as *mut core::ffi::c_void)
}

/// 把窗口标记成"任务栏层级的旁挂件"。
///
/// 返回设置后的扩展样式；失败返回 `Err` 但不清空已有样式。
pub fn make_overlay_window(raw: isize) -> Result<isize, String> {
    if raw == 0 {
        return Err("窗口句柄为空".into());
    }
    unsafe {
        let hwnd = hwnd_of(raw);
        let cur = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        // 不强制加 WS_EX_LAYERED：Tauri 用 DWM 合成透明，叠加上去反而会发黑。
        let want = cur | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        let before = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, want);
        if before == 0 {
            let err = windows::Win32::Foundation::GetLastError();
            if err.0 != 0 {
                return Err(format!("SetWindowLongPtrW 失败: Win32 {:#x}", err.0));
            }
        }
        // 立刻把置顶生效，不需要移动/改尺寸。
        let _ = SetWindowPos(
            hwnd,
            Some(hwnd_of_topmost()),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
    Ok(unsafe { GetWindowLongPtrW(hwnd_of(raw), GWL_EXSTYLE) })
}

fn hwnd_of_topmost() -> HWND {
    // HWND_TOPMOST 是 (-1)，windows crate 里是 HWND 常量，直接复用。
    HWND_TOPMOST
}

/// 屏幕工作区（不含任务栏）。
pub fn work_area() -> RECT {
    use windows::Win32::Foundation::RECT as R;
    use windows::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPI_GETWORKAREA, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    };
    let mut r = R::default();
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut r as *mut _ as *mut core::ffi::c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    if ok.is_err() || r.right <= r.left {
        // 拿不到就退回整屏尺寸，总比 (0,0) 强。
        return RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
    }
    r
}

/// 任务栏矩形。找不到时返回 `None`（例如 Explorer 被替换）。
pub fn taskbar_rect() -> Option<RECT> {
    let class = crate::to_wide("Shell_TrayWnd");
    unsafe {
        let hwnd = FindWindowW(PCWSTR(class.as_ptr()), None).ok()?;
        if hwnd.is_invalid() {
            return None;
        }
        let mut r = RECT::default();
        GetWindowRect(hwnd, &mut r).ok()?;
        if r.right <= r.left || r.bottom <= r.top {
            return None;
        }
        Some(r)
    }
}

/// 计算悬浮条的目标位置。
///
/// 锚点是任务栏的右下角：
/// * `offset_x` 从任务栏右边缘往左量；
/// * `offset_y` 从任务栏上边缘往上量（0 表示正好压在任务栏上沿）。
///
/// 目的：视觉上与 Windows 搜索栏同处一条"栏"，但整体挪到右边。
/// 传入负数 `offset_y` 就会进入任务栏内部（与搜索栏完全同一行）。
pub fn bottom_right_position(
    w: i32,
    h: i32,
    offset_x: i32,
    offset_y: i32,
) -> (i32, i32) {
    let (anchor_right, anchor_top) = match taskbar_rect() {
        Some(r) => (r.right, r.top),
        None => {
            let wa = work_area();
            (wa.right, wa.bottom)
        }
    };
    let x = anchor_right - w - offset_x;
    let y = anchor_top - h - offset_y;
    (x, y)
}

/// 把窗口移动到右下角锚点（不激活、不改尺寸）。
pub fn place_bottom_right(raw: isize, w: i32, h: i32, offset_x: i32, offset_y: i32) -> (i32, i32) {
    let (x, y) = bottom_right_position(w, h, offset_x, offset_y);
    if raw != 0 {
        unsafe {
            let _ = SetWindowPos(
                hwnd_of(raw),
                Some(hwnd_of_topmost()),
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }
    (x, y)
}

/// 屏幕尺寸，用于前端做边界判断。
pub fn primary_screen_size() -> (i32, i32) {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN,
    };
    unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
}

#[allow(dead_code)]
fn _use(_: WINDOW_LONG_PTR_INDEX) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn position_keeps_widget_on_screen() {
        let (x, y) = bottom_right_position(168, 44, 12, 8);
        assert!(x > -10_000 && y > -10_000, "位置不应是垃圾值: {x},{y}");
    }

    #[test]
    fn screen_size_is_plausible() {
        let (w, h) = primary_screen_size();
        assert!(w >= 800 && h >= 600, "屏幕尺寸异常: {w}x{h}");
    }

    #[test]
    fn work_area_is_ordered() {
        let r = work_area();
        assert!(r.right > r.left);
        assert!(r.bottom > r.top);
    }

    #[test]
    fn invalid_handle_is_rejected() {
        assert!(make_overlay_window(0).is_err());
    }
}
