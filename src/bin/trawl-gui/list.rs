use crate::canvas::{Canvas, EMPTY};
use crate::pictures::Wanted;
use crate::{send, with};
use trawl::client::Hit;
use trawl::fold;
use trawl::format;
use trawl::protocol::{Row, Sort};
use trawl::win;
use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect;
use windows_sys::Win32::UI::Shell::{
    PathCompactPathW, SHFILEINFOW, SHGFI_SMALLICON, SHGFI_SYSICONINDEX, SHGFI_TYPENAME, SHGFI_USEFILEATTRIBUTES,
    SHGetFileInfoW,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Column {
    Name,
    Folder,
    Kind,
    Size,
    Modified,
    Created,
}

pub struct Spec {
    pub column: Column,
    pub title: &'static str,
    pub width: i32,
    pub sort: Sort,
    pub shown: bool,
}

const fn spec(column: Column, title: &'static str, width: i32, sort: Sort, shown: bool) -> Spec {
    Spec { column, title, width, sort, shown }
}

pub const COLUMNS: [Spec; 6] = [
    spec(Column::Name, "Name", 320, Sort::Name, true),
    spec(Column::Folder, "Folder", 380, Sort::Path, true),
    spec(Column::Kind, "Type", 130, Sort::Extension, false),
    spec(Column::Size, "Size", 84, Sort::Size, true),
    spec(Column::Modified, "Modified", 136, Sort::Modified, true),
    spec(Column::Created, "Created", 136, Sort::Created, false),
];

pub const ROW: i32 = 26;
pub const TILE: i32 = 132;
const TILE_TEXT: i32 = 38;
const TILE_ICON: i32 = 48;
const LESS: i32 = 120;

const OWN_ICON: [&str; 9] = ["exe", "lnk", "ico", "url", "msi", "cur", "scr", "appref-ms", "cpl"];
const MANY_ICONS: usize = 20_000;

pub fn spec_of(column: Column) -> &'static Spec {
    COLUMNS.iter().find(|spec| spec.column == column).unwrap_or(&COLUMNS[0])
}

pub fn split(path: &str) -> (&str, &str) {
    match path.rfind('\\') {
        Some(at) if at + 1 < path.len() => path.split_at(at + 1),
        _ => ("", path),
    }
}

fn extension(row: &Row) -> String {
    split(&row.path).1.rsplit_once('.').map(|(_, extension)| extension.to_lowercase()).unwrap_or_default()
}

fn kind(row: &Row) -> (i32, String) {
    let key = if row.dir { "\\".to_string() } else { extension(row) };
    if let Some(found) = with(|app| app.kinds.get(&key).cloned()).flatten() {
        return found;
    }
    let (name, attributes) = if row.dir {
        ("folder".to_string(), FILE_ATTRIBUTE_DIRECTORY)
    } else {
        (format!("file.{key}"), FILE_ATTRIBUTE_NORMAL)
    };
    let mut info: SHFILEINFOW = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<SHFILEINFOW>() as u32;
    let flags = SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES | SHGFI_TYPENAME;
    unsafe { SHGetFileInfoW(win::wide(name).as_ptr(), attributes, &mut info, size, flags) };
    let found = (info.iIcon, win::from_wide(&info.szTypeName));
    with(|app| app.kinds.insert(key, found.clone()));
    found
}

fn icon(row: &Row) -> i32 {
    let has_own = !row.dir && OWN_ICON.contains(&extension(row).as_str());
    if has_own {
        let own = with(|app| {
            let found = app.icons.get(&row.path).copied();
            if found.is_none() {
                if app.icons.len() > MANY_ICONS {
                    app.icons.clear();
                }
                app.pictures.want(Wanted::Icon(row.path.clone()));
            }
            found
        });
        if let Some(index) = own.flatten() {
            return index;
        }
    }
    kind(row).0
}

pub fn text(row: &Row, column: Column) -> String {
    let (folder, name) = split(&row.path);
    match column {
        Column::Name => name.to_string(),
        Column::Folder if folder.len() > 3 => folder.trim_end_matches('\\').to_string(),
        Column::Folder => folder.to_string(),
        Column::Kind => kind(row).1,
        Column::Size => format::size(row.size),
        Column::Modified => format::time(row.mtime),
        Column::Created => format::time(row.ctime),
    }
}

pub fn fill(info: &mut NMLVDISPINFOW) {
    if info.item.mask & LVIF_TEXT == 0 || info.item.cchTextMax <= 0 {
        return;
    }
    let found = with(|app| {
        let column = app.columns.get(info.item.iSubItem.max(0) as usize).copied();
        column.zip(app.hit(info.item.iItem.max(0) as usize))
    });
    let text = found.flatten().map_or(String::new(), |(column, hit)| text(&hit.row, column));
    let room = info.item.cchTextMax as usize - 1;
    let units: Vec<u16> = text.encode_utf16().take(room).chain([0]).collect();
    unsafe { std::ptr::copy_nonoverlapping(units.as_ptr(), info.item.pszText, units.len()) };
}

fn write_name(canvas: &Canvas, name: &str, words: &[String], area: &RECT, color: u32) {
    canvas.line(name, area, color, DT_LEFT);
    for span in fold::spans(name, words) {
        let left = area.left + canvas.size_of(&name[..span.start]).cx;
        let right = (area.left + canvas.size_of(&name[..span.end]).cx).min(area.right);
        if left >= right {
            break;
        }
        unsafe {
            let saved = SaveDC(canvas.dc);
            IntersectClipRect(canvas.dc, left, area.top, right, area.bottom);
            canvas.line(name, area, canvas.colors.matched, DT_LEFT);
            RestoreDC(canvas.dc, saved);
        }
    }
}

fn compact(dc: HDC, folder: &str, width: i32) -> Vec<u16> {
    let mut units: Vec<u16> = folder.encode_utf16().collect();
    if units.len() > 250 {
        units.splice(80..units.len() - 160, "…".encode_utf16());
    }
    let length = units.len();
    units.resize(length.max(259) + 1, 0);
    unsafe { PathCompactPathW(dc, units.as_mut_ptr(), width.max(0) as u32) };
    let end = units.iter().position(|&unit| unit == 0).unwrap_or(length);
    units.truncate(end);
    units
}

fn spans(list: HWND, count: usize) -> Vec<(i32, i32)> {
    let header = send(list, LVM_GETHEADER, 0, 0) as HWND;
    let mut origin = POINT { x: 0, y: 0 };
    unsafe { MapWindowPoints(header, list, &mut origin, 1) };
    let of = |column: usize| {
        let mut area = EMPTY;
        send(header, HDM_GETITEMRECT, column, &raw mut area as isize);
        (area.left + origin.x, area.right + origin.x)
    };
    (0..count).map(of).collect()
}

struct Scene {
    canvas: Canvas,
    list: HWND,
    columns: Vec<Column>,
    words: Vec<String>,
    hit: Option<Hit>,
    background: u32,
}

fn scene(dc: HDC, item: usize) -> Option<Scene> {
    let list = with(|app| app.list)?;
    let is_selected = send(list, LVM_GETITEMSTATE, item, LVIS_SELECTED as isize) != 0;
    with(|app| {
        let canvas = Canvas::new(dc, app);
        canvas.choose(app.list_font);
        let background = match (is_selected, app.hovered == Some(item)) {
            (true, _) => app.colors.selected,
            (false, true) => app.colors.hovered,
            (false, false) => app.colors.background,
        };
        let (columns, words) = (app.columns.clone(), app.words.clone());
        Scene { canvas, list, columns, words, hit: app.hit(item), background }
    })
}

pub fn draw_row(dc: HDC, item: usize) {
    let Some(scene) = scene(dc, item) else { return };
    let (canvas, colors) = (&scene.canvas, scene.canvas.colors);
    let scale = |value: i32| canvas.scale(value);
    let mut bounds = RECT { left: LVIR_BOUNDS as i32, ..EMPTY };
    send(scene.list, LVM_GETITEMRECT, item, &raw mut bounds as isize);
    canvas.fill(&bounds, colors.background);
    let pill = RECT { left: bounds.left + scale(4), right: bounds.right - scale(4), ..bounds };
    canvas.rounded(&pill, scene.background, scene.background, 8);
    let Some(hit) = &scene.hit else { return };
    let row = &hit.row;
    let main = if row.hidden { colors.muted } else { colors.text };
    for (&column, (left, right)) in scene.columns.iter().zip(spans(scene.list, scene.columns.len())) {
        let mut area = RECT { left: left + scale(8), right: right - scale(8), ..bounds };
        if area.right <= area.left {
            continue;
        }
        match column {
            Column::Name => {
                area.left += scale(4);
                let size = scale(16);
                let top = area.top + (area.bottom - area.top - size) / 2;
                let square = RECT { left: area.left, top, right: area.left + size, bottom: top + size };
                canvas.icon(icon(row), &square, row.hidden);
                area.left += size + scale(8);
                write_name(canvas, split(&row.path).1, &scene.words, &area, main);
            }
            Column::Folder => {
                let units = compact(dc, &text(row, column), area.right - area.left);
                canvas.units(&units, &area, colors.muted, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
            }
            Column::Size => canvas.line(&text(row, column), &area, colors.muted, DT_RIGHT),
            _ => canvas.line(&text(row, column), &area, colors.muted, DT_LEFT),
        }
    }
}

pub fn draw_tile(dc: HDC, item: usize) {
    let Some(scene) = scene(dc, item) else { return };
    let (canvas, colors) = (&scene.canvas, scene.canvas.colors);
    let scale = |value: i32| canvas.scale(value);
    let mut at = POINT { x: 0, y: 0 };
    send(scene.list, LVM_GETITEMPOSITION, item, &raw mut at as isize);
    let size = scale(TILE);
    let square = RECT { left: at.x, top: at.y, right: at.x + size, bottom: at.y + size };
    let bounds = RECT {
        left: square.left - scale(6),
        top: square.top - scale(4),
        right: square.right + scale(6),
        bottom: square.bottom + scale(TILE_TEXT + 4),
    };
    canvas.fill(&bounds, colors.background);
    canvas.rounded(&bounds, scene.background, scene.background, 10);
    let Some(hit) = &scene.hit else { return };
    let row = &hit.row;
    let is_drawn = with(|app| match app.thumbnails.get(&row.path) {
        Some(bitmap) => bitmap.as_ref().map(|bitmap| canvas.picture(bitmap.0, &square, false)).is_some(),
        None => {
            app.pictures.want(Wanted::Thumbnail(row.path.clone(), size));
            false
        }
    });
    if is_drawn != Some(true) {
        let margin = (size - scale(TILE_ICON)) / 2;
        let mut middle = square;
        unsafe { InflateRect(&mut middle, -margin, -margin) };
        canvas.icon(kind(row).0, &middle, row.hidden);
    }
    let label = RECT { top: square.bottom + scale(4), bottom: bounds.bottom, ..square };
    let units: Vec<u16> = split(&row.path).1.encode_utf16().collect();
    let color = if row.hidden { colors.muted } else { colors.text };
    canvas.units(&units, &label, color, DT_CENTER | DT_WORDBREAK | DT_EDITCONTROL | DT_END_ELLIPSIS);
}

pub fn draw_heading(dc: HDC, at: usize, area: RECT) {
    with(|app| {
        let Some(&column) = app.columns.get(at) else { return };
        let canvas = Canvas::new(dc, app);
        canvas.choose(app.status_font);
        let mut text = spec_of(column).title.to_string();
        let sorts = spec_of(column).sort == app.ask.sort;
        if sorts {
            text += if app.ask.sort.starts_with_the_biggest() == app.ask.reverse { "  ▲" } else { "  ▼" };
        }
        let left = area.left + canvas.scale(if column == Column::Name { 12 } else { 8 });
        let room = RECT { left, right: area.right - canvas.scale(8), ..area };
        let color = if sorts { canvas.colors.accent } else { canvas.colors.muted };
        canvas.line(&text, &room, color, if column == Column::Size { DT_RIGHT } else { DT_LEFT });
    });
}

pub fn draw_rest(dc: HDC) {
    let Some((list, tiles, total)) = with(|app| (app.list, app.settings.thumbnails, app.listing.total())) else { return };
    let mut area = EMPTY;
    unsafe { GetClientRect(list, &mut area) };
    if total > 0 {
        if tiles {
            return;
        }
        let mut last = RECT { left: LVIR_BOUNDS as i32, ..EMPTY };
        send(list, LVM_GETITEMRECT, total - 1, &raw mut last as isize);
        area.top = last.bottom;
    } else if !tiles {
        let mut heading = EMPTY;
        unsafe { GetClientRect(send(list, LVM_GETHEADER, 0, 0) as HWND, &mut heading) };
        area.top = heading.bottom;
    }
    if area.top >= area.bottom {
        return;
    }
    with(|app| {
        let canvas = Canvas::new(dc, app);
        canvas.fill(&area, canvas.colors.background);
        if total == 0 && app.listing.answers(app.ask.seq) && app.failure.is_none() {
            let rest = if app.filter.is_some() { " with this filter. Ctrl+0 shows everything." } else { "" };
            let middle = RECT { bottom: area.top + (area.bottom - area.top) / 2, ..area };
            canvas.choose(app.list_font);
            let state = if app.is_partial { "Looking into files…".into() } else { format!("Nothing found{rest}") };
            canvas.line(&state, &middle, canvas.colors.muted, DT_CENTER);
        }
    });
}

pub fn set_up(list: HWND) {
    while send(list, LVM_DELETECOLUMN, 0, 0) != 0 {}
    let Some((columns, tiles, dpi)) = with(|app| (app.columns.clone(), app.settings.thumbnails, app.dpi as i32)) else {
        return;
    };
    for (at, &column) in columns.iter().enumerate() {
        let spec = spec_of(column);
        let title = win::wide(spec.title);
        let mut entry: LVCOLUMNW = unsafe { std::mem::zeroed() };
        entry.mask = LVCF_TEXT | LVCF_WIDTH | LVCF_FMT;
        entry.fmt = if column == Column::Size { LVCFMT_RIGHT } else { LVCFMT_LEFT };
        entry.cx = with(|app| app.width_of(column)).unwrap_or(spec.width) * dpi / 96;
        entry.pszText = title.as_ptr() as *mut _;
        send(list, LVM_INSERTCOLUMNW, at, &raw const entry as isize);
    }
    let blank = |width: i32, height: i32| unsafe { ImageList_Create(width, height, ILC_COLOR32, 0, 1) };
    let line = blank(16 * dpi / 96, ROW * dpi / 96);
    let tile = blank(TILE * dpi / 96, TILE * dpi / 96);
    for (kind, images) in [(LVSIL_SMALL, line), (LVSIL_NORMAL, tile)] {
        let old = send(list, LVM_SETIMAGELIST, kind as usize, images);
        if old != 0 {
            unsafe { ImageList_Destroy(old) };
        }
    }
    let spacing = ((TILE + 20) * dpi / 96) as isize | (((TILE + TILE_TEXT + 18) * dpi / 96) as isize) << 16;
    send(list, LVM_SETVIEW, if tiles { LV_VIEW_ICON } else { LV_VIEW_DETAILS } as usize, 0);
    send(list, LVM_SETICONSPACING, 0, spacing);
}

pub fn stretch(list: HWND) {
    let Some((columns, minimum)) = with(|app| (app.columns.clone(), app.scale(LESS) as isize)) else { return };
    let Some(flexible) = columns.iter().position(|&column| column == Column::Folder).or(Some(0)) else { return };
    let mut client = EMPTY;
    unsafe { GetClientRect(list, &mut client) };
    let others: isize = (0..columns.len())
        .filter(|&column| column != flexible)
        .map(|column| send(list, LVM_GETCOLUMNWIDTH, column, 0))
        .sum();
    let width = (client.right as isize - others).max(minimum);
    if send(list, LVM_GETCOLUMNWIDTH, flexible, 0) != width {
        send(list, LVM_SETCOLUMNWIDTH, flexible, width);
    }
}

pub fn set_state(list: HWND, item: isize, state: u32, mask: u32) {
    let mut change: LVITEMW = unsafe { std::mem::zeroed() };
    change.state = state;
    change.stateMask = mask;
    send(list, LVM_SETITEMSTATE, item as usize, &raw const change as isize);
}

pub fn selected(list: HWND, most: usize) -> Vec<usize> {
    let mut at: isize = -1;
    let next = || {
        at = send(list, LVM_GETNEXTITEM, at as usize, LVNI_SELECTED as isize);
        (at >= 0).then_some(at as usize)
    };
    std::iter::from_fn(next).take(most).collect()
}

pub fn at_point(list: HWND, x: i32, y: i32) -> Option<usize> {
    let mut test: LVHITTESTINFO = unsafe { std::mem::zeroed() };
    test.pt = POINT { x, y };
    let item = send(list, LVM_SUBITEMHITTEST, 0, &raw mut test as isize);
    usize::try_from(item).ok()
}
