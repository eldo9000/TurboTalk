//! One clipboard transaction. Never reinterpret bitmap, OLE or private
//! handles as movable global memory. Use Unicode input for rich clipboards.
use anyhow::{bail, Result};
use winapi::shared::minwindef::HGLOBAL;
use winapi::shared::windef::HWND;
use winapi::um::winbase::{GlobalAlloc, GlobalFree, GlobalLock, GlobalSize, GlobalUnlock, GHND};
use winapi::um::winuser::*;

struct Open;
impl Open {
    fn new(owner: HWND) -> Result<Self> {
        if owner.is_null() || unsafe { OpenClipboard(owner) } == 0 {
            bail!("Cannot open clipboard: {}", std::io::Error::last_os_error());
        }
        Ok(Self)
    }
    fn replace(&self, data: Option<Block>) -> Result<()> {
        unsafe {
            if EmptyClipboard() == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            if let Some(block) = data {
                if SetClipboardData(CF_UNICODETEXT, block.0.cast()).is_null() {
                    return Err(std::io::Error::last_os_error().into());
                }
                std::mem::forget(block); // Windows owns the allocation now.
            }
        }
        Ok(())
    }
}
impl Drop for Open {
    fn drop(&mut self) {
        unsafe {
            CloseClipboard();
        }
    }
}

struct Block(HGLOBAL);
impl Drop for Block {
    fn drop(&mut self) {
        unsafe {
            GlobalFree(self.0);
        }
    }
}
impl Block {
    fn new(units: &[u16]) -> Result<Self> {
        unsafe {
            let raw = GlobalAlloc(GHND, std::mem::size_of_val(units));
            if raw.is_null() {
                return Err(std::io::Error::last_os_error().into());
            }
            let block = Self(raw);
            let dst = GlobalLock(raw);
            if dst.is_null() {
                return Err(std::io::Error::last_os_error().into());
            }
            std::ptr::copy_nonoverlapping(units.as_ptr(), dst.cast(), units.len());
            GlobalUnlock(raw);
            Ok(block)
        }
    }
}

pub struct Restore {
    owner: HWND,
    previous: Option<Block>,
    written: u32,
}
impl Restore {
    pub fn apply(self) -> Result<bool> {
        let open = Open::new(self.owner)?;
        if self.written == 0 || unsafe { GetClipboardSequenceNumber() } != self.written {
            return Ok(false);
        }
        open.replace(self.previous)?;
        Ok(true)
    }
}

pub enum Prepared {
    Direct,
    Clipboard(Option<Restore>),
}

fn plain_text_only() -> bool {
    unsafe {
        let mut format = 0;
        loop {
            winapi::um::errhandlingapi::SetLastError(0);
            format = EnumClipboardFormats(format);
            match format {
                0 => return winapi::um::errhandlingapi::GetLastError() == 0,
                CF_UNICODETEXT | CF_TEXT | CF_OEMTEXT | CF_LOCALE => (),
                _ => return false,
            }
        }
    }
}

fn read_text() -> Result<Block> {
    unsafe {
        let handle = GetClipboardData(CF_UNICODETEXT);
        if handle.is_null() {
            bail!("clipboard text unavailable");
        }
        let size = GlobalSize(handle.cast());
        if size < 2 || size > 16 * 1024 * 1024 {
            bail!("unsupported clipboard size");
        }
        let src = GlobalLock(handle.cast());
        if src.is_null() {
            bail!("cannot lock clipboard text");
        }
        let units = std::slice::from_raw_parts(src.cast::<u16>(), size / 2);
        let result = match units.iter().position(|u| *u == 0) {
            Some(end) => Block::new(&units[..=end]),
            None => Err(anyhow::anyhow!("unterminated clipboard text")),
        };
        GlobalUnlock(handle.cast());
        result
    }
}

pub fn prepare(owner: HWND, text: &str, restore: bool) -> Result<Prepared> {
    let block = Block::new(&text.encode_utf16().chain([0]).collect::<Vec<_>>())?;
    let open = Open::new(owner)?;
    let previous = if restore && unsafe { CountClipboardFormats() } != 0 {
        if !plain_text_only() {
            return Ok(Prepared::Direct);
        }
        match read_text() {
            Ok(data) => Some(data),
            Err(_) => return Ok(Prepared::Direct),
        }
    } else {
        None
    };
    if let Err(err) = open.replace(Some(block)) {
        if restore && unsafe { CountClipboardFormats() } == 0 {
            open.replace(previous)?;
        }
        return Err(err);
    }
    let written = unsafe { GetClipboardSequenceNumber() };
    Ok(Prepared::Clipboard(restore.then_some(Restore {
        owner,
        previous,
        written,
    })))
}
// Isolate clipboard ownership and formats. Keep the real Win32 global memory APIs.
#[cfg(test)]
use fixture::{
    CloseClipboard, CountClipboardFormats, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardSequenceNumber, OpenClipboard, SetClipboardData,
};
#[cfg(test)]
#[allow(non_snake_case)]
mod fixture {
    use super::*;
    use std::cell::RefCell;
    use winapi::shared::ntdef::HANDLE;
    #[derive(Default)]
    struct Clip {
        data: Option<Block>,
        open: bool,
        rich: bool,
        fail: bool,
        version: u32,
    }
    thread_local! { static CLIP: RefCell<Clip> = RefCell::default(); }
    pub(super) unsafe fn OpenClipboard(_: HWND) -> i32 {
        CLIP.with(|c| (!std::mem::replace(&mut c.borrow_mut().open, true)) as i32)
    }
    pub(super) unsafe fn CloseClipboard() {
        CLIP.with(|c| c.borrow_mut().open = false);
    }
    pub(super) unsafe fn CountClipboardFormats() -> i32 {
        CLIP.with(|c| c.borrow().data.is_some() as i32)
    }
    pub(super) unsafe fn EnumClipboardFormats(last: u32) -> u32 {
        CLIP.with(|c| {
            if last != 0 {
                0
            } else if c.borrow().rich {
                CF_BITMAP
            } else {
                CF_UNICODETEXT
            }
        })
    }
    pub(super) unsafe fn GetClipboardSequenceNumber() -> u32 {
        CLIP.with(|c| {
            assert!(c.borrow().open);
            c.borrow().version
        })
    }
    pub(super) unsafe fn GetClipboardData(_: u32) -> HANDLE {
        CLIP.with(|c| c.borrow().data.as_ref().unwrap().0.cast())
    }
    pub(super) unsafe fn EmptyClipboard() -> i32 {
        CLIP.with(|c| {
            let mut c = c.borrow_mut();
            assert!(c.open);
            c.data = None;
            c.version += 1;
            1
        })
    }
    pub(super) unsafe fn SetClipboardData(_: u32, data: HANDLE) -> HANDLE {
        CLIP.with(|c| {
            let mut c = c.borrow_mut();
            assert!(c.open);
            if std::mem::take(&mut c.fail) {
                return std::ptr::null_mut();
            }
            c.data = Some(Block(data.cast()));
            c.version += 1;
            data
        })
    }

    #[test]
    fn clipboard_transaction() {
        use std::ptr::null_mut;
        unsafe {
            let hwnd = HWND_MESSAGE;
            let read = || {
                let _open = Open::new(hwnd).unwrap();
                let block = read_text().unwrap();
                let ptr = GlobalLock(block.0);
                let units = std::slice::from_raw_parts(ptr.cast::<u16>(), GlobalSize(block.0) / 2);
                let value = String::from_utf16_lossy(units)
                    .trim_end_matches(char::from(0))
                    .to_owned();
                GlobalUnlock(block.0);
                value
            };
            let write = |s| match prepare(hwnd, s, true).unwrap() {
                Prepared::Clipboard(Some(saved)) => saved,
                _ => panic!("expected text snapshot"),
            };
            assert!(prepare(null_mut(), "bad", false).is_err());
            assert!(write("first").apply().unwrap());
            assert_eq!(CountClipboardFormats(), 0);
            assert!(matches!(
                prepare(hwnd, "original", false).unwrap(),
                Prepared::Clipboard(None)
            ));
            let saved = write("Café 🌍");
            assert_eq!(read(), "Café 🌍");
            assert!(saved.apply().unwrap());
            assert_eq!(read(), "original");
            let stale = write("dictation");
            prepare(hwnd, "new copy", false).unwrap();
            assert!(!stale.apply().unwrap());
            assert_eq!(read(), "new copy");

            CLIP.with(|c| c.borrow_mut().fail = true);
            assert!(prepare(hwnd, "bad", true).is_err());
            assert_eq!(read(), "new copy");
            CLIP.with(|c| c.borrow_mut().rich = true);
            assert!(matches!(
                prepare(hwnd, "rich", true).unwrap(),
                Prepared::Direct
            ));
            assert_eq!(read(), "new copy");
            let _locked = Open::new(hwnd).unwrap();
            assert!(prepare(hwnd, "locked", false).is_err());
        }
    }
}
