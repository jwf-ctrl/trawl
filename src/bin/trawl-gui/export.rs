use crate::worker::Ask;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use trawl::client::Client;
use trawl::protocol::{Request, Row};
use trawl::{attr, format, win};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Controls::Dialogs::{
    GetSaveFileNameW, OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};

const AT_ONCE: usize = 20_000;

pub enum Source {
    Search(Ask),
    Rows(Vec<Row>),
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Table,
    FileList,
    Json,
    Paths,
}

pub fn ask_where(window: HWND) -> Option<String> {
    let kinds = "Table (*.csv)\0*.csv\0Paths (*.txt)\0*.txt\0JSON lines (*.jsonl)\0*.jsonl\0Everything file list (*.efu)\0*.efu\0\0";
    let kinds: Vec<u16> = kinds.encode_utf16().collect();
    let mut path = [0u16; 1024];
    let name = win::wide("files.csv");
    path[..name.len()].copy_from_slice(&name);
    let mut dialog: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    dialog.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    dialog.hwndOwner = window;
    dialog.lpstrFilter = kinds.as_ptr();
    dialog.lpstrFile = path.as_mut_ptr();
    dialog.nMaxFile = path.len() as u32;
    dialog.Flags = OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_HIDEREADONLY | OFN_NOCHANGEDIR;
    let extension = win::wide("csv");
    dialog.lpstrDefExt = extension.as_ptr();
    (unsafe { GetSaveFileNameW(&mut dialog) } != 0).then(|| win::from_wide(&path))
}

fn quoted(text: &str) -> String {
    if text.contains([',', '"', '\n']) { format!("\"{}\"", text.replace('"', "\"\"")) } else { text.to_string() }
}

fn write_row(out: &mut impl Write, kind: Kind, row: &Row) -> io::Result<()> {
    match kind {
        Kind::Paths => writeln!(out, "{}", row.path),
        Kind::Json => {
            serde_json::to_writer(&mut *out, row)?;
            writeln!(out)
        }
        Kind::Table => {
            let (path, letters) = (quoted(&row.path), attr::letters(row.attributes));
            writeln!(out, "{path},{},{},{},{letters}", row.size, format::time(row.mtime), format::time(row.ctime))
        }
        Kind::FileList => {
            let (modified, created) = (win::unix_to_filetime(row.mtime), win::unix_to_filetime(row.ctime));
            let attributes = row.attributes & !attr::EXTRA_LINK;
            writeln!(out, "\"{}\",{},{modified},{created},{attributes}", row.path, row.size)
        }
    }
}

fn write(source: Source, path: &str) -> Result<usize, String> {
    let extension = path.rsplit_once('.').map(|(_, extension)| extension.to_lowercase()).unwrap_or_default();
    let kind = match extension.as_str() {
        "efu" => Kind::FileList,
        "json" | "jsonl" => Kind::Json,
        "txt" => Kind::Paths,
        _ => Kind::Table,
    };
    let failed = |error: io::Error| format!("cannot write {path}: {error}");
    let mut out = BufWriter::new(File::create(path).map_err(failed)?);
    match kind {
        Kind::Table => writeln!(out, "\u{FEFF}Path,Size,Modified,Created,Attributes").map_err(failed)?,
        Kind::FileList => writeln!(out, "Filename,Size,Date Modified,Date Created,Attributes").map_err(failed)?,
        _ => {}
    }
    let mut count = 0;
    let mut put = |rows: Vec<Row>| {
        count += rows.len();
        rows.iter().try_for_each(|row| write_row(&mut out, kind, row)).map_err(failed)
    };
    match source {
        Source::Rows(rows) => put(rows)?,
        Source::Search(ask) => {
            let mut client = Client::connect()?;
            let (query, first) = (ask.text(), ask.first);
            let open = Request::Open { query, sort: ask.sort, reverse: ask.reverse, limit: AT_ONCE, first, near: true };
            let found = client.found(&open)?;
            let (handle, total) = (found.handle, found.total);
            let mut offset = found.rows.len();
            put(found.rows)?;
            while offset < total {
                let found = client.found(&Request::Rows { handle, offset, limit: AT_ONCE })?;
                if found.rows.is_empty() {
                    break;
                }
                offset += found.rows.len();
                put(found.rows)?;
            }
        }
    }
    out.flush().map_err(failed)?;
    Ok(count)
}

pub fn run(source: Source, path: &str) -> String {
    match write(source, path) {
        Ok(count) => format!("{} files written to {path}", format::count(count as u64)),
        Err(message) => message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_of_file_is_written() {
        let row = Row {
            path: r"C:\a, b\c.txt".into(),
            size: 5,
            mtime: 1_700_000_000,
            ctime: 0,
            dir: false,
            hidden: false,
            attributes: 0x20 | attr::EXTRA_LINK,
        };
        let line = |kind| {
            let mut out = Vec::new();
            write_row(&mut out, kind, &row).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert_eq!(line(Kind::Paths), "C:\\a, b\\c.txt\n");
        assert!(line(Kind::Table).starts_with("\"C:\\a, b\\c.txt\",5,2023-11-1"));
        assert_eq!(line(Kind::FileList), "\"C:\\a, b\\c.txt\",5,133444736000000000,0,32\n");
        assert!(serde_json::from_str::<Row>(&line(Kind::Json)).is_ok());
    }
}
