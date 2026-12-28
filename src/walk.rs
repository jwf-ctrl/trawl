use crate::attr::{self, DIR, EXTRA_LINK, REPARSE};
use crate::base::{Item, Mode, NONE, Raw, RawVolume};
use crate::bytes::u32_at;
use crate::index::Meta;
use crate::ntfs::{RECORD_MASK, ROOT_RECORD};
use crate::win;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};
use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_DIRECTORY_FILE, FILE_OPEN_FOR_BACKUP_INTENT, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
    FileIdFullDirectoryInformation, NtOpenFile, NtQueryDirectoryFile,
};
use windows_sys::Win32::Foundation::{
    HANDLE, INVALID_HANDLE_VALUE, STATUS_NO_MORE_FILES, STATUS_NO_SUCH_FILE, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_ATTRIBUTES,
    FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic,
    FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, GetFileAttributesExW, GetFileExInfoStandard,
    GetLongPathNameW, OPEN_EXISTING, ReadDirectoryChangesW, WIN32_FILE_ATTRIBUTE_DATA, WIN32_FIND_DATAW,
};
use windows_sys::Win32::System::IO::{GetOverlappedResult, IO_STATUS_BLOCK, OVERLAPPED};

const DEEPEST: u32 = 500;
const BUFFER: usize = 1 << 16;

pub fn extended(path: &str) -> String {
    match path.strip_prefix(r"\\") {
        Some(rest) if rest.starts_with("?\\") => path.to_string(),
        Some(rest) => format!(r"\\?\UNC\{rest}"),
        None => format!(r"\\?\{path}"),
    }
}

pub fn join(folder: &str, name: &str) -> String {
    format!("{}\\{name}", folder.trim_end_matches('\\'))
}

pub fn meta(attributes: u32, size: u64, mtime: u64, ctime: u64) -> Meta {
    let attributes = attr::from_windows(attributes);
    Meta {
        size: if attributes & DIR != 0 { 0 } else { size },
        mtime: win::filetime_to_unix(mtime),
        ctime: win::filetime_to_unix(ctime),
        attributes,
    }
}

const LIST_AND_WAIT: u32 = 0x0010_0001;
const CASELESS: u32 = 0x40;
const FOLDER_ID_ENTRY: usize = 80;

fn open_folder(above: Option<&OwnedHandle>, name: &str) -> io::Result<OwnedHandle> {
    let name = match above {
        Some(_) => name.to_string(),
        None => join(&extended(name), "").replacen(r"\\?\", r"\??\", 1),
    };
    let mut units: Vec<u16> = name.encode_utf16().collect();
    let text = UNICODE_STRING {
        Length: (units.len() * 2) as u16,
        MaximumLength: (units.len() * 2) as u16,
        Buffer: units.as_mut_ptr(),
    };
    let object = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: above.map_or(std::ptr::null_mut(), |above| above.as_raw_handle()),
        ObjectName: &text,
        Attributes: CASELESS,
        SecurityDescriptor: std::ptr::null(),
        SecurityQualityOfService: std::ptr::null(),
    };
    let mut handle: HANDLE = std::ptr::null_mut();
    let mut status: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let options =
        FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_FOR_BACKUP_INTENT | FILE_OPEN_REPARSE_POINT;
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    let result = unsafe { NtOpenFile(&mut handle, LIST_AND_WAIT, &object, &mut status, share, options) };
    if result < 0 {
        return Err(io::Error::other(format!("cannot open the folder: {result:#x}")));
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

pub fn each_entry(
    folder: &impl AsRawHandle,
    buffer: &mut Vec<u64>,
    visit: &mut dyn FnMut(&str, Meta, u64),
) -> io::Result<()> {
    buffer.resize(BUFFER / 8, 0);
    let mut name = String::new();
    loop {
        let mut status: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
        let result = unsafe {
            NtQueryDirectoryFile(
                folder.as_raw_handle(),
                std::ptr::null_mut(),
                None,
                std::ptr::null(),
                &mut status,
                buffer.as_mut_ptr().cast(),
                BUFFER as u32,
                FileIdFullDirectoryInformation,
                0,
                std::ptr::null(),
                0,
            )
        };
        if result == STATUS_NO_MORE_FILES || result == STATUS_NO_SUCH_FILE {
            return Ok(());
        }
        if result < 0 {
            return Err(io::Error::other(format!("cannot list the folder: {result:#x}")));
        }
        let mut at = 0;
        loop {
            let word = |place: usize| buffer[(at + place) / 8];
            let half = |place: usize| (word(place) >> ((place & 4) * 8)) as u32;
            let length = (half(60) as usize / 2).min((BUFFER - at - FOLDER_ID_ENTRY) / 2);
            let units = unsafe {
                std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>().add(at + FOLDER_ID_ENTRY).cast::<u16>(), length)
            };
            if units != [b'.' as u16] && units != [b'.' as u16; 2] {
                name.clear();
                name.extend(char::decode_utf16(units.iter().copied()).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)));
                visit(&name, meta(half(56), word(40), word(24), word(8)), word(72));
            }
            match half(0) as usize {
                0 => break,
                next => at += next,
            }
            if at + FOLDER_ID_ENTRY > BUFFER {
                break;
            }
        }
    }
}

fn each_found(folder: &str, visit: &mut dyn FnMut(&str, Meta, u64)) {
    let pattern = win::wide(extended(&join(folder, "*")));
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    let handle = unsafe {
        FindFirstFileExW(
            pattern.as_ptr(),
            FindExInfoBasic,
            (&raw mut data).cast(),
            FindExSearchNameMatch,
            std::ptr::null(),
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return;
    }
    let long = |high: u32, low: u32| (high as u64) << 32 | low as u64;
    loop {
        let name = win::from_wide(&data.cFileName);
        if name != "." && name != ".." {
            let (written, created) = (data.ftLastWriteTime, data.ftCreationTime);
            let meta = meta(
                data.dwFileAttributes,
                long(data.nFileSizeHigh, data.nFileSizeLow),
                long(written.dwHighDateTime, written.dwLowDateTime),
                long(created.dwHighDateTime, created.dwLowDateTime),
            );
            visit(&name, meta, 0);
        }
        if unsafe { FindNextFileW(handle, &mut data) } == 0 {
            break;
        }
    }
    unsafe { FindClose(handle) };
}

pub fn list(folder: &str) -> Vec<(String, Meta, u64)> {
    let mut found = Vec::new();
    let mut visit = |name: &str, meta: Meta, id: u64| found.push((name.to_string(), meta, id));
    if open_folder(None, folder).and_then(|handle| each_entry(&handle, &mut Vec::new(), &mut visit)).is_err() {
        found.clear();
        each_found(folder, &mut |name, meta, id| found.push((name.to_string(), meta, id)));
    }
    found
}

#[derive(Default, Clone)]
struct Piece {
    raw: Raw,
    folders: Vec<(u32, u32)>,
}

struct Job {
    above: Option<Arc<OwnedHandle>>,
    name: String,
    path: String,
    number: u32,
    depth: u32,
}

struct Queue {
    jobs: Vec<Job>,
    at_work: usize,
}

#[derive(Clone, Copy)]
pub struct Pace {
    pub threads: usize,
    pub gently: bool,
}

#[derive(Clone, Copy)]
pub struct Audience<'a> {
    pub seen: &'a AtomicU64,
    pub show: &'a (dyn Fn(Raw) + Sync),
    pub after: Duration,
}

struct Walker<'a> {
    queue: Mutex<Queue>,
    news: Condvar,
    over: Condvar,
    folders: AtomicU32,
    ids: bool,
    pace: Pace,
    audience: Option<Audience<'a>>,
    home: Option<String>,
    is_over: &'a AtomicBool,
}

impl Walker<'_> {
    fn next(&self) -> Option<Job> {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.is_over.load(Ordering::Relaxed) {
                queue.jobs.clear();
            }
            if let Some(job) = queue.jobs.pop() {
                queue.at_work += 1;
                return Some(job);
            }
            if queue.at_work == 0 {
                self.news.notify_all();
                self.over.notify_all();
                return None;
            }
            queue = self.news.wait(queue).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn done(&self, found: Vec<Job>) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        queue.at_work -= 1;
        let count = found.len();
        queue.jobs.extend(found);
        if count > 1 || queue.at_work == 0 {
            self.news.notify_all();
        } else if count == 1 {
            self.news.notify_one();
        }
    }

    fn work(&self, piece: &Mutex<Piece>) {
        let mut buffer = Vec::new();
        if self.pace.gently {
            win::step_back(true);
        }
        while let Some(job) = self.next() {
            let found = self.read(&job, &mut held(piece), &mut buffer);
            self.done(found);
        }
    }

    fn at_one_moment(&self, pieces: &[Mutex<Piece>]) -> (Vec<Piece>, usize) {
        let all: Vec<_> = pieces.iter().map(held).collect();
        (all.iter().map(|piece| (**piece).clone()).collect(), self.folders.load(Ordering::Relaxed) as usize)
    }

    fn report(&self, audience: Audience, pieces: &[Mutex<Piece>], finish: impl Fn(Vec<Piece>, usize) -> Raw) {
        let mut pause = audience.after;
        loop {
            let queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            let is_going = |queue: &mut Queue| !queue.jobs.is_empty() || queue.at_work > 0;
            let (queue, waited) =
                self.over.wait_timeout_while(queue, pause, is_going).unwrap_or_else(|e| e.into_inner());
            drop(queue);
            if !waited.timed_out() {
                return;
            }
            let (copies, folders) = self.at_one_moment(pieces);
            (audience.show)(finish(copies, folders));
            pause *= 2;
        }
    }

    fn rank(&self, above: &Job, name: &str) -> u8 {
        match above.depth {
            0 if name.eq_ignore_ascii_case("Windows") => 0,
            0 if name.eq_ignore_ascii_case("Users") => 2,
            1 if self.home.as_ref().is_some_and(|home| home.eq_ignore_ascii_case(name)) => 2,
            _ => 1,
        }
    }

    fn read(&self, job: &Job, piece: &mut Piece, buffer: &mut Vec<u64>) -> Vec<Job> {
        let mut inner: Vec<Job> = Vec::new();
        let before = (piece.raw.items.len(), piece.raw.names.len(), piece.folders.len());
        let mut visit = |name: &str, meta: Meta, id: u64| {
            let record = if self.ids { (id & RECORD_MASK) as u32 } else { NONE };
            let at = piece.raw.push(name, item(job.number, meta, record));
            if !meta.is_dir() {
                return;
            }
            let number = self.folders.fetch_add(1, Ordering::Relaxed);
            piece.folders.push((at, number));
            if meta.attributes & REPARSE == 0 && job.depth < DEEPEST {
                let path = if self.ids { String::new() } else { join(&job.path, name) };
                inner.push(Job { above: None, name: name.to_string(), path, number, depth: job.depth + 1 });
            }
        };
        let handle = open_folder(job.above.as_deref(), &job.name);
        let listed = handle.and_then(|handle| each_entry(&handle, buffer, &mut visit).map(|()| handle));
        match listed {
            Ok(handle) if !inner.is_empty() => {
                let handle = Arc::new(handle);
                inner.iter_mut().for_each(|job| job.above = Some(handle.clone()));
            }
            Ok(_) => {}
            Err(_) if self.ids => inner.clear(),
            Err(_) => {
                inner.clear();
                piece.raw.items.truncate(before.0);
                piece.raw.names.truncate(before.1);
                piece.folders.truncate(before.2);
                each_found(&job.path, &mut |name, meta, _| {
                    let at = piece.raw.push(name, item(job.number, meta, NONE));
                    if meta.is_dir() {
                        let number = self.folders.fetch_add(1, Ordering::Relaxed);
                        piece.folders.push((at, number));
                        if meta.attributes & REPARSE == 0 && job.depth < DEEPEST {
                            let path = join(&job.path, name);
                            let depth = job.depth + 1;
                            inner.push(Job { above: None, name: path.clone(), path, number, depth });
                        }
                    }
                });
            }
        }
        if let Some(audience) = self.audience {
            audience.seen.fetch_add((piece.raw.items.len() - before.0) as u64, Ordering::Relaxed);
            if job.depth < 2 {
                inner.sort_by_key(|inner| self.rank(job, inner.name.rsplit('\\').next().unwrap_or_default()));
            }
        }
        inner
    }
}

fn held(piece: &Mutex<Piece>) -> MutexGuard<'_, Piece> {
    piece.lock().unwrap_or_else(|e| e.into_inner())
}

fn joined(pieces: Vec<Piece>, folders: usize, root: &str, meta: Meta, record: u32) -> Raw {
    let mut place = vec![NONE; folders];
    let mut raw = Raw::default();
    raw.items.reserve(pieces.iter().map(|piece| piece.raw.items.len()).sum::<usize>() + 1);
    place[0] = raw.push(root, item(NONE, meta, record));
    for piece in pieces {
        let (base, names) = (raw.items.len() as u32, raw.names.len() as u32);
        piece.folders.iter().for_each(|&(at, number)| place[number as usize] = base + at);
        raw.names.extend_from_slice(&piece.raw.names);
        raw.items.extend(piece.raw.items.into_iter().map(|item| Item { name_off: item.name_off + names, ..item }));
    }
    raw.items[1..].iter_mut().for_each(|item| item.parent = place[item.parent as usize]);
    raw
}

fn item(parent: u32, meta: Meta, record: u32) -> Item {
    Item {
        name_off: 0,
        name_len: 0,
        parent,
        size: meta.size,
        mtime: meta.mtime,
        ctime: meta.ctime,
        record,
        attributes: meta.attributes,
    }
}

fn mark_links(raw: &mut Raw) {
    let highest = raw.items.iter().map(|item| item.record).max().unwrap_or(0) as usize;
    let mut seen = vec![0u64; highest / 64 + 1];
    for item in raw.items.iter_mut().filter(|item| item.attributes & DIR == 0) {
        let (word, bit) = (&mut seen[item.record as usize / 64], 1u64 << (item.record & 63));
        if *word & bit != 0 {
            item.attributes |= EXTRA_LINK;
        }
        *word |= bit;
    }
}

pub fn tree(path: &str, name: &str, meta: Meta, id: u64, ids: bool, pace: Pace) -> Raw {
    watched_tree(path, name, meta, id, ids, pace, None, &AtomicBool::new(false))
}

#[allow(clippy::too_many_arguments)]
fn watched_tree(
    path: &str,
    name: &str,
    meta: Meta,
    id: u64,
    ids: bool,
    pace: Pace,
    audience: Option<Audience>,
    is_over: &AtomicBool,
) -> Raw {
    let job = Job { above: None, name: path.to_string(), path: path.to_string(), number: 0, depth: 0 };
    let jobs = if meta.attributes & REPARSE == 0 { vec![job] } else { Vec::new() };
    let queue = Mutex::new(Queue { jobs, at_work: 0 });
    let home = std::env::var("USERPROFILE").ok().and_then(|path| Some(path.rsplit_once('\\')?.1.to_string()));
    let (news, over, folders) = (Condvar::new(), Condvar::new(), AtomicU32::new(1));
    let walker = Walker { queue, news, over, folders, ids, pace, audience, home, is_over };
    let mut first = Piece::default();
    if let Some(job) = walker.next() {
        let found = walker.read(&job, &mut first, &mut Vec::new());
        walker.done(found);
    }
    let is_small = walker.queue.lock().unwrap_or_else(|e| e.into_inner()).jobs.len() < 2;
    let threads = if is_small { 1 } else { pace.threads };
    let mut pieces: Vec<Mutex<Piece>> = (0..threads).map(|_| Mutex::default()).collect();
    pieces.push(Mutex::new(first));
    let finish = |pieces: Vec<Piece>, folders: usize| {
        let mut raw = joined(pieces, folders, name, meta, if ids { (id & RECORD_MASK) as u32 } else { NONE });
        if ids {
            mark_links(&mut raw);
        }
        raw
    };
    std::thread::scope(|scope| {
        pieces[..threads].iter().for_each(|piece| {
            scope.spawn(|| walker.work(piece));
        });
        if let Some(audience) = audience {
            walker.report(audience, &pieces, finish);
        }
    });
    let pieces = pieces.into_iter().map(|piece| piece.into_inner().unwrap_or_else(|e| e.into_inner())).collect();
    finish(pieces, walker.folders.into_inner() as usize)
}

pub fn scan(
    root: &str,
    mode: Mode,
    pace: Pace,
    audience: Option<Audience>,
    is_over: &AtomicBool,
) -> io::Result<Raw> {
    let check = || {
        let is_there = open_folder(None, root).map(drop).is_ok() || stat(&join(root, "")).is_ok_and(|meta| meta.is_dir());
        let gone = || io::Error::new(io::ErrorKind::NotFound, format!("{root} cannot be reached"));
        is_there.then_some(()).ok_or_else(gone)
    };
    check()?;
    let top = Meta { attributes: DIR, ..Meta::default() };
    let as_volume = |mut raw: Raw| {
        raw.volumes.push(RawVolume { root: 0, mode, journal_id: 0, next_usn: 0 });
        raw
    };
    let show = |raw: Raw| {
        if let Some(audience) = audience {
            (audience.show)(as_volume(raw));
        }
    };
    let audience = audience.map(|audience| Audience { show: &show, ..audience });
    let raw = as_volume(watched_tree(root, root, top, ROOT_RECORD as u64, mode == Mode::Journal, pace, audience, is_over));
    if is_over.load(Ordering::Relaxed) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    check().map(|()| raw)
}

pub fn long_path(path: &str) -> Option<String> {
    let wide = win::wide(extended(path));
    let mut buffer = vec![0u16; 32_768];
    let length = unsafe { GetLongPathNameW(wide.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if length == 0 || length >= buffer.len() {
        return None;
    }
    let long = String::from_utf16_lossy(&buffer[..length]);
    if let Some(share) = long.strip_prefix(r"\\?\UNC\") {
        return Some(format!(r"\\{share}"));
    }
    Some(long.strip_prefix(r"\\?\").unwrap_or(&long).to_string())
}

pub fn stat(path: &str) -> io::Result<Meta> {
    let wide = win::wide(extended(path));
    let mut data: WIN32_FILE_ATTRIBUTE_DATA = unsafe { std::mem::zeroed() };
    if unsafe { GetFileAttributesExW(wide.as_ptr(), GetFileExInfoStandard, (&raw mut data).cast()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let long = |high: u32, low: u32| (high as u64) << 32 | low as u64;
    Ok(meta(
        data.dwFileAttributes,
        long(data.nFileSizeHigh, data.nFileSizeLow),
        long(data.ftLastWriteTime.dwHighDateTime, data.ftLastWriteTime.dwLowDateTime),
        long(data.ftCreationTime.dwHighDateTime, data.ftCreationTime.dwLowDateTime),
    ))
}

const ADDED: u32 = 1;
const RENAMED_TO: u32 = 5;
const AT_ONCE: Duration = Duration::from_secs(30);

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Change {
    Path { root: String, relative: String, appeared: bool },
    Lost(String),
    Ended(String),
}

pub fn watch(root: String, report: impl Fn(Change) -> bool + Send + 'static) -> io::Result<win::Watcher> {
    let wide = win::wide(extended(&join(&root, "")));
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let folder = Arc::new(unsafe { OwnedHandle::from_raw_handle(handle) });
    let started = Instant::now();
    let (sender, is_recording) = mpsc::channel();
    let watcher = win::Watcher::over(folder.clone(), move |is_over| {
        let mut sender = Some(sender);
        let mut buffer = vec![0u32; 1 << 14];
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_DIR_NAME
            | FILE_NOTIFY_CHANGE_ATTRIBUTES
            | FILE_NOTIFY_CHANGE_SIZE
            | FILE_NOTIFY_CHANGE_LAST_WRITE;
        while !is_over.load(Ordering::Relaxed) {
            let mut length = 0;
            let mut state: OVERLAPPED = unsafe { std::mem::zeroed() };
            let is_asked = unsafe {
                ReadDirectoryChangesW(
                    folder.as_raw_handle(),
                    buffer.as_mut_ptr().cast(),
                    (buffer.len() * 4) as u32,
                    1,
                    filter,
                    std::ptr::null_mut(),
                    &raw mut state,
                    None,
                )
            } != 0;
            if let Some(sender) = sender.take() {
                let _ = sender.send(if is_asked { Ok(()) } else { Err(io::Error::last_os_error()) });
            }
            if !is_asked || unsafe { GetOverlappedResult(folder.as_raw_handle(), &raw const state, &mut length, 1) } == 0 {
                if started.elapsed() > AT_ONCE && !is_over.load(Ordering::Relaxed) {
                    report(Change::Ended(root));
                }
                break;
            }
            if length == 0 {
                if !report(Change::Lost(root.clone())) {
                    break;
                }
                continue;
            }
            let bytes = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), length as usize) };
            let mut at = 0;
            while let (Some(next), Some(action), Some(length)) = (u32_at(bytes, at), u32_at(bytes, at + 4), u32_at(bytes, at + 8))
            {
                if let Some(raw) = bytes.get(at + 12..at + 12 + length as usize) {
                    let units: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)).collect();
                    let relative = String::from_utf16_lossy(&units);
                    let appeared = matches!(action, ADDED | RENAMED_TO);
                    if !report(Change::Path { root: root.clone(), relative, appeared }) {
                        break;
                    }
                }
                if next == 0 {
                    break;
                }
                at += next as usize;
            }
        }
    });
    // Windows records changes from the first request on, so a scan may only start after it.
    is_recording.recv().map_err(io::Error::other)??;
    Ok(watcher)
}
