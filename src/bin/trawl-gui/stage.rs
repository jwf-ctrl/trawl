use crate::{Update, post, quiet, shell};
use std::ffi::c_void;
use std::fs::File;
use std::io::BufWriter;
use std::mem::ManuallyDrop;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use trawl::com::Object;
use trawl::win;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, HWND, RECT,
};
use windows_sys::Win32::System::Com::{
    CLSCTX_LOCAL_SERVER, CLSIDFromString, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, STGM_READ,
    STGM_SHARE_DENY_NONE,
};
use windows_sys::Win32::UI::Shell::{ASSOCSTR_SHELLEXTENSION, AssocQueryStringW, SHCreateStreamOnFileEx};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, GW_CHILD, GetClientRect, GetWindow, MSG, PM_NOREMOVE, PM_QS_SENDMESSAGE, PeekMessageW, SW_HIDE,
    ShowWindow,
};
use windows_sys::core::{GUID, HRESULT};

const KINDS: [&str; 16] = [
    "xls", "xlsx", "xlsm", "xlsb", "xlt", "xltx", "xltm", "ppt", "pptx", "pptm", "pot", "potx", "pps", "ppsx", "vsd", "vsdx",
];
const WORD_KINDS: [&str; 4] = ["docx", "docm", "dotx", "dotm"];
const PATIENCE: Duration = Duration::from_secs(15);
const FORGOTTEN: Duration = Duration::from_secs(24 * 3600);
const FAREWELL: Duration = Duration::from_secs(2);

const PREVIEW_HANDLER: GUID = GUID::from_u128(0x8895b1c6_b41f_4c1c_a562_0d564250836f);
const TAKES_FILE: GUID = GUID::from_u128(0xb7d14566_0509_4cce_a71f_0a554233bd9b);
const TAKES_STREAM: GUID = GUID::from_u128(0xb824b49d_22ac_4161_ac8a_9916e8fa3f7f);
const TAKES_ITEM: GUID = GUID::from_u128(0x7f73be3f_fb79_493c_a6c7_7ee14e245841);
const SHELL_ITEM: GUID = GUID::from_u128(0x43826d1e_e718_42ee_bc55_a1e261c37bfe);

fn is_one_of(kinds: &[&str], ext: &str) -> bool {
    kinds.iter().any(|kind| kind.eq_ignore_ascii_case(ext))
}

pub fn handler_for(path: &str) -> Option<GUID> {
    let ext = path.rsplit_once('.')?.1;
    if !is_one_of(&KINDS, ext) && !is_one_of(&WORD_KINDS, ext) {
        return None;
    }
    let (ext, extra) = (win::wide(format!(".{ext}")), win::wide("{8895b1c6-b41f-4c1c-a562-0d564250836f}"));
    let mut text = [0u16; 64];
    let mut length = text.len() as u32;
    let mut class = GUID::default();
    unsafe {
        let kind = ASSOCSTR_SHELLEXTENSION;
        let found = AssocQueryStringW(0, kind, ext.as_ptr(), extra.as_ptr(), text.as_mut_ptr(), &mut length) == 0;
        (found && CLSIDFromString(text.as_ptr(), &mut class) >= 0).then_some(class)
    }
}

pub fn is_from_internet(path: &str) -> bool {
    match std::fs::read(format!("{path}:Zone.Identifier")) {
        Ok(note) => String::from_utf8_lossy(&note).lines().any(|line| matches!(line.trim(), "ZoneId=3" | "ZoneId=4")),
        Err(error) => {
            let withheld = [ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION];
            error.raw_os_error().is_some_and(|code| withheld.contains(&(code as u32)))
        }
    }
}

struct Copy(PathBuf);

impl Copy {
    fn new(path: &str, serial: u64) -> Option<Copy> {
        let name = format!("trawl-{}-{serial}.{}", std::process::id(), path.rsplit_once('.')?.1);
        Some(Copy(std::env::temp_dir().join(name)))
    }

    fn of(path: &str, serial: u64) -> Option<Copy> {
        let copy = Copy::new(path, serial)?;
        // Windows would also copy the note that the file came from the internet.
        std::io::copy(&mut File::open(path).ok()?, &mut File::create(&copy.0).ok()?).ok()?;
        Some(copy)
    }

    fn quiet(path: &str, serial: u64) -> Option<Copy> {
        let document = std::fs::read(path).ok()?;
        let copy = Copy::new(path, serial)?;
        let mut out = BufWriter::new(File::create(&copy.0).ok()?);
        quiet::copy(&document, &mut out)?;
        out.into_inner().ok()?;
        Some(copy)
    }

    fn sweep() {
        let is_copy = |name: &str| {
            let numbers = name.strip_prefix("trawl-").and_then(|name| name.split_once('.')).map(|(numbers, _)| numbers);
            let numbers = numbers.and_then(|numbers| numbers.split_once('-'));
            numbers.is_some_and(|(process, serial)| process.parse::<u32>().is_ok() && serial.parse::<u64>().is_ok())
        };
        for entry in std::fs::read_dir(std::env::temp_dir()).into_iter().flatten().flatten() {
            let age = || entry.metadata().ok()?.modified().ok()?.elapsed().ok();
            if entry.file_name().to_str().is_some_and(is_copy) && age().is_some_and(|age| age > FORGOTTEN) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

impl Drop for Copy {
    fn drop(&mut self) {
        let path = std::mem::take(&mut self.0);
        if std::fs::remove_file(&path).is_err() {
            std::thread::spawn(move || {
                (0..20).any(|_| {
                    std::thread::sleep(Duration::from_millis(500));
                    std::fs::remove_file(&path).is_ok() || !path.exists()
                })
            });
        }
    }
}

struct Handler(Object);

impl Handler {
    fn new(class: &GUID) -> Option<Handler> {
        let mut out = null_mut();
        let result = unsafe { CoCreateInstance(class, null_mut(), CLSCTX_LOCAL_SERVER, &PREVIEW_HANDLER, &mut out) };
        Object::from(result, out).map(Handler)
    }

    fn take(&self, path: &str) -> bool {
        type WithText = unsafe extern "system" fn(*mut c_void, *const u16, u32) -> HRESULT;
        type WithObject = unsafe extern "system" fn(*mut c_void, *mut c_void, u32) -> HRESULT;
        let mode = STGM_READ | STGM_SHARE_DENY_NONE;
        let wide = win::wide(path);
        if let Some(taker) = self.0.cast(&TAKES_FILE) {
            return unsafe { taker.method::<WithText>(3)(taker.0, wide.as_ptr(), mode) } >= 0;
        }
        let (taker, source) = if let Some(taker) = self.0.cast(&TAKES_STREAM) {
            let mut out = null_mut();
            let result = unsafe { SHCreateStreamOnFileEx(wide.as_ptr(), mode, 0, 0, null_mut(), &mut out) };
            (Some(taker), Object::from(result, out))
        } else {
            (self.0.cast(&TAKES_ITEM), shell::item(path, &SHELL_ITEM))
        };
        let (Some(taker), Some(source)) = (taker, source) else { return false };
        unsafe { taker.method::<WithObject>(3)(taker.0, source.0, mode) >= 0 }
    }

    fn show(&self, path: &str, host: HWND) -> bool {
        type SetWindow = unsafe extern "system" fn(*mut c_void, HWND, *const RECT) -> HRESULT;
        type DoPreview = unsafe extern "system" fn(*mut c_void) -> HRESULT;
        let object = &self.0;
        self.take(path)
            && unsafe {
                object.method::<SetWindow>(3)(object.0, host, &room_in(host)) >= 0
                    && object.method::<DoPreview>(5)(object.0) >= 0
            }
    }

    fn fit(&self, host: HWND) {
        type SetRect = unsafe extern "system" fn(*mut c_void, *const RECT) -> HRESULT;
        unsafe { self.0.method::<SetRect>(4)(self.0.0, &room_in(host)) };
    }
}

impl Drop for Handler {
    fn drop(&mut self) {
        type Unload = unsafe extern "system" fn(*mut c_void) -> HRESULT;
        unsafe { self.0.method::<Unload>(6)(self.0.0) };
    }
}

fn room_in(host: HWND) -> RECT {
    let mut area = crate::canvas::EMPTY;
    unsafe { GetClientRect(host, &mut area) };
    area
}

struct Play {
    serial: u64,
    host: usize,
    path: String,
    class: GUID,
}

enum Wish {
    Show(Play),
    Fit,
    Clear(Sender<()>),
}

pub struct Shown {
    pub serial: u64,
    pub is_there: bool,
}

struct Act {
    handler: ManuallyDrop<Handler>,
    copy: Option<Copy>,
    host: HWND,
}

impl Drop for Act {
    fn drop(&mut self) {
        // Office keeps the copy open for as long as the handler lives. The copy is deleted after this.
        unsafe { ManuallyDrop::drop(&mut self.handler) };
    }
}

impl Act {
    fn new(handler: Handler, play: &Play) -> Option<Act> {
        let copy = if is_one_of(&WORD_KINDS, play.path.rsplit_once('.')?.1) {
            Some(Copy::quiet(&play.path, play.serial)?)
        } else if is_from_internet(&play.path) {
            Some(Copy::of(&play.path, play.serial)?)
        } else {
            None
        };
        let act = Act { handler: ManuallyDrop::new(handler), copy, host: play.host as HWND };
        let path = act.copy.as_ref().map_or(play.path.as_str().into(), |copy| copy.0.to_string_lossy());
        act.handler.show(&path, act.host).then_some(())?;
        Some(act)
    }
}

fn run(wishes: Receiver<Wish>, busy: Arc<Mutex<Option<Instant>>>, main: usize) {
    unsafe { CoInitializeEx(null(), COINIT_MULTITHREADED as u32) };
    Copy::sweep();
    let mut current: Option<Act> = None;
    while let Ok(first) = wishes.recv() {
        *busy.lock().unwrap() = Some(Instant::now());
        let (mut next, mut is_new, mut waiting) = (None, false, Vec::new());
        for wish in std::iter::once(first).chain(wishes.try_iter()) {
            match wish {
                Wish::Show(play) => (next, is_new) = (Some(play), true),
                Wish::Clear(done) => {
                    (next, is_new) = (None, true);
                    waiting.push(done);
                }
                Wish::Fit => {}
            }
        }
        if is_new {
            let fresh = next.as_ref().and_then(|play| Handler::new(&play.class));
            drop(current.take());
            if let Some(play) = next {
                current = fresh.and_then(|handler| Act::new(handler, &play));
                post(main, Update::Shown(Shown { serial: play.serial, is_there: current.is_some() }));
            }
        } else if let Some(act) = &current {
            act.handler.fit(act.host);
        }
        drop(waiting);
        *busy.lock().unwrap() = None;
    }
}

fn lose_patience(serials: Receiver<u64>, main: usize) {
    while let Ok(mut serial) = serials.recv() {
        loop {
            match serials.recv_timeout(PATIENCE) {
                Ok(newer) => serial = newer,
                Err(RecvTimeoutError::Timeout) => break post(main, Update::Shown(Shown { serial, is_there: false })),
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

pub struct Stage {
    hosts: Vec<HWND>,
    main: HWND,
    wishes: Sender<Wish>,
    serials: Sender<u64>,
    busy: Arc<Mutex<Option<Instant>>>,
}

impl Stage {
    pub fn new(main: HWND) -> Stage {
        let (wishes, waiting) = mpsc::channel();
        let (serials, pending) = mpsc::channel();
        let busy = Arc::default();
        let (since, number) = (Arc::clone(&busy), main as usize);
        std::thread::spawn(move || run(waiting, since, number));
        std::thread::spawn(move || lose_patience(pending, number));
        Stage { hosts: Vec::new(), main, wishes, serials, busy }
    }

    pub fn host(&self) -> Option<HWND> {
        self.hosts.last().copied()
    }

    pub fn show(&mut self, serial: u64, path: String, class: GUID, host: HWND) -> Vec<HWND> {
        if self.busy.lock().unwrap().is_some_and(|since| since.elapsed() > PATIENCE) {
            *self = Stage { hosts: std::mem::take(&mut self.hosts), ..Stage::new(self.main) };
        }
        let old = self.hosts.clone();
        self.hosts.push(host);
        let _ = self.serials.send(serial);
        let _ = self.wishes.send(Wish::Show(Play { serial, host: host as usize, path, class }));
        old
    }

    pub fn forget(&mut self, gone: &[HWND]) {
        self.hosts.retain(|host| !gone.contains(host));
    }

    pub fn fit(&self) {
        let _ = self.wishes.send(Wish::Fit);
    }

    pub fn clear(&self) -> Receiver<()> {
        let (done, is_done) = mpsc::channel();
        let _ = self.wishes.send(Wish::Clear(done));
        is_done
    }
}

pub fn retire(hosts: Vec<HWND>) -> Vec<HWND> {
    let is_closed = |&host: &HWND| unsafe {
        ShowWindow(host, SW_HIDE);
        GetWindow(host, GW_CHILD).is_null() && DestroyWindow(host) != 0
    };
    hosts.into_iter().filter(is_closed).collect()
}

pub fn await_farewell(is_done: Receiver<()>) {
    let started = Instant::now();
    let mut message: MSG = unsafe { std::mem::zeroed() };
    while started.elapsed() < FAREWELL && is_done.try_recv() == Err(TryRecvError::Empty) {
        unsafe { PeekMessageW(&mut message, null_mut(), 0, 0, PM_NOREMOVE | PM_QS_SENDMESSAGE) };
        std::thread::sleep(Duration::from_millis(5));
    }
}
