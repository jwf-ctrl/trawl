use crate::protocol::Row;
use crate::win;
use std::collections::HashMap;
use std::fs::Metadata;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::mem::size_of;
use std::os::windows::fs::MetadataExt;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{LazyLock, RwLock};
use std::time::Instant;

const QUIET_SECONDS: u32 = 3600;
const TRUSTED_MILLISECONDS: u64 = 30_000;

static IS_ON: AtomicBool = AtomicBool::new(false);

pub fn turn_on(is_on: bool) {
    IS_ON.store(is_on, Ordering::Relaxed);
}

fn is_on() -> bool {
    IS_ON.load(Ordering::Relaxed)
}

#[derive(Clone, Copy, PartialEq)]
pub struct Stamp {
    path: u64,
    listed: (u64, u32),
    size: u64,
    written: u64,
}

impl Stamp {
    pub fn of(row: &Row, file: &Metadata) -> Option<Stamp> {
        is_on().then(|| Stamp {
            path: key(&row.path),
            listed: (row.size, row.mtime),
            size: file.file_size(),
            written: file.last_write_time(),
        })
    }

    fn is_quiet(&self) -> bool {
        win::filetime_to_unix(self.written).saturating_add(QUIET_SECONDS) < win::now()
    }
}

fn key(path: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    hasher.finish()
}

fn milliseconds() -> u64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_millis() as u64
}

struct Known<T> {
    stamp: Stamp,
    what: T,
    bytes: usize,
    round: AtomicU32,
    checked: AtomicU64,
}

impl<T> Known<T> {
    /// The journal reports further writes through an open handle only once that handle is closed.
    fn is_current(&self, row: &Row) -> bool {
        if self.stamp.listed != (row.size, row.mtime) {
            return false;
        }
        let now = milliseconds();
        if self.stamp.is_quiet() && now < self.checked.load(Ordering::Relaxed) + TRUSTED_MILLISECONDS {
            return true;
        }
        let is_same = std::fs::metadata(&row.path)
            .is_ok_and(|file| file.file_size() == self.stamp.size && file.last_write_time() == self.stamp.written);
        if is_same {
            self.checked.store(now, Ordering::Relaxed);
        }
        is_same
    }
}

struct Files<T> {
    known: HashMap<u64, Known<T>>,
    bytes: usize,
    is_full: bool,
}

pub struct Memory<T> {
    most: usize,
    round: AtomicU32,
    files: RwLock<Option<Files<T>>>,
}

impl<T> Memory<T> {
    pub const fn new(most: usize) -> Memory<T> {
        Memory { most, round: AtomicU32::new(0), files: RwLock::new(None) }
    }

    pub fn next_round(&self) {
        self.round.fetch_add(1, Ordering::Relaxed);
        if let Some(files) = self.files.write().unwrap_or_else(|e| e.into_inner()).as_mut() {
            files.is_full = false;
        }
    }

    pub fn forget(&self) {
        *self.files.write().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn recall<R>(&self, row: &Row, judge: impl FnOnce(&T) -> Option<R>) -> Option<R> {
        if !is_on() {
            return None;
        }
        let files = self.files.read().unwrap_or_else(|e| e.into_inner());
        let known = files.as_ref()?.known.get(&key(&row.path))?;
        known.round.store(self.round.load(Ordering::Relaxed), Ordering::Relaxed);
        let verdict = judge(&known.what)?;
        known.is_current(row).then_some(verdict)
    }

    pub fn keep(&self, stamp: Stamp, what: T, bytes: usize) {
        let round = self.round.load(Ordering::Relaxed);
        let bytes = bytes + size_of::<(u64, Known<T>)>();
        let (last, checked) = (AtomicU32::new(round), AtomicU64::new(milliseconds()));
        let mut files = self.files.write().unwrap_or_else(|e| e.into_inner());
        let files = files.get_or_insert_with(|| Files { known: HashMap::new(), bytes: 0, is_full: false });
        if files.is_full {
            return;
        }
        files.bytes += bytes;
        if let Some(old) = files.known.insert(stamp.path, Known { stamp, what, bytes, round: last, checked }) {
            files.bytes -= old.bytes;
        }
        if files.bytes > self.most {
            files.known.retain(|_, known| *known.round.get_mut() == round);
            files.bytes = files.known.values().map(|known| known.bytes).sum();
            files.is_full = files.bytes > self.most / 4 * 3;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_file_is_unknown() {
        turn_on(true);
        let memory = Memory::new(1 << 20);
        let path = std::env::temp_dir().join(format!("trawl-memory-{}.txt", std::process::id()));
        let row = |size| Row { path: path.to_string_lossy().into(), size, ..Row::default() };
        let read = |text: &str| {
            std::fs::write(&path, text).unwrap();
            let file = std::fs::metadata(&path).unwrap();
            memory.keep(Stamp::of(&row(file.len()), &file).unwrap(), text.to_string(), text.len());
        };
        let recalled = |size| memory.recall(&row(size), |text| Some(text.clone()));
        read("some words");
        assert_eq!(recalled(10).as_deref(), Some("some words"));
        assert_eq!(recalled(11), None);
        std::fs::write(&path, "other words").unwrap();
        assert_eq!(recalled(10), None);
        read("other words");
        assert_eq!(recalled(11).as_deref(), Some("other words"));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(recalled(11), None);
        memory.forget();
        assert_eq!(recalled(11), None);
    }

    #[test]
    fn it_stays_within_its_limit() {
        turn_on(true);
        let memory = Memory::new(100_000);
        let stamp = |path| Stamp { path, listed: (0, 0), size: 0, written: 0 };
        let count = || memory.files.read().unwrap().as_ref().unwrap().known.len();
        (0..50).for_each(|path| memory.keep(stamp(path), (), 1_000));
        assert_eq!(count(), 50);
        memory.next_round();
        (100..160).for_each(|path| memory.keep(stamp(path), (), 1_000));
        assert_eq!(count(), 60);
        (200..500).for_each(|path| memory.keep(stamp(path), (), 1_000));
        assert!((80..100).contains(&count()));
    }
}
