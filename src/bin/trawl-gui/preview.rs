use crate::App;
use crate::canvas::{Canvas, EMPTY};
use crate::pictures::Bitmap;
use crate::{shell, stage};
use std::collections::HashMap;
use std::io::Read;
use std::os::windows::fs::MetadataExt;
use std::sync::mpsc::Receiver;
use trawl::client::{Client, Hit};
use trawl::content::CLOUD_OR_OFFLINE;
use trawl::document;
use trawl::facts::Facts;
use trawl::format;
use trawl::protocol::{Reply, Request, Usage};
use windows_sys::Win32::Foundation::RECT;
use windows_sys::Win32::Graphics::Gdi::{DT_CENTER, DT_LEFT, DT_RIGHT, HDC, HFONT};
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows_sys::Win32::UI::WindowsAndMessaging::WHEEL_DELTA;
use windows_sys::core::GUID;

const MOST_BYTES: u64 = 512 << 10;
const MOST_LINES: usize = 5_000;
const MOST_CHARS: usize = 400;
const FOLDER_ROWS: usize = 24;
const SEEN_BEST: [&str; 22] = [
    "avif", "bmp", "gif", "heic", "ico", "jfif", "jpeg", "jpg", "pdf", "png", "psd", "svg", "tif", "tiff", "webp", "avi",
    "m4v", "mkv", "mov", "mp4", "webm", "wmv",
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Manner {
    Usual,
    Formatted,
    Plain,
}

pub struct Look {
    pub serial: u64,
    pub hit: Hit,
    pub size: i32,
    pub manner: Manner,
}

pub struct Pages {
    text: String,
    matched: Vec<usize>,
    room: i32,
    lines: Vec<String>,
    numbers: Vec<usize>,
}

impl Pages {
    fn new(text: String, matched: Vec<usize>) -> Pages {
        Pages { text, matched, room: 0, lines: Vec::new(), numbers: Vec::new() }
    }

    fn fit(&mut self, room: i32, measure: impl Fn(&str) -> i32) -> bool {
        let is_first = self.room == 0;
        if self.room == room {
            return false;
        }
        self.room = room;
        self.lines.clear();
        self.numbers.clear();
        let mut known = HashMap::new();
        let mut wide = |c: char| *known.entry(c).or_insert_with(|| measure(c.encode_utf8(&mut [0; 4])));
        let space = wide(' ');
        for (at, paragraph) in self.text.lines().enumerate() {
            if self.lines.len() >= MOST_LINES {
                break;
            }
            let from = self.lines.len();
            let (mut line, mut width) = (String::new(), 0);
            for word in paragraph.split_whitespace() {
                let long: i32 = word.chars().take(MOST_CHARS).map(&mut wide).sum();
                if width > 0 && width + space + long > room {
                    self.lines.push(std::mem::take(&mut line));
                    width = 0;
                }
                if width > 0 {
                    line.push(' ');
                    width += space;
                }
                line.extend(word.chars().take(MOST_CHARS));
                width += long;
            }
            if width > 0 || self.lines.last().is_some_and(|last| !last.is_empty()) {
                self.lines.push(line);
            }
            if self.matched.contains(&(at + 1)) {
                self.numbers.extend(from + 1..=self.lines.len());
            }
        }
        is_first
    }
}

fn first_seen(matched: &[usize]) -> usize {
    matched.first().map_or(0, |line| line.saturating_sub(4))
}

pub enum Body {
    Nothing,
    Text(Vec<String>, Vec<usize>),
    Pages(Pages),
    Folder(Usage),
    Picture(Bitmap),
    Opening(GUID),
    Live,
}

pub struct Seen {
    pub serial: u64,
    pub about: String,
    pub body: Body,
    pub reason: Option<&'static str>,
}

fn is_text(bytes: &[u8]) -> bool {
    let odd = bytes.iter().filter(|&&byte| byte < 0x20 && !matches!(byte, b'\t' | b'\n' | b'\r' | 0x0C | 0x1B)).count();
    odd * 200 <= bytes.len()
}

fn decoded(bytes: &[u8]) -> Option<String> {
    let wide = |read: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = bytes[2..].as_chunks::<2>().0.iter().map(|&pair| read(pair)).collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xFF, 0xFE, ..] => Some(wide(u16::from_le_bytes)),
        [0xFE, 0xFF, ..] => Some(wide(u16::from_be_bytes)),
        _ if !is_text(bytes) => None,
        _ => match std::str::from_utf8(bytes) {
            Ok(text) => Some(text.trim_start_matches('\u{FEFF}').to_string()),
            Err(error) if error.valid_up_to() + 4 > bytes.len() => Some(String::from_utf8_lossy(bytes).into_owned()),
            Err(_) => Some(bytes.iter().map(|&byte| byte as char).collect()),
        },
    }
}

fn is_here(path: &str) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.file_attributes() & CLOUD_OR_OFFLINE == 0)
}

fn text(path: &str) -> Option<Vec<String>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path).ok()?.take(MOST_BYTES).read_to_end(&mut bytes).ok()?;
    let text = decoded(&bytes)?;
    let shown = |line: &str| -> String {
        let mut out = String::new();
        for c in line.chars().take(MOST_CHARS) {
            match c {
                '\t' => out.push_str(&"    "[..4 - out.chars().count() % 4]),
                c if c.is_control() => {}
                c => out.push(c),
            }
        }
        out
    };
    Some(text.lines().take(MOST_LINES).map(shown).collect())
}

fn body(client: &mut Option<Client>, look: &Look) -> Body {
    let row = &look.hit.row;
    if row.dir {
        if client.is_none() {
            *client = Client::running();
        }
        let request = Request::Du { path: Some(row.path.clone()), limit: FOLDER_ROWS };
        return match client.as_mut().map(|client| client.call(&request)) {
            Some(Ok(Reply::Usage { usage, .. })) => Body::Folder(usage),
            Some(Err(_)) => {
                *client = None;
                Body::Nothing
            }
            _ => Body::Nothing,
        };
    }
    let matched: Vec<usize> = look.hit.lines.iter().map(|line| line.0).collect();
    let extension = row.path.rsplit_once('.').map(|(_, extension)| extension.to_lowercase()).unwrap_or_default();
    let is_seen_best = SEEN_BEST.contains(&extension.as_str());
    let picture = |of_content| {
        shell::picture(&row.path, look.size, of_content).map(|bitmap| Body::Picture(Bitmap::new(bitmap)))
    };
    let is_readable = row.size > 0 && is_here(&row.path);
    if document::is_one(&row.path) {
        if is_seen_best && matched.is_empty() && let Some(page) = picture(true) {
            return page;
        }
        if is_readable && let Some(text) = document::text(&row.path).filter(|text| !text.trim().is_empty()) {
            return Body::Pages(Pages::new(text, matched));
        }
    }
    if !is_seen_best && is_readable && let Some(lines) = text(&row.path) {
        return Body::Text(lines, matched);
    }
    picture(false).unwrap_or(Body::Nothing)
}

fn handler(look: &Look) -> Result<Option<GUID>, &'static str> {
    let row = &look.hit.row;
    if look.manner == Manner::Plain || row.dir || row.size == 0 {
        return Ok(None);
    }
    let class = stage::handler_for(&row.path).filter(|_| is_here(&row.path));
    if class.is_none() || look.manner == Manner::Formatted {
        return Ok(class);
    }
    if stage::is_from_internet(&row.path) {
        return Err("This file is from the internet. If you trust it, click here to see it as its program shows it");
    }
    if !look.hit.lines.is_empty() {
        return Err("Show it as its program does");
    }
    Ok(class)
}

pub fn run(looks: Receiver<Look>, post: impl Fn(Seen)) {
    unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
    let mut client = None;
    while let Ok(mut look) = looks.recv() {
        while let Ok(newer) = looks.try_recv() {
            look = newer;
        }
        let row = &look.hit.row;
        let facts = if !row.dir && Facts::are_in(&row.path) { Facts::of(row) } else { None };
        let about = facts.map_or(String::new(), |facts| facts.summary());
        let handler = handler(&look);
        let body = match handler {
            Ok(Some(class)) => Body::Opening(class),
            _ => body(&mut client, &look),
        };
        post(Seen { serial: look.serial, about, body, reason: handler.err() });
    }
}

pub struct Link {
    pub area: RECT,
    pub path: String,
    pub is_folder: bool,
}

pub fn picture_size(app: &App, pane: RECT) -> i32 {
    (pane.right - pane.left - app.scale(32)).min(pane.bottom - pane.top - app.scale(110)).max(app.scale(48))
}

pub struct Preview {
    pub serial: u64,
    pub hit: Option<Hit>,
    pub about: String,
    pub body: Body,
    pub help: bool,
    pub scroll: usize,
    turned: isize,
    pub links: Vec<Link>,
    pub reason: Option<&'static str>,
    pub reason_area: RECT,
    pub room: RECT,
}

impl Preview {
    pub fn new() -> Preview {
        Preview {
            serial: 0,
            hit: None,
            about: String::new(),
            body: Body::Nothing,
            help: false,
            scroll: 0,
            turned: 0,
            links: Vec::new(),
            reason: None,
            reason_area: EMPTY,
            room: EMPTY,
        }
    }

    pub fn arrived(&mut self, seen: Seen) -> bool {
        if seen.serial != self.serial {
            return false;
        }
        self.about = seen.about;
        self.body = seen.body;
        self.reason = seen.reason;
        self.scroll = match &self.body {
            Body::Text(_, matched) => first_seen(matched),
            _ => 0,
        };
        true
    }

    fn lines(&self) -> usize {
        match &self.body {
            _ if self.help => trawl::SPEC.lines().count(),
            Body::Text(lines, _) => lines.len(),
            Body::Pages(pages) => pages.lines.len(),
            _ => 0,
        }
    }

    /// Scrolls three lines for each notch of the wheel. Touchpads and fine wheels report small parts of one.
    pub fn turn(&mut self, by: i16) {
        const NOTCH: isize = WHEEL_DELTA as isize;
        self.turned += by as isize * 3;
        self.scroll = self.scroll.saturating_add_signed(-(self.turned / NOTCH)).min(self.lines().saturating_sub(3));
        self.turned %= NOTCH;
    }
}

pub struct Fonts {
    pub title: HFONT,
    pub normal: HFONT,
    pub code: HFONT,
}

pub fn paint(app: &mut App, dc: HDC, area: RECT) {
    let canvas = Canvas::new(dc, app);
    let colors = canvas.colors;
    let App { preview, pane_fonts: fonts, .. } = app;
    canvas.fill(&area, colors.background);
    canvas.fill(&RECT { right: area.left + canvas.scale(1).max(1), ..area }, colors.border);
    let margin = canvas.scale(16);
    let (left, right) = (area.left + margin, area.right - margin);
    let mut room = RECT { left, top: area.top + canvas.scale(6), right, bottom: area.bottom };
    preview.links.clear();
    preview.reason_area = EMPTY;
    if right <= left {
        return;
    }
    if preview.help {
        let lines: Vec<&str> = trawl::SPEC.lines().collect();
        canvas.choose(fonts.code);
        text_lines(&canvas, &room, preview.scroll, &lines, &[], false);
        return;
    }
    let Some(hit) = &preview.hit else {
        canvas.choose(fonts.normal);
        let line = RECT { bottom: room.top + canvas.scale(24), ..room };
        canvas.line("Select a file to look inside", &line, colors.muted, DT_CENTER);
        return;
    };
    let row = &hit.row;
    let name = row.path.trim_end_matches('\\').rsplit('\\').next().unwrap_or(&row.path);
    canvas.choose(fonts.title);
    canvas.paragraph(name, &mut room, colors.text, canvas.scale(42));
    room.top += canvas.scale(4);
    canvas.choose(fonts.normal);
    let line = canvas.scale(18);
    let modified = format!("{}  ·  modified {}", format::size(row.size), format::time(row.mtime));
    canvas.paragraph(&modified, &mut room, colors.muted, line);
    if row.ctime != 0 {
        canvas.paragraph(&format!("created {}", format::time(row.ctime)), &mut room, colors.muted, line);
    }
    if !preview.about.is_empty() {
        canvas.paragraph(&preview.about, &mut room, colors.text, line * 3);
    }
    if let Some(reason) = preview.reason {
        let top = room.top;
        canvas.paragraph(reason, &mut room, colors.accent, line * 2);
        preview.reason_area = RECT { top, bottom: room.top, ..room };
    }
    room.top += canvas.scale(12);
    room.bottom -= canvas.scale(12);
    preview.room = room;
    match &mut preview.body {
        Body::Nothing | Body::Live => {}
        Body::Opening(_) => canvas.line("Opening…", &RECT { bottom: room.top + line, ..room }, colors.muted, DT_LEFT),
        Body::Pages(pages) => {
            canvas.choose(fonts.normal);
            if pages.fit(room.right - room.left, |text| canvas.size_of(text).cx) {
                preview.scroll = first_seen(&pages.numbers);
            }
            text_lines(&canvas, &room, preview.scroll, &pages.lines, &pages.numbers, false);
        }
        Body::Picture(bitmap) => canvas.picture(bitmap.0, &room, true),
        Body::Text(lines, matched) => {
            canvas.choose(fonts.code);
            text_lines(&canvas, &room, preview.scroll, lines, matched, true);
        }
        Body::Folder(usage) => {
            let line = canvas.scale(26);
            let files = format!("{} files", format::count(usage.files));
            canvas.paragraph(&files, &mut room, colors.muted, line);
            room.top += canvas.scale(6);
            let folders = usage.folders.iter().map(|folder| (&folder.path, folder.size, true));
            let largest = usage.largest.iter().map(|file| (&file.path, file.size, false));
            for (path, size, is_folder) in folders.chain(largest) {
                if room.top + line > room.bottom {
                    break;
                }
                let row = RECT { bottom: room.top + line, ..room };
                let share = if usage.size == 0 { 0.0 } else { (size as f64 / usage.size as f64).min(1.0) };
                let base = RECT { top: row.bottom - canvas.scale(5), bottom: row.bottom - canvas.scale(3), ..row };
                canvas.fill(&base, colors.field);
                let end = base.left + ((base.right - base.left) as f64 * share) as i32;
                canvas.fill(&RECT { right: end, ..base }, if is_folder { colors.accent } else { colors.muted });
                let words = RECT { bottom: base.top, ..row };
                let sizes = format!("{}  {:.0}%", format::size(size), share * 100.0);
                canvas.line(&sizes, &words, colors.muted, DT_RIGHT);
                let name = path.trim_end_matches('\\').rsplit('\\').next().unwrap_or(path);
                canvas.line(name, &RECT { right: words.right - canvas.scale(96), ..words }, colors.text, DT_LEFT);
                preview.links.push(Link { area: row, path: path.clone(), is_folder });
                room.top += line;
            }
        }
    }
}

fn text_lines(
    canvas: &Canvas,
    room: &RECT,
    from: usize,
    lines: &[impl AsRef<str>],
    matched: &[usize],
    has_numbers: bool,
) {
    let size = canvas.size_of("0");
    let height = size.cy + canvas.scale(2);
    let digits = lines.len().max(1).ilog10() as i32 + 1;
    let gutter = if has_numbers { digits * size.cx + canvas.scale(12) } else { 0 };
    let mut top = room.top;
    for (at, line) in lines.iter().enumerate().skip(from) {
        if top + height > room.bottom {
            break;
        }
        let row = RECT { top, bottom: top + height, ..*room };
        if matched.contains(&(at + 1)) {
            canvas.fill(&row, canvas.colors.selected);
        }
        if has_numbers {
            let numbers = RECT { right: room.left + digits * size.cx, ..row };
            canvas.line(&(at + 1).to_string(), &numbers, canvas.colors.muted, DT_RIGHT);
        }
        canvas.line(line.as_ref(), &RECT { left: room.left + gutter, ..row }, canvas.colors.text, DT_LEFT);
        top += height;
    }
}
