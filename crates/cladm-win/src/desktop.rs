//! 桌面层窗口与任务栏停靠。
//!
//! 老师要的两个位置都不是"浮在最上面"：
//!
//! * **桌面层**：把窗口挂到壁纸层（WorkerW）。挂上去之后它在图标下面、
//!   壁纸上面，按 Win+D 不会被隐藏，看起来就是贴在桌面上的一块信息板。
//! * **任务栏**：Win11 的任务栏是 XAML 合成，第三方窗口**无法**真正成为它的
//!   子窗口（经典 deskband 机制已被移除）。所以这里做的是"贴右侧停靠"：
//!   读取任务栏矩形，把窗口摆到同高、右端的位置，并跟随任务栏移动/自动隐藏。
//!
//! 两个函数都只接受裸 `isize`（HWND 值），避免把 windows crate 的类型
//! 泄漏到调用方的依赖树里。

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowW, GetClassNameW, GetWindowRect, IsWindowVisible, SetParent,
    SetWindowPos, GWL_EXSTYLE, GetWindowLongW, SetWindowLongW, HWND_BOTTOM, HWND_TOPMOST, SMTO_NORMAL,
    SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_SHOWWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TRANSPARENT,
};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 取窗口类名。
unsafe fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = GetClassNameW(hwnd, &mut buf);
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// 该窗口下是否挂着 `SHELLDLL_DefView`（那棵子树才是"图标层"）。
unsafe fn has_defview(hwnd: HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::FindWindowExW;
    let cls = wide("SHELLDLL_DefView");
    let child = FindWindowExW(Some(hwnd), None, PCWSTR(cls.as_ptr()), PCWSTR::null());
    match child {
        Ok(h) => !h.0.is_null(),
        Err(_) => false,
    }
}

struct FindCtx {
    /// 壁纸层：没有 SHELLDLL_DefView 的那个 WorkerW。
    wallpaper: isize,
    /// 图标层所在的那个 WorkerW（备用）。
    with_icons: isize,
}

unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
    let ctx = &mut *(lparam.0 as *mut FindCtx);
    if class_name(hwnd) == "WorkerW" {
        if has_defview(hwnd) {
            if ctx.with_icons == 0 {
                ctx.with_icons = hwnd.0 as isize;
            }
        } else if ctx.wallpaper == 0 {
            ctx.wallpaper = hwnd.0 as isize;
        }
    }
    true.into()
}

/// 把窗口挂到桌面壁纸层。成功返回 true。
pub fn attach_to_workerw(hwnd: isize) -> Result<(), String> {
    unsafe {
        let target = HWND(hwnd as *mut _);
        let progman = wide("Progman");
        let prog = match FindWindowW(PCWSTR(progman.as_ptr()), PCWSTR::null()) {
            Ok(p) if !p.0.is_null() => p,
            _ => return Err("找不到 Progman".into()),
        };

        // 0x052C：让 Progman 把自己拆出一个 WorkerW 供壁纸层使用。
        // 很多机器上不先发这条消息就根本枚举不到可用的 WorkerW。
        let mut _result: usize = 0;
        let _ = windows::Win32::UI::WindowsAndMessaging::SendMessageTimeoutW(
            prog,
            0x052C,
            WPARAM(0),
            LPARAM(0),
            SMTO_NORMAL,
            1000,
            Some(&mut _result as *mut usize),
        );

        let mut ctx = FindCtx {
            wallpaper: 0,
            with_icons: 0,
        };
        let _ = EnumWindows(
            Some(enum_cb),
            LPARAM(&mut ctx as *mut FindCtx as isize),
        );

        let parent = if ctx.wallpaper != 0 {
            ctx.wallpaper
        } else if ctx.with_icons != 0 {
            ctx.with_icons
        } else {
            prog.0 as isize
        };

        // 去掉焦点/任务栏存在感，避免被 Alt+Tab 或点击抢焦点
        let ex = GetWindowLongW(target, GWL_EXSTYLE);
        SetWindowLongW(
            target,
            GWL_EXSTYLE,
            ex | WS_EX_TOOLWINDOW.0 as i32 | WS_EX_NOACTIVATE.0 as i32,
        );

        // 关键：跨进程 SetParent 要求两个窗口的 DPI 感知模式一致，
        // 否则直接 ERROR_ACCESS_DENIED。explorer 的 WorkerW 是系统/非感知，
        // 而 Tauri 窗口是 per-monitor-v2 —— 所以临时把本线程切成 UNWARE 再挂。
        use windows::Win32::UI::HiDpi::{
            SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_UNAWARE,
        };
        let prev_ctx = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_UNAWARE);
        let set_result = SetParent(target, Some(HWND(parent as *mut _)));
        let _ = SetThreadDpiAwarenessContext(prev_ctx);

        // SetParent 返回旧父窗口；Err 才是真的失败。
        if let Err(e) = set_result {
            return Err(format!(
                "SetParent 失败（progman={:#x} wallpaper={:#x} with_icons={:#x}）: {e}",
                prog.0 as isize, ctx.wallpaper, ctx.with_icons
            ));
        }
        SetWindowPos(
            target,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOACTIVATE
                | SWP_NOOWNERZORDER
                | windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
                | windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE,
        )
        .map_err(|e| format!("SetWindowPos 失败: {e}"))?;
        Ok(())
    }
}

/// 该窗口所在显示器的缩放比例（96 DPI = 1.0）。
///
/// 为什么必须按它换算：`SetWindowPos` 用的是**物理像素**，而我们的
/// 286×158 是**逻辑尺寸**。150% 缩放下直接拿逻辑值算位置，窗口会宽出
/// 1.5 倍并溢出屏幕右边缘。
/// 缩放比例由调用方传入（Tauri 的 `scale_factor()`）。
///
/// 不要用 `GetDpiForWindow`：窗口还没定位到目标显示器时它返回 96，
/// 于是尺寸不放大、右边缘直接溢出屏幕（这个是实测踩到的）。
fn dpi_scale(scale: f32) -> f32 {
    if scale > 1.01 {
        return scale;
    }
    // 调用方给的值可能是 1.0：窗口在 setup 早期还没挂到显示器上，
    // Tauri 的 scale_factor() 此时返回 1.0（实测踩到，导致右边缘溢出）。
    // 这时改用系统 DPI —— 我们摆放的就是主屏。
    use windows::Win32::UI::HiDpi::GetDpiForSystem;
    let d = unsafe { GetDpiForSystem() };
    if d == 0 {
        1.0
    } else {
        d as f32 / 96.0
    }
}

/// 桌面窗口（Progman）的句柄。
///
/// 用途：跨进程 `SetParent` 到壁纸层会被 DPI 规则拒绝，那就把窗口插到
/// Progman **之上**——所有应用窗口之下。视觉上同样是"贴在桌面上"，
/// 而且不会被任何应用窗口压住之前先压住别人。
pub fn progman_hwnd() -> Option<isize> {
    unsafe {
        let cls = wide("Progman");
        let h = FindWindowW(PCWSTR(cls.as_ptr()), PCWSTR::null()).ok()?;
        if h.0.is_null() {
            None
        } else {
            Some(h.0 as isize)
        }
    }
}

/// 让窗口**鼠标穿透**：点它等于点在下面的东西上。
///
/// 为什么必须加：这块板子只是显示信息，如果它吃掉点击，学生点桌面图标、
/// 拖窗口、点输入法候选条都会被它挡住。`WS_EX_TRANSPARENT` 让命中测试直接
/// 穿过；配合 `WS_EX_NOACTIVATE`，它也不会抢焦点。
pub fn make_click_through(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    unsafe {
        let target = HWND(hwnd as *mut _);
        let ex = GetWindowLongW(target, GWL_EXSTYLE);
        let want = ex
            | WS_EX_TRANSPARENT.0 as i32
            | WS_EX_NOACTIVATE.0 as i32
            | WS_EX_TOOLWINDOW.0 as i32;
        if want == ex {
            return true;
        }
        SetWindowLongW(target, GWL_EXSTYLE, want);
        // 改扩展样式后需要一次 SWP_FRAMECHANGED 才保证生效
        SetWindowPos(
            target,
            None,
            0,
            0,
            0,
            0,
            SWP_NOACTIVATE
                | SWP_NOOWNERZORDER
                | windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
                | windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE
                | windows::Win32::UI::WindowsAndMessaging::SWP_FRAMECHANGED,
        )
        .is_ok()
    }
}

/// 主屏尺寸。
pub fn screen_size() -> (i32, i32) {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
    unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
}

/// 挂到壁纸层并摆到**水平居中、靠上**的位置。
///
/// 为什么不再靠右：右上会和输入法工具栏、系统悬浮控件打架。
///
/// 挂上 WorkerW 之后，这个窗口的坐标是相对壁纸层的，而壁纸层铺满整屏，
/// 所以直接用屏幕坐标算就行。
pub fn place_desktop(hwnd: isize, width: i32, height: i32, margin: i32, scale: f32) -> Result<(), String> {
    if hwnd == 0 {
        return Err("窗口句柄为 0".into());
    }
    make_click_through(hwnd);
    let (x, y, pw, ph) = desktop_geometry(width, height, margin, scale);

    // **不再尝试挂到壁纸层**。
    //
    // 之前这里会调 `attach_to_workerw`：我这台机器上它被 Windows 拒绝（0x80070005），
    // 所以看起来一切正常；但在用户机器上它**成功**了 —— 窗口被 SetParent 挂到
    // WorkerW 下面，于是"弹一下就没了"。
    //
    // 跨进程 SetParent 要求两个窗口的 DPI 感知模式一致，这条规则在不同机器上
    // 结果不同（有的拒绝、有的成功但把窗口埋掉），所以直接不试：
    // 信息板就是一个普通窗口，放在右上角，鼠标穿透、不抢焦点、不置顶。
    if !move_only(HWND(hwnd as *mut _), x, y, pw, ph) {
        return Err("SetWindowPos 放置失败".into());
    }
    Ok(())
}

/// 只移动/缩放，**压到底层**、不激活。
///
/// 桌面信息板的设计位置是"叠在底层"：任何正在使用的窗口都该盖住它，
/// 它只贴在壁纸上方、当背景信息用。所以这里用 `HWND_BOTTOM` 而不是
/// 不动 z 序 —— 后者在别的窗口反复激活后可能被顶到中间。
///
/// **已经在这个位置就什么都不做** —— 2 秒一次的同步线程如果每次都 SetWindowPos，
/// 会触发重绘，表现出来就是信息板"隔一会儿闪一下"。
fn move_only(target: HWND, x: i32, y: i32, w: i32, h: i32) -> bool {
    unsafe {
        let mut cur = RECT::default();
        if GetWindowRect(target, &mut cur).is_ok()
            && cur.left == x
            && cur.top == y
            && (cur.right - cur.left) == w
            && (cur.bottom - cur.top) == h
            && IsWindowVisible(target).as_bool()
        {
            return true; // 位置没变：不碰窗口，避免闪烁
        }
        let flags = SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW;
        // HWND_BOTTOM 与 SWP_NOZORDER 互斥，这里要真的把它压到底层。
        SetWindowPos(target, Some(HWND_BOTTOM), x, y, w, h, flags).is_ok()
    }
}

/// 信息板的目标矩形（物理像素）：右上角、距边 `margin`。
///
/// 逻辑尺寸要按缩放换算，否则高缩放屏上会溢出右边缘（实测踩过）。
fn desktop_geometry(width: i32, height: i32, margin: i32, scale: f32) -> (i32, i32, i32, i32) {
    let (sw, _sh) = screen_size();
    let s = dpi_scale(scale);
    let pw = (width as f32 * s).round() as i32;
    let ph = (height as f32 * s).round() as i32;
    let m = (margin as f32 * s).round() as i32;
    let x = (sw - pw - m).max(0);
    (x, m, pw, ph)
}

/// 重新把信息板摆回右上角（分辨率变化、任务栏移动后调用）。
///
/// 只移动，不重设扩展样式、不尝试挂壁纸层 —— 那些只在启动时做一次。
/// 放在 2 秒一次的同步线程里跑，开销可以忽略。
pub fn reposition_desktop(hwnd: isize, width: i32, height: i32, margin: i32, scale: f32) -> bool {
    if hwnd == 0 {
        return false;
    }
    let (x, y, pw, ph) = desktop_geometry(width, height, margin, scale);
    move_only(HWND(hwnd as *mut _), x, y, pw, ph)
}

/// 任务栏矩形（屏幕坐标）。任务栏自动隐藏时也返回它的"贴边"位置。
pub fn taskbar_rect() -> Option<(i32, i32, i32, i32)> {
    unsafe {
        let cls = wide("Shell_TrayWnd");
        let tray = FindWindowW(PCWSTR(cls.as_ptr()), PCWSTR::null()).ok()?;
        if tray.0.is_null() {
            return None;
        }
        let mut r = RECT::default();
        GetWindowRect(tray, &mut r).ok()?;
        Some((r.left, r.top, r.right, r.bottom))
    }
}

/// 系统托盘（时钟/图标）占据的矩形。
///
/// 为什么需要它：把条子贴在任务栏**最右端**会压住时钟和托盘图标 ——
/// 那不是"嵌入"，是遮盖。真正像 360 那样贴着托盘左侧才看着是任务栏的一部分。
pub fn tray_notify_rect() -> Option<(i32, i32, i32, i32)> {
    use windows::Win32::UI::WindowsAndMessaging::FindWindowExW;
    unsafe {
        let tray_cls = wide("Shell_TrayWnd");
        let tray = FindWindowW(PCWSTR(tray_cls.as_ptr()), PCWSTR::null()).ok()?;
        if tray.0.is_null() {
            return None;
        }
        let notify_cls = wide("TrayNotifyWnd");
        let notify = FindWindowExW(Some(tray), None, PCWSTR(notify_cls.as_ptr()), PCWSTR::null()).ok()?;
        if notify.0.is_null() {
            return None;
        }
        let mut r = RECT::default();
        GetWindowRect(notify, &mut r).ok()?;
        Some((r.left, r.top, r.right, r.bottom))
    }
}

/// 停靠计划（纯函数，便于测试）。
///
/// 返回 `None` 表示**这次别动**：任务栏或托盘矩形不可信时（展开隐藏图标、
/// 任务栏重建等瞬间 `TrayNotifyWnd` 的矩形会变得离谱），宁可保持原位，
/// 也不要把它挪到屏幕外 —— 那看起来就是"任务栏条不见了"。
pub fn plan_dock(
    taskbar: (i32, i32, i32, i32),
    tray: Option<(i32, i32, i32, i32)>,
    width: i32,
    margin_right: i32,
    scale: f32,
) -> Option<(i32, i32, i32, i32)> {
    let (left, top, right, bottom) = taskbar;
    let tb_w = right - left;
    let tb_h = bottom - top;
    // 任务栏矩形必须像样：太窄/太扁说明正在重建或读到了别的窗口。
    if tb_w < 200 || tb_h < 16 {
        return None;
    }
    let height = tb_h.max(24);
    let s = dpi_scale(scale);
    let want = (width as f32 * s).round() as i32;
    let w = want.clamp(120, (tb_w - 80).max(120)).min(tb_w);
    if w <= 0 {
        return None;
    }

    // 托盘矩形可信才贴着它左侧；不可信就退到任务栏右端。
    let tray_left = match tray {
        Some((tl, tt, tr, tb)) if tr > tl && tb > tt && (tb - tt) >= 8 && tl >= left && tr <= right + 8 => {
            Some(tl)
        }
        _ => None,
    };
    let x_right = right - w - margin_right;
    let x = match tray_left {
        Some(tl) => {
            let cand = tl - w - margin_right;
            if cand >= left {
                cand
            } else {
                x_right
            }
        }
        None => x_right,
    };

    // 结果必须落在任务栏范围内，否则宁可不动。
    if x < left || x + w > right || height <= 0 {
        return None;
    }
    Some((x, top, w, height))
}

/// 把窗口贴到任务栏右端停靠：与任务栏同高、垂直居中。
///
/// Win11 不允许真正的子窗口嵌入，所以这是"视觉上融入任务栏"的方案：
/// 尺寸与位置都跟随任务栏，任务栏一动这里就跟着动。
///
/// 矩形不可信时**保持原位不动**（见 `plan_dock`）。
pub fn dock_to_taskbar(hwnd: isize, width: i32, margin_right: i32, scale: f32) -> bool {
    dock_to_taskbar_ex(hwnd, width, margin_right, scale).0
}

/// 同 `dock_to_taskbar`，额外返回一句说明（给诊断日志用）。
pub fn dock_to_taskbar_ex(
    hwnd: isize,
    width: i32,
    margin_right: i32,
    scale: f32,
) -> (bool, &'static str) {
    let Some(tb) = taskbar_rect() else {
        return (false, "找不到任务栏");
    };
    let Some((x, y, w, height)) = plan_dock(tb, tray_notify_rect(), width, margin_right, scale)
    else {
        return (false, "任务栏/托盘矩形不可信，保持原位");
    };

    unsafe {
        let target = HWND(hwnd as *mut _);
        // 扩展样式只在**变了**的时候才写：每次都 SetWindowLongW 会触发
        // 非客户区重算与重绘，任务栏条就会周期性闪一下。
        let ex = GetWindowLongW(target, GWL_EXSTYLE);
        let want = ex
            | WS_EX_TOOLWINDOW.0 as i32
            | WS_EX_NOACTIVATE.0 as i32
            | WS_EX_TRANSPARENT.0 as i32;
        if want != ex {
            SetWindowLongW(target, GWL_EXSTYLE, want);
        }

        // 位置没变、已可见：**只重新置顶**，不移动不缩放。
        //
        // 这是"点开托盘弹出窗后条子被盖住"的正解。以前的写法有两个极端：
        //   a) 每次完整 SetWindowPos(TOPMOST, ...) —— 会重绘，条子周期性闪；
        //   b) 位置没变就完全不动 —— 一旦被别的 TOPMOST 窗口压到下面
        //      （托盘的"显示隐藏的图标"、开始菜单、通知中心都是 TOPMOST），
        //      就再也回不到顶层，学生看到的就是"条子不见了"。
        // 现在：位置没变时用 SWP_NOMOVE|SWP_NOSIZE 只改 z 序，既不闪也能抢回顶层。
        let mut cur = RECT::default();
        let same_place = GetWindowRect(target, &mut cur).is_ok()
            && cur.left == x
            && cur.top == y
            && (cur.right - cur.left) == w
            && (cur.bottom - cur.top) == height
            && IsWindowVisible(target).as_bool();
        if same_place {
            let raised = SetWindowPos(
                target,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            )
            .is_ok();
            return (raised, "位置未变，已重新置顶");
        }

        // 任务栏条必须是 **TOPMOST**：设计上它就压在顶层，任何窗口都不该盖住它。
        let ok = SetWindowPos(
            target,
            Some(HWND_TOPMOST),
            x,
            y,
            w,
            height,
            SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
        )
        .is_ok();
        (ok, if ok { "已停靠" } else { "SetWindowPos 失败" })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taskbar_is_findable_on_windows() {
        // 桌面环境里一定有任务栏；拿不到说明调用方应当跳过停靠而不是崩。
        let r = taskbar_rect();
        assert!(r.is_some(), "应能找到 Shell_TrayWnd");
        let (l, t, rr, b) = r.unwrap();
        assert!(rr > l && b > t, "任务栏矩形应有正面积: {:?}", (l, t, rr, b));
    }

    #[test]
    fn plan_dock_uses_tray_when_trustworthy() {
        // 1920 宽的任务栏，托盘从 1700 开始：条子贴托盘左侧。
        let tb = (0, 1032, 1920, 1080);
        let tray = Some((1700, 1032, 1900, 1080));
        let (x, y, w, h) = plan_dock(tb, tray, 232, 8, 1.0).expect("应能算出位置");
        assert_eq!(x, 1700 - 232 - 8);
        assert_eq!(y, 1032);
        assert_eq!(w, 232);
        assert_eq!(h, 48);
    }

    #[test]
    fn plan_dock_falls_back_when_tray_is_bogus() {
        let tb = (0, 1032, 1920, 1080);
        // 展开隐藏图标时可能读到这种离谱矩形：面积为负 / 跑到任务栏外。
        for tray in [
            Some((1700, 1032, 1600, 1080)),
            Some((5000, 1032, 5100, 1080)),
            Some((1700, 1032, 1700, 1080)),
            None,
        ] {
            let got = plan_dock(tb, tray, 232, 8, 1.0).expect("托盘不可信应退回右端");
            assert_eq!(got.0, 1920 - 232 - 8, "应退回任务栏右端: {tray:?}");
        }
    }

    #[test]
    fn plan_dock_refuses_to_move_on_bogus_taskbar() {
        // 任务栏重建的瞬间：矩形没有意义 → 宁可不动（返回 None）。
        assert!(plan_dock((0, 0, 10, 4), None, 232, 8, 1.0).is_none());
        assert!(plan_dock((0, 1032, 1920, 1034), None, 232, 8, 1.0).is_none());
        // 算出来的位置跑到任务栏左边（右边距大得离谱）也要拒绝。
        assert!(plan_dock((0, 1032, 1920, 1080), None, 232, 5000, 1.0).is_none());
    }

    #[test]
    fn plan_dock_falls_back_when_tray_is_too_far_left() {
        // 托盘贴在任务栏最左边：贴它左侧会跑到屏幕外 → 退回右端。
        let tb = (0, 1032, 400, 1080);
        let tray = Some((210, 1032, 400, 1080));
        let (x, _, w, _) = plan_dock(tb, tray, 232, 8, 1.0).expect("应退回右端而不是拒绝");
        assert_eq!(x, 400 - w - 8);
    }

    #[test]
    fn docking_rejects_bogus_hwnd_gracefully() {
        // 传 0 不能 panic，只是返回 false
        assert!(!dock_to_taskbar(0, 200, 8, 1.0));
    }

    #[test]
    fn attaching_bogus_hwnd_returns_false() {
        assert!(attach_to_workerw(0).is_err());
        assert!(place_desktop(0, 280, 150, 16, 1.0).is_err());
    }

    #[test]
    fn screen_size_is_positive() {
        let (w, h) = screen_size();
        assert!(w > 0 && h > 0, "主屏尺寸应有效: {w}x{h}");
    }
}
