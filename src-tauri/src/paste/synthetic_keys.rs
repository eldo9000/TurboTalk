// Cmd+V synthesis for the clipboard-paste tier.
//
// Two paths:
//   * `post_cmd_v_native` — CGEventPost (core-graphics crate). Opt-in via
//     `Config::native_paste_keystroke` (default off, experimental). Every
//     failure returns Err so the caller can fall back.
//   * `post_cmd_v` — `osascript` System Events `keystroke "v"`. The default,
//     and the fallback when the native path errors.
//
// History: a CGEvent version crashed with EXC_BREAKPOINT on macOS 26 from
// ad-hoc signed builds (commits a1cd35e, ca39ccd) and was replaced by
// osascript. The crash was never root-caused. Strongest suspect: the old
// code resolved the 'V' keycode via TISCopyCurrentKeyboardLayoutInputSource
// (first step, "[synth] v_keycode", from the paste worker thread). TIS/HIToolbox
// calls assert main-queue execution on recent macOS (dispatch_assert_queue →
// EXC_BREAKPOINT). The native path here therefore resolves the keycode on the
// main thread (see `resolve_v_keycode`, called via dispatch_native in mod.rs)
// and only creates/posts CGEvents (thread-safe) from the worker. Unconfirmed
// until tested in the Developer ID signed build.
//
// Source/tap choice: `HIDSystemState` source + `HID` tap, i.e. events enter at
// the lowest level, as if from hardware, so they pass through the window
// server's normal routing; the Command flag is set explicitly so physically
// held modifiers cannot leak in. Requires Accessibility trust (checked first).
//
// Layout: osascript `keystroke "v"` is character-based, so Cmd+V works on
// Dvorak etc. The native path matches that by scanning keycodes with
// UCKeyTranslate for the one producing 'v' on the current layout (falls back
// to kVK_ANSI_V = 9 only if the layout has no unicode data). Layouts where
// 'v' is not reachable unshifted without a dead key may still misfire; the
// osascript path remains the default for that reason.

use core_foundation::base::{CFRelease, CFTypeRef, TCFType};
use core_foundation::string::{CFString, CFStringRef};
use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

/// kVK_ANSI_V.
const DEFAULT_V_KEYCODE: u16 = 9;

/// Decide whether to attempt the native path. Pure so it can be unit-tested.
pub fn should_try_native(native_enabled: bool) -> bool {
    native_enabled
}

fn ax_trusted() -> bool {
    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> bool;
    }
    // SAFETY: no pointers; reports process trust state only.
    unsafe { AXIsProcessTrusted() }
}

/// Find the virtual keycode that types 'v' on the current keyboard layout.
/// MUST run on the main thread (TIS APIs assert the main queue).
pub fn resolve_v_keycode() -> anyhow::Result<u16> {
    enum UCKeyboardLayout {}
    const K_UC_KEY_ACTION_DOWN: u16 = 1;
    const K_UC_KEY_TRANSLATE_NO_DEAD_KEYS_MASK: u32 = 1;

    #[link(name = "Carbon", kind = "framework")]
    extern "C" {
        fn TISCopyCurrentKeyboardLayoutInputSource() -> CFTypeRef;
        fn TISGetInputSourceProperty(input_source: CFTypeRef, key: CFStringRef) -> CFTypeRef;
        fn CFDataGetBytePtr(data: CFTypeRef) -> *const u8;
        fn UCKeyTranslate(
            key_layout: *const UCKeyboardLayout,
            virtual_key_code: u16,
            key_action: u16,
            modifier_key_state: u32,
            keyboard_type: u32,
            key_translate_options: u32,
            dead_key_state: *mut u32,
            max_string_length: u32,
            actual_string_length: *mut u32,
            unicode_string: *mut u16,
        ) -> i32;
    }

    // SAFETY: FFI into Carbon; every returned pointer is null-checked, the
    // input source is released on all paths, and the layout data is only read
    // while the input source (which owns it) is alive.
    unsafe {
        let source = TISCopyCurrentKeyboardLayoutInputSource();
        if source.is_null() {
            anyhow::bail!("TISCopyCurrentKeyboardLayoutInputSource returned null");
        }
        let key = CFString::new("TISPropertyUnicodeKeyLayoutData");
        let data = TISGetInputSourceProperty(source, key.as_concrete_TypeRef());
        let layout = if data.is_null() {
            std::ptr::null()
        } else {
            CFDataGetBytePtr(data) as *const UCKeyboardLayout
        };
        if layout.is_null() {
            CFRelease(source);
            // e.g. ASCII-capable-less input methods: use the ANSI position.
            return Ok(DEFAULT_V_KEYCODE);
        }
        let mut found = None;
        for code in 0u16..=0x7F {
            let mut dead = 0u32;
            let mut len = 0u32;
            let mut buf = [0u16; 4];
            let status = UCKeyTranslate(
                layout,
                code,
                K_UC_KEY_ACTION_DOWN,
                0,
                0,
                K_UC_KEY_TRANSLATE_NO_DEAD_KEYS_MASK,
                &mut dead,
                4,
                &mut len,
                buf.as_mut_ptr(),
            );
            if status == 0 && len == 1 && buf[0] == u16::from(b'v') {
                found = Some(code);
                break;
            }
        }
        CFRelease(source);
        Ok(found.unwrap_or(DEFAULT_V_KEYCODE))
    }
}

/// Post Cmd+V (key-down + key-up) with CGEventPost. No panics; any failure is
/// an Err so the caller can fall back to `post_cmd_v`.
pub fn post_cmd_v_native(v_keycode: u16) -> anyhow::Result<()> {
    if !ax_trusted() {
        anyhow::bail!("Accessibility not trusted; CGEventPost would be dropped");
    }
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|()| anyhow::anyhow!("CGEventSourceCreate returned null"))?;
    let down = CGEvent::new_keyboard_event(source.clone(), v_keycode, true)
        .map_err(|()| anyhow::anyhow!("CGEventCreateKeyboardEvent (down) returned null"))?;
    let up = CGEvent::new_keyboard_event(source, v_keycode, false)
        .map_err(|()| anyhow::anyhow!("CGEventCreateKeyboardEvent (up) returned null"))?;
    down.set_flags(CGEventFlags::CGEventFlagCommand);
    up.set_flags(CGEventFlags::CGEventFlagCommand);
    down.post(CGEventTapLocation::HID);
    up.post(CGEventTapLocation::HID);
    Ok(())
}

/// osascript path (default / fallback).
pub fn post_cmd_v() {
    let script = "tell application \"System Events\" to keystroke \"v\" using command down";
    match std::process::Command::new("osascript")
        .args(["-e", script])
        .output()
    {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            tracing::warn!(
                "[synthetic_keys] osascript failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Err(e) => {
            tracing::warn!("[synthetic_keys] osascript spawn failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_gated_by_flag() {
        assert!(!should_try_native(false));
        assert!(should_try_native(true));
    }
}
