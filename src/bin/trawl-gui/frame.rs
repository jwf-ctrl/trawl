use crate::canvas::{Canvas, EMPTY};
use crate::commands::{self, Command};
use crate::list::{self, Column};
use crate::listing::Listing;
use crate::look::{self, Palette};
use crate::preview::{self, Body, Manner, Preview};
use crate::settings::{self, Settings};
use crate::shell;
use crate::stage::Stage;
use crate::worker::Ask;
use crate::{
    APP, ARRANGE, App, Handles, Spot, TRAY, UPDATE, catch_up, columns_of, handles, palette, redraw, search, send,
    show_query, start_threads, take_update, with,
};
use std::collections::HashMap;
use trawl::format;
use trawl::protocol::Sort;
use trawl::win;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const HOTKEY: i32 = 1;
const TRAY_ICON: u32 = 1;
const HINT: &str = "Search files and folders…   ext:pdf   size:>100mb   dm:today   content:text";

struct Areas {
    field: RECT,
    edit: RECT,
    menu: RECT,
    bar: RECT,
    list: RECT,
    pane: RECT,
    splitter: RECT,
    status: RECT,
}

fn client(window: HWND) -> RECT {
    let mut area = EMPTY;
    unsafe { GetClientRect(window, &mut area) };
    area
}

fn has(area: &RECT, x: i32, y: i32) -> bool {
    x >= area.left && x < area.right && y >= area.top && y < area.bottom
}

fn areas(window: HWND) -> Option<Areas> {
    let RECT { right: width, bottom: height, .. } = client(window);
    with(|app| {
        let margin = app.scale(12);
        let field = RECT { left: margin, top: margin, right: width - margin, bottom: margin + app.scale(44) };
        let line = app.scale(27);
        let top = field.top + (field.bottom - field.top - line) / 2;
        let menu = RECT { left: field.right - app.scale(46), ..field };
        let edit = RECT { left: field.left + app.scale(14), top, right: menu.left - app.scale(6), bottom: top + line };
        let bar_top = field.bottom + app.scale(8);
        let bar = RECT { left: margin, top: bar_top, right: width - margin, bottom: bar_top + app.scale(28) };
        let (list_top, status_top) = (bar.bottom + app.scale(8), height - app.scale(30));
        let share = app.settings.preview_width.clamp(15, 70);
        let wide = if app.settings.preview { (width * share / 100).max(app.scale(200)) } else { 0 };
        let list = RECT { left: 0, top: list_top, right: width - wide, bottom: status_top };
        let splitter = if wide == 0 { EMPTY } else { RECT { left: list.right, right: list.right + app.scale(5), ..list } };
        let pane = RECT { left: list.right.max(splitter.right), right: width, ..list };
        let status = RECT { left: margin, top: status_top, right: width - margin, bottom: height };
        Areas { field, edit, menu, bar, list, pane, splitter, status }
    })
}

pub fn arrange(window: HWND) {
    let (Some(areas), Some(windows)) = (areas(window), handles()) else { return };
    let place = |target: HWND, area: RECT| unsafe {
        MoveWindow(target, area.left, area.top, area.right - area.left, area.bottom - area.top, 1)
    };
    place(windows.edit, areas.edit);
    place(windows.list, areas.list);
    place(windows.pane, areas.pane);
    unsafe { ShowWindow(windows.pane, if areas.pane.right > areas.pane.left { SW_SHOWNA } else { SW_HIDE }) };
    list::stretch(windows.list);
    redraw(window);
}

fn redraw_part(window: HWND, part: impl Fn(&Areas) -> RECT) {
    if let Some(areas) = areas(window) {
        unsafe { InvalidateRect(window, &part(&areas), 0) };
    }
}

pub fn redraw_status(window: HWND) {
    redraw_part(window, |areas| areas.status);
}

pub fn redraw_bar(window: HWND) {
    redraw_part(window, |areas| areas.bar);
}

pub fn menu_corner(window: HWND) -> Option<POINT> {
    let areas = areas(window)?;
    let mut at = POINT { x: areas.menu.left, y: areas.menu.bottom };
    unsafe { ClientToScreen(window, &mut at) };
    Some(at)
}

fn short(count: usize) -> String {
    match count {
        0..10_000 => format::count(count as u64),
        10_000..1_000_000 => format!("{}k", count / 1_000),
        _ => format!("{:.1}M", count as f64 / 1e6),
    }
}

fn paint_bar(app: &mut App, canvas: &Canvas, bar: RECT) {
    let colors = canvas.colors;
    let filters = app.settings.filters.iter().map(|filter| filter.name.clone());
    let names: Vec<String> = std::iter::once("All".to_string()).chain(filters).collect();
    let (padding, gap) = (canvas.scale(11), canvas.scale(6));
    app.chips.clear();
    let mut left = bar.left;
    for (at, name) in names.iter().enumerate() {
        let count = app.counts.get(at).map_or(String::new(), |&count| short(count));
        let count_width = canvas.size_of("0,000").cx.max(canvas.size_of(&count).cx);
        let right = left + padding * 2 + canvas.size_of(name).cx + gap + count_width;
        if right > bar.right {
            break;
        }
        let chip = RECT { left, right, ..bar };
        let is_chosen = app.filter.map_or(0, |at| at + 1) == at;
        let is_hovered = app.spot == Some(Spot::Chip(at));
        let (inside, border) = match (is_chosen, is_hovered) {
            (true, _) => (colors.accent, colors.accent),
            (false, true) => (colors.hovered, colors.border),
            (false, false) => (colors.background, colors.border),
        };
        canvas.rounded(&chip, inside, border, 14);
        let (main, side) = if is_chosen { (colors.on_accent, colors.on_accent) } else { (colors.text, colors.muted) };
        let room = RECT { left: left + padding, right: right - padding, ..chip };
        canvas.line(name, &room, main, DT_LEFT);
        canvas.line(&count, &room, side, DT_RIGHT);
        app.chips.push(chip);
        left = right + gap;
    }
}

fn paint_status(app: &App, canvas: &Canvas, status: RECT, selection: (usize, u64)) {
    let colors = canvas.colors;
    let order = match app.ask.sort {
        Sort::Relevance if app.words.is_empty() => "",
        Sort::Relevance => "best match first",
        Sort::Name => "by name",
        Sort::Path => "by folder",
        Sort::Size => "by size",
        Sort::Modified => "by date modified",
        Sort::Created => "by date created",
        Sort::Extension => "by type",
    };
    let noun = if app.listing.total() == 1 { "item" } else { "items" };
    let time = if app.ms < 10.0 { format!("{:.1} ms", app.ms) } else { format!("{:.0} ms", app.ms) };
    let mut parts = vec![format!("{} {noun}", format::count(app.listing.total() as u64)), time];
    if selection.0 > 0 {
        parts.push(format!("{} selected, {}", format::count(selection.0 as u64), format::size(selection.1)));
    }
    if !order.is_empty() {
        parts.push(order.to_string());
    }
    let summary = parts.join("  ·  ");
    match (&app.notice, &app.failure, &app.note) {
        (Some(notice), ..) => canvas.line(notice, &status, colors.accent, DT_LEFT),
        (None, Some(failure), _) => canvas.line(failure, &status, colors.warning, DT_LEFT),
        (None, None, Some(note)) => canvas.line(&format!("{summary}  ·  {note}"), &status, colors.warning, DT_LEFT),
        (None, None, None) => {
            canvas.line(&summary, &status, colors.muted, DT_LEFT);
            let hint = "Enter open   Ctrl+Enter show in folder   F1 syntax";
            let width = canvas.size_of(&summary).cx + canvas.size_of(hint).cx + canvas.scale(40);
            if width < status.right - status.left {
                canvas.line(hint, &status, colors.muted, DT_RIGHT);
            }
        }
    }
}

fn selection(list: HWND) -> (usize, u64) {
    let count = send(list, LVM_GETSELECTEDCOUNT, 0, 0).max(0) as usize;
    if count < 2 {
        return (0, 0);
    }
    let items = list::selected(list, 5_000);
    let size = with(|app| {
        items.iter().filter_map(|&item| app.listing.known(item)).map(|hit| hit.row.size).sum()
    });
    (count, size.unwrap_or(0))
}

fn paint_whole(window: HWND, draw: impl FnOnce(HDC, RECT)) {
    let area = client(window);
    unsafe {
        let mut paint: PAINTSTRUCT = std::mem::zeroed();
        let screen = BeginPaint(window, &mut paint);
        let mut dc = std::ptr::null_mut();
        let buffer = BeginBufferedPaint(screen, &area, BPBF_COMPATIBLEBITMAP, std::ptr::null(), &mut dc);
        draw(if buffer == 0 { screen } else { dc }, area);
        if buffer != 0 {
            EndBufferedPaint(buffer, 1);
        }
        EndPaint(window, &paint);
    }
}

fn paint(window: HWND) {
    let (Some(areas), Some(windows)) = (areas(window), handles()) else { return };
    let selection = selection(windows.list);
    let is_focused = unsafe { GetFocus() } == windows.edit;
    let paint_all = |app: &mut App, dc: HDC, whole: RECT| {
        let canvas = Canvas::new(dc, app);
        let colors = canvas.colors;
        canvas.fill(&whole, colors.background);
        canvas.rounded(&areas.field, colors.field, if is_focused { colors.accent } else { colors.border }, 12);
        let bars = if app.spot == Some(Spot::Menu) { colors.accent } else { colors.muted };
        let (x, y) = ((areas.menu.left + areas.menu.right) / 2, (areas.menu.top + areas.menu.bottom) / 2);
        for shift in [-6, -1, 4] {
            let (top, half) = (y + canvas.scale(shift), canvas.scale(8));
            canvas.fill(&RECT { left: x - half, top, right: x + half, bottom: top + canvas.scale(2) }, bars);
        }
        canvas.choose(app.status_font);
        paint_bar(app, &canvas, areas.bar);
        paint_status(app, &canvas, areas.status, selection);
        if app.spot == Some(Spot::Splitter) {
            canvas.fill(&areas.splitter, colors.border);
        }
    };
    paint_whole(window, |dc, whole| {
        with(|app| paint_all(app, dc, whole));
    });
}

fn set_dpi(dpi: u32) {
    let fonts = with(|app| {
        let old = std::mem::take(&mut app.fonts);
        app.dpi = dpi;
        let text = "Segoe UI";
        let font = |pixels: i32, weight: i32, face: &str| look::font(app.scale(pixels), weight, face);
        let (search, list, status) = (font(20, 400, text), font(14, 400, text), font(13, 400, text));
        let (title, normal, code) = (font(16, 600, text), font(13, 400, text), font(13, 400, "Consolas"));
        (app.list_font, app.status_font) = (list, status);
        app.pane_fonts = preview::Fonts { title, normal, code };
        app.fonts = vec![search, list, status, title, normal, code];
        app.thumbnails.clear();
        (app.main, app.edit, app.list, search, list, old)
    });
    if let Some((main, edit, list, search_font, list_font, old)) = fonts {
        for (kind, size) in [(ICON_BIG, 32), (ICON_SMALL, 16)] {
            let icon = look::icon(size * dpi as i32 / 96);
            let old = send(main, WM_SETICON, kind as usize, icon as isize);
            unsafe { DestroyIcon(old as HICON) };
        }
        send(edit, WM_SETFONT, search_font as usize, 1);
        send(list, WM_SETFONT, list_font as usize, 1);
        old.into_iter().for_each(|font| unsafe {
            DeleteObject(font);
        });
        list::set_up(list);
    }
}

pub fn color(windows: Handles, colors: Palette) {
    let dark = colors.dark as u32;
    let theme = |window: HWND, name: &str| unsafe {
        SetWindowTheme(window, win::wide(name).as_ptr(), std::ptr::null());
    };
    unsafe {
        let attribute = |kind: i32, value: &u32| {
            DwmSetWindowAttribute(windows.main, kind as u32, std::ptr::from_ref(value).cast(), 4);
        };
        attribute(DWMWA_USE_IMMERSIVE_DARK_MODE, &dark);
        attribute(DWMWA_CAPTION_COLOR, &colors.background);
        attribute(DWMWA_TEXT_COLOR, &colors.text);
        with(|app| {
            DeleteObject(app.field_brush);
            app.field_brush = CreateSolidBrush(colors.field);
        });
    }
    theme(windows.list, if colors.dark { "DarkMode_Explorer" } else { "Explorer" });
    let header = send(windows.list, LVM_GETHEADER, 0, 0) as HWND;
    theme(header, if colors.dark { "DarkMode_ItemsView" } else { "ItemsView" });
    send(windows.list, LVM_SETBKCOLOR, 0, colors.background as isize);
    send(windows.list, LVM_SETTEXTBKCOLOR, 0, colors.background as isize);
    send(windows.list, LVM_SETTEXTCOLOR, 0, colors.text as isize);
    [windows.main, windows.edit, windows.list, windows.pane].into_iter().for_each(redraw);
}

pub fn keep_on_top(window: HWND, yes: bool) {
    let place = if yes { HWND_TOPMOST } else { HWND_NOTOPMOST };
    unsafe { SetWindowPos(window, place, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE) };
}

pub fn show(window: HWND) {
    unsafe {
        ShowWindow(window, if IsIconic(window) != 0 { SW_RESTORE } else { SW_SHOW });
        SetForegroundWindow(window);
    }
    if let Some(windows) = handles() {
        unsafe { SetFocus(windows.edit) };
        send(windows.edit, EM_SETSEL, 0, -1);
        commands::look_at_selection();
    }
    catch_up();
}

fn hide(window: HWND) {
    commands::leave_document();
    unsafe {
        ShowWindow(window, SW_HIDE);
        trawl::content::forget();
        SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

pub fn register_hotkey(window: HWND, name: &str) -> bool {
    unsafe { UnregisterHotKey(window, HOTKEY) };
    let register = |(modifiers, key): (HOT_KEY_MODIFIERS, u16)| unsafe {
        RegisterHotKey(window, HOTKEY, modifiers | MOD_NOREPEAT, key as u32) != 0
    };
    settings::parse_hotkey(name).is_some_and(register)
}

pub fn show_in_tray(window: HWND, yes: bool) {
    let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = window;
    data.uID = TRAY_ICON;
    if !yes {
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &data);
            UnregisterHotKey(window, HOTKEY);
        }
        return;
    }
    data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    data.uCallbackMessage = TRAY;
    data.hIcon = send(window, WM_GETICON, ICON_SMALL as usize, 0) as HICON;
    let tip = win::wide("Trawl");
    data.szTip[..tip.len()].copy_from_slice(&tip);
    unsafe { Shell_NotifyIconW(NIM_ADD, &data) };
}

fn remember_place(window: HWND) {
    let mut placement: WINDOWPLACEMENT = unsafe { std::mem::zeroed() };
    placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
    unsafe { GetWindowPlacement(window, &mut placement) };
    crate::remember_columns();
    with(|app| {
        let area = placement.rcNormalPosition;
        app.settings.place = Some([area.left, area.top, area.right, area.bottom]);
        app.settings.maximized = placement.showCmd == SW_SHOWMAXIMIZED as u32;
        app.settings.save();
    });
}

fn spot_at(window: HWND, x: i32, y: i32) -> Option<Spot> {
    let areas = areas(window)?;
    if has(&areas.menu, x, y) {
        return Some(Spot::Menu);
    }
    if has(&areas.splitter, x, y) {
        return Some(Spot::Splitter);
    }
    with(|app| app.chips.iter().position(|chip| has(chip, x, y)).map(Spot::Chip)).flatten()
}

fn hover(window: HWND, spot: Option<Spot>) {
    if with(|app| std::mem::replace(&mut app.spot, spot)) != Some(spot) {
        redraw_bar(window);
        redraw_part(window, |areas| areas.field);
        redraw_part(window, |areas| areas.splitter);
    }
    if spot.is_some() {
        watch_leaving(window);
    }
}

fn watch_leaving(window: HWND) {
    let mut track = TRACKMOUSEEVENT {
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: window,
        dwHoverTime: 0,
    };
    unsafe { TrackMouseEvent(&mut track) };
}

fn position(lparam: LPARAM) -> (i32, i32) {
    (lparam as i16 as i32, (lparam >> 16) as i16 as i32)
}

fn click(window: HWND, x: i32, y: i32) {
    match spot_at(window, x, y) {
        Some(Spot::Menu) => commands::perform(Command::Menu),
        Some(Spot::Chip(at)) => crate::choose_filter(at.checked_sub(1)),
        Some(Spot::Splitter) => unsafe {
            SetCapture(window);
        },
        None => unsafe {
            SetFocus(window);
        },
    }
}

fn move_splitter(window: HWND, x: i32) {
    let width = client(window).right.max(1);
    with(|app| app.settings.preview_width = ((width - x) * 100 / width).clamp(15, 70));
    arrange(window);
}

fn hover_row(list: HWND, row: Option<usize>) {
    let before = with(|app| std::mem::replace(&mut app.hovered, row)).flatten();
    if before == row {
        return;
    }
    for item in [before, row].into_iter().flatten() {
        let mut area = RECT { left: LVIR_BOUNDS as i32, ..EMPTY };
        send(list, LVM_GETITEMRECT, item, &raw mut area as isize);
        unsafe {
            InflateRect(&mut area, 16, 16);
            InvalidateRect(list, &area, 0);
        }
    }
}

unsafe extern "system" fn list_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    match message {
        WM_NOTIFY => {
            let header = unsafe { &*(lparam as *const NMHDR) };
            match header.code {
                NM_CUSTOMDRAW => {
                    let draw = unsafe { &*(lparam as *const NMCUSTOMDRAW) };
                    if draw.dwDrawStage == CDDS_PREPAINT {
                        let whole = client(draw.hdr.hwndFrom);
                        with(|app| Canvas::new(draw.hdc, app).fill(&whole, app.colors.background));
                        return CDRF_NOTIFYITEMDRAW as LRESULT;
                    }
                    if draw.dwDrawStage == CDDS_ITEMPREPAINT {
                        list::draw_heading(draw.hdc, draw.dwItemSpec, draw.rc);
                        return CDRF_SKIPDEFAULT as LRESULT;
                    }
                }
                NM_RCLICK => {
                    if let Some(windows) = handles() {
                        commands::column_menu(windows);
                    }
                    return 1;
                }
                HDN_ENDTRACKW => {
                    if let Some(windows) = handles() {
                        unsafe { PostMessageW(windows.main, ARRANGE, 0, 0) };
                    }
                }
                _ => {}
            }
        }
        WM_MOUSEMOVE => {
            let (x, y) = position(lparam);
            hover_row(window, list::at_point(window, x, y));
            watch_leaving(window);
        }
        WM_MOUSELEAVE => hover_row(window, None),
        WM_CTLCOLOREDIT => return color_edit(wparam as HDC),
        _ => {}
    }
    unsafe { DefSubclassProc(window, message, wparam, lparam) }
}

fn color_edit(dc: HDC) -> LRESULT {
    let brush = with(|app| unsafe {
        SetTextColor(dc, app.colors.text);
        SetBkColor(dc, app.colors.field);
        app.field_brush as LRESULT
    });
    brush.unwrap_or(0)
}

pub fn stage_window(pane: HWND, room: RECT) -> HWND {
    let (width, height) = ((room.right - room.left).max(0), (room.bottom - room.top).max(0));
    let (none, kind, style) = (std::ptr::null_mut(), win::wide("STATIC"), WS_CHILD | WS_CLIPCHILDREN);
    let nothing = std::ptr::null();
    unsafe {
        let instance = GetModuleHandleW(nothing);
        CreateWindowExW(0, kind.as_ptr(), nothing, style, room.left, room.top, width, height, pane, none, instance, nothing.cast())
    }
}

fn place_stage() {
    let is_live = |app: &mut App| (app.stage.host(), app.preview.room, matches!(app.preview.body, Body::Live) && !app.preview.help);
    let Some((Some(host), room, is_live)) = with(is_live) else { return };
    let mut now = EMPTY;
    unsafe {
        GetWindowRect(host, &mut now);
        MapWindowPoints(std::ptr::null_mut(), GetParent(host), (&raw mut now).cast(), 2);
    }
    let is_same = (now.left, now.top, now.right, now.bottom) == (room.left, room.top, room.right, room.bottom);
    if !is_same {
        let (width, height) = ((room.right - room.left).max(0), (room.bottom - room.top).max(0));
        unsafe { MoveWindow(host, room.left, room.top, width, height, 1) };
        with(|app| app.stage.fit());
    }
    unsafe { ShowWindow(host, if is_live { SW_SHOWNA } else { SW_HIDE }) };
}

unsafe extern "system" fn pane_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match message {
        WM_PAINT => {
            paint_whole(window, |dc, area| {
                with(|app| preview::paint(app, dc, area));
            });
            place_stage();
        }
        WM_ERASEBKGND => return 1,
        WM_MOUSEWHEEL => {
            let turned = (wparam >> 16) as i16;
            with(|app| app.preview.turn(turned));
            redraw(window);
        }
        WM_LBUTTONDOWN => {
            let (x, y) = position(lparam);
            if with(|app| has(&app.preview.reason_area, x, y)) == Some(true) {
                commands::look_again(Manner::Formatted);
                return 0;
            }
            let find = |app: &mut App| {
                let link = app.preview.links.iter().find(|link| has(&link.area, x, y))?;
                Some((link.path.clone(), link.is_folder))
            };
            match with(find).flatten() {
                Some((path, true)) => commands::search_inside(&path),
                Some((path, false)) => {
                    let (folder, name) = list::split(&path);
                    show_query(&format!("parent:\"{folder}\" exact:\"{name}\""));
                }
                None => {}
            }
        }
        _ => return unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
    0
}

fn click_header(column: Column) {
    let key = list::spec_of(column).sort;
    let Some((sort, reverse)) = with(|app| (app.ask.sort, app.ask.reverse)) else { return };
    let (sort, reverse) = match (sort == key, reverse) {
        (false, _) => (key, false),
        (true, false) => (key, true),
        (true, true) => (Sort::Relevance, false),
    };
    crate::choose_order(sort, reverse);
}

fn column_at(place: i32) -> Option<Column> {
    with(|app| app.columns.get(place.max(0) as usize).copied()).flatten()
}

fn draw_item(draw: &NMCUSTOMDRAW) -> LRESULT {
    match draw.dwDrawStage {
        CDDS_PREPAINT => (CDRF_NOTIFYITEMDRAW | CDRF_NOTIFYPOSTPAINT) as LRESULT,
        CDDS_POSTPAINT => {
            list::draw_rest(draw.hdc);
            CDRF_DODEFAULT as LRESULT
        }
        CDDS_ITEMPREPAINT => {
            let are_tiles = with(|app| app.settings.thumbnails) == Some(true);
            let draw_one = if are_tiles { list::draw_tile } else { list::draw_row };
            draw_one(draw.hdc, draw.dwItemSpec);
            CDRF_SKIPDEFAULT as LRESULT
        }
        _ => CDRF_DODEFAULT as LRESULT,
    }
}

fn notify(windows: Handles, header: &NMHDR, lparam: LPARAM) -> Option<LRESULT> {
    if header.hwndFrom != windows.list {
        return None;
    }
    match header.code {
        NM_CUSTOMDRAW => return Some(draw_item(unsafe { &*(lparam as *const NMCUSTOMDRAW) })),
        LVN_GETDISPINFOW => list::fill(unsafe { &mut *(lparam as *mut NMLVDISPINFOW) }),
        LVN_COLUMNCLICK => {
            if let Some(column) = column_at(unsafe { (*(lparam as *const NMLISTVIEW)).iSubItem }) {
                click_header(column);
            }
        }
        NM_DBLCLK => {
            let click = unsafe { &*(lparam as *const NMITEMACTIVATE) };
            if click.iItem >= 0 {
                let on_folder = column_at(click.iSubItem) == Some(Column::Folder);
                commands::perform(if on_folder { Command::Reveal } else { Command::Open });
            }
        }
        NM_RCLICK => commands::file_menu(windows),
        LVN_BEGINDRAG => commands::drag(windows),
        LVN_ITEMCHANGED | LVN_ODSTATECHANGED => commands::selection_changed(),
        LVN_BEGINLABELEDITW => {
            let item = unsafe { (*(lparam as *const NMLVDISPINFOW)).item.iItem };
            commands::begin_rename(windows.list, item.max(0) as usize);
        }
        LVN_ENDLABELEDITW => {
            let item = unsafe { &(*(lparam as *const NMLVDISPINFOW)).item };
            if !item.pszText.is_null() {
                let name = unsafe { win::text_at(item.pszText) };
                commands::end_rename(item.iItem.max(0) as usize, &name);
            }
            unsafe { PostMessageW(windows.main, ARRANGE, 0, 0) };
        }
        _ => return None,
    }
    Some(0)
}

fn cursor(window: HWND) -> *const u16 {
    let mut at = POINT { x: 0, y: 0 };
    unsafe {
        GetCursorPos(&mut at);
        ScreenToClient(window, &mut at);
    }
    match spot_at(window, at.x, at.y) {
        Some(Spot::Splitter) => IDC_SIZEWE,
        Some(_) => IDC_HAND,
        None => IDC_ARROW,
    }
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if matches!(message, WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR)
        && let Some(answer) = shell::menu_message(message, wparam, lparam)
    {
        return answer;
    }
    match message {
        WM_SIZE => {
            arrange(window);
            if wparam as u32 != SIZE_MINIMIZED {
                catch_up();
            }
        }
        ARRANGE => {
            arrange(window);
            catch_up();
        }
        WM_PAINT => paint(window),
        WM_ERASEBKGND => return 1,
        WM_SETFOCUS => {
            if let Some(windows) = handles() {
                unsafe { SetFocus(windows.edit) };
            }
        }
        WM_GETMINMAXINFO => {
            let info = unsafe { &mut *(lparam as *mut MINMAXINFO) };
            let dpi = unsafe { GetDpiForWindow(window) } as i32;
            info.ptMinTrackSize = POINT { x: 520 * dpi / 96, y: 320 * dpi / 96 };
        }
        WM_COMMAND => match (wparam >> 16) as u32 {
            EN_CHANGE => {
                with(|app| app.past = None);
                search();
            }
            EN_SETFOCUS | EN_KILLFOCUS => redraw_part(window, |areas| areas.field),
            _ => {}
        },
        WM_CTLCOLOREDIT => return color_edit(wparam as HDC),
        WM_NOTIFY => {
            let header = unsafe { &*(lparam as *const NMHDR) };
            if let Some(windows) = handles()
                && let Some(result) = notify(windows, header, lparam)
            {
                return result;
            }
        }
        WM_MOUSEMOVE => {
            let (x, y) = position(lparam);
            if unsafe { GetCapture() } == window {
                move_splitter(window, x);
            } else {
                hover(window, spot_at(window, x, y));
            }
        }
        WM_MOUSELEAVE => hover(window, None),
        WM_LBUTTONDOWN => {
            let (x, y) = position(lparam);
            click(window, x, y);
        }
        WM_LBUTTONUP => {
            if unsafe { GetCapture() } == window {
                unsafe { ReleaseCapture() };
                with(|app| {
                    app.settings.save();
                    if matches!(app.preview.body, Body::Picture(_)) {
                        app.preview.hit = None;
                    }
                });
                commands::look_at_selection();
            }
        }
        WM_SETCURSOR if wparam as HWND == window && lparam as u32 & 0xFFFF == HTCLIENT => {
            unsafe { SetCursor(LoadCursorW(std::ptr::null_mut(), cursor(window))) };
            return 1;
        }
        UPDATE => unsafe { take_update(lparam) },
        TRAY => match lparam as u32 {
            WM_LBUTTONUP => show(window),
            WM_RBUTTONUP => {
                if let Some(windows) = handles() {
                    commands::tray_menu(windows);
                }
            }
            _ => {}
        },
        WM_HOTKEY => {
            if unsafe { GetForegroundWindow() } == window {
                hide(window);
            } else {
                show(window);
            }
        }
        WM_COPYDATA => {
            let data = unsafe { &*(lparam as *const COPYDATASTRUCT) };
            show(window);
            if data.cbData > 0 && !data.lpData.is_null() {
                let length = data.cbData as usize / 2;
                let units = unsafe { std::slice::from_raw_parts(data.lpData as *const u16, length) };
                show_query(&String::from_utf16_lossy(units));
            }
            return 1;
        }
        WM_SETTINGCHANGE => {
            if let Some(windows) = handles() {
                commands::apply_colors(windows);
            }
        }
        WM_DPICHANGED => {
            let area = unsafe { &*(lparam as *const RECT) };
            crate::remember_columns();
            set_dpi((wparam & 0xFFFF) as u32);
            let (width, height) = (area.right - area.left, area.bottom - area.top);
            let flags = SWP_NOZORDER | SWP_NOACTIVATE;
            unsafe { SetWindowPos(window, std::ptr::null_mut(), area.left, area.top, width, height, flags) };
        }
        WM_CLOSE => {
            remember_place(window);
            if with(|app| app.settings.resident) == Some(true) {
                hide(window);
            } else {
                unsafe { DestroyWindow(window) };
            }
        }
        WM_DESTROY => {
            commands::leave_document();
            show_in_tray(window, false);
            unsafe { PostQuitMessage(0) };
        }
        _ => {
            if with(|app| app.settings.resident && app.taskbar_created == message) == Some(true) {
                show_in_tray(window, true);
            }
            return unsafe { DefWindowProcW(window, message, wparam, lparam) };
        }
    }
    0
}

type Procedure = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;

fn register(class: &[u16], procedure: Procedure) -> bool {
    let definition = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(procedure),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: unsafe { GetModuleHandleW(std::ptr::null()) },
        hIcon: std::ptr::null_mut(),
        hCursor: unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) },
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class.as_ptr(),
        hIconSm: std::ptr::null_mut(),
    };
    unsafe { RegisterClassExW(&definition) != 0 }
}

fn starting_place(settings: &Settings, dpi: i32) -> RECT {
    if let Some([left, top, right, bottom]) = settings.place {
        let area = RECT { left, top, right, bottom };
        if right > left && bottom > top && !unsafe { MonitorFromRect(&area, MONITOR_DEFAULTTONULL) }.is_null() {
            return area;
        }
    }
    let screen = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let (width, height) = ((1120 * dpi / 96).min(screen.0), (700 * dpi / 96).min(screen.1));
    let (left, top) = ((screen.0 - width) / 2, (screen.1 - height) / 2);
    RECT { left, top, right: left + width, bottom: top + height }
}

pub fn create(class: &[u16], settings: Settings, hidden: bool) -> Option<()> {
    let none = std::ptr::null_mut();
    let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
    let dpi = unsafe { GetDpiForSystem() }.max(96);
    let pane_class = win::wide("Trawl.Pane");
    if !register(class, window_proc) || !register(&pane_class, pane_proc) {
        return None;
    }
    unsafe { BufferedPaintInit() };
    let create = |kind: &[u16], title: &str, style: u32, area: RECT, parent: HWND| unsafe {
        let (width, height) = (area.right - area.left, area.bottom - area.top);
        let (kind, title) = (kind.as_ptr(), win::wide(title));
        let nothing = std::ptr::null();
        CreateWindowExW(0, kind, title.as_ptr(), style, area.left, area.top, width, height, parent, none, instance, nothing)
    };
    let place = starting_place(&settings, dpi as i32);
    let main = create(class, "Trawl", WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN, place, none);
    if main.is_null() {
        return None;
    }
    let child = |kind: &str, style: u32| create(&win::wide(kind), "", WS_CHILD | WS_VISIBLE | style, EMPTY, main);
    let edit = child("EDIT", WS_TABSTOP | ES_AUTOHSCROLL as u32);
    let style = LVS_REPORT | LVS_OWNERDATA | LVS_SHOWSELALWAYS | LVS_EDITLABELS | LVS_SHAREIMAGELISTS;
    let list = child("SysListView32", WS_TABSTOP | style);
    let pane = child("Trawl.Pane", WS_CLIPCHILDREN);
    send(list, LVM_SETEXTENDEDLISTVIEWSTYLE, 0, (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER) as isize);
    unsafe { SetWindowSubclass(list, Some(list_proc), 1, 0) };
    send(edit, EM_SETCUEBANNER, 1, win::wide(HINT).as_ptr() as isize);

    let (jobs, latest, looks, pictures) = start_threads(main);
    let colors = palette(settings.theme);
    let columns = columns_of(&settings);
    let (resident, on_top, maximized) = (settings.resident, settings.on_top, settings.maximized);
    let hotkey = settings.hotkey.clone();
    let app = App {
        main,
        edit,
        list,
        pane,
        settings,
        colors,
        dpi,
        fonts: Vec::new(),
        list_font: none,
        status_font: none,
        pane_fonts: preview::Fonts { title: none, normal: none, code: none },
        field_brush: none,
        taskbar_created: unsafe { RegisterWindowMessageW(win::wide("TaskbarCreated").as_ptr()) },
        jobs,
        latest,
        looks,
        pictures,
        stage: Stage::new(main),
        ask: Ask::default(),
        listing: Listing::default(),
        filter: None,
        ms: 0.0,
        words: Vec::new(),
        counts: Vec::new(),
        is_partial: false,
        note: None,
        failure: None,
        notice: None,
        stale: false,
        columns,
        kinds: HashMap::new(),
        icons: HashMap::new(),
        thumbnails: HashMap::new(),
        preview: Preview::new(),
        hovered: None,
        spot: None,
        chips: Vec::new(),
        past: None,
        awaits_hotkey: false,
        renaming: None,
    };
    APP.with(|slot| *slot.borrow_mut() = Some(app));
    look::color_menus(colors.dark);
    set_dpi(unsafe { GetDpiForWindow(main) }.max(96));
    color(handles()?, colors);
    arrange(main);
    if on_top {
        keep_on_top(main, true);
    }
    if resident {
        show_in_tray(main, true);
        register_hotkey(main, &hotkey);
    }
    if !hidden {
        unsafe {
            ShowWindow(main, if maximized { SW_SHOWMAXIMIZED } else { SW_SHOWNORMAL });
            SetFocus(edit);
        }
        catch_up();
    }
    Some(())
}
