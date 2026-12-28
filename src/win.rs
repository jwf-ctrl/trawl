use std::ffi::OsStr;
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, OwnedHandle};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, LocalFree, SYSTEMTIME};
use windows_sys::Win32::Globalization::{GetLocaleInfoEx, LOCALE_SSHORTDATE};
use windows_sys::Win32::NetworkManagement::WNet::{
    CONNECT_TEMPORARY, NETRESOURCEW, RESOURCETYPE_DISK, WNetAddConnection2W, WNetGetConnectionW,
};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{
    GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    BusType1394, BusTypeSd, BusTypeUsb, BusTypeiScsi, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
};
use windows_sys::Win32::System::IO::{CancelIoEx, CancelSynchronousIo, DeviceIoControl};
use windows_sys::Win32::System::Ioctl::{
    DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery, STORAGE_DEVICE_DESCRIPTOR,
    STORAGE_PROPERTY_ID, STORAGE_PROPERTY_QUERY, StorageDeviceProperty, StorageDeviceSeekPenaltyProperty,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW,
};
use windows_sys::Win32::System::SystemInformation::{GetSystemDirectoryW, GetWindowsDirectoryW};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, OpenProcessToken, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
    THREAD_MODE_BACKGROUND_END,
};
use windows_sys::Win32::System::Time::{
    FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime, TzSpecificLocalTimeToSystemTime,
};
use windows_sys::Win32::UI::Shell::*;
use windows_sys::core::GUID;

const EPOCH_GAP: u64 = 11_644_473_600;
pub const TICKS_PER_SECOND: u64 = 10_000_000;
const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_FIXED: u32 = 3;
const DRIVE_REMOTE: u32 = 4;

pub fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain([0]).collect()
}

pub fn from_wide(buffer: &[u16]) -> String {
    let end = buffer.iter().position(|&unit| unit == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

fn token_info(class: i32, size: usize) -> io::Result<Vec<u64>> {
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0u64; size.div_ceil(8)];
        let mut written = 0;
        let ok = GetTokenInformation(token, class, buffer.as_mut_ptr().cast(), size as u32, &mut written);
        let error = io::Error::last_os_error();
        CloseHandle(token);
        if ok == 0 { Err(error) } else { Ok(buffer) }
    }
}

pub fn elevation() -> io::Result<bool> {
    let buffer = token_info(TokenElevation, std::mem::size_of::<TOKEN_ELEVATION>())?;
    Ok(unsafe { (*(buffer.as_ptr() as *const TOKEN_ELEVATION)).TokenIsElevated != 0 })
}

pub fn is_elevated() -> bool {
    elevation().unwrap_or(true)
}

pub fn user_sid() -> io::Result<String> {
    let buffer = token_info(TokenUser, 512)?;
    unsafe {
        let user = &*(buffer.as_ptr() as *const TOKEN_USER);
        let mut text: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let sid = text_at(text);
        LocalFree(text.cast());
        Ok(sid)
    }
}

fn folder(query: unsafe extern "system" fn(*mut u16, u32) -> u32, name: &str) -> String {
    let mut buffer = [0u16; 260];
    let length = unsafe { query(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    format!("{}\\{name}", from_wide(&buffer[..length.min(buffer.len())]))
}

pub fn class_text(key: &str) -> Option<String> {
    registered_text(HKEY_CLASSES_ROOT, key, "")
}

pub fn machine_text(key: &str) -> Option<String> {
    registered_text(HKEY_LOCAL_MACHINE, key, "")
}

fn registered_text(root: HKEY, key: &str, name: &str) -> Option<String> {
    let mut buffer = [0u16; 512];
    let mut length = std::mem::size_of_val(&buffer) as u32;
    let result = unsafe {
        RegGetValueW(
            root,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut length,
        )
    };
    (result == 0).then(|| from_wide(&buffer)).filter(|text| !text.is_empty())
}

const KNOWN_FOLDERS: [(&str, GUID); 26] = [
    ("desktop", FOLDERID_Desktop),
    ("downloads", FOLDERID_Downloads),
    ("documents", FOLDERID_Documents),
    ("personal", FOLDERID_Documents),
    ("pictures", FOLDERID_Pictures),
    ("mypictures", FOLDERID_Pictures),
    ("music", FOLDERID_Music),
    ("mymusic", FOLDERID_Music),
    ("videos", FOLDERID_Videos),
    ("myvideo", FOLDERID_Videos),
    ("appdata", FOLDERID_RoamingAppData),
    ("localappdata", FOLDERID_LocalAppData),
    ("programdata", FOLDERID_ProgramData),
    ("startup", FOLDERID_Startup),
    ("startmenu", FOLDERID_StartMenu),
    ("recent", FOLDERID_Recent),
    ("sendto", FOLDERID_SendTo),
    ("fonts", FOLDERID_Fonts),
    ("profile", FOLDERID_Profile),
    ("public", FOLDERID_Public),
    ("favorites", FOLDERID_Favorites),
    ("windows", FOLDERID_Windows),
    ("system", FOLDERID_System),
    ("programfiles", FOLDERID_ProgramFiles),
    ("programfilesx86", FOLDERID_ProgramFilesX86),
    ("screenshots", FOLDERID_Screenshots),
];

pub fn known_folder(name: &str) -> Option<String> {
    let plain: String = name.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect();
    let (_, id) = KNOWN_FOLDERS.iter().find(|(known, _)| *known == plain)?;
    let mut text = std::ptr::null_mut();
    unsafe {
        let result = SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut text);
        let path = (result >= 0).then(|| text_at(text));
        CoTaskMemFree(text.cast());
        path
    }
}

/// # Safety
///
/// `text` points to UTF-16 units that end with a zero.
pub unsafe fn text_at(text: *const u16) -> String {
    unsafe {
        let length = (0..).take_while(|&at| *text.add(at) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(text, length))
    }
}

pub fn system_program(name: &str) -> String {
    folder(GetSystemDirectoryW, name)
}

pub fn windows_program(name: &str) -> String {
    folder(GetWindowsDirectoryW, name)
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Place {
    Internal,
    External,
    Network,
}

pub struct Drive {
    pub root: String,
    pub label: String,
    pub place: Place,
    pub ntfs: bool,
}

/// An elevated process does not see the network connections of the user, so this reads them from the registry.
fn mapped(root: &str, name: &str) -> Option<String> {
    registered_text(HKEY_CURRENT_USER, &format!(r"Network\{}", root.trim_end_matches(':')), name)
}

pub fn drive_letters() -> Vec<String> {
    let mask = unsafe { GetLogicalDrives() };
    let letters = (0..26u8).map(|bit| (mask & (1 << bit) != 0, format!("{}:", (b'A' + bit) as char)));
    letters.filter(|(is_there, root)| *is_there || mapped(root, "RemotePath").is_some()).map(|(_, root)| root).collect()
}

pub fn connect(root: &str) {
    if unsafe { GetDriveTypeW(wide(format!("{root}\\")).as_ptr()) } == DRIVE_REMOTE {
        return;
    }
    let Some(share) = mapped(root, "RemotePath") else { return };
    let (local, remote, user) = (wide(root), wide(share), mapped(root, "UserName").map(wide));
    let mut resource: NETRESOURCEW = unsafe { std::mem::zeroed() };
    resource.dwType = RESOURCETYPE_DISK;
    resource.lpLocalName = local.as_ptr().cast_mut();
    resource.lpRemoteName = remote.as_ptr().cast_mut();
    let user = user.as_ref().map_or(std::ptr::null(), |user| user.as_ptr());
    unsafe { WNetAddConnection2W(&resource, std::ptr::null(), user, CONNECT_TEMPORARY) };
}

fn share_of(root: &str) -> String {
    let mut buffer = [0u16; 512];
    let mut length = buffer.len() as u32;
    let result = unsafe { WNetGetConnectionW(wide(root).as_ptr(), buffer.as_mut_ptr(), &mut length) };
    if result == 0 { from_wide(&buffer) } else { mapped(root, "RemotePath").unwrap_or_default() }
}

/// Many external disks report themselves as fixed, so the type of connection decides.
fn place_of(root: &str, kind: u32) -> Place {
    if windows_program("").get(..2).is_some_and(|home| home.eq_ignore_ascii_case(root)) {
        return Place::Internal;
    }
    if kind == DRIVE_REMOVABLE {
        return Place::External;
    }
    let volume = OpenOptions::new().access_mode(0).open(format!(r"\\.\{root}"));
    let device = volume.ok().and_then(|volume| property::<STORAGE_DEVICE_DESCRIPTOR>(volume.as_handle()));
    match device.map(|device| device.BusType) {
        Some(bus) if [BusTypeUsb, BusType1394, BusTypeSd].contains(&bus) => Place::External,
        Some(bus) if bus == BusTypeiScsi => Place::Network,
        _ => Place::Internal,
    }
}

pub fn drives() -> Vec<Drive> {
    let drive = |root: String| {
        let path = wide(format!("{root}\\"));
        let kind = unsafe { GetDriveTypeW(path.as_ptr()) };
        if kind == DRIVE_REMOTE || (![DRIVE_REMOVABLE, DRIVE_FIXED].contains(&kind) && mapped(&root, "RemotePath").is_some()) {
            // Asking an unreachable network drive for its label blocks until Windows gives up.
            return Some(Drive { label: share_of(&root), root, place: Place::Network, ntfs: false });
        }
        if ![DRIVE_REMOVABLE, DRIVE_FIXED].contains(&kind) {
            return None;
        }
        let (mut label, mut system) = ([0u16; 64], [0u16; 32]);
        let ok = unsafe {
            GetVolumeInformationW(
                path.as_ptr(),
                label.as_mut_ptr(),
                label.len() as u32,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                system.as_mut_ptr(),
                system.len() as u32,
            )
        };
        let (label, ntfs) = (from_wide(&label), from_wide(&system) == "NTFS");
        (ok != 0).then(|| Drive { place: place_of(&root, kind), root, label, ntfs })
    };
    drive_letters().into_iter().filter_map(drive).collect()
}

pub fn filetime_to_unix(ticks: u64) -> u32 {
    (ticks / TICKS_PER_SECOND).saturating_sub(EPOCH_GAP).min(u32::MAX as u64) as u32
}

pub fn unix_to_filetime(seconds: u32) -> u64 {
    if seconds == 0 { 0 } else { (seconds as u64 + EPOCH_GAP) * TICKS_PER_SECOND }
}

trait Property {
    const ID: STORAGE_PROPERTY_ID;
}

impl Property for STORAGE_DEVICE_DESCRIPTOR {
    const ID: STORAGE_PROPERTY_ID = StorageDeviceProperty;
}

impl Property for DEVICE_SEEK_PENALTY_DESCRIPTOR {
    const ID: STORAGE_PROPERTY_ID = StorageDeviceSeekPenaltyProperty;
}

fn property<T: Property>(volume: BorrowedHandle<'_>) -> Option<T> {
    let query = STORAGE_PROPERTY_QUERY { PropertyId: T::ID, QueryType: PropertyStandardQuery, AdditionalParameters: [0] };
    let mut returned = 0;
    unsafe {
        let mut answer: T = std::mem::zeroed();
        let ok = DeviceIoControl(
            volume.as_raw_handle(),
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&raw const query).cast(),
            size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            (&raw mut answer).cast(),
            size_of::<T>() as u32,
            &mut returned,
            std::ptr::null_mut(),
        );
        (ok != 0).then_some(answer)
    }
}

pub fn has_disk_head(volume: BorrowedHandle<'_>) -> bool {
    let answer = property::<DEVICE_SEEK_PENALTY_DESCRIPTOR>(volume);
    answer.is_some_and(|answer| answer.IncursSeekPenalty != 0)
}

#[must_use]
pub struct Watcher {
    is_over: Arc<AtomicBool>,
    folder: Option<Arc<OwnedHandle>>,
    thread: Option<JoinHandle<()>>,
}

impl Watcher {
    pub fn start(watch: impl FnOnce(&AtomicBool) + Send + 'static) -> Watcher {
        let is_over = Arc::new(AtomicBool::new(false));
        let over = is_over.clone();
        Watcher { is_over, folder: None, thread: Some(std::thread::spawn(move || watch(&over))) }
    }

    pub fn over(folder: Arc<OwnedHandle>, watch: impl FnOnce(&AtomicBool) + Send + 'static) -> Watcher {
        let mut watcher = Watcher::start(watch);
        watcher.folder = Some(folder);
        watcher
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.is_over.store(true, Ordering::Relaxed);
        let Some(thread) = self.thread.take() else { return };
        let folder = self.folder.take();
        std::thread::spawn(move || {
            // A thread that is not waiting at this moment misses the call and waits again.
            while !thread.is_finished() {
                match &folder {
                    Some(folder) => unsafe { CancelIoEx(folder.as_raw_handle(), std::ptr::null()) },
                    None => unsafe { CancelSynchronousIo(thread.as_raw_handle()) },
                };
                std::thread::sleep(Duration::from_millis(50));
            }
        });
    }
}

pub fn step_back(yes: bool) {
    let mode = if yes { THREAD_MODE_BACKGROUND_BEGIN } else { THREAD_MODE_BACKGROUND_END };
    unsafe { SetThreadPriority(GetCurrentThread(), mode) };
}

pub fn now() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as u32)
        .unwrap_or(0)
}

pub struct Local {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub weekday: u16,
    pub hour: u16,
    pub minute: u16,
}

pub fn to_local(unix: u32) -> Local {
    let ticks = (unix as u64 + EPOCH_GAP) * TICKS_PER_SECOND;
    let file = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let mut utc: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let mut local: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe {
        FileTimeToSystemTime(&file, &mut utc);
        SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local);
    }
    Local {
        year: local.wYear,
        month: local.wMonth,
        day: local.wDay,
        weekday: local.wDayOfWeek,
        hour: local.wHour,
        minute: local.wMinute,
    }
}

pub fn local_midnight(year: u16, month: u16, day: u16) -> Option<u32> {
    from_local(year, month, day, [0; 3])
}

pub fn from_local(year: u16, month: u16, day: u16, [hour, minute, second]: [u16; 3]) -> Option<u32> {
    let mut local: SYSTEMTIME = unsafe { std::mem::zeroed() };
    (local.wYear, local.wMonth, local.wDay) = (year, month, day);
    (local.wHour, local.wMinute, local.wSecond) = (hour, minute, second);
    let mut utc: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let mut file = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    unsafe {
        if TzSpecificLocalTimeToSystemTime(std::ptr::null(), &local, &mut utc) == 0 {
            return None;
        }
        if SystemTimeToFileTime(&utc, &mut file) == 0 {
            return None;
        }
    }
    Some(filetime_to_unix((file.dwHighDateTime as u64) << 32 | file.dwLowDateTime as u64))
}

pub fn is_day_first() -> bool {
    let mut format = [0u16; 80];
    unsafe {
        GetLocaleInfoEx(std::ptr::null(), LOCALE_SSHORTDATE, format.as_mut_ptr(), format.len() as i32);
    }
    let format = from_wide(&format);
    !format.trim_start_matches(|c: char| !c.is_alphabetic()).to_lowercase().starts_with('m')
}
