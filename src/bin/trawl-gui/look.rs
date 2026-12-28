use trawl::win;
use windows_sys::Win32::Graphics::Gdi::{CLEARTYPE_QUALITY, CreateFontW, DEFAULT_CHARSET, HFONT};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::Win32::UI::WindowsAndMessaging::{HICON, IMAGE_ICON, LR_DEFAULTCOLOR, LoadImageW};

const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

#[derive(Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    pub background: u32,
    pub field: u32,
    pub border: u32,
    pub text: u32,
    pub muted: u32,
    pub accent: u32,
    pub on_accent: u32,
    pub warning: u32,
    pub selected: u32,
    pub hovered: u32,
    pub matched: u32,
}

pub const DARK: Palette = Palette {
    dark: true,
    background: rgb(21, 24, 29),
    field: rgb(32, 37, 45),
    border: rgb(52, 59, 70),
    text: rgb(230, 233, 237),
    muted: rgb(141, 150, 164),
    accent: rgb(43, 183, 166),
    on_accent: rgb(9, 30, 27),
    warning: rgb(240, 180, 90),
    selected: rgb(36, 66, 68),
    hovered: rgb(29, 34, 41),
    matched: rgb(94, 226, 208),
};

pub const LIGHT: Palette = Palette {
    dark: false,
    background: rgb(249, 250, 251),
    field: rgb(255, 255, 255),
    border: rgb(208, 214, 222),
    text: rgb(27, 31, 37),
    muted: rgb(98, 107, 120),
    accent: rgb(0, 128, 115),
    on_accent: rgb(255, 255, 255),
    warning: rgb(166, 92, 0),
    selected: rgb(204, 234, 230),
    hovered: rgb(237, 241, 244),
    matched: rgb(0, 118, 105),
};

pub fn is_system_dark() -> bool {
    let mut light = 1u32;
    let mut size = 4;
    let key = win::wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let name = win::wide("AppsUseLightTheme");
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&raw mut light).cast(),
            &mut size,
        )
    };
    read == 0 && light == 0
}

/// Makes menus follow the colors. The functions are undocumented, so this does nothing where Windows lacks them.
pub fn color_menus(dark: bool) {
    type SetMode = unsafe extern "system" fn(i32) -> i32;
    type Flush = unsafe extern "system" fn();
    const SET_PREFERRED_APP_MODE: usize = 135;
    const FLUSH_MENU_THEMES: usize = 136;
    const FORCE_DARK: i32 = 2;
    const FORCE_LIGHT: i32 = 3;
    unsafe {
        let library = GetModuleHandleW(win::wide("uxtheme.dll").as_ptr());
        if library.is_null() {
            return;
        }
        if let (Some(set), Some(flush)) = (
            GetProcAddress(library, SET_PREFERRED_APP_MODE as *const u8),
            GetProcAddress(library, FLUSH_MENU_THEMES as *const u8),
        ) {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, SetMode>(set)(if dark { FORCE_DARK } else { FORCE_LIGHT });
            std::mem::transmute::<unsafe extern "system" fn() -> isize, Flush>(flush)();
        }
    }
}

pub fn font(pixels: i32, weight: i32, face: &str) -> HFONT {
    let face = win::wide(face);
    unsafe {
        CreateFontW(
            -pixels,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            CLEARTYPE_QUALITY as u32,
            0,
            face.as_ptr(),
        )
    }
}

pub fn icon(size: i32) -> HICON {
    const LOGO: usize = 1;
    unsafe { LoadImageW(GetModuleHandleW(std::ptr::null()), LOGO as *const u16, IMAGE_ICON, size, size, LR_DEFAULTCOLOR) }
}
