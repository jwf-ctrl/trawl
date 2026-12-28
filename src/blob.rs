use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::ops::Deref;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READONLY, UnmapViewOfFile,
};

/// # Safety
///
/// Every bit pattern is a valid value.
pub unsafe trait Plain: Copy + Send + Sync + 'static {}
unsafe impl Plain for u8 {}
unsafe impl Plain for u16 {}
unsafe impl Plain for i16 {}
unsafe impl Plain for u32 {}
unsafe impl Plain for u64 {}

pub fn bytes_of<T: Plain>(values: &[T]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(values.as_ptr().cast(), std::mem::size_of_val(values)) }
}

enum Store {
    Heap(Vec<u64>),
    Mapped { address: *const u8, _file: File },
}

pub struct Blob {
    store: Store,
    length: usize,
    pub path: Option<PathBuf>,
}

unsafe impl Send for Blob {}
unsafe impl Sync for Blob {}

impl Blob {
    pub fn map(path: &Path) -> io::Result<Blob> {
        let file = File::open(path)?;
        let length = file.metadata()?.len() as usize;
        if length == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        unsafe {
            let handle = file.as_raw_handle();
            let mapping = CreateFileMappingW(handle, std::ptr::null(), PAGE_READONLY, 0, 0, std::ptr::null());
            if mapping.is_null() || mapping == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let view = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0);
            let error = io::Error::last_os_error();
            CloseHandle(mapping);
            if view.Value.is_null() {
                return Err(error);
            }
            let address = view.Value as *const u8;
            Ok(Blob { store: Store::Mapped { address, _file: file }, length, path: Some(path.to_path_buf()) })
        }
    }

    pub fn heap(bytes: &[u8]) -> Blob {
        let mut words = vec![0u64; bytes.len().div_ceil(8)];
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), words.as_mut_ptr().cast(), bytes.len()) };
        Blob { store: Store::Heap(words), length: bytes.len(), path: None }
    }

    pub fn bytes(&self) -> &[u8] {
        let address = match &self.store {
            Store::Heap(words) => words.as_ptr().cast(),
            Store::Mapped { address, .. } => *address,
        };
        unsafe { std::slice::from_raw_parts(address, self.length) }
    }

    pub fn column<T: Plain>(&self, start: u64, bytes: u64) -> io::Result<Column<T>> {
        let size = std::mem::size_of::<T>();
        let (start, bytes) = (start as usize, bytes as usize);
        let fits = start.checked_add(bytes).is_some_and(|end| end <= self.length);
        if !fits || !start.is_multiple_of(8) || !bytes.is_multiple_of(size) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Column { address: unsafe { self.bytes().as_ptr().add(start) }.cast(), length: bytes / size })
    }
}

impl Drop for Blob {
    fn drop(&mut self) {
        if let Store::Mapped { address, .. } = &self.store {
            unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: *address as *mut _ }) };
        }
    }
}

pub struct Column<T> {
    address: *const T,
    length: usize,
}

unsafe impl<T: Plain> Send for Column<T> {}
unsafe impl<T: Plain> Sync for Column<T> {}

impl<T: Plain> Deref for Column<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        unsafe { std::slice::from_raw_parts(self.address, self.length) }
    }
}

pub type Draft = Arc<AtomicBool>;

pub enum Sink {
    Memory(Vec<u8>),
    Disk { file: BufWriter<File>, at: u64, path: PathBuf, draft: Option<Draft> },
}

impl Sink {
    pub fn disk(path: &Path, draft: Option<Draft>) -> io::Result<Sink> {
        let file = BufWriter::with_capacity(1 << 20, File::create(path)?);
        Ok(Sink::Disk { file, at: 0, path: path.to_path_buf(), draft })
    }

    fn at(&self) -> u64 {
        match self {
            Sink::Memory(bytes) => bytes.len() as u64,
            Sink::Disk { at, .. } => *at,
        }
    }

    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self {
            Sink::Memory(out) => out.extend_from_slice(bytes),
            Sink::Disk { file, at, draft, .. } => {
                if draft.as_ref().is_some_and(|draft| draft.load(Ordering::Relaxed)) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                file.write_all(bytes)?;
                *at += bytes.len() as u64;
            }
        }
        Ok(())
    }

    pub fn section(&mut self, bytes: &[u8]) -> io::Result<(u64, u64)> {
        let start = self.at();
        self.write(bytes)?;
        let padding = (8 - bytes.len() % 8) % 8;
        self.write(&[0; 8][..padding])?;
        Ok((start, bytes.len() as u64))
    }

    pub fn finish(self, header: &[u8]) -> io::Result<Blob> {
        match self {
            Sink::Memory(mut bytes) => {
                bytes[..header.len()].copy_from_slice(header);
                Ok(Blob::heap(&bytes))
            }
            Sink::Disk { file, path, draft, .. } => {
                use std::io::Seek;
                let mut file = file.into_inner().map_err(|error| error.into_error())?;
                file.rewind()?;
                file.write_all(header)?;
                if draft.is_none() {
                    file.sync_all()?;
                }
                drop(file);
                Blob::map(&path)
            }
        }
    }
}
