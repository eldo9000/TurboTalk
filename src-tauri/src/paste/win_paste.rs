use super::win_clipboard::{prepare, Prepared};
use anyhow::{bail, Context, Result};
use tauri::Manager;
use winapi::um::winuser::*;

fn key(vk: u16, scan: u16, flags: u32) -> INPUT {
    let mut input: INPUT = unsafe { std::mem::zeroed() };
    input.type_ = INPUT_KEYBOARD;
    unsafe {
        let k = input.u.ki_mut();
        k.wVk = vk;
        k.wScan = scan;
        k.dwFlags = flags;
    }
    input
}

fn send(inputs: &mut [INPUT]) -> usize {
    unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_mut_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        ) as usize
    }
}

// VK_PACKET delivers UTF-16 text without generating a Ctrl+V shortcut or
// releasing the user's held dictation modifier.
pub fn type_text(text: &str) -> Result<()> {
    let mut inputs = Vec::new();
    for unit in text.encode_utf16() {
        inputs.push(key(0, unit, KEYEVENTF_UNICODE));
        inputs.push(key(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
    }
    if send(&mut inputs) != inputs.len() {
        bail!("Unicode input was not fully accepted");
    }
    Ok(())
}

pub fn paste(text: &str, app: &tauri::AppHandle) -> Result<bool> {
    let owner = app
        .get_webview_window("main")
        .context("missing clipboard owner")?
        .hwnd()?
        .0
        .cast();
    let restore = crate::settings::load().restore_clipboard;
    let saved = match prepare(owner, text, restore)? {
        Prepared::Direct => {
            type_text(text)?;
            return Ok(true);
        }
        Prepared::Clipboard(saved) => saved,
    };
    let ctrl = VK_CONTROL as u16;
    let v = b'V' as u16;
    let sent = send(&mut [
        key(ctrl, 0, 0),
        key(v, 0, 0),
        key(v, 0, KEYEVENTF_KEYUP),
        key(ctrl, 0, KEYEVENTF_KEYUP),
    ]);
    if sent < 4 {
        if sent == 2 {
            send(&mut [key(v, 0, KEYEVENTF_KEYUP)]);
        }
        if sent > 0 {
            send(&mut [key(ctrl, 0, KEYEVENTF_KEYUP)]);
        }
        return Ok(false); // Keep transcript available for manual paste.
    }
    if let Some(saved) = saved {
        // Allow the foreground app to process its queued paste before restore.
        std::thread::sleep(std::time::Duration::from_millis(200));
        match saved.apply() {
            Ok(true) => (),
            Ok(false) => tracing::debug!("[paste] preserving newer clipboard"),
            Err(e) => tracing::warn!("[paste] clipboard restore failed: {e}"),
        }
    }
    Ok(true)
}
