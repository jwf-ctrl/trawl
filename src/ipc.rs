use crate::win;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use windows_sys::Win32::Foundation::{ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
    SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
};

pub const MAX_REQUEST: u32 = 1 << 20;
pub const MAX_REPLY: u32 = 256 << 20;

pub fn trial_pipe() -> Option<String> {
    std::env::var_os("TRAWL_PIPE").map(|name| name.to_string_lossy().into_owned())
}

pub fn pipe_name() -> io::Result<String> {
    if !win::is_elevated()
        && let Some(name) = trial_pipe()
    {
        return Ok(format!(r"\\.\pipe\{name}"));
    }
    Ok(format!(r"\\.\pipe\trawl.{}", win::user_sid()?))
}

pub fn send(stream: &mut impl Write, body: &[u8]) -> io::Result<()> {
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(body);
    stream.write_all(&frame)
}

pub fn receive(stream: &mut impl Read, max: u32) -> io::Result<Vec<u8>> {
    let mut length = [0; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length);
    if length > max {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "message too large"));
    }
    let mut body = vec![0; length as usize];
    stream.read_exact(&mut body)?;
    Ok(body)
}

pub struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    pub fn parse(sddl: &str) -> io::Result<Descriptor> {
        let mut descriptor = std::ptr::null_mut();
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                win::wide(sddl).as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(Descriptor(descriptor)) }
    }

    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }

    pub fn raw(&self) -> PSECURITY_DESCRIPTOR {
        self.0
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

pub struct Server {
    name: Vec<u16>,
    descriptor: Descriptor,
    pending: File,
}

fn instance(name: &[u16], descriptor: &Descriptor, first: bool) -> io::Result<File> {
    let attributes = descriptor.attributes();
    let open = PIPE_ACCESS_DUPLEX | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
    let handle = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            open,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            1 << 16,
            1 << 16,
            0,
            &attributes,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_handle(handle) })
}

impl Server {
    pub fn bind() -> io::Result<Server> {
        let sid = win::user_sid()?;
        let descriptor = Descriptor::parse(&format!("O:{sid}D:P(A;;GA;;;SY)(A;;GA;;;{sid})S:(ML;;NW;;;ME)"))?;
        let name = win::wide(pipe_name()?);
        let pending = instance(&name, &descriptor, true)?;
        Ok(Server { name, descriptor, pending })
    }

    pub fn accept(&mut self) -> io::Result<File> {
        let ok = unsafe { ConnectNamedPipe(self.pending.as_raw_handle(), std::ptr::null_mut()) };
        let connected = ok != 0 || io::Error::last_os_error().raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32);
        let next = instance(&self.name, &self.descriptor, false)?;
        let current = std::mem::replace(&mut self.pending, next);
        if connected { Ok(current) } else { Err(io::ErrorKind::ConnectionAborted.into()) }
    }
}

fn owned_by_us(pipe: &File) -> io::Result<bool> {
    let mut owner: PSID = std::ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    unsafe {
        let status = GetSecurityInfo(
            pipe.as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        );
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let mut text: *mut u16 = std::ptr::null_mut();
        let ok = ConvertSidToStringSidW(owner, &mut text);
        LocalFree(descriptor);
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let sid = win::text_at(text);
        LocalFree(text.cast());
        Ok(sid == win::user_sid()?)
    }
}

pub fn connect() -> io::Result<File> {
    let name = pipe_name()?;
    for _ in 0..50 {
        match OpenOptions::new().read(true).write(true).security_qos_flags(SECURITY_IDENTIFICATION).open(&name) {
            Ok(pipe) => {
                return if owned_by_us(&pipe)? {
                    Ok(pipe)
                } else {
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, "the pipe belongs to another user"))
                };
            }
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                unsafe { WaitNamedPipeW(win::wide(&name).as_ptr(), 200) };
            }
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(io::ErrorKind::TimedOut, "the indexer is busy"))
}
