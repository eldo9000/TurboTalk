// macOS clipboard module.
//
// NSPasteboard is main-thread-only in practice (calling it from a background
// thread has thrown NSInternalInconsistencyException -> SIGTRAP on macOS 26),
// so the primary path is the `native` submodule, which `paste::paste` runs on
// the main thread via `dispatch_native`: full-format snapshot, a transient
// write, and a restore guarded by NSPasteboard `changeCount`.
//
// The only thing kept at the top level is `write_text`, a pbcopy-subprocess
// write (safe from any thread) used when the native write fails. There is no
// snapshot/restore on that path; the transcript is simply left on the clipboard.

use anyhow::Result;
use std::io::Write;
use std::process::{Command, Stdio};

/// Write text to the clipboard via pbcopy.
fn write_clipboard(text: &str) -> Result<()> {
    let mut child = Command::new("/usr/bin/pbcopy")
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| anyhow::anyhow!("pbcopy spawn failed: {e}"))?;
    child
        .stdin
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("pbcopy stdin not available"))?
        .write_all(text.as_bytes())
        .map_err(|e| anyhow::anyhow!("pbcopy write failed: {e}"))?;
    let status = child
        .wait()
        .map_err(|e| anyhow::anyhow!("pbcopy wait failed: {e}"))?;
    if !status.success() {
        anyhow::bail!("pbcopy failed with status {status}");
    }
    Ok(())
}

/// Clear the pasteboard and write plain text (pbcopy fallback path).
pub fn write_text(text: &str) -> Result<()> {
    write_clipboard(text)
}

/// Native NSPasteboard implementation for main-thread use only.
/// Provides full format snapshot/restore with changeCount guard.
#[cfg(target_os = "macos")]
pub mod native {
    use anyhow::Result;
    use objc2::msg_send;
    use objc2::runtime::AnyObject;
    use std::ffi::CString;
    use std::os::raw::{c_char, c_void};

    #[derive(Clone)]
    pub struct PasteboardSnapshot {
        pub change_count: i64,
        pub items: Vec<PasteboardItem>,
    }

    #[derive(Clone)]
    pub struct PasteboardItem {
        pub types: Vec<String>,
        pub data: Vec<Vec<u8>>,
    }

    fn ns_string(s: &str) -> *mut AnyObject {
        // Interior NULs cannot be represented in a C string; drop them rather than panic.
        let c_str = CString::new(s.replace('\0', "")).unwrap_or_default();
        unsafe { msg_send![objc2::class!(NSString), stringWithUTF8String: c_str.as_ptr()] }
    }

    fn nsstring_to_string(ns: *mut AnyObject) -> String {
        unsafe {
            let utf8: *const c_char = msg_send![ns, UTF8String];
            if utf8.is_null() {
                return String::new();
            }
            std::ffi::CStr::from_ptr(utf8)
                .to_string_lossy()
                .into_owned()
        }
    }

    fn nsdata_from_bytes(bytes: &[u8]) -> *mut AnyObject {
        unsafe {
            msg_send![objc2::class!(NSData), dataWithBytes: bytes.as_ptr() as *const c_void, length: bytes.len()]
        }
    }

    fn nsdata_to_vec(data: *mut AnyObject) -> Vec<u8> {
        unsafe {
            let ptr: *const c_void = msg_send![data, bytes];
            let len: usize = msg_send![data, length];
            if ptr.is_null() || len == 0 {
                return Vec::new();
            }
            std::slice::from_raw_parts(ptr as *const u8, len).to_vec()
        }
    }

    pub fn snapshot() -> Result<PasteboardSnapshot> {
        unsafe {
            let pb: *mut AnyObject = msg_send![objc2::class!(NSPasteboard), generalPasteboard];
            if pb.is_null() {
                anyhow::bail!("NSPasteboard returned null");
            }
            let change_count: i64 = msg_send![pb, changeCount];

            let items_obj: *mut AnyObject = msg_send![pb, pasteboardItems];
            let items = if items_obj.is_null() {
                Vec::new()
            } else {
                let count: usize = msg_send![items_obj, count];
                let mut items = Vec::with_capacity(count);
                for i in 0..count {
                    let item: *mut AnyObject = msg_send![items_obj, objectAtIndex: i];
                    let types_array: *mut AnyObject = msg_send![item, types];
                    let type_count: usize = msg_send![types_array, count];
                    let mut types = Vec::with_capacity(type_count);
                    let mut data = Vec::with_capacity(type_count);
                    for j in 0..type_count {
                        let uti: *mut AnyObject = msg_send![types_array, objectAtIndex: j];
                        let type_name = nsstring_to_string(uti);
                        let data_obj: *mut AnyObject = msg_send![item, dataForType: uti];
                        let bytes = if data_obj.is_null() {
                            Vec::new()
                        } else {
                            nsdata_to_vec(data_obj)
                        };
                        types.push(type_name);
                        data.push(bytes);
                    }
                    items.push(PasteboardItem { types, data });
                }
                items
            };
            Ok(PasteboardSnapshot {
                change_count,
                items,
            })
        }
    }

    /// Replace the pasteboard with `text`, marked transient + concealed so
    /// clipboard managers (nspasteboard.org convention) skip the transcript.
    pub fn write_text(text: &str) -> Result<()> {
        unsafe {
            let pb: *mut AnyObject = msg_send![objc2::class!(NSPasteboard), generalPasteboard];
            if pb.is_null() {
                anyhow::bail!("NSPasteboard returned null");
            }
            let () = msg_send![pb, clearContents];
            let item: *mut AnyObject = msg_send![objc2::class!(NSPasteboardItem), alloc];
            let item: *mut AnyObject = msg_send![item, init];
            let () = msg_send![item, autorelease];
            let ns_text = ns_string(text);
            let ns_type = ns_string("public.utf8-plain-text");
            let ok: i8 = msg_send![item, setString: ns_text, forType: ns_type];
            if ok == 0 {
                anyhow::bail!("setString:forType: returned NO");
            }
            for marker in [
                "org.nspasteboard.TransientType",
                "org.nspasteboard.ConcealedType",
            ] {
                let t = ns_string(marker);
                let d = nsdata_from_bytes(b"");
                let _: i8 = msg_send![item, setData: d, forType: t];
            }
            let arr: *mut AnyObject = msg_send![objc2::class!(NSMutableArray), array];
            let () = msg_send![arr, addObject: item];
            let ok: i8 = msg_send![pb, writeObjects: arr];
            if ok == 0 {
                anyhow::bail!("writeObjects: returned NO");
            }
            Ok(())
        }
    }

    pub fn current_change_count() -> Result<i64> {
        unsafe {
            let pb: *mut AnyObject = msg_send![objc2::class!(NSPasteboard), generalPasteboard];
            if pb.is_null() {
                anyhow::bail!("NSPasteboard returned null");
            }
            let count: i64 = msg_send![pb, changeCount];
            Ok(count)
        }
    }

    pub fn restore_if_untouched(snapshot: &PasteboardSnapshot) -> Result<bool> {
        unsafe {
            let pb: *mut AnyObject = msg_send![objc2::class!(NSPasteboard), generalPasteboard];
            if pb.is_null() {
                anyhow::bail!("NSPasteboard returned null");
            }
            let current: i64 = msg_send![pb, changeCount];
            if current != snapshot.change_count {
                return Ok(false);
            }
            let () = msg_send![pb, clearContents];
            if snapshot.items.is_empty() {
                return Ok(true);
            }
            let arr: *mut AnyObject = msg_send![objc2::class!(NSMutableArray), array];
            for item in &snapshot.items {
                let ns_item: *mut AnyObject = msg_send![objc2::class!(NSPasteboardItem), alloc];
                let ns_item: *mut AnyObject = msg_send![ns_item, init];
                let () = msg_send![ns_item, autorelease];
                for (type_name, bytes) in item.types.iter().zip(item.data.iter()) {
                    let ns_type = ns_string(type_name);
                    let ns_data = nsdata_from_bytes(bytes);
                    let () = msg_send![ns_item, setData: ns_data, forType: ns_type];
                }
                let () = msg_send![arr, addObject: ns_item];
            }
            let ok: i8 = msg_send![pb, writeObjects: arr];
            if ok == 0 {
                anyhow::bail!("writeObjects: returned NO");
            }
            Ok(true)
        }
    }
}
