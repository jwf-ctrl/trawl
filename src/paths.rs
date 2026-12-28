use crate::ipc::Descriptor;
use crate::protocol::DriveChoice;
use crate::saved;
use crate::win::{self, Drive, Place};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, SetFileSecurityW};
use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath};

pub const TASK: &str = "Trawl Indexer";

pub fn install_dir() -> Option<PathBuf> {
    let mut text: *mut u16 = std::ptr::null_mut();
    let result = unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, std::ptr::null_mut(), &mut text) };
    let folder = (result >= 0).then(|| unsafe { win::text_at(text) });
    unsafe { CoTaskMemFree(text.cast()) };
    Some(Path::new(&folder?).join("Trawl"))
}

pub fn is_installed_copy() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let (Some(folder), Some(install)) = (exe.parent(), install_dir()) else { return false };
    folder.as_os_str().eq_ignore_ascii_case(install.as_os_str())
}

fn private_directory(path: &Path) -> io::Result<()> {
    let descriptor = Descriptor::parse("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")?;
    let attributes = descriptor.attributes();
    let wide = win::wide(path);
    unsafe {
        if CreateDirectoryW(wide.as_ptr(), &attributes) == 0
            && SetFileSecurityW(wide.as_ptr(), DACL_SECURITY_INFORMATION, descriptor.raw()) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub fn data_dir() -> Option<PathBuf> {
    if win::is_elevated() {
        if !is_installed_copy() {
            return None;
        }
        let folder = install_dir()?.join("data");
        private_directory(&folder).ok()?;
        return Some(folder);
    }
    let folder = match std::env::var_os("TRAWL_DATA") {
        Some(folder) => PathBuf::from(folder),
        None => PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Trawl"),
    };
    std::fs::create_dir_all(&folder).ok()?;
    Some(folder)
}

pub fn normalize_root(text: &str) -> Option<String> {
    let text = text.trim().replace('/', "\\");
    let text = text.trim_end_matches('\\');
    (text.len() >= 2 && text.as_bytes()[1] == b':').then(|| {
        let mut chars = text.chars();
        let drive = chars.next().map(|c| c.to_ascii_uppercase()).unwrap_or('C');
        format!("{drive}{}", chars.as_str())
    })
}

fn config_file() -> Option<PathBuf> {
    Some(data_dir()?.join("config.json"))
}

fn config() -> io::Result<Value> {
    let config = config_file().map(|file| saved::load(&file)).transpose()?;
    Ok(config.flatten().unwrap_or_else(|| json!({})))
}

fn is_on(root: &str, drive: &str) -> bool {
    root.get(..2).is_some_and(|letter| letter.eq_ignore_ascii_case(drive))
}

fn wanted(drives: &[Drive], listed: Option<Vec<String>>, chosen: &BTreeMap<String, bool>) -> Vec<String> {
    let internal = drives.iter().filter(|drive| drive.place == Place::Internal);
    let mut roots = listed.unwrap_or_else(|| internal.map(|drive| drive.root.clone()).collect());
    for (drive, &on) in chosen {
        if !on {
            roots.retain(|root| !is_on(root, drive));
        } else if drives.iter().any(|known| known.root == *drive) && !roots.contains(drive) {
            roots.retain(|root| !is_on(root, drive));
            roots.push(drive.clone());
        }
    }
    let mut seen = HashSet::new();
    roots.retain(|root| seen.insert(root.clone()));
    roots
}

pub fn configured_roots(drives: &[Drive]) -> Result<Vec<String>, String> {
    let parse = |list: Vec<String>| list.iter().filter_map(|root| normalize_root(root)).collect::<Vec<_>>();
    let config = config().map_err(|error| error.to_string())?;
    let listed = match std::env::var("TRAWL_ROOTS") {
        Ok(list) if !win::is_elevated() => Some(list.split(';').map(String::from).collect()),
        _ => config["roots"].as_array().map(|list| list.iter().filter_map(|root| root.as_str().map(String::from)).collect()),
    };
    let chosen = config["drives"].as_object().into_iter().flatten();
    let chosen = chosen.filter_map(|(root, on)| Some((normalize_root(root)?, on.as_bool()?))).collect();
    Ok(wanted(drives, listed.map(parse), &chosen))
}

pub fn usual_roots(drives: &[Drive]) -> Vec<String> {
    wanted(drives, None, &BTreeMap::new())
}

pub fn drive_choices() -> Result<Vec<DriveChoice>, String> {
    let drives = win::drives();
    let roots = configured_roots(&drives)?;
    let choice = |drive: Drive| DriveChoice {
        on: roots.iter().any(|root| is_on(root, &drive.root)),
        root: drive.root,
        label: drive.label,
        place: drive.place,
    };
    Ok(drives.into_iter().map(choice).collect())
}

pub fn choose_drive(root: &str, on: bool) -> Result<(), String> {
    let root = normalize_root(root).unwrap_or_default();
    if !win::drives().iter().any(|drive| drive.root == root) {
        return Err(format!("there is no drive {root}"));
    }
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let file = config_file().ok_or("there is no place for settings")?;
    let mut config = config().map_err(|error| error.to_string())?;
    if !config.is_object() || !matches!(config["drives"], Value::Null | Value::Object(_)) {
        return Err(format!("{} is not as expected", file.display()));
    }
    if let Some(drives) = config["drives"].as_object_mut() {
        drives.retain(|drive, _| normalize_root(drive).as_ref() != Some(&root));
    }
    config["drives"][root] = on.into();
    saved::save(&file, &config).map_err(|error| format!("{}: {error}", file.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drives_outside_the_pc_are_only_indexed_on_request() {
        let drive = |root: &str, place| Drive { root: root.into(), label: String::new(), place, ntfs: true };
        let drives = [drive("C:", Place::Internal), drive("E:", Place::External), drive("Z:", Place::Network)];
        let roots = |listed: Option<&[&str]>, chosen: &[(&str, bool)]| {
            let listed = listed.map(|list| list.iter().map(|root| root.to_string()).collect());
            wanted(&drives, listed, &chosen.iter().map(|&(root, on)| (root.to_string(), on)).collect())
        };
        assert_eq!(roots(None, &[]), ["C:"]);
        assert_eq!(roots(None, &[("E:", true), ("Z:", true)]), ["C:", "E:", "Z:"]);
        assert_eq!(roots(None, &[("C:", false), ("E:", false), ("X:", true)]), [""; 0]);
        assert_eq!(roots(Some(&["C:", r"E:\Music", "C:"]), &[]), ["C:", r"E:\Music"]);
        assert_eq!(roots(Some(&["C:", r"E:\Music"]), &[("E:", true)]), ["C:", "E:"]);
        assert_eq!(roots(Some(&["C:", r"E:\Music"]), &[("E:", false)]), ["C:"]);
    }
}
