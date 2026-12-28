use crate::App;
use crate::look::Palette;
use crate::shell;
use windows_sys::Win32::Foundation::{RECT, SIZE};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Controls::{
    CLR_DEFAULT, CLR_NONE, ILD_BLEND50, ILD_SCALE, ILD_TRANSPARENT, IMAGELISTDRAWPARAMS, ImageList_DrawIndirect,
};

pub const EMPTY: RECT = RECT { left: 0, top: 0, right: 0, bottom: 0 };

pub struct Canvas {
    pub dc: HDC,
    pub colors: Palette,
    dpi: i32,
    saved: i32,
}

impl Canvas {
    pub fn new(dc: HDC, app: &App) -> Canvas {
        unsafe {
            let saved = SaveDC(dc);
            SetBkMode(dc, TRANSPARENT as i32);
            Canvas { dc, colors: app.colors, dpi: app.dpi as i32, saved }
        }
    }

    pub fn scale(&self, value: i32) -> i32 {
        value * self.dpi / 96
    }

    pub fn choose(&self, font: HFONT) {
        unsafe { SelectObject(self.dc, font) };
    }

    pub fn fill(&self, area: &RECT, color: u32) {
        unsafe {
            SetDCBrushColor(self.dc, color);
            FillRect(self.dc, area, GetStockObject(DC_BRUSH));
        }
    }

    pub fn rounded(&self, area: &RECT, inside: u32, border: u32, round: i32) {
        let round = self.scale(round);
        unsafe {
            SetDCBrushColor(self.dc, inside);
            SetDCPenColor(self.dc, border);
            let old_brush = SelectObject(self.dc, GetStockObject(DC_BRUSH));
            let old_pen = SelectObject(self.dc, GetStockObject(DC_PEN));
            RoundRect(self.dc, area.left, area.top, area.right, area.bottom, round, round);
            SelectObject(self.dc, old_brush);
            SelectObject(self.dc, old_pen);
        }
    }

    fn draw(&self, units: &[u16], area: &mut RECT, color: u32, flags: u32) {
        if !units.is_empty() {
            unsafe {
                SetTextColor(self.dc, color);
                DrawTextW(self.dc, units.as_ptr(), units.len() as i32, area, flags | DT_NOPREFIX);
            }
        }
    }

    pub fn units(&self, units: &[u16], area: &RECT, color: u32, flags: u32) {
        self.draw(units, &mut area.clone(), color, flags);
    }

    pub fn line(&self, text: &str, area: &RECT, color: u32, side: u32) {
        let units: Vec<u16> = text.encode_utf16().collect();
        self.units(&units, area, color, side | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    }

    pub fn paragraph(&self, text: &str, area: &mut RECT, color: u32, most: i32) {
        let units: Vec<u16> = text.encode_utf16().collect();
        let mut needed = *area;
        self.draw(&units, &mut needed, color, DT_WORDBREAK | DT_EDITCONTROL | DT_CALCRECT);
        let height = (needed.bottom - needed.top).min(most);
        let target = RECT { bottom: area.top + height, ..*area };
        self.units(&units, &target, color, DT_WORDBREAK | DT_EDITCONTROL | DT_END_ELLIPSIS);
        area.top += height;
    }

    pub fn size_of(&self, text: &str) -> SIZE {
        let units: Vec<u16> = text.encode_utf16().collect();
        let mut size = SIZE { cx: 0, cy: 0 };
        if !units.is_empty() {
            unsafe { GetTextExtentPoint32W(self.dc, units.as_ptr(), units.len() as i32, &mut size) };
        }
        size
    }

    pub fn icon(&self, index: i32, area: &RECT, faded: bool) {
        let size = area.right - area.left;
        let Some((own, icons)) = shell::icons(size) else { return };
        let style = ILD_TRANSPARENT | if faded { ILD_BLEND50 } else { 0 } | if own == size { 0 } else { ILD_SCALE };
        let what = IMAGELISTDRAWPARAMS {
            cbSize: std::mem::size_of::<IMAGELISTDRAWPARAMS>() as u32,
            himl: icons,
            i: index,
            hdcDst: self.dc,
            x: area.left,
            y: area.top,
            cx: size,
            cy: size,
            rgbBk: CLR_NONE as u32,
            rgbFg: CLR_DEFAULT as u32,
            fStyle: style,
            ..Default::default()
        };
        unsafe { ImageList_DrawIndirect(&what) };
    }

    pub fn picture(&self, bitmap: HBITMAP, area: &RECT, at_top: bool) {
        unsafe {
            let mut info: BITMAP = std::mem::zeroed();
            GetObjectW(bitmap, std::mem::size_of::<BITMAP>() as i32, (&raw mut info).cast());
            let (width, height) = (info.bmWidth, info.bmHeight.abs());
            let room = (area.right - area.left, area.bottom - area.top);
            if width <= 0 || height <= 0 || room.0 <= 0 || room.1 <= 0 {
                return;
            }
            let share = (room.0 as f64 / width as f64).min(room.1 as f64 / height as f64).min(1.0);
            let (wide, high) = ((width as f64 * share) as i32, (height as f64 * share) as i32);
            let left = area.left + (room.0 - wide) / 2;
            let top = if at_top { area.top } else { area.top + (room.1 - high) / 2 };
            let memory = CreateCompatibleDC(self.dc);
            let old = SelectObject(memory, bitmap);
            let blend =
                BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: 1 };
            SetStretchBltMode(self.dc, HALFTONE);
            GdiAlphaBlend(self.dc, left, top, wide, high, memory, 0, 0, width, height, blend);
            SelectObject(memory, old);
            DeleteDC(memory);
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe { RestoreDC(self.dc, self.saved) };
    }
}
