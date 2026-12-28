use crate::com::Object;
use crate::facts;
use crate::ipc;
use crate::win;
use std::collections::HashMap;
use std::ffi::c_void;
use std::io::{self, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::ptr::{null, null_mut};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, PROPERTYKEY};
use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
use windows_sys::Win32::Security::{
    GetLengthSid, SID_AND_ATTRIBUTES, SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
    TokenIntegrityLevel,
};
use windows_sys::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear, PropVariantToString};
use windows_sys::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CLSIDFromString, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, STGM_READ,
    STGM_SHARE_DENY_NONE,
};
use windows_sys::Win32::System::Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode};
use windows_sys::Win32::System::SystemServices::SE_GROUP_INTEGRITY;
use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::UI::Shell::PropertiesSystem::{GPS_BESTEFFORT, SHGetPropertyStoreFromParsingName};
use windows_sys::Win32::UI::Shell::SHCreateStreamOnFileEx;
use windows_sys::core::{GUID, HRESULT};

pub const READER: &str = "--read-documents";

const KINDS: [&str; 24] = [
    "pdf", "doc", "docx", "docm", "dot", "dotx", "xls", "xlsx", "xlsm", "xlsb", "ppt", "pptx", "pptm", "ppsx", "odt",
    "ods", "odp", "rtf", "msg", "one", "vsd", "vsdx", "pub", "epub",
];
const MOST: usize = 32 << 20;
const PATIENCE: Duration = Duration::from_secs(20);
const LINGER: Duration = Duration::from_secs(20);
const MOST_HELPERS: usize = 8;

const INIT: u32 = 1 | 2 | 4 | 8 | 16;
const HAS_TEXT: i32 = 1;
const END_OF_PARAGRAPH: i32 = 3;
const NO_BREAK: i32 = 0;
const NO_MORE_CHUNKS: HRESULT = 0x8004_1700_u32 as i32;
const EMBEDDED_UNAVAILABLE: HRESULT = 0x8004_1707_u32 as i32;
const LINK_UNAVAILABLE: HRESULT = 0x8004_1708_u32 as i32;
const LAST_TEXT: HRESULT = 0x0004_1709;

const TEXT_BY_PATH: u8 = 0;
const TEXT_BY_STREAM: u8 = 1;
const PROPERTIES_OF: u8 = 2;

const PROPERTIES: GUID = GUID::from_u128(0x886d8eeb_8cf2_4446_8d02_cdba1dbdcf99);
const PROPERTY_HANDLERS: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\PropertySystem\PropertyHandlers";
const FILTER: GUID = GUID::from_u128(0x89bcb740_6119_101a_bcb7_00dd010655af);
const PERSIST_FILE: GUID = GUID::from_u128(0x0000010b_0000_0000_c000_000000000046);
const PERSIST_STREAM: GUID = GUID::from_u128(0x00000109_0000_0000_c000_000000000046);
const TAKES_STREAM: GUID = GUID::from_u128(0xb824b49d_22ac_4161_ac8a_9916e8fa3f7f);

#[repr(C)]
#[derive(Default)]
struct Chunk {
    id: u32,
    before: i32,
    flags: i32,
    locale: u32,
    rest: [u64; 8],
}

pub fn is_one(path: &str) -> bool {
    let ext = path.rsplit_once('.').map(|(_, ext)| ext);
    ext.is_some_and(|ext| KINDS.iter().any(|kind| kind.eq_ignore_ascii_case(ext)))
}

fn registered(ext: &str) -> Option<GUID> {
    let handler = win::class_text(&format!(r".{ext}\PersistentHandler"))?;
    let key = format!(r"CLSID\{handler}\PersistentAddinsRegistered\{{89BCB740-6119-101A-BCB7-00DD010655AF}}");
    let mut class = GUID::default();
    (unsafe { CLSIDFromString(win::wide(win::class_text(&key)?).as_ptr(), &mut class) } >= 0).then_some(class)
}

fn class_for(path: &str) -> Option<GUID> {
    static KNOWN: Mutex<Option<HashMap<String, Option<GUID>>>> = Mutex::new(None);
    let ext = path.rsplit_once('.')?.1.to_ascii_lowercase();
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    *known.get_or_insert_default().entry(ext).or_insert_with_key(|ext| registered(ext))
}

/// How to hand a file to a filter. Some offer both ways but crash on one of them.
#[derive(Clone, Copy, PartialEq)]
enum Way {
    ByPath,
    ByStream,
}

impl Way {
    fn usual(path: &str) -> Way {
        let is_pdf = path.rsplit_once('.').is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("pdf"));
        if is_pdf { Way::ByStream } else { Way::ByPath }
    }
}

fn opened(path: &str, way: Way) -> Option<Object> {
    type FromStream = unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT;
    type WithStream = unsafe extern "system" fn(*mut c_void, *mut c_void, u32) -> HRESULT;
    type FromFile = unsafe extern "system" fn(*mut c_void, *const u16, u32) -> HRESULT;
    let class = class_for(path)?;
    let path = win::wide(path);
    let mode = STGM_READ | STGM_SHARE_DENY_NONE;
    let mut out = null_mut();
    unsafe {
        let result = CoCreateInstance(&class, null_mut(), CLSCTX_INPROC_SERVER, &FILTER, &mut out);
        let filter = Object::from(result, out)?;
        let result = if way == Way::ByPath {
            let taker = filter.cast(&PERSIST_FILE)?;
            taker.method::<FromFile>(5)(taker.0, path.as_ptr(), mode)
        } else {
            let mut out = null_mut();
            let result = SHCreateStreamOnFileEx(path.as_ptr(), mode, 0, 0, null_mut(), &mut out);
            let stream = Object::from(result, out)?;
            match filter.cast(&TAKES_STREAM) {
                Some(taker) => taker.method::<WithStream>(3)(taker.0, stream.0, mode),
                None => {
                    let taker = filter.cast(&PERSIST_STREAM)?;
                    taker.method::<FromStream>(5)(taker.0, stream.0)
                }
            }
        };
        (result >= 0).then_some(filter)
    }
}

fn filtered(path: &str, way: Way) -> Option<String> {
    type Init = unsafe extern "system" fn(*mut c_void, u32, u32, *const c_void, *mut u32) -> HRESULT;
    type GetChunk = unsafe extern "system" fn(*mut c_void, *mut Chunk) -> HRESULT;
    type GetText = unsafe extern "system" fn(*mut c_void, *mut u32, *mut u16) -> HRESULT;
    let filter = opened(path, way)?;
    let (mut flags, started) = (0, Instant::now());
    let (mut units, mut buffer) = (Vec::new(), [0u16; 4096]);
    unsafe {
        if filter.method::<Init>(3)(filter.0, INIT, 0, null(), &mut flags) < 0 {
            return None;
        }
        while units.len() < MOST && started.elapsed() < PATIENCE {
            let mut chunk = Chunk::default();
            match filter.method::<GetChunk>(4)(filter.0, &mut chunk) {
                EMBEDDED_UNAVAILABLE | LINK_UNAVAILABLE => continue,
                NO_MORE_CHUNKS => break,
                error if error < 0 => break,
                _ => {}
            }
            if chunk.flags & HAS_TEXT == 0 {
                continue;
            }
            if chunk.before != NO_BREAK && !units.is_empty() {
                units.push(if chunk.before >= END_OF_PARAGRAPH { u16::from(b'\n') } else { u16::from(b' ') });
            }
            loop {
                let mut length = buffer.len() as u32;
                let result = filter.method::<GetText>(5)(filter.0, &mut length, buffer.as_mut_ptr());
                if result < 0 {
                    break;
                }
                let got = &buffer[..(length as usize).min(buffer.len())];
                units.extend(got.iter().map(|&unit| if unit == 0 { u16::from(b' ') } else { unit }));
                if result == LAST_TEXT || got.is_empty() {
                    break;
                }
            }
        }
    }
    Some(String::from_utf16_lossy(&units).replace('\r', "\n"))
}

#[must_use]
fn gives_up_write_access() -> bool {
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_DEFAULT | TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let (mut low, mut is_done) = (null_mut(), false);
        if ConvertStringSidToSidW(win::wide("S-1-16-4096").as_ptr(), &mut low) != 0 {
            let label = TOKEN_MANDATORY_LABEL {
                Label: SID_AND_ATTRIBUTES { Sid: low, Attributes: SE_GROUP_INTEGRITY as u32 },
            };
            let size = std::mem::size_of::<TOKEN_MANDATORY_LABEL>() as u32 + GetLengthSid(low);
            is_done = SetTokenInformation(token, TokenIntegrityLevel, (&raw const label).cast(), size) != 0;
            LocalFree(low);
        }
        CloseHandle(token);
        is_done
    }
}

pub fn serve() {
    static BUSY_SINCE: Mutex<Option<Instant>> = Mutex::new(None);
    let busy = |since: Option<Instant>| *BUSY_SINCE.lock().unwrap_or_else(|e| e.into_inner()) = since;
    unsafe {
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
        CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
    }
    if !gives_up_write_access() {
        return;
    }
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(Duration::from_secs(1));
            let since = *BUSY_SINCE.lock().unwrap_or_else(|e| e.into_inner());
            if since.is_some_and(|since| since.elapsed() > PATIENCE * 3 / 2) {
                std::process::exit(1);
            }
        }
    });
    let (mut input, mut output) = (std::io::stdin().lock(), std::io::stdout().lock());
    while let Ok(request) = ipc::receive(&mut input, ipc::MAX_REQUEST) {
        let Some((&wish, path)) = request.split_first() else { return };
        busy(Some(Instant::now()));
        let text = std::str::from_utf8(path).ok().and_then(|path| match wish {
            TEXT_BY_PATH => filtered(path, Way::ByPath),
            TEXT_BY_STREAM => filtered(path, Way::ByStream),
            _ => told(path),
        });
        busy(None);
        let answer = text.map_or(vec![0], |text| [&[1], text.as_bytes()].concat());
        if ipc::send(&mut output, &answer).and_then(|()| output.flush()).is_err() {
            return;
        }
    }
}

fn told(path: &str) -> Option<String> {
    type GetValue = unsafe extern "system" fn(*mut c_void, *const PROPERTYKEY, *mut PROPVARIANT) -> HRESULT;
    let (mut out, mut buffer) = (null_mut(), [0u16; 1024]);
    let mut lines = String::new();
    unsafe {
        let flags = GPS_BESTEFFORT;
        let result = SHGetPropertyStoreFromParsingName(win::wide(path).as_ptr(), null_mut(), flags, &PROPERTIES, &mut out);
        let store = Object::from(result, out)?;
        for (at, &(_, fmtid, pid)) in facts::KEYS.iter().enumerate() {
            let mut value: PROPVARIANT = std::mem::zeroed();
            let is_there = store.method::<GetValue>(5)(store.0, &PROPERTYKEY { fmtid, pid }, &mut value) >= 0;
            // An error may only mean that the text was cut.
            buffer[0] = 0;
            if is_there {
                PropVariantToString(&value, buffer.as_mut_ptr(), buffer.len() as u32);
                PropVariantClear(&mut value);
            }
            if buffer[0] != 0 {
                lines.push_str(&format!("{at}\t{}\n", win::from_wide(&buffer).replace(['\n', '\r', '\t'], " ")));
            }
        }
    }
    Some(lines)
}

struct Reader {
    process: Child,
    input: ChildStdin,
    output: ChildStdout,
}

impl Reader {
    fn start() -> Option<Reader> {
        let mut process = Command::new(std::env::current_exe().ok()?)
            .arg(READER)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let (input, output) = (process.stdin.take()?, process.stdout.take()?);
        Some(Reader { process, input, output })
    }

    fn ask(&mut self, path: &str, wish: u8) -> io::Result<Option<String>> {
        ipc::send(&mut self.input, &[&[wish], path.as_bytes()].concat())?;
        let answer = ipc::receive(&mut self.output, ipc::MAX_REPLY)?;
        Ok(answer.strip_prefix(&[1]).map(|text| String::from_utf8_lossy(text).into_owned()))
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

struct Pool {
    idle: Vec<(Reader, Instant)>,
    busy: usize,
    is_watched: bool,
}

static POOL: Mutex<Pool> = Mutex::new(Pool { idle: Vec::new(), busy: 0, is_watched: false });
static IS_ONE_BACK: Condvar = Condvar::new();

fn pool() -> MutexGuard<'static, Pool> {
    POOL.lock().unwrap_or_else(|e| e.into_inner())
}

fn watch() {
    loop {
        std::thread::sleep(LINGER / 4);
        let mut pool = pool();
        let gone = pool.idle.iter().take_while(|(_, since)| since.elapsed() > LINGER).count();
        let gone: Vec<_> = pool.idle.drain(..gone).collect();
        pool.is_watched = pool.busy > 0 || !pool.idle.is_empty();
        let is_over = !pool.is_watched;
        drop(pool);
        drop(gone);
        if is_over {
            return;
        }
    }
}

fn asked(path: &str, wish: u8) -> Option<String> {
    static MOST: LazyLock<usize> =
        LazyLock::new(|| std::thread::available_parallelism().map_or(1, |cores| cores.get()).min(MOST_HELPERS));
    let mut free = pool();
    while free.idle.is_empty() && free.busy >= *MOST {
        free = IS_ONE_BACK.wait(free).unwrap_or_else(|e| e.into_inner());
    }
    free.busy += 1;
    let idle = free.idle.pop();
    drop(free);
    let reader = idle.map(|(reader, _)| reader).or_else(Reader::start);
    let answer = reader.and_then(|mut reader| Some((reader.ask(path, wish).ok()?, reader)));
    let mut free = pool();
    free.busy -= 1;
    let answer = answer.and_then(|(answer, reader)| {
        free.idle.push((reader, Instant::now()));
        answer
    });
    if !free.is_watched && !free.idle.is_empty() {
        free.is_watched = true;
        std::thread::spawn(watch);
    }
    drop(free);
    IS_ONE_BACK.notify_one();
    answer
}

pub fn text(path: &str) -> Option<String> {
    class_for(path)?;
    let mut wishes = [TEXT_BY_PATH, TEXT_BY_STREAM];
    if Way::usual(path) == Way::ByStream {
        wishes.reverse();
    }
    wishes.into_iter().find_map(|wish| asked(path, wish))
}

pub fn properties(path: &str) -> Option<String> {
    static KNOWN: Mutex<Option<HashMap<String, bool>>> = Mutex::new(None);
    let ext = path.rsplit_once('.')?.1.to_ascii_lowercase();
    let is_told = |ext: &String| win::machine_text(&format!(r"{PROPERTY_HANDLERS}\.{ext}")).is_some();
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    let is_told = *known.get_or_insert_default().entry(ext).or_insert_with_key(is_told);
    drop(known);
    if is_told { asked(path, PROPERTIES_OF) } else { None }
}
