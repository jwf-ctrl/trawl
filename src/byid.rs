use crate::attr::DIR;
use crate::ntfs::{FileName, Record};
use crate::walk;
use crate::win;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use windows_sys::Wdk::Storage::FileSystem::{FileHardLinkInformation, NtQueryInformationFile};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, INVALID_HANDLE_VALUE, STATUS_BUFFER_OVERFLOW,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_DESCRIPTOR,
    FILE_ID_DESCRIPTOR_0, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_TRAVERSE, FileIdType, GetFileInformationByHandle, OpenFileById,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

const SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
const FLAGS: u32 = FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT;

pub struct ById {
    volume: File,
    top: File,
}

fn long(high: u32, low: u32) -> u64 {
    (high as u64) << 32 | low as u64
}

impl ById {
    pub fn open(root: &str) -> io::Result<ById> {
        let root = root.trim_end_matches('\\');
        let open = |access: u32, path: String| {
            OpenOptions::new().access_mode(access).share_mode(SHARE).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path)
        };
        Ok(ById {
            volume: open(FILE_TRAVERSE, format!(r"\\.\{root}"))?,
            top: open(FILE_READ_ATTRIBUTES, format!(r"\\?\{root}\"))?,
        })
    }

    pub fn volume(&self) -> BorrowedHandle<'_> {
        self.volume.as_handle()
    }

    fn open_id(&self, id: u64, access: u32) -> io::Result<OwnedHandle> {
        let descriptor = FILE_ID_DESCRIPTOR {
            dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
            Type: FileIdType,
            Anonymous: FILE_ID_DESCRIPTOR_0 { FileId: id as i64 },
        };
        let handle =
            unsafe { OpenFileById(self.top.as_raw_handle(), &descriptor, access, SHARE, std::ptr::null(), FLAGS) };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }

    pub fn record(&self, id: u64, parent: Option<u64>) -> io::Result<Option<Record>> {
        let handle = match self.open_id(id, FILE_READ_ATTRIBUTES) {
            Ok(handle) => handle,
            Err(error) => {
                let is_shut = |code: u32| error.raw_os_error() == Some(code as i32);
                if !is_shut(ERROR_ACCESS_DENIED) && !is_shut(ERROR_SHARING_VIOLATION) {
                    return Ok(None);
                }
                let listed = parent.map(|parent| self.children(parent)).transpose()?.unwrap_or_default();
                return listed.into_iter().find(|child| child.0 == id).map(|child| Some(child.1)).ok_or(error);
            }
        };
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(Record {
            base: 0,
            dir: info.dwFileAttributes & u32::from(DIR) != 0,
            attributes: info.dwFileAttributes,
            mtime: long(info.ftLastWriteTime.dwHighDateTime, info.ftLastWriteTime.dwLowDateTime),
            ctime: long(info.ftCreationTime.dwHighDateTime, info.ftCreationTime.dwLowDateTime),
            size: Some(long(info.nFileSizeHigh, info.nFileSizeLow)),
            names: names(&handle)?,
        }))
    }

    pub fn children(&self, folder: u64) -> io::Result<Vec<(u64, Record)>> {
        let handle = self.open_id(folder, FILE_LIST_DIRECTORY)?;
        let mut found = Vec::new();
        walk::each_entry(&handle, &mut Vec::new(), &mut |name, meta, id| {
            let record = Record {
                base: 0,
                dir: meta.is_dir(),
                attributes: meta.attributes as u32,
                mtime: win::unix_to_filetime(meta.mtime),
                ctime: win::unix_to_filetime(meta.ctime),
                size: Some(meta.size),
                names: vec![FileName { parent: folder, namespace: 1, name: name.to_string() }],
            };
            found.push((id, record));
        })?;
        Ok(found)
    }
}

fn names(file: &OwnedHandle) -> io::Result<Vec<FileName>> {
    let mut buffer = vec![0u64; 128];
    loop {
        let bytes = buffer.len() * 8;
        let mut status: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
        let result = unsafe {
            NtQueryInformationFile(
                file.as_raw_handle(),
                &mut status,
                buffer.as_mut_ptr().cast(),
                bytes as u32,
                FileHardLinkInformation,
            )
        };
        let half = |at: usize| (buffer[at / 8] >> ((at & 4) * 8)) as u32;
        if result == STATUS_BUFFER_OVERFLOW {
            buffer.resize((half(0) as usize).div_ceil(8).max(buffer.len() * 2), 0);
            continue;
        }
        if result < 0 {
            return Err(io::Error::other(format!("cannot read the names of a file: {result:#x}")));
        }
        let mut found = Vec::new();
        let mut at = 8;
        for _ in 0..half(4) {
            let length = (half(at + 16) as usize).min((bytes - at - 20) / 2);
            let units =
                unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>().add(at + 20).cast::<u16>(), length) };
            let parent = buffer[(at + 8) / 8];
            found.push(FileName { parent, namespace: 1, name: String::from_utf16_lossy(units) });
            match half(at) as usize {
                0 => break,
                next => at += next,
            }
            if at + 24 > bytes {
                break;
            }
        }
        return Ok(found);
    }
}
