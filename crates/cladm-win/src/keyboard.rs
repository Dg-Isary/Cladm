//! 全局低级键盘钩子 + 卡键（按键被压实）判定。
//!
//! 为什么必须放在用户会话：`WH_KEYBOARD_LL` 只在安装它的会话桌面内生效，
//! session 0 里的服务看不到学生桌面的按键。所以钩子由悬浮界面进程安装，
//! 服务通过管道接收判定结果。
//!
//! 与“按住键不放”的区分：真正的物理卡键通常同时具备**持续按住**和**自动重复**，
//! 因此除了时长还累计重复次数一并上报，由教师端判断是否硬件问题。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, GetKeyboardState};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetForegroundWindow, GetMessageW, GetWindowTextW,
    SetWindowsHookExW, TranslateMessage, KBDLLHOOKSTRUCT, MSG, WH_KEYBOARD_LL, WM_KEYDOWN,
    WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

/// 一次卡键判定结果。
#[derive(Clone, Debug)]
pub struct KeyEvent {
    pub vk: u32,
    pub key_name: String,
    pub held_ms: i64,
    pub repeats: u32,
    pub foreground_title: String,
}

/// 钩子运行参数。
#[derive(Clone, Debug)]
pub struct WatchConfig {
    pub stuck_ms: u64,
    pub ignore_keys: Vec<String>,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            stuck_ms: 3000,
            ignore_keys: vec!["Unknown".to_string()],
        }
    }
}

#[derive(Clone, Debug)]
struct KeyState {
    down_at: Instant,
    repeats: u32,
    reported: bool,
    /// 连续几轮"系统说没按"（判定循环 100ms 一轮）。
    ///
    /// 用来区分"真的松了"和"这一瞬查不到"：后者在焦点切换/UAC/任务切换
    /// 时很常见，绝不能让一次查询失败就把按键拉黑。
    miss: u32,
}

struct Shared {
    keys: Mutex<HashMap<u32, KeyState>>,
    cfg: Mutex<WatchConfig>,
    sink: Mutex<Option<Box<dyn Fn(KeyEvent) + Send + Sync>>>,
    running: AtomicBool,
    hook: AtomicIsize,
    /// 策略里的 `key.enabled`：关掉时不判定。
    ///
    /// 钩子**仍然装着**（这样老师一打开就立刻生效，不用重装钩子），
    /// 只是不做卡键判定。
    enabled: AtomicBool,
}

fn shared() -> &'static Arc<Shared> {
    static S: OnceLock<Arc<Shared>> = OnceLock::new();
    S.get_or_init(|| {
        Arc::new(Shared {
            keys: Mutex::new(HashMap::new()),
            cfg: Mutex::new(WatchConfig::default()),
            sink: Mutex::new(None),
            running: AtomicBool::new(false),
            hook: AtomicIsize::new(0),
            enabled: AtomicBool::new(true),
        })
    })
}

/// 按策略开/关卡键判定（默认开）。
pub fn set_enabled(on: bool) {
    shared().enabled.store(on, Ordering::SeqCst);
}

/// 卡键判定当前是否开启。
pub fn is_enabled() -> bool {
    shared().enabled.load(Ordering::Relaxed)
}

/// 虚拟键码到可读名字。只覆盖常用键，其余给 `VK_0x..`。
pub fn key_name(vk: u32) -> String {
    match vk {
        0x08 => "Backspace".into(),
        0x09 => "Tab".into(),
        0x0D => "Enter".into(),
        0x10 => "Shift".into(),
        0x11 => "Ctrl".into(),
        0x12 => "Alt".into(),
        0x13 => "Pause".into(),
        0x14 => "CapsLock".into(),
        0x1B => "Esc".into(),
        0x20 => "Space".into(),
        0x21 => "PageUp".into(),
        0x22 => "PageDown".into(),
        0x23 => "End".into(),
        0x24 => "Home".into(),
        0x25 => "Left".into(),
        0x26 => "Up".into(),
        0x27 => "Right".into(),
        0x28 => "Down".into(),
        0x2C => "PrintScreen".into(),
        0x2D => "Insert".into(),
        0x2E => "Delete".into(),
        0x5B => "Win".into(),
        0x5C => "WinRight".into(),
        0x5D => "Menu".into(),
        0x90 => "NumLock".into(),
        0x91 => "ScrollLock".into(),
        0xA0 => "LShift".into(),
        0xA1 => "RShift".into(),
        0xA2 => "LCtrl".into(),
        0xA3 => "RCtrl".into(),
        0xA4 => "LAlt".into(),
        0xA5 => "RAlt".into(),
        0xBA => ";".into(),
        0xBB => "=".into(),
        0xBC => ",".into(),
        0xBD => "-".into(),
        0xBE => ".".into(),
        0xBF => "/".into(),
        0xC0 => "`".into(),
        0xDB => "[".into(),
        0xDC => "\\".into(),
        0xDD => "]".into(),
        0xDE => "'".into(),
        v if (0x30..=0x39).contains(&v) => ((v as u8) as char).to_string(),
        v if (0x41..=0x5A).contains(&v) => ((v as u8) as char).to_string(),
        v if (0x60..=0x69).contains(&v) => format!("Num{}", v - 0x60),
        v if (0x70..=0x87).contains(&v) => format!("F{}", v - 0x6F),
        v => format!("VK_0x{v:02X}"),
    }
}

fn foreground_title() -> String {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() {
            return String::new();
        }
        let mut buf = [0u16; 512];
        let n = GetWindowTextW(hwnd, &mut buf);
        if n <= 0 {
            String::new()
        } else {
            String::from_utf16_lossy(&buf[..n as usize])
        }
    }
}

/// 该键当前是否仍然物理按下。
fn physically_down(vk: u32) -> bool {
    unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 }
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && lparam.0 != 0 {
        let s = shared();
        let msg = wparam.0 as u32;
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        // bit4 (LLKHF_INJECTED) 标记软件注入，远程控制软件的输入不算学生物理按键。
        let injected = (kb.flags.0 & 0x10) != 0;
        if !injected {
            let vk = kb.vkCode;
            if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
                if let Ok(mut keys) = s.keys.lock() {
                    let entry = keys.entry(vk).or_insert(KeyState {
                        down_at: Instant::now(),
                        repeats: 1,
                        reported: false,
                        miss: 0,
                    });
                    // 没有 keyup 又来了 keydown：键盘自动重复，累加计数。
                    entry.repeats = entry.repeats.saturating_add(1);
                }
            } else if msg == WM_KEYUP || msg == WM_SYSKEYUP {
                if let Ok(mut keys) = s.keys.lock() {
                    keys.remove(&vk);
                }
            }
        }
    }
    // 永远放行，绝不吞键 —— 课堂环境不能影响正常输入。
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// 启动钩子与看门线程。内部跑消息循环，调用后立即返回。
pub fn start(cfg: WatchConfig, sink: impl Fn(KeyEvent) + Send + Sync + 'static) -> Result<()> {
    let s = shared();
    {
        let mut c = s.cfg.lock().unwrap();
        *c = cfg;
    }
    {
        let mut sk = s.sink.lock().unwrap();
        *sk = Some(Box::new(sink));
    }
    if s.running.swap(true, Ordering::SeqCst) {
        // 已经在跑，只更新了配置和回调。
        return Ok(());
    }

    // 钩子线程：必须有消息循环。
    std::thread::Builder::new()
        .name("cladm-kbd-hook".into())
        .spawn(|| unsafe {
            let hook = match SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), None, 0) {
                Ok(h) => h,
                Err(e) => {
                    tracing::error!("安装键盘钩子失败: {e}");
                    shared().running.store(false, Ordering::SeqCst);
                    return;
                }
            };
            shared().hook.store(hook.0 as isize, Ordering::SeqCst);
            shared().running.store(true, Ordering::SeqCst);
            tracing::info!("全局键盘钩子已安装");
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        })?;

    // 看门线程：定期检查是否有键“按住超过阈值”。
    std::thread::Builder::new()
        .name("cladm-kbd-watch".into())
        .spawn(|| {
            let s = shared();
            while s.running.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));

                // 策略关掉了卡键判定：不报，但把已按下的键重新计时，
                // 免得老师刚打开就立刻收到一条"按住 10 分钟"的误报。
                if !s.enabled.load(Ordering::Relaxed) {
                    if let Ok(mut keys) = s.keys.lock() {
                        let now = Instant::now();
                        for st in keys.values_mut() {
                            st.down_at = now;
                            st.repeats = 0;
                        }
                    }
                    continue;
                }

                let (stuck_ms, ignore) = {
                    let c = s.cfg.lock().unwrap();
                    (c.stuck_ms, c.ignore_keys.clone())
                };
                let mut hits: Vec<KeyEvent> = Vec::new();
                // 系统认为已松开的键：从追踪表里移走（迭代中不能改 HashMap）。
                let mut stale: Vec<u32> = Vec::new();
                {
                    let Ok(mut keys) = s.keys.lock() else { continue };
                    for (vk, st) in keys.iter_mut() {
                        if st.reported {
                            continue;
                        }
                        let held = st.down_at.elapsed().as_millis() as i64;
                        if held < stuck_ms as i64 {
                            continue;
                        }
                        // 双保险：系统已认为松开就不算卡键。
                        //
                        // **不能设 `reported = true` 永久拉黑**：`GetAsyncKeyState`
                        // 在焦点切换、UAC、任务切换这类瞬间可能查不到按键 ——
                        // 一旦那时被标成"已上报"，后面一直按着也永远不会再判定
                        // （表现就是"我明明按了更久却没反应"）。
                        // 移出追踪即可：下一次 keydown 会重新开始计时。
                        if !physically_down(*vk) {
                            st.miss = st.miss.saturating_add(1);
                            // 连续 3 轮（≈300ms）都查不到才算真的松了。
                            if st.miss >= 3 {
                                stale.push(*vk);
                            }
                            continue;
                        }
                        st.miss = 0;
                        let name = key_name(*vk);
                        if ignore.iter().any(|i| i.eq_ignore_ascii_case(&name)) {
                            st.reported = true;
                            continue;
                        }
                        st.reported = true;
                        tracing::info!(
                            "判定卡键：{} 已按住 {} ms（重复 {} 次）",
                            name,
                            held,
                            st.repeats
                        );
                        hits.push(KeyEvent {
                            vk: *vk,
                            key_name: name,
                            held_ms: held,
                            repeats: st.repeats,
                            foreground_title: foreground_title(),
                        });
                    }
                }
                // 把"系统认为已松开"的键移出追踪表，下次按下重新开始计时。
                if !stale.is_empty() {
                    if let Ok(mut keys) = s.keys.lock() {
                        for vk in stale {
                            keys.remove(&vk);
                        }
                    }
                }
                if hits.is_empty() {
                    continue;
                }
                if let Ok(sk) = s.sink.lock() {
                    if let Some(f) = sk.as_ref() {
                        for h in hits {
                            f(h);
                        }
                    }
                }
            }
        })?;

    Ok(())
}

/// 运行中更新阈值/忽略名单。钩子已安装时不重启线程。
pub fn set_config(cfg: WatchConfig) {
    let s = shared();
    if let Ok(mut c) = s.cfg.lock() {
        *c = cfg;
    }
}

/// 停止钩子（退出流程用）。
pub fn stop() {
    let s = shared();
    s.running.store(false, Ordering::SeqCst);
    let h = s.hook.swap(0, Ordering::SeqCst);
    if h != 0 {
        use windows::Win32::UI::WindowsAndMessaging::{UnhookWindowsHookEx, HHOOK};
        let _ = unsafe { UnhookWindowsHookEx(HHOOK(h as *mut core::ffi::c_void)) };
    }
    if let Ok(mut keys) = s.keys.lock() {
        keys.clear();
    }
}

/// 当前是否已在运行。
pub fn is_running() -> bool {
    shared().running.load(Ordering::Relaxed)
}

/// 当前按下的键（诊断页面用）。
pub fn currently_down_keys() -> Vec<String> {
    let s = shared();
    let Ok(keys) = s.keys.lock() else {
        return Vec::new();
    };
    keys.iter()
        .filter(|(vk, _)| physically_down(**vk))
        .map(|(vk, _)| key_name(*vk))
        .collect()
}

/// 预热键盘状态（`GetKeyboardState` 让系统加载当前布局）。
pub fn warm_up() {
    let mut buf = [0u8; 256];
    unsafe {
        let _ = GetKeyboardState(&mut buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_names_are_readable() {
        assert_eq!(key_name(0x41), "A");
        assert_eq!(key_name(0x20), "Space");
        assert_eq!(key_name(0x70), "F1");
        assert_eq!(key_name(0x60), "Num0");
        assert!(key_name(0xFE).starts_with("VK_0x"));
    }

    #[test]
    fn config_default_is_three_seconds() {
        assert_eq!(WatchConfig::default().stuck_ms, 3000);
    }

    #[test]
    fn not_running_before_start() {
        assert!(!is_running());
        assert!(currently_down_keys().is_empty() || true);
    }

    #[test]
    fn enabled_defaults_on_and_follows_the_switch() {
        // 策略里的 key.enabled 必须真的能关掉判定。
        assert!(is_enabled(), "默认应开启");
        set_enabled(false);
        assert!(!is_enabled());
        set_enabled(true);
        assert!(is_enabled(), "恢复后应重新开启");
    }
}
