#![windows_subsystem = "windows"]

mod canvas;
mod commands;
mod export;
mod frame;
mod list;
mod listing;
mod look;
mod pictures;
mod preview;
mod quiet;
mod settings;
mod shell;
mod stage;
mod worker;

use commands::Command;
use list::{COLUMNS, Column};
use listing::Listing;
use look::Palette;
use pictures::{Bitmap, Picture, Pictures};
use preview::{Look, Preview, Seen};
use settings::{Settings, Shown, Theme};
use stage::{Shown as Staged, Stage};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use trawl::client::Hit;
use trawl::protocol::Sort;
use trawl::win;
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{HBRUSH, HFONT, InvalidateRect};
use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
use windows_sys::Win32::System::Ole::OleInitialize;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use worker::{Answer, Ask, Job, PAGE, Results};

pub const UPDATE: u32 = WM_APP + 1;
pub const TRAY: u32 = WM_APP + 2;
pub const ARRANGE: u32 = WM_APP + 3;

const MANY_TILES: usize = 800;

pub enum Update {
    Answer(Answer),
    Picture(Picture),
    Seen(Seen),
    Shown(Staged),
    Notice(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Spot {
    Chip(usize),
    Menu,
    Splitter,
}

pub struct App {
    pub main: HWND,
    pub edit: HWND,
    pub list: HWND,
    pub pane: HWND,
    pub settings: Settings,
    pub colors: Palette,
    pub dpi: u32,
    pub fonts: Vec<HFONT>,
    pub list_font: HFONT,
    pub status_font: HFONT,
    pub pane_fonts: preview::Fonts,
    pub field_brush: HBRUSH,
    pub taskbar_created: u32,

    pub jobs: Sender<Job>,
    pub latest: Arc<AtomicU64>,
    pub looks: Sender<Look>,
    pub pictures: Pictures,
    pub stage: Stage,

    pub ask: Ask,
    pub listing: Listing,
    pub filter: Option<usize>,
    pub ms: f64,
    pub words: Vec<String>,
    pub counts: Vec<usize>,
    pub is_partial: bool,
    pub note: Option<String>,
    pub failure: Option<String>,
    pub notice: Option<String>,
    pub stale: bool,

    pub columns: Vec<Column>,
    pub kinds: HashMap<String, (i32, String)>,
    pub icons: HashMap<String, i32>,
    pub thumbnails: HashMap<String, Option<Bitmap>>,
    pub preview: Preview,
    pub hovered: Option<usize>,
    pub spot: Option<Spot>,
    pub chips: Vec<RECT>,
    pub past: Option<(usize, String)>,
    pub awaits_hotkey: bool,
    pub renaming: Option<String>,
}

impl App {
    pub fn scale(&self, value: i32) -> i32 {
        value * self.dpi as i32 / 96
    }

    pub fn hit(&mut self, item: usize) -> Option<Hit> {
        self.listing.known_or_ask(item, &self.jobs)
    }

    pub fn width_of(&self, column: Column) -> i32 {
        let name = format!("{column:?}");
        let known = self.settings.columns.iter().find(|shown| shown.column == name).map(|shown| shown.width);
        known.unwrap_or(list::spec_of(column).width).clamp(30, 2_000)
    }
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

pub fn with<R>(work: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|app| {
        let app = app.try_borrow_mut();
        debug_assert!(app.is_ok(), "`with` inside `with` does nothing: call back into the window after the closure");
        app.ok()?.as_mut().map(work)
    })
}

#[derive(Clone, Copy)]
pub struct Handles {
    pub main: HWND,
    pub edit: HWND,
    pub list: HWND,
    pub pane: HWND,
}

pub fn handles() -> Option<Handles> {
    with(|app| Handles { main: app.main, edit: app.edit, list: app.list, pane: app.pane })
}

pub fn send(window: HWND, message: u32, wparam: usize, lparam: isize) -> isize {
    unsafe { SendMessageW(window, message, wparam, lparam) }
}

pub fn redraw(window: HWND) {
    unsafe { InvalidateRect(window, std::ptr::null(), 0) };
}

pub fn text_of(window: HWND) -> String {
    let length = unsafe { GetWindowTextLengthW(window) }.max(0) as usize;
    let mut buffer = vec![0u16; length + 1];
    unsafe { GetWindowTextW(window, buffer.as_mut_ptr(), buffer.len() as i32) };
    win::from_wide(&buffer)
}

pub fn post(window: usize, update: Update) {
    let pointer = Box::into_raw(Box::new(update));
    if unsafe { PostMessageW(window as HWND, UPDATE, 0, pointer as isize) } == 0 {
        drop(unsafe { Box::from_raw(pointer) });
    }
}

pub fn search() {
    let Some(windows) = handles() else { return };
    let query = text_of(windows.edit);
    with(|app| {
        let filters: Vec<String> = app.settings.filters.iter().map(|filter| filter.query.clone()).collect();
        let ask = Ask {
            seq: app.ask.seq + 1,
            query,
            filter: app.filter.and_then(|at| filters.get(at).cloned()).unwrap_or_default(),
            filters: std::iter::once(String::new()).chain(filters).collect(),
            sort: app.ask.sort,
            reverse: app.ask.reverse,
            first: app.settings.opened.iter().take(100).map(|file| file.path.clone()).collect(),
        };
        app.ask = ask.clone();
        app.failure = None;
        app.notice = None;
        app.latest.store(ask.seq, Ordering::Relaxed);
        let _ = app.jobs.send(Job::Search(ask));
    });
}

fn is_seen(window: HWND) -> bool {
    unsafe { IsWindowVisible(window) != 0 && IsIconic(window) == 0 }
}

fn refresh() {
    let Some(windows) = handles() else { return };
    let may_move = send(windows.list, LVM_GETEDITCONTROL, 0, 0) == 0 && selected_paths(windows.list).is_some();
    let is_wanted = may_move && is_seen(windows.main);
    let top = send(windows.list, LVM_GETTOPINDEX, 0, 0).max(0) as usize;
    with(|app| {
        app.stale = !is_wanted;
        if is_wanted {
            let _ = app.jobs.send(Job::Refresh { top });
        }
    });
}

pub fn catch_up() {
    worker::wake_watcher();
    if with(|app| std::mem::take(&mut app.stale)) == Some(true) {
        refresh();
    }
}

fn selected_paths(list: HWND) -> Option<Vec<(usize, String)>> {
    let items = list::selected(list, PAGE + 1);
    if items.len() > PAGE {
        return None;
    }
    with(|app| items.into_iter().map(|item| Some((item, app.listing.known(item)?.row.path.clone()))).collect()).flatten()
}

fn reselect(list: HWND, before: Option<&[(usize, String)]>) {
    let Some(before) = before else {
        list::set_state(list, -1, 0, LVIS_SELECTED | LVIS_FOCUSED);
        return;
    };
    let places = with(|app| app.listing.hits().map(|(item, hit)| (hit.row.path.clone(), item)).collect::<HashMap<_, _>>());
    let places = places.unwrap_or_default();
    let moved: Vec<(usize, Option<usize>)> =
        before.iter().map(|(item, path)| (*item, places.get(path).copied())).filter(|(was, is)| Some(*was) != *is).collect();
    let state = LVIS_SELECTED | LVIS_FOCUSED;
    moved.iter().for_each(|(was, _)| list::set_state(list, *was as isize, 0, state));
    moved.iter().filter_map(|(_, is)| *is).for_each(|is| list::set_state(list, is as isize, state, state));
}

fn apply_results(results: Results) {
    let Some(windows) = handles() else { return };
    let list = windows.list;
    if results.refresh && send(list, LVM_GETEDITCONTROL, 0, 0) != 0 {
        with(|app| app.stale = true);
        return;
    }
    let before = if results.refresh { selected_paths(list) } else { Some(Vec::new()) };
    let Results { seq, listing, ms, words, note, refresh, partial } = results;
    let total = listing.total();
    let first_part = with(|app| {
        if seq != app.ask.seq {
            return None;
        }
        let is_new = !app.listing.answers(seq);
        app.listing = listing;
        if !refresh {
            app.ms = ms;
        }
        app.words = words;
        app.note = note;
        app.failure = None;
        app.stale &= partial;
        app.is_partial = partial;
        if app.thumbnails.len() > MANY_TILES {
            app.thumbnails.clear();
        }
        Some(is_new)
    });
    let Some(Some(first_part)) = first_part else { return };
    let flags = if first_part { 0 } else { LVSICF_NOSCROLL };
    send(list, LVM_SETITEMCOUNT, total, flags as isize);
    if first_part {
        list::set_state(list, -1, 0, LVIS_SELECTED | LVIS_FOCUSED);
        send(list, LVM_ENSUREVISIBLE, 0, 0);
        commands::look_at_selection();
    } else {
        reselect(list, before.as_deref());
    }
    redraw(list);
    list::stretch(list);
    frame::redraw_status(windows.main);
}

fn apply(update: Update) {
    let Some(windows) = handles() else { return };
    match update {
        Update::Answer(Answer::Results(results)) => apply_results(results),
        Update::Answer(Answer::Page { edition, page, hits }) => {
            with(|app| app.listing.add_page(edition, page, hits));
            redraw(windows.list);
            commands::selection_changed();
        }
        Update::Answer(Answer::Counts { seq, counts }) => {
            with(|app| {
                if seq == app.ask.seq {
                    app.counts = counts;
                }
            });
            frame::redraw_bar(windows.main);
        }
        Update::Answer(Answer::Failed { seq, message }) => {
            with(|app| {
                if seq == app.ask.seq {
                    app.failure = Some(message);
                    app.counts.clear();
                }
            });
            frame::redraw_bar(windows.main);
            frame::redraw_status(windows.main);
        }
        Update::Answer(Answer::Changed) => refresh(),
        Update::Picture(Picture::Icon { path, index }) => {
            with(|app| app.icons.insert(path, index));
            redraw(windows.list);
        }
        Update::Picture(Picture::Thumbnail { path, size, bitmap }) => {
            with(|app| (size == app.scale(list::TILE)).then(|| app.thumbnails.insert(path, bitmap)));
            redraw(windows.list);
        }
        Update::Seen(seen) => {
            if with(|app| app.preview.arrived(seen)) == Some(true) {
                redraw(windows.pane);
                commands::stage_document(windows);
            }
        }
        Update::Shown(shown) => commands::staged(windows, shown),
        Update::Notice(text) => {
            with(|app| app.notice = Some(text));
            frame::redraw_status(windows.main);
        }
    }
}

/// # Safety
///
/// `pointer` comes from `post` and is passed here once.
pub unsafe fn take_update(pointer: isize) {
    apply(*unsafe { Box::from_raw(pointer as *mut Update) });
}

pub fn show_query(query: &str) {
    let Some(windows) = handles() else { return };
    unsafe {
        SetWindowTextW(windows.edit, win::wide(query).as_ptr());
        SetFocus(windows.edit);
    }
    let end = query.encode_utf16().count();
    send(windows.edit, EM_SETSEL, end, end as isize);
}

pub fn choose_filter(filter: Option<usize>) {
    let is_new = with(|app| {
        let filter = filter.filter(|&at| at < app.settings.filters.len());
        std::mem::replace(&mut app.filter, filter) != filter
    });
    if is_new == Some(true) {
        search();
        if let Some(windows) = handles() {
            frame::redraw_bar(windows.main);
        }
    }
}

pub fn choose_order(sort: Sort, reverse: bool) {
    with(|app| (app.ask.sort, app.ask.reverse) = (sort, reverse));
    if let Some(windows) = handles() {
        redraw(send(windows.list, LVM_GETHEADER, 0, 0) as HWND);
        search();
    }
}

fn is_down(key: u16) -> bool {
    unsafe { GetKeyState(key as i32) < 0 }
}

fn walk_history(windows: Handles, older: bool) -> bool {
    let current = text_of(windows.edit);
    let query = with(|app| {
        let (at, typed) = app.past.clone().unwrap_or((usize::MAX, current.clone()));
        let next = if older { at.wrapping_add(1) } else { at.wrapping_sub(1) };
        if next == usize::MAX {
            app.past = None;
            return (at != usize::MAX).then_some(typed);
        }
        let query = app.settings.history.get(next).cloned()?;
        app.past = Some((next, typed));
        Some(query)
    })
    .flatten();
    let past = with(|app| app.past.clone()).flatten();
    if let Some(query) = &query {
        show_query(query);
        with(|app| app.past = past);
    }
    query.is_some()
}

fn keyboard(message: &MSG) -> bool {
    let Some(windows) = handles() else { return false };
    let focus = message.hwnd;
    if ![windows.edit, windows.list, windows.main].contains(&focus) {
        return false;
    }
    let (control, shift, alt) = (is_down(VK_CONTROL), is_down(VK_SHIFT), is_down(VK_MENU));
    let in_edit = focus != windows.list;
    if message.message == WM_CHAR && !in_edit && message.wParam >= 0x20 && !control {
        unsafe { SetFocus(windows.edit) };
        let end = text_of(windows.edit).encode_utf16().count();
        send(windows.edit, EM_SETSEL, end, end as isize);
        send(windows.edit, WM_CHAR, message.wParam, message.lParam);
        return true;
    }
    if message.message != WM_KEYDOWN && message.message != WM_SYSKEYDOWN {
        return false;
    }
    let key = message.wParam as u16;
    if with(|app| app.awaits_hotkey) == Some(true) {
        return commands::take_hotkey(key);
    }
    // Right Alt types characters on many keyboards, as Ctrl and Alt together.
    if control && alt {
        return false;
    }
    let letter = u8::try_from(key).map_or('\0', char::from);
    let has_selection = in_edit && {
        let range = send(windows.edit, EM_GETSEL, 0, 0) as u32;
        range & 0xFFFF != range >> 16
    };
    let command = match (key, control, shift, alt) {
        (VK_ESCAPE, ..) if text_of(windows.edit).is_empty() => Command::Close,
        (VK_ESCAPE, ..) => {
            show_query("");
            return true;
        }
        (VK_RETURN, false, _, true) => Command::Properties,
        (VK_RETURN, true, true, _) => Command::OpenElevated,
        (VK_RETURN, true, ..) => Command::Reveal,
        (VK_RETURN, ..) => Command::Open,
        (VK_F1, ..) => Command::Help,
        (VK_F2, ..) => Command::Rename,
        (VK_F5, ..) => {
            search();
            return true;
        }
        (VK_F10, false, false, _) => Command::Menu,
        (VK_F4, false, _, false) => Command::Preview,
        (VK_DELETE, false, ..) if !in_edit => if shift { Command::Erase } else { Command::Delete },
        (VK_TAB, false, ..) => {
            unsafe { SetFocus(if in_edit { windows.list } else { windows.edit }) };
            return true;
        }
        (VK_UP, false, _, false) if in_edit => return walk_history(windows, true),
        (VK_DOWN, false, _, false) if in_edit && with(|app| app.past.is_some()) == Some(true) => {
            return walk_history(windows, false);
        }
        (VK_DOWN | VK_NEXT, false, _, false) if in_edit => {
            unsafe { SetFocus(windows.list) };
            if list::selected(windows.list, 1).is_empty() {
                let state = LVIS_SELECTED | LVIS_FOCUSED;
                list::set_state(windows.list, 0, state, state);
            }
            return true;
        }
        (VK_UP, false, false, false) if send(windows.list, LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as isize) <= 0 => {
            unsafe { SetFocus(windows.edit) };
            return true;
        }
        (_, false, _, true) if letter == 'P' => Command::Preview,
        (_, true, _, false) => match letter {
            'A' if in_edit => {
                send(windows.edit, EM_SETSEL, 0, -1);
                return true;
            }
            'A' => {
                list::set_state(windows.list, -1, LVIS_SELECTED, LVIS_SELECTED);
                return true;
            }
            'C' if shift => Command::CopyPath,
            'C' if !has_selection => Command::Copy,
            'X' if !has_selection => Command::Cut,
            'S' | 'E' => Command::Export,
            'D' => Command::Bookmark,
            'T' => Command::OnTop,
            'G' => Command::Thumbnails,
            'P' => Command::Preview,
            'M' => Command::Menu,
            'W' => Command::Close,
            'L' | 'F' => {
                unsafe { SetFocus(windows.edit) };
                send(windows.edit, EM_SETSEL, 0, -1);
                return true;
            }
            '0'..='9' => {
                choose_filter((letter as usize - '0' as usize).checked_sub(1));
                return true;
            }
            _ => return false,
        },
        _ => return false,
    };
    commands::perform(command);
    true
}

fn class_name() -> Vec<u16> {
    let suffix = trawl::ipc::trial_pipe().unwrap_or_default();
    win::wide(format!("Trawl.Window{suffix}"))
}

fn hand_over(class: &[u16], query: &str) -> bool {
    let existing = unsafe { FindWindowW(class.as_ptr(), std::ptr::null()) };
    if existing.is_null() {
        return false;
    }
    let units: Vec<u16> = query.encode_utf16().collect();
    let data = COPYDATASTRUCT { dwData: 1, cbData: (units.len() * 2) as u32, lpData: units.as_ptr() as *mut _ };
    unsafe {
        let mut process = 0;
        GetWindowThreadProcessId(existing, &mut process);
        AllowSetForegroundWindow(process);
    }
    send(existing, WM_COPYDATA, 0, &raw const data as isize);
    true
}

pub fn palette(theme: Theme) -> Palette {
    match theme {
        Theme::Dark => look::DARK,
        Theme::Light => look::LIGHT,
        Theme::System if look::is_system_dark() => look::DARK,
        Theme::System => look::LIGHT,
    }
}

pub fn columns_of(settings: &Settings) -> Vec<Column> {
    let is_shown = |column: Column, usual: bool| {
        let name = format!("{column:?}");
        settings.columns.iter().find(|shown| shown.column == name).map_or(usual, |shown| shown.shown)
    };
    COLUMNS.iter().filter(|spec| spec.column == Column::Name || is_shown(spec.column, spec.shown)).map(|spec| spec.column).collect()
}

pub fn remember_columns() {
    let Some(list) = handles().map(|windows| windows.list) else { return };
    let details = with(|app| (!app.settings.thumbnails).then(|| (app.columns.clone(), app.dpi as i32)));
    let Some((columns, dpi)) = details.flatten() else { return };
    let width = |column: Column| {
        let at = columns.iter().position(|&other| other == column)?;
        Some(send(list, LVM_GETCOLUMNWIDTH, at, 0) as i32 * 96 / dpi)
    };
    let widths: Vec<Option<i32>> = COLUMNS.iter().map(|spec| width(spec.column)).collect();
    with(|app| {
        let shown = COLUMNS.iter().zip(widths).map(|(spec, width)| Shown {
            column: format!("{:?}", spec.column),
            width: width.unwrap_or_else(|| app.width_of(spec.column)),
            shown: width.is_some(),
        });
        app.settings.columns = shown.collect();
    });
}

fn main() {
    let mut arguments: Vec<String> = std::env::args().skip(1).collect();
    if arguments.first().is_some_and(|first| first == "--daemon") {
        let _ = trawl::daemon::run();
        return;
    }
    if arguments.first().is_some_and(|first| first == trawl::document::READER) {
        trawl::document::serve();
        return;
    }
    let hidden = arguments.first().is_some_and(|first| first == "--hidden");
    arguments.retain(|argument| !argument.is_empty() && argument != "--hidden");
    let query = match arguments.as_slice() {
        // Explorer says `"C:\"` for a drive, and the backslash escapes the quote.
        [flag, folder] if flag == "--in" => format!("in:\"{}\" ", folder.trim_end_matches('"')),
        words => words.join(" "),
    };
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let class = class_name();
    if (hidden && !unsafe { FindWindowW(class.as_ptr(), std::ptr::null()) }.is_null()) || hand_over(&class, &query) {
        return;
    }
    unsafe {
        OleInitialize(std::ptr::null());
        let controls = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
        };
        InitCommonControlsEx(&controls);
    }
    trawl::memory::turn_on(true);
    let settings = Settings::load();
    let hidden = hidden && settings.resident;
    if frame::create(&class, settings, hidden).is_none() {
        return;
    }
    if query.is_empty() {
        search();
    } else {
        show_query(&query);
    }
    let mut message: MSG = unsafe { std::mem::zeroed() };
    while unsafe { GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) } > 0 {
        if !keyboard(&message) {
            unsafe {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
}

pub fn start_threads(window: HWND) -> (Sender<Job>, Arc<AtomicU64>, Sender<Look>, Pictures) {
    let target = window as usize;
    let latest = Arc::new(AtomicU64::new(0));
    let (jobs, queue) = mpsc::channel();
    let newest = latest.clone();
    std::thread::spawn(move || worker::run(queue, newest, move |answer| post(target, Update::Answer(answer))));
    let seen = move || is_seen(target as HWND);
    std::thread::spawn(move || worker::watch(seen, move |answer| post(target, Update::Answer(answer))));
    let (looks, waiting) = mpsc::channel();
    std::thread::spawn(move || preview::run(waiting, move |seen| post(target, Update::Seen(seen))));
    let pictures = Pictures::start(move |picture| post(target, Update::Picture(picture)));
    (jobs, latest, looks, pictures)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[should_panic(expected = "`with` inside `with`")]
    fn calling_back_into_the_window_is_noticed() {
        APP.with(|app| {
            let _in_use = app.borrow_mut();
            with(|_| ());
        });
    }
}
