use std::cell::Cell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use trawl::com::Object;
use trawl::win;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::HBITMAP;
use windows_sys::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE};
use windows_sys::Win32::UI::Controls::{HIMAGELIST, ImageList_GetIconSize};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_SHIFT};
use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
use windows_sys::Win32::UI::Shell::{
    BHID_DataObject, BHID_SFUIObject, CMF_CANRENAME, CMF_EXTENDEDVERBS, CMF_NORMAL, CMIC_MASK_PTINVOKE,
    CMINVOKECOMMANDINFO, CMINVOKECOMMANDINFOEX, DROPFILES, FOF_ALLOWUNDO, FOF_WANTNUKEWARNING,
    GCS_VERBW, ILFree, SHCreateItemFromParsingName, SHCreateShellItemArrayFromIDLists, SHDoDragDrop,
    SHGetImageList, SHIL_EXTRALARGE, SHIL_LARGE, SHIL_SMALL, SHMultiFileProperties, SHOpenFolderAndSelectItems,
    SHParseDisplayName, SIIGBF_RESIZETOFIT, SIIGBF_THUMBNAILONLY, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetMenuItemCount, HMENU, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR,
    MF_STRING, SW_SHOWNORMAL, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
};
use windows_sys::core::{GUID, HRESULT};

const UNICODE_TEXT: u32 = 13;
const FILE_DROP: u32 = 15;
const SHELL_COMMANDS: u32 = 0x4000;
const LAST_SHELL_COMMAND: u32 = 0x7FFF;
const CMIC_MASK_UNICODE: u32 = 0x4000;
const RECYCLE_ON_DELETE: u32 = 0x0008_0000;

const CONTEXT_MENU: GUID = GUID::from_u128(0x000214e4_0000_0000_c000_000000000046);
const CONTEXT_MENU_2: GUID = GUID::from_u128(0x000214f4_0000_0000_c000_000000000046);
const CONTEXT_MENU_3: GUID = GUID::from_u128(0xbcfce0a0_ec17_11d0_8d10_00a0c90f2719);
const DATA_OBJECT: GUID = GUID::from_u128(0x0000010e_0000_0000_c000_000000000046);
const SHELL_ITEM: GUID = GUID::from_u128(0x43826d1e_e718_42ee_bc55_a1e261c37bfe);
const IMAGE_FACTORY: GUID = GUID::from_u128(0xbcc18b79_ba16_442f_80c4_8a59c30c463b);
const IMAGE_LIST: GUID = GUID::from_u128(0x46eb5926_582e_4017_9fdf_e8998daa0950);
const FILE_OPERATION: GUID = GUID::from_u128(0x947aab5f_0a5c_4c13_b4d6_4bf7836fc9f8);
const FILE_OPERATION_CLASS: GUID = GUID::from_u128(0x3ad05575_8857_4850_9277_11b85bdb8e09);

struct Place(*mut ITEMIDLIST);

impl Place {
    fn of(path: &str) -> Option<Place> {
        let mut list = null_mut();
        let result = unsafe { SHParseDisplayName(win::wide(path).as_ptr(), null_mut(), &mut list, 0, null_mut()) };
        (result >= 0 && !list.is_null()).then(|| Place(list))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        unsafe { ILFree(self.0) };
    }
}

fn items(paths: &[String]) -> Option<Object> {
    let places: Vec<Place> = paths.iter().filter_map(|path| Place::of(path)).collect();
    let lists: Vec<*const ITEMIDLIST> = places.iter().map(|place| place.0 as *const _).collect();
    let mut array = null_mut();
    let result = unsafe { SHCreateShellItemArrayFromIDLists(lists.len() as u32, lists.as_ptr(), &mut array) };
    Object::from(result, array)
}

fn handler(array: &Object, handler: &GUID, id: &GUID) -> Option<Object> {
    type Bind =
        unsafe extern "system" fn(*mut c_void, *mut c_void, *const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
    let mut out = null_mut();
    let result = unsafe { array.method::<Bind>(3)(array.0, null_mut(), handler, id, &mut out) };
    Object::from(result, out)
}

pub fn item(path: &str, id: &GUID) -> Option<Object> {
    let mut out = null_mut();
    let result = unsafe { SHCreateItemFromParsingName(win::wide(path).as_ptr(), null_mut(), id, &mut out) };
    Object::from(result, out)
}

fn execute(window: HWND, verb: &str, file: &str, folder: &str) {
    let (verb, file, folder) = (win::wide(verb), win::wide(file), win::wide(folder));
    unsafe { ShellExecuteW(window, verb.as_ptr(), file.as_ptr(), null(), folder.as_ptr(), SW_SHOWNORMAL) };
}

fn folder_of(path: &str) -> &str {
    path.rfind('\\').map_or(path, |at| &path[..at + 1])
}

pub fn open(window: HWND, path: &str, elevated: bool) {
    execute(window, if elevated { "runas" } else { "open" }, path, folder_of(path));
}

pub fn reveal(paths: &[String]) {
    let mut folders: Vec<(&str, Vec<&String>)> = Vec::new();
    for path in paths {
        let folder = folder_of(path.trim_end_matches('\\'));
        match folders.iter_mut().find(|other| other.0 == folder) {
            Some(other) => other.1.push(path),
            None => folders.push((folder, vec![path])),
        }
    }
    for (folder, members) in folders.into_iter().take(5) {
        let Some(place) = Place::of(folder) else { continue };
        let places: Vec<Place> = members.into_iter().filter_map(|path| Place::of(path)).collect();
        let lists: Vec<*const ITEMIDLIST> = places.iter().map(|place| place.0 as *const _).collect();
        unsafe { SHOpenFolderAndSelectItems(place.0, lists.len() as u32, lists.as_ptr(), 0) };
    }
}

pub fn terminal(window: HWND, path: &str, is_folder: bool) {
    let folder = if is_folder { path } else { folder_of(path) };
    execute(window, "open", &win::system_program(r"WindowsPowerShell\v1.0\powershell.exe"), folder);
}

fn memory(bytes: &[u8]) -> *mut c_void {
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
        if !memory.is_null() {
            let target = GlobalLock(memory).cast::<u8>();
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), target, bytes.len());
            GlobalUnlock(memory);
        }
        memory
    }
}

fn to_clipboard(window: HWND, formats: &[(u32, Vec<u8>)]) -> bool {
    unsafe {
        if !(0..10).any(|_| OpenClipboard(window) != 0 || { std::thread::sleep(std::time::Duration::from_millis(5)); false }) {
            return false;
        }
        EmptyClipboard();
        for (format, bytes) in formats {
            SetClipboardData(*format, memory(bytes));
        }
        CloseClipboard();
    }
    true
}

fn text_bytes(text: &str) -> Vec<u8> {
    win::wide(text).into_iter().flat_map(u16::to_le_bytes).collect()
}

pub fn copy_text(window: HWND, text: &str) -> bool {
    to_clipboard(window, &[(UNICODE_TEXT, text_bytes(text))])
}

pub fn copy_files(window: HWND, paths: &[String], cut: bool) -> bool {
    let header = DROPFILES { pFiles: std::mem::size_of::<DROPFILES>() as u32, pt: POINT { x: 0, y: 0 }, fNC: 0, fWide: 1 };
    let header = unsafe { std::slice::from_raw_parts((&raw const header).cast::<u8>(), std::mem::size_of::<DROPFILES>()) };
    let mut files = header.to_vec();
    paths.iter().for_each(|path| files.extend(text_bytes(path)));
    files.extend([0, 0]);
    let effect = if cut { DROPEFFECT_MOVE } else { DROPEFFECT_COPY | DROPEFFECT_LINK };
    let preferred = unsafe { RegisterClipboardFormatW(win::wide("Preferred DropEffect").as_ptr()) };
    let formats = [
        (FILE_DROP, files),
        (UNICODE_TEXT, text_bytes(&paths.join("\r\n"))),
        (preferred, effect.to_le_bytes().to_vec()),
    ];
    to_clipboard(window, &formats)
}

pub fn drag(window: HWND, paths: &[String]) {
    let Some(array) = items(paths) else { return };
    let Some(data) = handler(&array, &BHID_DataObject, &DATA_OBJECT) else { return };
    let mut effect = 0;
    unsafe {
        SHDoDragDrop(window, data.0, null_mut(), DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK, &mut effect)
    };
}

pub fn properties(paths: &[String]) {
    if let Some(array) = items(paths)
        && let Some(data) = handler(&array, &BHID_DataObject, &DATA_OBJECT)
    {
        unsafe { SHMultiFileProperties(data.0, 0) };
    }
}

fn operation(window: HWND, flags: u32, prepare: impl FnOnce(&Object) -> Option<HRESULT>) -> bool {
    type SetFlags = unsafe extern "system" fn(*mut c_void, u32) -> HRESULT;
    type SetOwner = unsafe extern "system" fn(*mut c_void, HWND) -> HRESULT;
    type Perform = unsafe extern "system" fn(*mut c_void) -> HRESULT;
    let mut out = null_mut();
    let result = unsafe { CoCreateInstance(&FILE_OPERATION_CLASS, null_mut(), CLSCTX_ALL, &FILE_OPERATION, &mut out) };
    let Some(operation) = Object::from(result, out) else { return false };
    unsafe {
        operation.method::<SetFlags>(5)(operation.0, flags);
        operation.method::<SetOwner>(9)(operation.0, window);
        prepare(&operation).is_some_and(|result| result >= 0) && operation.method::<Perform>(21)(operation.0) >= 0
    }
}

pub fn delete(window: HWND, paths: &[String], for_good: bool) -> bool {
    type DeleteItems = unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT;
    let flags = if for_good { 0 } else { FOF_ALLOWUNDO | RECYCLE_ON_DELETE };
    let Some(array) = items(paths) else { return false };
    operation(window, flags | FOF_WANTNUKEWARNING, |operation| {
        Some(unsafe { operation.method::<DeleteItems>(19)(operation.0, array.0) })
    })
}

pub fn rename(window: HWND, path: &str, name: &str) -> bool {
    type RenameItem = unsafe extern "system" fn(*mut c_void, *mut c_void, *const u16, *mut c_void) -> HRESULT;
    let Some(item) = item(path, &SHELL_ITEM) else { return false };
    let name = win::wide(name);
    operation(window, FOF_ALLOWUNDO, |operation| {
        Some(unsafe { operation.method::<RenameItem>(12)(operation.0, item.0, name.as_ptr(), null_mut()) })
    })
}

pub fn icons(size: i32) -> Option<(i32, HIMAGELIST)> {
    static LISTS: OnceLock<Vec<(i32, HIMAGELIST)>> = OnceLock::new();
    let lists = LISTS.get_or_init(|| {
        let list = |kind: u32| {
            let (mut out, mut wide, mut high) = (null_mut(), 0, 0);
            let result = unsafe { SHGetImageList(kind as i32, &IMAGE_LIST, &mut out) };
            let is_known = result >= 0 && unsafe { ImageList_GetIconSize(out as HIMAGELIST, &mut wide, &mut high) } != 0;
            is_known.then_some((wide, out as HIMAGELIST))
        };
        let mut lists: Vec<_> = [SHIL_SMALL, SHIL_LARGE, SHIL_EXTRALARGE].into_iter().filter_map(list).collect();
        lists.sort_unstable();
        lists
    });
    lists.iter().find(|list| list.0 >= size).or(lists.last()).copied()
}

pub fn picture(path: &str, size: i32, of_content: bool) -> Option<HBITMAP> {
    type GetImage = unsafe extern "system" fn(*mut c_void, SIZE, i32, *mut HBITMAP) -> HRESULT;
    let factory = item(path, &IMAGE_FACTORY)?;
    let mut bitmap = null_mut();
    let flags = if of_content { SIIGBF_THUMBNAILONLY } else { SIIGBF_RESIZETOFIT };
    let result = unsafe { factory.method::<GetImage>(3)(factory.0, SIZE { cx: size, cy: size }, flags, &mut bitmap) };
    (result >= 0 && !bitmap.is_null()).then_some(bitmap)
}

pub enum Line {
    Do { id: u32, text: String, checked: bool, enabled: bool },
    More { text: String, lines: Vec<Line> },
    Gap,
}

pub fn escaped(menu_text: &str) -> String {
    menu_text.replace('&', "&&")
}

impl Line {
    pub fn new(id: u32, text: impl Into<String>) -> Line {
        Line::Do { id, text: text.into(), checked: false, enabled: true }
    }

    pub fn checked(id: u32, text: impl Into<String>, checked: bool) -> Line {
        Line::Do { id, text: text.into(), checked, enabled: true }
    }

    pub fn note(text: impl Into<String>) -> Line {
        Line::Do { id: 0, text: text.into(), checked: false, enabled: false }
    }
}

struct Menu(HMENU);

impl Menu {
    fn new() -> Menu {
        Menu(unsafe { CreatePopupMenu() })
    }

    fn fill(&self, lines: &[Line]) {
        for line in lines {
            let (flags, id, text) = match line {
                Line::Gap => (MF_SEPARATOR, 0, None),
                Line::Do { id, text, checked, enabled } => {
                    let state = if *checked { MF_CHECKED } else { 0 } | if *enabled { 0 } else { MF_GRAYED };
                    (MF_STRING | state, *id as usize, Some(text))
                }
                Line::More { text, lines } => {
                    let inner = Menu::new();
                    inner.fill(lines);
                    let handle = inner.0;
                    std::mem::forget(inner);
                    (MF_POPUP, handle as usize, Some(text))
                }
            };
            let text = text.map(win::wide);
            unsafe { AppendMenuW(self.0, flags, id, text.as_ref().map_or(null(), |text| text.as_ptr())) };
        }
    }

    fn track(&self, window: HWND, at: POINT) -> u32 {
        unsafe { TrackPopupMenu(self.0, TPM_RETURNCMD | TPM_RIGHTBUTTON, at.x, at.y, 0, window, null()) as u32 }
    }
}

impl Drop for Menu {
    fn drop(&mut self) {
        unsafe { DestroyMenu(self.0) };
    }
}

pub fn menu(window: HWND, at: POINT, lines: &[Line]) -> u32 {
    let menu = Menu::new();
    menu.fill(lines);
    menu.track(window, at)
}

thread_local! {
    static SHOWN: Cell<(*mut c_void, bool)> = const { Cell::new((null_mut(), false)) };
}

pub fn menu_message(message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    type Handle = unsafe extern "system" fn(*mut c_void, u32, WPARAM, LPARAM) -> HRESULT;
    type HandleWithResult = unsafe extern "system" fn(*mut c_void, u32, WPARAM, LPARAM, *mut LRESULT) -> HRESULT;
    let (menu, third) = SHOWN.get();
    if menu.is_null() {
        return None;
    }
    let menu = std::mem::ManuallyDrop::new(Object(menu));
    let mut answer = 0;
    let result = unsafe {
        if third {
            menu.method::<HandleWithResult>(7)(menu.0, message, wparam, lparam, &mut answer)
        } else {
            menu.method::<Handle>(6)(menu.0, message, wparam, lparam)
        }
    };
    (result >= 0).then_some(answer)
}

pub enum Chosen {
    Nothing,
    Own(u32),
    Rename,
    Shell,
}

pub fn file_menu(window: HWND, at: POINT, lines: &[Line], paths: &[String]) -> Chosen {
    type QueryMenu = unsafe extern "system" fn(*mut c_void, HMENU, u32, u32, u32, u32) -> HRESULT;
    type Invoke = unsafe extern "system" fn(*mut c_void, *const CMINVOKECOMMANDINFO) -> HRESULT;
    type CommandText = unsafe extern "system" fn(*mut c_void, usize, u32, *mut u32, *mut u8, u32) -> HRESULT;
    let menu = Menu::new();
    menu.fill(lines);
    let theirs = items(paths).and_then(|array| handler(&array, &BHID_SFUIObject, &CONTEXT_MENU));
    let mut drawer = None;
    if let Some(theirs) = &theirs {
        let extended = if unsafe { GetKeyState(VK_SHIFT as i32) } < 0 { CMF_EXTENDEDVERBS } else { 0 };
        let flags = CMF_NORMAL | CMF_CANRENAME | extended;
        unsafe {
            theirs.method::<QueryMenu>(3)(
                theirs.0,
                menu.0,
                GetMenuItemCount(menu.0).max(0) as u32,
                SHELL_COMMANDS,
                LAST_SHELL_COMMAND,
                flags,
            )
        };
        let third = theirs.cast(&CONTEXT_MENU_3);
        let is_third = third.is_some();
        drawer = third.or_else(|| theirs.cast(&CONTEXT_MENU_2));
        SHOWN.set((drawer.as_ref().map_or(null_mut(), |drawer| drawer.0), is_third));
    }
    let chosen = menu.track(window, at);
    SHOWN.set((null_mut(), false));
    drop(drawer);
    match (chosen, theirs) {
        (0, _) => Chosen::Nothing,
        (SHELL_COMMANDS..=LAST_SHELL_COMMAND, Some(theirs)) => {
            let command = (chosen - SHELL_COMMANDS) as usize;
            let mut verb = [0u16; 64];
            unsafe {
                theirs.method::<CommandText>(5)(theirs.0, command, GCS_VERBW, null_mut(), verb.as_mut_ptr().cast(), 63)
            };
            match win::from_wide(&verb).as_str() {
                "rename" => return Chosen::Rename,
                "delete" => crate::commands::leave_document(),
                _ => {}
            }
            let folder = win::wide(paths.first().map_or("", |path| folder_of(path)));
            let mut info: CMINVOKECOMMANDINFOEX = unsafe { std::mem::zeroed() };
            info.cbSize = std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32;
            info.fMask = CMIC_MASK_UNICODE | CMIC_MASK_PTINVOKE;
            info.hwnd = window;
            info.lpVerb = command as *const u8;
            info.lpVerbW = command as *const u16;
            info.lpDirectoryW = folder.as_ptr();
            info.nShow = SW_SHOWNORMAL;
            info.ptInvoke = at;
            unsafe { theirs.method::<Invoke>(4)(theirs.0, (&raw const info).cast()) };
            Chosen::Shell
        }
        (own, _) => Chosen::Own(own),
    }
}
