use crate::com::Object;
use crate::win;
use std::ffi::c_void;
use std::io;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{ERROR_SUCCESS, RPC_E_CHANGED_MODE};
use windows_sys::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize};
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_DWORD, REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ,
    RRF_RT_REG_SZ, RegDeleteKeyValueW, RegDeleteTreeW, RegGetValueW, RegSetKeyValueW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
};
use windows_sys::core::{GUID, HRESULT};

const WINDOW: &str = "trawl-gui.exe";
const CONSOLE: &str = "trawl.exe";
const FOLDER_MENUS: [(&str, &str); 3] = [
    (r"Classes\Directory\shell\Trawl", "%1"),
    (r"Classes\Directory\Background\shell\Trawl", "%V"),
    (r"Classes\Drive\shell\Trawl", "%1"),
];
const PROGRAMS: &str = r"Microsoft\Windows\CurrentVersion\Uninstall\Trawl";
const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

const SHELL_LINK: GUID = GUID::from_u128(0x000214f9_0000_0000_c000_000000000046);
const SHELL_LINK_CLASS: GUID = GUID::from_u128(0x00021401_0000_0000_c000_000000000046);
const PERSIST_FILE: GUID = GUID::from_u128(0x0000010b_0000_0000_c000_000000000046);

enum Value<'a> {
    Text(&'a str),
    Number(u32),
}

pub struct Reach {
    software: String,
    environment: String,
    start_menu: PathBuf,
}

fn put(key: &str, name: &str, value: Value) -> io::Result<()> {
    let (key, name) = (win::wide(key), win::wide(name));
    let wide;
    let number;
    let (kind, data, length): (_, *const c_void, _) = match value {
        Value::Text(text) => {
            wide = win::wide(text);
            (REG_SZ, wide.as_ptr().cast(), wide.len() * 2)
        }
        Value::Number(value) => {
            number = value;
            (REG_DWORD, (&raw const number).cast(), 4)
        }
    };
    let result = unsafe {
        RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), kind, data, length as u32)
    };
    if result == ERROR_SUCCESS { Ok(()) } else { Err(io::Error::from_raw_os_error(result as i32)) }
}

fn remove(key: &str) {
    unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, win::wide(key).as_ptr()) };
}

fn search_path(environment: &str) -> io::Result<Option<(String, REG_VALUE_TYPE)>> {
    const MISSING: u32 = 2;
    let (key, name) = (win::wide(environment), win::wide("Path"));
    let mut buffer = vec![0u16; 1 << 15];
    let (mut kind, mut length) = (0, (buffer.len() * 2) as u32);
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
    let data = buffer.as_mut_ptr().cast();
    match unsafe { RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), flags, &mut kind, data, &mut length) } {
        ERROR_SUCCESS => Ok(Some((win::from_wide(&buffer), kind))),
        MISSING => Ok(None),
        error => Err(io::Error::from_raw_os_error(error as i32)),
    }
}

fn set_search_path(environment: &str, text: &str, kind: REG_VALUE_TYPE) {
    let (key, name, text) = (win::wide(environment), win::wide("Path"), win::wide(text));
    let topic = win::wide("Environment");
    let mut answer = 0;
    unsafe {
        let data = text.as_ptr().cast();
        RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), kind, data, text.len() as u32 * 2);
        let area = topic.as_ptr() as isize;
        SendMessageTimeoutW(HWND_BROADCAST, WM_SETTINGCHANGE, 0, area, SMTO_ABORTIFHUNG, 1_000, &mut answer);
    }
}

fn is_same_folder(entry: &str, folder: &str) -> bool {
    entry.trim().trim_matches('"').trim_end_matches('\\').eq_ignore_ascii_case(folder)
}

fn with_folder(path: &str, folder: &str) -> Option<String> {
    if path.split(';').any(|entry| is_same_folder(entry, folder)) {
        return None;
    }
    let path = path.trim_end_matches(';');
    Some(if path.is_empty() { folder.to_string() } else { format!("{path};{folder}") })
}

fn without_folder(path: &str, folder: &str) -> Option<String> {
    let kept: Vec<&str> = path.split(';').filter(|entry| !is_same_folder(entry, folder)).collect();
    (kept.len() < path.split(';').count()).then(|| kept.join(";"))
}

fn write_link(link: &Path, program: &Path, about: &str) -> Option<()> {
    type Set = unsafe extern "system" fn(*mut c_void, *const u16) -> HRESULT;
    type SetIcon = unsafe extern "system" fn(*mut c_void, *const u16, i32) -> HRESULT;
    type Save = unsafe extern "system" fn(*mut c_void, *const u16, i32) -> HRESULT;
    let (link, program, about) = (win::wide(link), win::wide(program), win::wide(about));
    let mut out = null_mut();
    unsafe {
        let result = CoCreateInstance(&SHELL_LINK_CLASS, null_mut(), CLSCTX_INPROC_SERVER, &SHELL_LINK, &mut out);
        let shortcut = Object::from(result, out)?;
        let results = [
            shortcut.method::<Set>(20)(shortcut.0, program.as_ptr()),
            shortcut.method::<Set>(7)(shortcut.0, about.as_ptr()),
            shortcut.method::<SetIcon>(17)(shortcut.0, program.as_ptr(), 0),
        ];
        let file = shortcut.cast(&PERSIST_FILE)?;
        let is_saved = file.method::<Save>(6)(file.0, link.as_ptr(), 1) >= 0;
        (is_saved && results.iter().all(|&result| result >= 0)).then_some(())
    }
}

impl Reach {
    pub fn usual() -> Option<Reach> {
        let programs = PathBuf::from(std::env::var_os("APPDATA")?).join(r"Microsoft\Windows\Start Menu\Programs");
        Some(Reach { software: "Software".into(), environment: "Environment".into(), start_menu: programs })
    }

    fn link(&self) -> PathBuf {
        self.start_menu.join("Trawl.lnk")
    }

    pub fn offer(&self, folder: &Path) {
        let window = folder.join(WINDOW);
        let program = window.display();
        let text = |key: &str, name: &str, value: &str| put(&format!(r"{}\{key}", self.software), name, Value::Text(value));
        for (key, place) in FOLDER_MENUS {
            let _ = text(key, "", "Search with Trawl");
            let _ = text(key, "Icon", &format!("\"{program}\",0"));
            let _ = text(&format!(r"{key}\command"), "", &format!("\"{program}\" --in \"{place}\""));
        }
        let size: u64 = [WINDOW, CONSOLE].iter().filter_map(|name| folder.join(name).metadata().ok()).map(|file| file.len()).sum();
        let _ = text(PROGRAMS, "DisplayName", "Trawl");
        let _ = text(PROGRAMS, "DisplayVersion", env!("CARGO_PKG_VERSION"));
        let _ = text(PROGRAMS, "Publisher", "Trawl");
        let _ = text(PROGRAMS, "DisplayIcon", &format!("{program},0"));
        let _ = text(PROGRAMS, "InstallLocation", &folder.to_string_lossy());
        let _ = text(PROGRAMS, "UninstallString", &format!("\"{}\" uninstall", folder.join(CONSOLE).display()));
        for (name, value) in [("EstimatedSize", (size >> 10) as u32), ("NoModify", 1), ("NoRepair", 1)] {
            let _ = put(&format!(r"{}\{PROGRAMS}", self.software), name, Value::Number(value));
        }
        if let Ok(known) = search_path(&self.environment) {
            let (path, kind) = known.unwrap_or((String::new(), REG_EXPAND_SZ));
            if let Some(path) = with_folder(&path, &folder.to_string_lossy()) {
                set_search_path(&self.environment, &path, kind);
            }
        }
        unsafe {
            let result = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
            let _ = write_link(&self.link(), &window, "Find any file at once");
            if result != RPC_E_CHANGED_MODE {
                CoUninitialize();
            }
        }
    }

    pub fn withdraw(&self, folder: &Path) {
        for (key, _) in FOLDER_MENUS {
            remove(&format!(r"{}\{key}", self.software));
        }
        remove(&format!(r"{}\{PROGRAMS}", self.software));
        if let Ok(Some((path, kind))) = search_path(&self.environment)
            && let Some(path) = without_folder(&path, &folder.to_string_lossy())
        {
            set_search_path(&self.environment, &path, kind);
        }
        let _ = std::fs::remove_file(self.link());
    }
}

pub fn forget_start() {
    unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, win::wide(RUN).as_ptr(), win::wide("Trawl").as_ptr()) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Registry::RRF_RT_ANY;

    #[test]
    fn a_search_path_keeps_what_others_put_there() {
        let folder = r"C:\Program Files\Trawl";
        assert_eq!(with_folder("", folder).as_deref(), Some(folder));
        assert_eq!(with_folder(r"%USERPROFILE%\bin;", folder).unwrap(), format!(r"%USERPROFILE%\bin;{folder}"));
        assert_eq!(with_folder(r"C:\a;c:\program files\trawl\;C:\b", folder), None);
        assert_eq!(without_folder(&format!(r"C:\a;{folder};;C:\b"), folder).as_deref(), Some(r"C:\a;;C:\b"));
        assert_eq!(without_folder(r"C:\a;C:\Program Files\Trawl2", folder), None);
    }

    #[test]
    fn a_search_path_that_cannot_be_read_stays_as_it_is() {
        let root = format!(r"Software\TrawlTestUnread{}", std::process::id());
        let missing = std::env::temp_dir().join(format!("trawl-unread-{}", std::process::id()));
        let reach = Reach { software: root.clone(), environment: root.clone(), start_menu: missing };
        let kept = || {
            let (key, name) = (win::wide(&root), win::wide("Path"));
            let (mut kind, mut length) = (0, 0);
            let (key, name) = (key.as_ptr(), name.as_ptr());
            unsafe { RegGetValueW(HKEY_CURRENT_USER, key, name, RRF_RT_ANY, &mut kind, null_mut(), &mut length) };
            (kind, length)
        };
        let too_long = r"C:\a;".repeat(10_000);
        for value in [Value::Number(7), Value::Text(&too_long)] {
            put(&root, "Path", value).unwrap();
            let before = kept();
            assert!(search_path(&root).is_err());
            reach.offer(Path::new(r"C:\Program Files\Trawl"));
            reach.withdraw(Path::new(r"C:\Program Files\Trawl"));
            assert_eq!(kept(), before);
        }
        remove(&root);
    }

    #[test]
    fn everything_offered_is_withdrawn() {
        let scratch = std::env::temp_dir().join(format!("trawl-reach-{}", std::process::id()));
        std::fs::create_dir_all(&scratch).unwrap();
        let root = format!(r"Software\TrawlTest{}", std::process::id());
        let environment = format!(r"{root}\Environment");
        let reach = Reach { software: root.clone(), environment: environment.clone(), start_menu: scratch.clone() };
        set_search_path(&environment, r"%A%\b", REG_EXPAND_SZ);
        let folder = Path::new(r"C:\Program Files\Trawl");
        reach.offer(folder);
        reach.offer(folder);
        let path = || search_path(&environment).unwrap().unwrap();
        assert_eq!(path(), (r"%A%\b;C:\Program Files\Trawl".to_string(), REG_EXPAND_SZ));
        assert!(reach.link().metadata().unwrap().len() > 100);
        reach.withdraw(folder);
        assert_eq!(path().0, r"%A%\b");
        assert!(!reach.link().exists());
        remove(&root);
        std::fs::remove_dir_all(&scratch).unwrap();
        assert!(search_path(&environment).unwrap().is_none());
    }
}
