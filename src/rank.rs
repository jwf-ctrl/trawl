use crate::attr::{DIR, HIDDEN, SYSTEM};
use memchr::memmem::Finder;

const DEEPER: i32 = 25;
const NOISE: i32 = 800;
const NOISY: i32 = -650;
const NOISE_ANYWHERE: [&str; 13] = [
    "node_modules", ".git", "winsxs", "__pycache__", ".cargo", ".rustup", "appdata", ".cache", ".gradle", ".venv",
    "site-packages", ".vs", ".nuget",
];
const NOISE_AT_ROOT: [&str; 6] =
    ["windows", "$recycle.bin", "system volume information", "programdata", "recovery", "$windows.~bt"];
const PROGRAMS: [&str; 2] = ["program files", "program files (x86)"];
const PERSONAL: [&str; 8] =
    ["desktop", "documents", "downloads", "pictures", "music", "videos", "onedrive", "dropbox"];

const DOCUMENTS: &[u8] = b" pdf doc docx xls xlsx ppt pptx odt ods odp txt md rtf csv lnk exe epub ";
const MEDIA: &[u8] = b" jpg jpeg png gif webp heic svg mp3 flac wav m4a mp4 mkv mov avi zip 7z rar iso psd ";
const DEBRIS: &[u8] =
    b" tmp log etl pdb obj o lib dll sys mui cat manifest dat bin cache map pyc rlib rmeta d nls pf blf mum ";

pub fn folder(above: i16, name: &[u8], depth: u32, home: bool) -> i16 {
    let is = |list: &[&str]| list.iter().any(|known| known.as_bytes() == name);
    let mut score = above as i32 - DEEPER;
    if above as i32 > NOISY && (is(&NOISE_ANYWHERE) || (depth == 1 && is(&NOISE_AT_ROOT))) {
        score -= NOISE;
    }
    if depth == 1 && is(&PROGRAMS) {
        score -= 100;
    }
    if home && is(&PERSONAL) {
        score += 150;
    }
    clamp(score)
}

fn clamp(score: i32) -> i16 {
    score.clamp(-20_000, 20_000) as i16
}

pub fn extension(folded: &[u8]) -> Option<&[u8]> {
    let dot = memchr::memrchr(b'.', folded)?;
    Some(&folded[dot + 1..]).filter(|ext| !ext.is_empty())
}

fn listed(list: &[u8], ext: &[u8]) -> bool {
    list.split(|&b| b == b' ').any(|known| known == ext)
}

pub fn entry(folder: i16, name: &[u8], attributes: u16, mtime: u32, now: u32) -> i16 {
    let mut score = folder as i32 - DEEPER;
    score += match now.saturating_sub(mtime) / 86_400 {
        _ if mtime == 0 => 0,
        0 => 120,
        1..=7 => 90,
        8..=30 => 60,
        31..=365 => 30,
        _ => 0,
    };
    if attributes & (HIDDEN | SYSTEM) != 0 {
        score -= 200;
    }
    if attributes & DIR != 0 {
        score += 50;
    } else if let Some(ext) = extension(name).filter(|ext| ext.len() <= 8) {
        if listed(DOCUMENTS, ext) {
            score += 50;
        } else if listed(MEDIA, ext) {
            score += 25;
        } else if listed(DEBRIS, ext) {
            score -= 60;
        }
    }
    clamp(score - name.len().min(100) as i32)
}

pub const EXACT: i32 = 1000;
pub const STEM: i32 = 900;
pub const PREFIX: i32 = 600;
pub const WORD: i32 = 400;
pub const INSIDE: i32 = 200;

pub fn quality(name: &[u8], finder: &Finder) -> i32 {
    let needle = finder.needle();
    let Some(at) = finder.find(name) else { return 0 };
    if at == 0 {
        if name.len() == needle.len() {
            return EXACT;
        }
        let stem = memchr::memrchr(b'.', name).unwrap_or(name.len());
        return if stem == needle.len() { STEM } else { PREFIX };
    }
    let boundary = |at: usize| name[at - 1] < 0x80 && !name[at - 1].is_ascii_alphanumeric();
    if boundary(at) || finder.find_iter(&name[at..]).any(|next| boundary(at + next)) {
        WORD
    } else {
        INSIDE
    }
}
