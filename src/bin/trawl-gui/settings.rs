use serde::{Deserialize, Serialize};
use std::io;
use std::path::PathBuf;
use trawl::{paths, saved, win};
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegDeleteKeyValueW, RegSetKeyValueW};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN, VK_DELETE, VK_F1, VK_F24, VK_HOME, VK_INSERT, VK_PAUSE,
    VK_SPACE,
};

const MAX_HISTORY: usize = 200;
const MAX_OPENED: usize = 400;
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Named {
    pub name: String,
    pub query: String,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Shown {
    pub column: String,
    pub width: i32,
    pub shown: bool,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Opened {
    pub path: String,
    pub count: u32,
    pub last: u32,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Settings {
    pub theme: Theme,
    pub resident: bool,
    pub hotkey: String,
    pub on_top: bool,
    pub preview: bool,
    pub preview_width: i32,
    pub thumbnails: bool,
    pub columns: Vec<Shown>,
    pub place: Option<[i32; 4]>,
    pub maximized: bool,
    pub filters: Vec<Named>,
    pub bookmarks: Vec<Named>,
    pub remember: bool,
    pub history: Vec<String>,
    pub opened: Vec<Opened>,
    #[serde(skip)]
    file: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Settings {
        let filter = |(name, query): (&str, &str)| Named { name: name.into(), query: query.into() };
        let filters = [
            ("Folders", "folder:"),
            ("Documents", "type:doc"),
            ("Pictures", "type:image"),
            ("Videos", "type:video"),
            ("Audio", "type:audio"),
            ("Code", "type:code"),
            ("Archives", "type:archive"),
            ("Programs", "type:exe"),
        ];
        Settings {
            theme: Theme::System,
            resident: false,
            hotkey: "Ctrl+Alt+Space".into(),
            on_top: false,
            preview: false,
            preview_width: 34,
            thumbnails: false,
            columns: Vec::new(),
            place: None,
            maximized: false,
            filters: filters.map(filter).to_vec(),
            bookmarks: Vec::new(),
            remember: true,
            history: Vec::new(),
            opened: Vec::new(),
            file: None,
        }
    }
}

impl Settings {
    pub fn load() -> Settings {
        paths::data_dir().map_or_else(Settings::default, |folder| Settings::of(folder.join("window.json")))
    }

    fn of(file: PathBuf) -> Settings {
        match saved::load(&file) {
            Ok(settings) => Settings { file: Some(file), ..settings.unwrap_or_default() },
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                let is_kept = std::fs::copy(&file, file.with_extension("damaged.json")).is_ok();
                Settings { file: is_kept.then_some(file), ..Settings::default() }
            }
            Err(_) => Settings::default(),
        }
    }

    pub fn save(&self) {
        if let Some(file) = &self.file {
            let _ = saved::save(file, self);
        }
    }

    pub fn searched(&mut self, query: &str) {
        let query = query.trim();
        if self.remember && !query.is_empty() {
            self.history.retain(|other| other != query);
            self.history.insert(0, query.to_string());
            self.history.truncate(MAX_HISTORY);
        }
    }

    pub fn opened(&mut self, path: &str) {
        if !self.remember {
            return;
        }
        let now = win::now();
        match self.opened.iter_mut().find(|other| other.path.eq_ignore_ascii_case(path)) {
            Some(known) => (known.count, known.last) = (known.count + 1, now),
            None => self.opened.push(Opened { path: path.to_string(), count: 1, last: now }),
        }
        self.opened.sort_by_cached_key(|file| {
            let days = now.saturating_sub(file.last) / 86_400;
            std::cmp::Reverse(u64::from(file.count) * 1_000 / u64::from(days + 7))
        });
        self.opened.truncate(MAX_OPENED);
    }

    pub fn start_with_windows(&self) {
        if trawl::ipc::trial_pipe().is_some() {
            return;
        }
        let Ok(exe) = std::env::current_exe() else { return };
        let (key, name) = (win::wide(RUN_KEY), win::wide("Trawl"));
        unsafe {
            if self.resident {
                let line = win::wide(format!("\"{}\" --hidden", exe.display()));
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    name.as_ptr(),
                    REG_SZ,
                    line.as_ptr().cast(),
                    line.len() as u32 * 2,
                );
            } else {
                RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr());
            }
        }
    }
}

const MODIFIERS: [(&str, HOT_KEY_MODIFIERS); 4] =
    [("Ctrl", MOD_CONTROL), ("Alt", MOD_ALT), ("Shift", MOD_SHIFT), ("Win", MOD_WIN)];
const NAMED_KEYS: [(&str, u16); 5] =
    [("Space", VK_SPACE), ("Insert", VK_INSERT), ("Delete", VK_DELETE), ("Home", VK_HOME), ("Pause", VK_PAUSE)];

pub fn parse_hotkey(text: &str) -> Option<(HOT_KEY_MODIFIERS, u16)> {
    let mut modifiers = 0;
    let mut key = None;
    for part in text.split('+').map(str::trim) {
        let find = |list: &[(&str, u16)]| list.iter().find(|(name, _)| name.eq_ignore_ascii_case(part)).map(|item| item.1);
        if let Some((_, modifier)) = MODIFIERS.iter().find(|(name, _)| name.eq_ignore_ascii_case(part)) {
            modifiers |= modifier;
        } else if let Some(named) = find(&NAMED_KEYS) {
            key = Some(named);
        } else if let Some(number) = part.strip_prefix(['F', 'f']).and_then(|number| number.parse::<u16>().ok()) {
            key = (1..=24).contains(&number).then_some(VK_F1 + number - 1);
        } else if let [letter] = part.as_bytes() {
            key = letter.is_ascii_alphanumeric().then_some(letter.to_ascii_uppercase() as u16);
        }
    }
    key.filter(|&key| modifiers != 0 || (VK_F1..=VK_F24).contains(&key)).map(|key| (modifiers, key))
}

pub fn name_hotkey(modifiers: HOT_KEY_MODIFIERS, key: u16) -> Option<String> {
    let key_name = match key {
        VK_F1..=VK_F24 => format!("F{}", key - VK_F1 + 1),
        _ => match NAMED_KEYS.iter().find(|(_, code)| *code == key) {
            Some((name, _)) => name.to_string(),
            None => char::from_u32(key as u32).filter(char::is_ascii_alphanumeric)?.to_string(),
        },
    };
    let mut parts: Vec<&str> = MODIFIERS.iter().filter(|(_, code)| modifiers & code != 0).map(|(name, _)| *name).collect();
    parts.push(&key_name);
    let name = parts.join("+");
    parse_hotkey(&name).map(|_| name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE;

    #[test]
    fn hotkeys_read_back_as_written() {
        for name in ["Ctrl+Alt+Space", "Win+F2", "Ctrl+Shift+T", "F9", "Alt+7"] {
            let (modifiers, key) = parse_hotkey(name).unwrap();
            assert_eq!(name_hotkey(modifiers, key).as_deref(), Some(name));
        }
        assert!(["T", "Space", "Ctrl", "", "Ctrl+Ü"].iter().all(|name| parse_hotkey(name).is_none()));
    }

    #[test]
    fn bookmarks_survive_a_file_that_is_locked_or_damaged() {
        let folder = std::env::temp_dir().join(format!("trawl-window-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("window.json");
        let bookmarks = |file: &PathBuf| Settings::of(file.clone()).bookmarks.len();

        let mut settings = Settings::of(file.clone());
        settings.bookmarks.push(Named { name: "a".into(), query: "b".into() });
        settings.save();
        assert_eq!(bookmarks(&file), 1);

        let lock = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_DELETE).open(&file).unwrap();
        let blind = Settings::of(file.clone());
        drop(lock);
        blind.save();
        assert_eq!(bookmarks(&file), 1);

        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, &text[..text.len() / 2]).unwrap();
        Settings::of(file.clone()).save();
        assert_eq!(std::fs::read_to_string(folder.join("window.damaged.json")).unwrap(), text[..text.len() / 2]);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn what_is_opened_often_comes_first() {
        let mut settings = Settings::default();
        ["a", "b", "B", "c"].iter().for_each(|path| settings.opened(path));
        assert_eq!(settings.opened[0].path, "b");
        assert_eq!(settings.opened.len(), 3);
        ["x", "y", " x "].iter().for_each(|query| settings.searched(query));
        assert_eq!(settings.history, ["x", "y"]);
    }
}
