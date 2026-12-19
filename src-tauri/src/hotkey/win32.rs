//! Low-level mouse and keyboard hooks run on a dedicated message loop.
//! A single worker dispatches matching events to the dictation controllers.

use super::Controller;
use crate::recorder::Recorder;
use parking_lot::Mutex;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{tray::TrayIcon, AppHandle};
use winapi::shared::minwindef::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use winapi::um::winuser::{
    CallNextHookEx, GetMessageW, SetWindowsHookExW, UnhookWindowsHookEx, KBDLLHOOKSTRUCT, MSG,
    WH_KEYBOARD_LL, WM_KEYDOWN, WM_SYSKEYDOWN,
};

use winapi::um::winuser::{
    MSLLHOOKSTRUCT, WH_MOUSE_LL, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
};
const LLKHF_INJECTED: u32 = 0x0010;
const LLMHF_INJECTED: u32 = 1;

static LISTENER_ALIVE: AtomicBool = AtomicBool::new(false);
static HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);
static KEY_EVENT_COUNT: AtomicU64 = AtomicU64::new(0);
static ESC_CANCEL_COUNT: AtomicU64 = AtomicU64::new(0);
static LISTENER_STARTED_MS: AtomicU64 = AtomicU64::new(0);

/// True while the PTT key is physically held. Prevents the first
/// WM_KEYDOWN from re-entering on autorepeat.
static PTT_KEY_HELD: AtomicBool = AtomicBool::new(false);

/// Escape key dedup same as PTT_KEY_HELD.
static ESC_KEY_HELD: AtomicBool = AtomicBool::new(false);

/// Cached hotkey VK code (first match from vk_codes_for_name).
/// 0 = no hotkey configured. Read by hook_callback on every keystroke;
/// populated once at spawn() and updated when save_config fires.
static HOTKEY_VK: AtomicU32 = AtomicU32::new(0);

/// Cached config flags read by hook_callback without touching the RwLock.
static CANCEL_ON_ESC: AtomicBool = AtomicBool::new(false);
static CANCEL_ON_HOLD: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Serialize, specta::Type)]
pub struct HotkeyProbe {
    pub method: String,
    pub listener_alive: bool,
    pub hook_installed: bool,
    pub key_event_count: u64,
    pub esc_cancel_count: u64,
    pub listener_started_ms: u64,
}

pub fn diagnostic_probe() -> HotkeyProbe {
    HotkeyProbe {
        method: "WH_KEYBOARD_LL + WH_MOUSE_LL (message pump)".into(),
        listener_alive: LISTENER_ALIVE.load(Ordering::Relaxed),
        hook_installed: HOOK_INSTALLED.load(Ordering::Relaxed),
        key_event_count: KEY_EVENT_COUNT.load(Ordering::Relaxed),
        esc_cancel_count: ESC_CANCEL_COUNT.load(Ordering::Relaxed),
        listener_started_ms: LISTENER_STARTED_MS.load(Ordering::Relaxed),
    }
}

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// VK codes for each Settings hotkey name.
fn vk_codes_for_name(name: &str) -> &'static [u32] {
    match name {
        "left_control" => &[0xA2],
        "right_control" => &[0xA3],
        "left_option" => &[0xA4],
        "right_option" => &[0xA5],
        "left_shift" => &[0xA0],
        "right_shift" => &[0xA1],
        "left_command" => &[0x5B],
        "right_command" => &[0x5C],
        // VK_F13–VK_F24 (0x7C–0x87)
        "f13" => &[0x7C],
        "f14" => &[0x7D],
        "f15" => &[0x7E],
        "f16" => &[0x7F],
        "f17" => &[0x80],
        "f18" => &[0x81],
        "f19" => &[0x82],
        "f20" => &[0x83],
        "f21" => &[0x84],
        "f22" => &[0x85],
        "f23" => &[0x86],
        "f24" => &[0x87],
        "mouse_middle" => &[0x04],
        "mouse_back" => &[0x05],
        "mouse_forward" => &[0x06],
        _ => &[],
    }
}

struct HookContext {
    recorder: Arc<Recorder>,
    tray_icon: TrayIcon,
    app: AppHandle,
    hotkey_state: Arc<parking_lot::RwLock<crate::settings::HotkeyConfig>>,
}

// Keep app locks, IPC and media operations off the input thread. A single
// consumer preserves press/release order even during slow cancellation.
static EVENTS: Mutex<Option<std::sync::mpsc::Sender<(u32, bool)>>> = Mutex::new(None);

fn mouse_button(message: u32, data: u32) -> Option<(u32, bool)> {
    match message {
        WM_MBUTTONDOWN | WM_MBUTTONUP => Some((4, message == WM_MBUTTONDOWN)),
        WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let vk = match data >> 16 {
                1 => 5,
                2 => 6,
                _ => return None,
            };
            Some((vk, message == WM_XBUTTONDOWN))
        }
        _ => None,
    }
}

unsafe extern "system" fn mouse_callback(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code >= 0
        && matches!(
            w as u32,
            WM_MBUTTONDOWN | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP
        )
    {
        let event = &*(l as *const MSLLHOOKSTRUCT);
        if event.flags & LLMHF_INJECTED == 0 {
            if let Some((vk, down)) = mouse_button(w as u32, event.mouseData) {
                if vk == HOTKEY_VK.load(Ordering::Relaxed) {
                    if dispatch(vk, down) {
                        return 1;
                    }
                }
            }
        }
    }
    CallNextHookEx(std::ptr::null_mut(), code, w, l)
}

fn dispatch(vk: u32, down: bool) -> bool {
    EVENTS
        .lock()
        .as_ref()
        .is_some_and(|tx| tx.send((vk, down)).is_ok())
}

/// Low-level keyboard hook callback. Runs on the hook thread during
/// `GetMessageW` processing.
///
/// # Safety
///
/// `lParam` must point to a valid `KBDLLHOOKSTRUCT` when `code >= 0`.
/// Must call `CallNextHookEx` with the original parameters.
unsafe extern "system" fn hook_callback(code: i32, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    // Must always call CallNextHookEx — even on panic — so Windows keyboard
    // processing is never blocked by a TurboTalk crash.
    let result =
        std::panic::catch_unwind(|| unsafe { _hook_callback_impl(code, w_param, l_param) });
    match result {
        Ok(ret) => ret,
        Err(_) => {
            // Panic in hook callback: log and pass through. The panic hook
            // already wrote the backtrace to stderr.
            CallNextHookEx(std::ptr::null_mut(), code, w_param, l_param)
        }
    }
}

unsafe fn _hook_callback_impl(code: i32, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(std::ptr::null_mut(), code, w_param, l_param);
    }

    KEY_EVENT_COUNT.fetch_add(1, Ordering::Relaxed);

    let kb = &*(l_param as *const KBDLLHOOKSTRUCT);
    let vk = kb.vkCode;

    // Skip synthetic/injected keystrokes to avoid reacting to automation
    // or software that programmatically generates keystrokes.
    if (kb.flags & LLKHF_INJECTED) != 0 {
        return CallNextHookEx(std::ptr::null_mut(), code, w_param, l_param);
    }

    // ── Fast path: atomics-only check before touching Mutex/RwLock ───────
    // 99.9% of keystrokes don't match the hotkey. Acquiring the Mutex and
    // RwLock on every one causes measurable input lag system-wide.
    let hotkey_vk = HOTKEY_VK.load(Ordering::Relaxed);
    let esc_enabled = CANCEL_ON_ESC.load(Ordering::Relaxed);
    let is_escape = esc_enabled && vk == 0x1B;
    if !is_escape && vk != hotkey_vk {
        return CallNextHookEx(std::ptr::null_mut(), code, w_param, l_param);
    }

    dispatch(vk, matches!(w_param as u32, WM_KEYDOWN | WM_SYSKEYDOWN));
    CallNextHookEx(std::ptr::null_mut(), code, w_param, l_param)
}

fn handle(ctx: &HookContext, vk: u32, down: bool) {
    let controller = {
        let hk = ctx.hotkey_state.read();
        Controller::from_mode(&hk.mode, &ctx.recorder, &ctx.tray_icon, &ctx.app)
    };
    if vk == 0x1B {
        if !ESC_KEY_HELD.swap(down, Ordering::AcqRel) && down {
            ESC_CANCEL_COUNT.fetch_add(1, Ordering::Relaxed);
            controller.cancel_if_busy();
        }
    } else if PTT_KEY_HELD.swap(down, Ordering::AcqRel) != down {
        if down {
            if CANCEL_ON_HOLD.load(Ordering::Relaxed) {
                controller.arm_hold_cancel_if_busy();
            }
            controller.press();
        } else {
            controller.release();
        }
    }
}

pub fn spawn(
    recorder: Arc<Recorder>,
    tray_icon: TrayIcon,
    app: AppHandle,
    hotkey_state: Arc<parking_lot::RwLock<crate::settings::HotkeyConfig>>,
) {
    std::thread::spawn(move || {
        let (hotkey_vk, cancel_on_esc, cancel_on_hold) = {
            let hk = hotkey_state.read();
            let vks = vk_codes_for_name(&hk.key);
            let vk = vks.first().copied().unwrap_or(0);
            tracing::info!(
                "[hotkey] Win32 WH_KEYBOARD_LL hook starting — key={} mode={} vk=0x{:02X}",
                hk.key,
                hk.mode,
                vk,
            );
            if vks.is_empty() {
                tracing::warn!("[hotkey] unknown hotkey key {:?} on Windows", hk.key);
            }
            (vk, hk.cancel_on_esc, hk.cancel_on_hold)
        };

        HOTKEY_VK.store(hotkey_vk, Ordering::Relaxed);
        CANCEL_ON_ESC.store(cancel_on_esc, Ordering::Relaxed);
        CANCEL_ON_HOLD.store(cancel_on_hold, Ordering::Relaxed);

        LISTENER_STARTED_MS.store(epoch_ms(), Ordering::Relaxed);

        let ctx = HookContext {
            recorder,
            tray_icon: tray_icon.clone(),
            app: app.clone(),
            hotkey_state,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        *EVENTS.lock() = Some(tx);
        std::thread::spawn(move || {
            for (vk, down) in rx {
                handle(&ctx, vk, down);
            }
        });

        // Install the low-level keyboard hook.
        // dwThreadId = 0 (global hook); hmod = NULL since the hook proc
        // lives in our own module.
        let hook =
            unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_callback), 0 as HINSTANCE, 0) };

        let mouse = unsafe {
            SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_callback), std::ptr::null_mut(), 0)
        };
        if mouse.is_null() || hook.is_null() {
            super::effects::emit_critical(
                &app,
                "ui-error",
                super::effects::UiError {
                    kind: "hotkey",
                    message: "Could not install the Windows hotkey listener. Restart Turbo Talk."
                        .into(),
                    recoverable: true,
                },
            );
        }
        if hook.is_null() {
            if !mouse.is_null() {
                unsafe {
                    UnhookWindowsHookEx(mouse);
                }
            }
            tracing::error!("[hotkey] SetWindowsHookExW(WH_KEYBOARD_LL) failed");
            *EVENTS.lock() = None;
            return;
        }

        HOOK_INSTALLED.store(true, Ordering::Relaxed);
        LISTENER_ALIVE.store(true, Ordering::Relaxed);
        tracing::info!("[hotkey] Win32 WH_KEYBOARD_LL hook installed");

        // ── Message pump ─────────────────────────────────────────────────
        // `GetMessageW` blocks until a message arrives; the hook callback
        // fires synchronously inside this call for each keyboard event.
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        loop {
            let ret = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
            match ret {
                0 => break, // WM_QUIT
                -1 => {
                    tracing::error!("[hotkey] GetMessageW returned -1");
                    break;
                }
                _ => {} // message processed, continue
            }
        }

        // ── Cleanup ──────────────────────────────────────────────────────
        if !mouse.is_null() {
            unsafe {
                UnhookWindowsHookEx(mouse);
            }
        }
        unsafe {
            UnhookWindowsHookEx(hook);
        }
        *EVENTS.lock() = None;
        LISTENER_ALIVE.store(false, Ordering::Relaxed);
        HOOK_INSTALLED.store(false, Ordering::Relaxed);
        tracing::info!("[hotkey] Win32 WH_KEYBOARD_LL hook stopped");
    });
}

/// Update the cached hotkey VK code and flags after settings change.
/// Called from `save_config` so the running hook immediately responds to
/// the new key without requiring an app restart.
pub fn update_hotkey_vk(key_name: &str, cancel_on_esc: bool, cancel_on_hold: bool) {
    let vks = vk_codes_for_name(key_name);
    let vk = vks.first().copied().unwrap_or(0);
    HOTKEY_VK.store(vk, Ordering::Relaxed);
    CANCEL_ON_ESC.store(cancel_on_esc, Ordering::Relaxed);
    CANCEL_ON_HOLD.store(cancel_on_hold, Ordering::Relaxed);
    tracing::info!(
        "[hotkey] updated hotkey — key={} vk=0x{:02X} cancel_on_esc={} cancel_on_hold={}",
        key_name,
        vk,
        cancel_on_esc,
        cancel_on_hold,
    );
    if vks.is_empty() {
        tracing::warn!("[hotkey] unknown hotkey key {:?} on Windows", key_name);
    }
}

pub fn accessibility_trusted() -> bool {
    true
}

pub fn iohid_listener_running() -> bool {
    false
}

#[test]
fn mouse_bindings_match_native_messages() {
    for (name, data, press, release) in [
        ("mouse_middle", 0, WM_MBUTTONDOWN, WM_MBUTTONUP),
        ("mouse_back", 1 << 16, WM_XBUTTONDOWN, WM_XBUTTONUP),
        ("mouse_forward", 2 << 16, WM_XBUTTONDOWN, WM_XBUTTONUP),
    ] {
        let vk = vk_codes_for_name(name)[0];
        assert_eq!(mouse_button(press, data), Some((vk, true)));
        assert_eq!(mouse_button(release, data), Some((vk, false)));
    }
    assert_eq!(mouse_button(WM_XBUTTONDOWN, 0), None);
}
