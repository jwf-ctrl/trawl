use crate::win;
use std::cell::RefCell;
use std::io;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetWindowThreadProcessId,
    HWND_MESSAGE, MSG, MSGFLT_ALLOW, ChangeWindowMessageFilterEx, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW,
    QS_ALLINPUT, RegisterClassExW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_COPYDATA, WM_USER, WNDCLASSEXW,
};

const QUERY2W: usize = 18;
const REPLY: usize = 0x7472_6177;
const IS_DB_LOADED: usize = 401;

pub const FULL_PATH: u32 = 0x4;
pub const SIZE: u32 = 0x10;
pub const MODIFIED: u32 = 0x40;

pub const BY_NAME: u32 = 1;
pub const BY_PATH: u32 = 3;
pub const BY_SIZE_DESC: u32 = 6;
pub const BY_MODIFIED_DESC: u32 = 14;

pub struct Item {
    pub path: String,
    pub folder: bool,
    pub size: u64,
    pub modified: u64,
}

pub struct Answer {
    pub total: usize,
    pub items: Vec<Item>,
    pub elapsed: Duration,
}

pub struct Everything {
    target: HWND,
    window: HWND,
    pub pid: u32,
    pub version: String,
}

thread_local! {
    static INBOX: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
}

unsafe extern "system" fn receive(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if message == WM_COPYDATA {
        let data = unsafe { &*(lparam as *const COPYDATASTRUCT) };
        if data.dwData == REPLY {
            let bytes = unsafe { std::slice::from_raw_parts(data.lpData.cast::<u8>(), data.cbData as usize) };
            INBOX.with(|inbox| *inbox.borrow_mut() = Some(bytes.to_vec()));
            return 1;
        }
    }
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

struct Data<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Data<'_> {
    fn u32(&mut self) -> Option<u32> {
        let found = self.bytes.get(self.at..self.at + 4)?;
        self.at += 4;
        Some(u32::from_le_bytes(found.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(self.u32()? as u64 | (self.u32()? as u64) << 32)
    }

    fn text(&mut self) -> Option<String> {
        let length = self.u32()? as usize;
        let raw = self.bytes.get(self.at..self.at + length * 2)?;
        self.at += length * 2 + 2;
        let units: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|&pair| u16::from_le_bytes(pair)).collect();
        Some(String::from_utf16_lossy(&units))
    }
}

fn decode(bytes: &[u8]) -> Option<(usize, Vec<Item>)> {
    let mut head = Data { bytes, at: 0 };
    let total = head.u32()? as usize;
    let count = head.u32()? as usize;
    let _offset = head.u32()?;
    let flags = head.u32()?;
    let _sort = head.u32()?;
    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        let kind = head.u32()?;
        let mut data = Data { bytes, at: head.u32()? as usize };
        let path = if flags & FULL_PATH != 0 { data.text()? } else { String::new() };
        let size = if flags & SIZE != 0 { data.u64()? } else { 0 };
        let modified = if flags & MODIFIED != 0 { data.u64()? } else { 0 };
        items.push(Item { path, folder: kind & 1 != 0, size, modified });
    }
    Some((total, items))
}

impl Everything {
    pub fn connect(instance: &str) -> Option<Everything> {
        let class = if instance.is_empty() {
            "EVERYTHING_TASKBAR_NOTIFICATION".to_string()
        } else {
            format!("EVERYTHING_TASKBAR_NOTIFICATION_({instance})")
        };
        unsafe {
            let target = FindWindowW(win::wide(class).as_ptr(), std::ptr::null());
            if target.is_null() {
                return None;
            }
            let name = win::wide("Trawl.EverythingClient");
            let mut definition: WNDCLASSEXW = std::mem::zeroed();
            definition.cbSize = std::mem::size_of::<WNDCLASSEXW>() as u32;
            definition.lpfnWndProc = Some(receive);
            definition.hInstance = GetModuleHandleW(std::ptr::null());
            definition.lpszClassName = name.as_ptr();
            RegisterClassExW(&definition);
            let window = CreateWindowExW(
                0,
                name.as_ptr(),
                std::ptr::null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                std::ptr::null_mut(),
                definition.hInstance,
                std::ptr::null(),
            );
            if window.is_null() {
                return None;
            }
            ChangeWindowMessageFilterEx(window, WM_COPYDATA, MSGFLT_ALLOW, std::ptr::null_mut());
            let mut pid = 0;
            GetWindowThreadProcessId(target, &mut pid);
            let mut found = Everything { target, window, pid, version: String::new() };
            let part = |which: usize| found.ask(which).unwrap_or(0);
            found.version = format!("{}.{}.{}.{}", part(0), part(1), part(2), part(3));
            Some(found)
        }
    }

    fn ask(&self, what: usize) -> Option<usize> {
        let mut out = 0;
        let ok =
            unsafe { SendMessageTimeoutW(self.target, WM_USER, what, 0, SMTO_ABORTIFHUNG, 5000, &mut out) };
        (ok != 0).then_some(out)
    }

    pub fn is_loaded(&self) -> bool {
        self.ask(IS_DB_LOADED) == Some(1)
    }

    pub fn query(&self, text: &str, sort: u32, fields: u32, offset: usize, limit: usize) -> io::Result<Answer> {
        let mut body: Vec<u8> = Vec::with_capacity(32 + text.len() * 2);
        for value in [self.window as usize as u32, REPLY as u32, 0, offset as u32, limit as u32, fields, sort] {
            body.extend_from_slice(&value.to_le_bytes());
        }
        body.extend(win::wide(text).iter().flat_map(|unit| unit.to_le_bytes()));
        let data =
            COPYDATASTRUCT { dwData: QUERY2W, cbData: body.len() as u32, lpData: body.as_mut_ptr().cast() };
        INBOX.with(|inbox| inbox.borrow_mut().take());
        let started = Instant::now();
        let mut out = 0;
        let sent = unsafe {
            SendMessageTimeoutW(
                self.target,
                WM_COPYDATA,
                self.window as usize,
                &data as *const _ as isize,
                SMTO_ABORTIFHUNG,
                120_000,
                &mut out,
            )
        };
        if sent == 0 || out == 0 {
            return Err(io::Error::other("Everything refused the query"));
        }
        loop {
            if let Some(bytes) = INBOX.with(|inbox| inbox.borrow_mut().take()) {
                let elapsed = started.elapsed();
                let (total, items) = decode(&bytes).ok_or(io::ErrorKind::InvalidData)?;
                return Ok(Answer { total, items, elapsed });
            }
            if started.elapsed() > Duration::from_secs(600) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            unsafe {
                MsgWaitForMultipleObjects(0, std::ptr::null(), 0, 1000, QS_ALLINPUT);
                let mut message: MSG = std::mem::zeroed();
                while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    DispatchMessageW(&message);
                }
            }
        }
    }
}

impl Drop for Everything {
    fn drop(&mut self) {
        unsafe { DestroyWindow(self.window) };
    }
}
