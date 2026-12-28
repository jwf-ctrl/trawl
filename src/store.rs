use crate::base::Base;
use crate::blob::{Draft, Sink};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const DOUBT: &str = "unchecked";

pub struct Store {
    folder: Option<PathBuf>,
    next: AtomicU64,
}

const WHOLE: &str = "index-";
const PART: &str = "part-";

fn number(path: &Path, kind: &str) -> Option<u64> {
    path.file_name()?.to_str()?.strip_prefix(kind)?.strip_suffix(".bin")?.parse().ok()
}

impl Store {
    pub fn new(folder: Option<PathBuf>) -> Store {
        let store = Store { folder, next: AtomicU64::new(1) };
        store.next.store(store.files(WHOLE).last().map_or(1, |last| last.0 + 1), Ordering::Relaxed);
        store
    }

    fn files(&self, kind: &str) -> Vec<(u64, PathBuf)> {
        let entries = self.folder.as_ref().and_then(|folder| fs::read_dir(folder).ok());
        let paths = entries.into_iter().flatten().flatten().map(|entry| entry.path());
        let mut found: Vec<(u64, PathBuf)> = paths.filter_map(|path| Some((number(&path, kind)?, path))).collect();
        found.sort();
        found
    }

    fn doubt(&self) -> Option<PathBuf> {
        self.folder.as_ref().map(|folder| folder.join(DOUBT))
    }

    pub fn load(&self) -> Option<Base> {
        let doubt = self.doubt()?;
        let is_doubtful = doubt.exists();
        for (_, path) in self.files(WHOLE).into_iter().rev() {
            if let Ok(base) = Base::open(&path)
                && (!is_doubtful || base.verify())
            {
                if !is_doubtful {
                    let _ = fs::write(&doubt, b"");
                }
                return Some(base);
            }
            let _ = fs::remove_file(path);
        }
        None
    }

    pub fn check(&self, base: &Base) -> bool {
        let is_sound = base.verify();
        if is_sound && let Some(doubt) = self.doubt() {
            let _ = fs::remove_file(doubt);
        }
        is_sound
    }

    pub fn sink(&self, draft: Option<Draft>) -> io::Result<Sink> {
        let kind = if draft.is_none() { WHOLE } else { PART };
        match &self.folder {
            Some(folder) => {
                let path = folder.join(format!("{kind}{}.bin", self.next.fetch_add(1, Ordering::Relaxed)));
                Sink::disk(&path, draft)
            }
            None => Ok(Sink::Memory(Vec::new())),
        }
    }

    pub fn sweep(&self, current: Option<&Path>) {
        let is_part = current.is_some_and(|path| number(path, PART).is_some());
        let whole = if is_part { Vec::new() } else { self.files(WHOLE) };
        for (_, path) in whole.into_iter().chain(self.files(PART)) {
            if Some(path.as_path()) != current {
                let _ = fs::remove_file(path);
            }
        }
        if let Some(folder) = &self.folder {
            let _ = fs::remove_file(folder.join("index.bin"));
        }
    }
}
