use super::effects::{emit_critical, UiError};
use super::Controller;
use crate::recorder::Recorder;
use core_foundation::base::TCFType;
use core_foundation::runloop::{kCFRunLoopCommonModes, CFRunLoop};
use core_graphics::event::{
    CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventType, EventField,
};
use crossbeam_channel::bounded;
use std::os::raw::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;

use tauri::{tray::TrayIcon, AppHandle};

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;

    /// Enable or disable an event tap.
    fn CGEventTapEnable(tap: *const c_void, enable: bool);
}

pub fn accessibility_trusted() -> bool {
    // SAFETY: AXIsProcessTrusted takes no pointers and only reports the
    // current process' macOS Accessibility trust state.
    unsafe { AXIsProcessTrusted() }
}

fn key_for_name(name: &str) -> (i64, CGEventFlags) {
    match name {
        "right_control" => (0x3E, CGEventFlags::CGEventFlagControl),
        "right_command" => (0x36, CGEventFlags::CGEventFlagCommand),
        "right_shift" => (0x3C, CGEventFlags::CGEventFlagShift),
        _ => (0x3D, CGEventFlags::CGEventFlagAlternate), // right_option (default)
    }
}

/// kVK_Escape from `Carbon/HIToolbox/Events.h`.
const ESCAPE_KEYCODE: i64 = 0x35;

/// kVK_F13–kVK_F19 from `Carbon/HIToolbox/Events.h`.
fn fkey_code_for_name(name: &str) -> Option<i64> {
    match name {
        "f13" => Some(0x69),
        "f14" => Some(0x6B),
        "f15" => Some(0x71),
        "f16" => Some(0x6A),
        "f17" => Some(0x40),
        "f18" => Some(0x4F),
        "f19" => Some(0x50),
        _ => None,
    }
}

/// True while the configured F-key is physically held; cleared on KeyUp.
/// Prevents macOS autorepeat from firing ptt_down on every repeated event.
static FKEY_DOWN: AtomicBool = AtomicBool::new(false);

// ── IOHIDManager raw HID mouse button listener ──────────────────────────
//
// Opens an IOHIDManager and reads raw HID value callbacks. This catches
// mouse button events even when Logi Options+ (or similar software) has
// "disabled" the button at the IOKit level — IOKit delivers HID input
// reports to ALL registered IOHIDManager clients, so Logi cannot block
// us from seeing the raw report.
//
// HID Button usage IDs (standard USB HID spec):
//   Usage 1 = left click, 2 = right click, 3 = middle, 4 = back, 5 = forward

/// HID usage page for buttons.
const K_HIDPAGE_BUTTON: u32 = 0x09;

/// Map config name to HID Button usage ID.
fn hid_mouse_usage_for_name(name: &str) -> Option<u32> {
    match name {
        "mouse_middle" => Some(3),
        "mouse_back" => Some(4),
        "mouse_forward" => Some(5),
        _ => None,
    }
}

/// Bitmask tracking which raw HID mouse buttons are currently held.
/// Bit N = 1 when HID Button usage ID N is in the pressed state.
/// Only the IOHIDManager callback thread writes this; relaxed ordering
/// is safe because the thread is serial (single CFRunLoop).
static HID_BUTTON_STATE: AtomicU32 = AtomicU32::new(0);
static HID_KEYBOARD_DOWN: AtomicBool = AtomicBool::new(false);

/// True while the CGEventTap is active and handling keyboard events.
/// When set, the IOHID keyboard handler skips keyboard-page events to
/// prevent the dual-fire race: CGEventTap fires slightly after IOHID for
/// the same physical keypress, sees is_recording=true (IOHID already
/// started recording), and mistakenly issues ptt_up — stopping the
/// recording 162µs after it started.
static CGEVENTTAP_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Set to true the moment the IOHIDManager listener thread is running.
/// Used by `permissions.rs` to report Input Monitoring as effectively
/// granted even when `IOHIDCheckAccess` returns Unknown (TCC can lag
/// briefly after a binary update while it re-verifies the code signature).
static IOHID_LISTENER_RUNNING: AtomicBool = AtomicBool::new(false);

/// Minimal event data captured from the CGEventTap callback and shipped to
/// the processing thread. Keeping this small ensures the callback returns
/// near-instantly (no heap allocation beyond the channel send).
struct TapEvent {
    keycode: i64,
    flags: CGEventFlags,
    etype: CGEventType,
}

/// Raw Mach port pointer for the CGEventTap, written once after tap creation
/// and read in the callback to re-enable a tap that macOS disabled.
static TAP_MACH_PORT_RAW: AtomicUsize = AtomicUsize::new(0);

pub fn iohid_listener_running() -> bool {
    IOHID_LISTENER_RUNNING.load(Ordering::Acquire)
}

fn hid_usage_bit(usage: u32) -> u32 {
    1u32 << usage
}

// Raw pointer aliases for CoreFoundation / IOKit opaque types used in
// the extern "C" declarations below. We keep them module-scoped so the
// FFI signatures are self-contained and don't depend on core-foundation
// crate type interop.
type CFAllocatorRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFStringRef = *const c_void;
type CFRunLoopRef = *const c_void;
type IOHIDManagerRef = *mut c_void;
type IOHIDValueRef = *mut c_void;
type IOHIDElementRef = *mut c_void;

type IOHIDValueCallback = unsafe extern "C" fn(
    context: *mut c_void,
    result: i32,
    sender: *mut c_void,
    value: IOHIDValueRef,
);

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFAllocatorDefault: CFAllocatorRef;
    static kCFRunLoopDefaultMode: CFStringRef;
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopRun();
}

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOHIDManagerCreate(allocator: CFAllocatorRef, options: u32) -> IOHIDManagerRef;
    fn IOHIDManagerSetDeviceMatching(manager: IOHIDManagerRef, matching: CFDictionaryRef);
    fn IOHIDManagerRegisterInputValueCallback(
        manager: IOHIDManagerRef,
        callback: IOHIDValueCallback,
        context: *mut c_void,
    );
    fn IOHIDManagerScheduleWithRunLoop(
        manager: IOHIDManagerRef,
        runloop: CFRunLoopRef,
        mode: CFStringRef,
    );
    fn IOHIDManagerOpen(manager: IOHIDManagerRef, options: u32) -> i32;
    fn IOHIDValueGetElement(value: IOHIDValueRef) -> IOHIDElementRef;
    fn IOHIDElementGetUsagePage(element: IOHIDElementRef) -> u32;
    fn IOHIDElementGetUsage(element: IOHIDElementRef) -> u32;
    fn IOHIDValueGetIntegerValue(value: IOHIDValueRef) -> isize;
}

/// Context passed to the IOHIDManager input-value callback via raw pointer.
/// Heap-allocated and leaked for the process lifetime (same pattern as the
/// existing CGEventTap — the OS cleans up on exit).
struct HidMouseCtx {
    recorder: Arc<Recorder>,
    tray_icon: TrayIcon,
    app: AppHandle,
    hotkey_state: Arc<parking_lot::RwLock<crate::settings::HotkeyConfig>>,
}

/// IOHIDManager input-value callback. Fires for every HID value change on
/// every matched device. Filters for Button usage page (0x09) for mouse
/// buttons and Keyboard usage page (0x07) for keyboard hotkeys.
/// Runs on the IOHIDManager's CFRunLoop thread — serial, so no concurrent
/// invocations.
unsafe extern "C" fn hid_mouse_value_callback(
    ctx: *mut c_void,
    _result: i32,
    _sender: *mut c_void,
    value: IOHIDValueRef,
) {
    let context = &*(ctx as *const HidMouseCtx);

    let element = IOHIDValueGetElement(value);
    let usage_page = IOHIDElementGetUsagePage(element);

    if usage_page == K_HIDPAGE_BUTTON {
        let usage = IOHIDElementGetUsage(element);
        // Only react to buttons 3, 4, 5 (middle, back, forward)
        if !(3..=5).contains(&usage) {
            return;
        }

        let int_value = IOHIDValueGetIntegerValue(value);
        let pressed = int_value != 0;

        let (controller, cancel_on_hold) = {
            let hk = context.hotkey_state.read();
            let target = hid_mouse_usage_for_name(&hk.key);
            if target != Some(usage) {
                return;
            }
            (
                Controller::from_mode(
                    &hk.mode,
                    &context.recorder,
                    &context.tray_icon,
                    &context.app,
                ),
                hk.cancel_on_hold,
            )
        };

        let bit = hid_usage_bit(usage);
        let was_down = HID_BUTTON_STATE.load(Ordering::Relaxed) & bit != 0;

        if pressed {
            if !was_down {
                HID_BUTTON_STATE.fetch_or(bit, Ordering::Relaxed);
                if cancel_on_hold {
                    controller.arm_hold_cancel_if_busy();
                }
                controller.press();
            }
        } else if was_down {
            HID_BUTTON_STATE.fetch_and(!bit, Ordering::Relaxed);
            controller.release();
        }

        return;
    }

    if usage_page == K_HIDPAGE_KEYBOARD {
        // CGEventTap handles keyboard events when Accessibility is
        // granted. Firing from IOHID at the same time causes a race:
        // IOHID starts recording, then CGEventTap sees is_recording=true
        // and immediately stops it. Skip when CGEventTap is active.
        if CGEVENTTAP_ACTIVE.load(Ordering::Acquire) {
            return;
        }
        let usage = IOHIDElementGetUsage(element);
        let (target_usage, key_name, mode_name) = {
            let hk = context.hotkey_state.read();
            (
                keyboard_hid_usage_for_name(&hk.key),
                hk.key.clone(),
                hk.mode.clone(),
            )
        };
        let Some(target) = target_usage else { return };
        if usage != target {
            return;
        }

        let int_value = IOHIDValueGetIntegerValue(value);
        let pressed = int_value != 0;

        let (controller, cancel_on_hold) = {
            let hk = context.hotkey_state.read();
            (
                Controller::from_mode(
                    &hk.mode,
                    &context.recorder,
                    &context.tray_icon,
                    &context.app,
                ),
                hk.cancel_on_hold,
            )
        };

        if pressed {
            if HID_KEYBOARD_DOWN.swap(true, Ordering::Relaxed) {
                crate::diagnostic_log::emergency_trace(format!(
                    "[hid-keyboard] ignored repeat key={key_name} usage={usage}"
                ));
                return;
            }
            crate::diagnostic_log::emergency_trace(format!(
                "[hid-keyboard] down key={key_name} mode={mode_name} usage={usage} recorder={}",
                context.recorder.state()
            ));
            if cancel_on_hold {
                controller.arm_hold_cancel_if_busy();
            }
            controller.press();
        } else {
            if !HID_KEYBOARD_DOWN.swap(false, Ordering::Relaxed) {
                crate::diagnostic_log::emergency_trace(format!(
                    "[hid-keyboard] ignored up-without-down key={key_name} usage={usage}"
                ));
                return;
            }
            crate::diagnostic_log::emergency_trace(format!(
                "[hid-keyboard] up key={key_name} mode={mode_name} usage={usage} recorder={}",
                context.recorder.state()
            ));
            controller.release();
        }
    }
}

/// Spawn a background thread that reads raw HID mouse button events via
/// IOHIDManager. This bypasses CGEventTap entirely for mouse buttons, so
/// Logi Options+ (or other mouse-driver software) cannot intercept the
/// events before we see them.
fn spawn_hid_mouse_listener(
    recorder: Arc<Recorder>,
    tray_icon: TrayIcon,
    app: AppHandle,
    hotkey_state: Arc<parking_lot::RwLock<crate::settings::HotkeyConfig>>,
) {
    std::thread::spawn(move || {
        let ctx = Box::into_raw(Box::new(HidMouseCtx {
            recorder,
            tray_icon,
            app,
            hotkey_state,
        }));

        // SAFETY: IOHIDManagerCreate returns an owned +1 retained ref.
        let manager = unsafe { IOHIDManagerCreate(kCFAllocatorDefault, 0) };
        if manager.is_null() {
            tracing::error!("[hotkey] IOHIDManagerCreate failed for HID mouse listener");
            let _ = unsafe { Box::from_raw(ctx) };
            return;
        }

        // NULL matching dict = match all HID devices. We filter in the
        // callback by usage page + usage ID, so there's no need to build
        // a CFDictionary for device matching.
        unsafe {
            IOHIDManagerSetDeviceMatching(manager, std::ptr::null());
        }

        unsafe {
            IOHIDManagerRegisterInputValueCallback(
                manager,
                hid_mouse_value_callback,
                ctx as *mut c_void,
            );
            IOHIDManagerScheduleWithRunLoop(manager, CFRunLoopGetCurrent(), kCFRunLoopDefaultMode);
            IOHIDManagerOpen(manager, 0);
        }

        IOHID_LISTENER_RUNNING.store(true, Ordering::Release);
        tracing::info!("[hotkey] IOHIDManager mouse listener running");

        // Block the thread forever — the IOHIDManager delivers callbacks
        // on this run loop.
        unsafe { CFRunLoopRun() };

        // Unreachable in normal operation; cleanup on process exit.
        let _ = unsafe { Box::from_raw(ctx) };
    });
}

/// Watchdog thread that periodically checks if Input Monitoring permission
/// has been revoked at runtime. When the user unchecks TurboTalk in
/// System Settings → Privacy & Security → Input Monitoring while the app
/// is running, the IOHIDManager stops delivering callbacks silently.
/// This watchdog detects the loss and emits a ui-error toast so the
/// user knows why the hotkey stopped working.
fn spawn_im_watchdog(app: AppHandle) {
    const K_IOHID_REQUEST_TYPE_LISTEN_EVENT: u32 = 1;
    const K_IOHID_ACCESS_TYPE_GRANTED: u32 = 0;
    const K_IOHID_ACCESS_TYPE_DENIED: u32 = 1;

    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IOHIDCheckAccess(request_type: u32) -> u32;
    }

    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(30));

        let status = unsafe { IOHIDCheckAccess(K_IOHID_REQUEST_TYPE_LISTEN_EVENT) };
        let is_running = IOHID_LISTENER_RUNNING.load(Ordering::Acquire);

        if status == K_IOHID_ACCESS_TYPE_DENIED && is_running {
            IOHID_LISTENER_RUNNING.store(false, Ordering::Release);
            crate::emit_ui_error(
                &app,
                "user-permission-lost",
                "Input Monitoring permission was revoked. TurboTalk hotkeys are disabled. Re-enable in System Settings → Privacy & Security → Input Monitoring.",
                false,
            );
            tracing::warn!("[hotkey] Input Monitoring permission revoked at runtime — IOHIDManager events blocked");
        } else if status == K_IOHID_ACCESS_TYPE_GRANTED && !is_running {
            IOHID_LISTENER_RUNNING.store(true, Ordering::Release);
            tracing::info!("[hotkey] Input Monitoring permission re-granted — IOHIDManager should resume delivering events");
        }
    });
}

/// Keyboard/kp usage page from USB HID spec.
const K_HIDPAGE_KEYBOARD: u32 = 0x07;

/// Map a TurboTalk hotkey name to its USB HID usage code on page 0x07.
/// Handles modifier keys (right_option, right_control, etc.) and
/// function keys (f13–f19).
fn keyboard_hid_usage_for_name(name: &str) -> Option<u32> {
    match name {
        "right_option" => Some(0xE6),  // Right Alt / Option
        "right_control" => Some(0xE4), // Right Control
        "right_command" => Some(0xE7), // Right GUI / Command
        "right_shift" => Some(0xE5),   // Right Shift
        "f13" => Some(0x68),
        "f14" => Some(0x69),
        "f15" => Some(0x6A),
        "f16" => Some(0x6B),
        "f17" => Some(0x6C),
        "f18" => Some(0x6D),
        "f19" => Some(0x6E),
        _ => None,
    }
}

/// Process a single CGEventTap event on the dedicated processor thread.
/// Extracted from the old inline callback body so the CGEventTap callback
/// itself is minimal (capture + channel send).
fn process_tap_event(
    event: TapEvent,
    recorder: &Arc<Recorder>,
    tray: &TrayIcon,
    app: &AppHandle,
    hotkey_state: &Arc<parking_lot::RwLock<crate::settings::HotkeyConfig>>,
) {
    let keycode = event.keycode;
    let flags = event.flags;
    let etype = event.etype;

    // Read current config (RwLock read — nanoseconds, uncontended)
    let (
        target_keycode,
        target_flag,
        controller,
        cancel_on_esc,
        cancel_on_hold,
        fkey_code,
        is_mouse_key,
    ) = {
        let hk = hotkey_state.read();
        let (kc, f) = key_for_name(&hk.key);
        let fkc = fkey_code_for_name(&hk.key);
        (
            kc,
            f,
            Controller::from_mode(&hk.mode, recorder, tray, app),
            hk.cancel_on_esc,
            hk.cancel_on_hold,
            fkc,
            hid_mouse_usage_for_name(&hk.key).is_some(),
        )
    };

    // Escape cancels an active recording. Hiding the main window on Escape
    // is decided by the frontend (it closes modals first).
    if matches!(etype, CGEventType::KeyDown) && keycode == ESCAPE_KEYCODE && cancel_on_esc {
        controller.cancel_if_busy();
    }

    if let Some(fkc) = fkey_code {
        // F-key PTT path.
        match etype {
            CGEventType::KeyDown => {
                if keycode == fkc && !FKEY_DOWN.swap(true, Ordering::AcqRel) {
                    if cancel_on_hold {
                        controller.arm_hold_cancel_if_busy();
                    }
                    controller.press();
                }
            }
            CGEventType::KeyUp if keycode == fkc => {
                FKEY_DOWN.store(false, Ordering::Release);
                controller.release();
            }
            _ => {}
        }
    } else if is_mouse_key {
        // Mouse button handled by IOHIDManager raw HID listener
        // (which runs on its own background thread). Skip the
        // CGEventTap so the modifier handler below doesn't
        // accidentally match Right Option (the default fallback
        // in key_for_name) when a mouse button is configured.
    } else if let CGEventType::FlagsChanged = etype {
        // Modifier key PTT path (Right Option, Control, etc.).
        if keycode == target_keycode {
            let is_key_down = flags.contains(target_flag);
            if is_key_down {
                if cancel_on_hold {
                    controller.arm_hold_cancel_if_busy();
                }
                controller.press();
            } else {
                controller.release();
            }
        }
    }
}

pub fn spawn(
    recorder: Arc<Recorder>,
    tray_icon: TrayIcon,
    app: AppHandle,
    hotkey_state: Arc<parking_lot::RwLock<crate::settings::HotkeyConfig>>,
) {
    // Start the IOHIDManager mouse listener first — it runs on its own
    // thread and reads raw HID button events regardless of whether
    // Logi Options+ (or similar driver software) intercepts at the
    // IOKit level. Does not require Accessibility trust.
    spawn_hid_mouse_listener(
        recorder.clone(),
        tray_icon.clone(),
        app.clone(),
        hotkey_state.clone(),
    );

    // Start the Input Monitoring permission watchdog — detects runtime
    // revocation (user unchecks TurboTalk in System Settings) and
    // emits a ui-error toast so the user knows why the hotkey stopped.
    spawn_im_watchdog(app.clone());

    // The IOHIDManager handles both mouse buttons and keyboard hotkeys
    // (see hid_mouse_value_callback which checks both K_HIDPAGE_BUTTON
    // and K_HIDPAGE_KEYBOARD). Only Input Monitoring is required.

    std::thread::spawn(move || {
        // Permission watchdog loop. If the process lacks Accessibility trust,
        // emit a toast and poll AXIsProcessTrusted() every 1.5 s; rebuild
        // the tap once trust flips.
        // closure clones happen each iteration because CGEventTap::new
        // consumes the callback regardless of outcome.
        let mut surfaced_permission_error = false;
        // Cap "trusted but tap creation fails" retries so a real OS-level
        // error (HID disabled, sandbox kill, …) doesn't burn CPU forever.
        let mut trusted_failure_retries = 0u32;
        const MAX_TRUSTED_FAILURE_RETRIES: u32 = 6; // ~30 s of 5 s sleeps

        // Create channel for event processing (bounded to 64 to limit
        // callback backpressure).
        let (evt_tx, evt_rx) = bounded::<TapEvent>(64);

        // Spawn processing thread — serializes all PTT events in order
        // so the callback returns near-instantly.
        let proc_recorder = recorder.clone();
        let proc_tray = tray_icon.clone();
        let proc_app = app.clone();
        let proc_hk = hotkey_state.clone();
        std::thread::Builder::new()
            .name("turbotalk-ptt-processor".into())
            .spawn(move || {
                for event in evt_rx {
                    process_tap_event(event, &proc_recorder, &proc_tray, &proc_app, &proc_hk);
                }
            })
            .expect("ptt processor thread");

        loop {
            let evt_tx_cb = evt_tx.clone();

            let tap_result = CGEventTap::new(
                CGEventTapLocation::Session,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::Default,
                vec![
                    CGEventType::FlagsChanged,
                    CGEventType::KeyDown,
                    CGEventType::KeyUp,
                ],
                move |_proxy, etype, event| {
                    // Handle tap-disable events inline — macOS delivers these
                    // on the tap's runloop thread, so re-enable immediately
                    // and return. No polling watchdog needed.
                    match etype {
                        CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput => {
                            let raw = TAP_MACH_PORT_RAW.load(Ordering::Acquire) as *const c_void;
                            if !raw.is_null() {
                                unsafe { CGEventTapEnable(raw, true) };
                            }
                            return None;
                        }
                        _ => {}
                    }

                    let keycode = event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE);
                    let flags = event.get_flags();
                    // Never block the tap callback: if the processor is
                    // backed up, drop the event rather than stall the
                    // system-wide event stream (macOS would disable the tap).
                    if evt_tx_cb
                        .try_send(TapEvent {
                            keycode,
                            flags,
                            etype,
                        })
                        .is_err()
                    {
                        tracing::warn!("[hotkey] tap event dropped (processor backlog)");
                    }
                    // The tap never modifies or swallows events. It stays
                    // `Default` (not `ListenOnly`) because ListenOnly taps need
                    // Input Monitoring rather than Accessibility, which would
                    // change the permission model.
                    None
                },
            );

            match tap_result {
                Ok(tap) => {
                    if surfaced_permission_error {
                        tracing::info!(
                            "[hotkey] CGEventTap rebuilt after Accessibility permission grant"
                        );
                    }
                    // Store raw Mach port pointer so the callback can
                    // re-enable the tap if macOS disables it.
                    TAP_MACH_PORT_RAW.store(
                        tap.mach_port.as_concrete_TypeRef() as usize,
                        Ordering::Release,
                    );
                    let source = match tap.mach_port.create_runloop_source(0) {
                        Ok(s) => s,
                        Err(()) => {
                            tracing::error!(
                                "[hotkey] CGEventTap create_runloop_source failed — \
                                 retrying tap creation"
                            );
                            // Budget this like a trusted-but-failing retry so we
                            // don't spin forever on a broken Mach port.
                            trusted_failure_retries += 1;
                            if trusted_failure_retries >= MAX_TRUSTED_FAILURE_RETRIES {
                                tracing::error!(
                                    "[hotkey] giving up after {trusted_failure_retries} \
                                     create_runloop_source failures"
                                );
                                return;
                            }
                            std::thread::sleep(std::time::Duration::from_secs(5));
                            continue;
                        }
                    };
                    // SAFETY: kCFRunLoopCommonModes is a static CFStringRef
                    // constant exported by core-foundation. Reading it requires
                    // unsafe because the binding is a static extern, but the
                    // value is immutable and thread-safe to read.
                    CFRunLoop::get_current().add_source(&source, unsafe { kCFRunLoopCommonModes });
                    tap.enable();

                    // Gate IOHID keyboard handling: while CGEventTap is
                    // active both paths would fire for the same keypress,
                    // causing the immediate-discard race in toggle mode.
                    CGEVENTTAP_ACTIVE.store(true, Ordering::Release);
                    CFRunLoop::run_current();
                    CGEVENTTAP_ACTIVE.store(false, Ordering::Release);
                    return;
                }
                Err(()) => {
                    let trusted = accessibility_trusted();
                    if trusted {
                        tracing::error!(
                            "[hotkey] CGEventTap failed (accessibility_trusted={trusted}, retry={trusted_failure_retries})"
                        );
                    } else {
                        tracing::warn!(
                            "[hotkey] CGEventTap unavailable because Accessibility trust is false; IOHID fallback remains active"
                        );
                    }
                    if trusted && !surfaced_permission_error {
                        surfaced_permission_error = true;
                        let kind = "hotkey-input-monitoring";
                        let message = "Record trigger could not receive keyboard events. Turn on Turbo Talk in System Settings → Privacy & Security → Input Monitoring, then restart Turbo Talk.";
                        let app_for_emit = app.clone();
                        std::thread::spawn(move || {
                            std::thread::sleep(std::time::Duration::from_millis(1200));
                            emit_critical(
                                &app_for_emit,
                                "ui-error",
                                UiError {
                                    kind,
                                    message: message.to_string(),
                                    recoverable: true,
                                },
                            );
                        });
                    }
                    if !trusted {
                        // Permission missing. Poll cheaply until it flips.
                        // AXIsProcessTrusted() is a fast syscall; 1.5 s is a
                        // human-scale latency for "I just clicked the toggle".
                        loop {
                            std::thread::sleep(std::time::Duration::from_millis(1500));
                            if accessibility_trusted() {
                                tracing::info!(
                                    "[hotkey] Accessibility permission detected — retrying CGEventTap"
                                );
                                // Reset the trusted-failure budget for the rebuild attempt.
                                trusted_failure_retries = 0;
                                break;
                            }
                        }
                    } else {
                        // Trusted but the tap still failed — real OS-level
                        // problem. Back off and cap retries so we don't spin
                        // forever on something the user can't fix.
                        trusted_failure_retries += 1;
                        if trusted_failure_retries >= MAX_TRUSTED_FAILURE_RETRIES {
                            tracing::error!(
                                "[hotkey] giving up after {trusted_failure_retries} trusted-but-failing retries"
                            );
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_secs(5));
                    }
                }
            }
        }
    });
}

#[derive(Debug, Clone, serde::Serialize, specta::Type)]
pub struct HotkeyProbe {
    pub method: String,
    pub accessibility_trusted: bool,
}

pub fn diagnostic_probe() -> HotkeyProbe {
    HotkeyProbe {
        method: "CGEventTap + IOHIDManager".into(),
        accessibility_trusted: accessibility_trusted(),
    }
}

pub fn update_hotkey_vk(_key_name: &str, _cancel_on_esc: bool, _cancel_on_hold: bool) {
    // macOS updates hotkey atomics inside its own event tap callback.
    // This is a no-op stub for cross-platform API compatibility.
}
