use crate::client::{Hit, Results};
use crate::protocol::{DriveChoice, Status};
use crate::search::Usage;
use crate::win::{self, Place};
use serde_json::{Value, json};
use std::fmt::Write;

pub fn size(bytes: u64) -> String {
    let units = ["B", "K", "M", "G", "T"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < units.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 || value >= 100.0 {
        format!("{value:.0}{}", units[unit])
    } else {
        format!("{value:.1}{}", units[unit])
    }
}

pub fn count(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub fn time(unix: u32) -> String {
    if unix == 0 {
        return "-".into();
    }
    let t = win::to_local(unix);
    format!("{:04}-{:02}-{:02} {:02}:{:02}", t.year, t.month, t.day, t.hour, t.minute)
}

fn split(path: &str) -> (&str, &str) {
    match path.rfind('\\') {
        Some(at) if at + 1 < path.len() => path.split_at(at + 1),
        _ => ("", path),
    }
}

fn line(out: &mut String, indent: &str, name: &str, hit: &Hit) {
    let row = &hit.row;
    let slash = if row.dir && !name.ends_with('\\') { "\\" } else { "" };
    let _ = write!(out, "{indent}{name}{slash}");
    let _ = write!(out, "  {}", size(row.size));
    let _ = writeln!(out, "  {}", time(row.mtime));
    for (number, text) in &hit.lines {
        let _ = match number {
            0 => writeln!(out, "{indent}    {text}"),
            _ => writeln!(out, "{indent}    {number}: {text}"),
        };
    }
}

pub fn results(results: &Results) -> String {
    let mut out = String::new();
    let shown = results.hits.len();
    let noun = if results.total == 1 { "match" } else { "matches" };
    let _ = write!(out, "{} {noun}, {:.0} ms", count(results.total as u64), results.ms);
    if shown < results.total {
        if shown == 0 {
            let _ = write!(out, "; offset {} is past the end", results.offset);
        } else {
            let end = results.offset + shown;
            let _ = write!(out, "; showing {}-{end}", results.offset + 1);
            if end < results.total {
                let _ = write!(out, " (offset={end} for more)");
            }
        }
    }
    out.push('\n');
    if let Some(note) = &results.note {
        let _ = writeln!(out, "note: {note}");
    }
    let mut groups: Vec<(&str, Vec<(&str, &Hit)>)> = Vec::new();
    for hit in &results.hits {
        let (folder, name) = split(&hit.row.path);
        match groups.iter_mut().find(|group| group.0 == folder) {
            Some(group) => group.1.push((name, hit)),
            None => groups.push((folder, vec![(name, hit)])),
        }
    }
    for (folder, members) in groups {
        if members.len() == 1 {
            line(&mut out, "", &members[0].1.row.path, members[0].1);
        } else {
            let _ = writeln!(out, "{folder}");
            for (name, hit) in members {
                line(&mut out, "  ", name, hit);
            }
        }
    }
    out
}

pub fn results_json(results: &Results) -> Value {
    let rows: Vec<Value> = results
        .hits
        .iter()
        .map(|hit| {
            let row = &hit.row;
            let mut value = json!({"path": row.path, "size": row.size, "modified": row.mtime, "dir": row.dir});
            if !hit.lines.is_empty() {
                let (about, lines): (Vec<_>, Vec<_>) = hit.lines.iter().partition(|(number, _)| *number == 0);
                if let Some((_, text)) = about.first() {
                    value["about"] = json!(text);
                }
                value["lines"] = lines.iter().map(|(number, text)| json!({"line": number, "text": text})).collect();
            }
            value
        })
        .collect();
    json!({"total": results.total, "ms": results.ms, "note": results.note, "results": rows})
}

pub fn usage(usage: &Usage, note: Option<&str>) -> String {
    let mut out = String::new();
    let scope = usage.path.as_deref().unwrap_or("all indexed drives");
    let _ = writeln!(out, "{scope}: {} in {} files", size(usage.size), count(usage.files));
    if let Some(note) = note {
        let _ = writeln!(out, "note: {note}");
    }
    if !usage.folders.is_empty() {
        out.push_str("folders:\n");
        for row in &usage.folders {
            let share = if usage.size == 0 { 0 } else { (row.size as u128 * 100 / usage.size as u128) as u64 };
            let _ = writeln!(out, "  {:>6} {share:>3}%  {}  ({} files)", size(row.size), row.path, count(row.files));
        }
    }
    if !usage.largest.is_empty() {
        out.push_str("largest files:\n");
        for row in &usage.largest {
            let _ = writeln!(out, "  {:>6}  {}", size(row.size), row.path);
        }
    }
    out
}

pub fn drives(drives: &[DriveChoice]) -> String {
    let line = |drive: &DriveChoice| {
        let state = if drive.on { "on " } else { "off" };
        format!("{}  {state}  {:<8}  {}", drive.root, place(drive.place), drive.label).trim_end().to_string() + "\n"
    };
    drives.iter().map(line).collect()
}

pub fn place(place: Place) -> &'static str {
    match place {
        Place::Internal => "internal",
        Place::External => "external",
        Place::Network => "network",
    }
}

pub fn status(status: &Status) -> String {
    let mut out = format!(
        "trawl {} pid {}{}, up {}s, {} entries\n",
        status.version,
        status.pid,
        if status.elevated { " (elevated)" } else { "" },
        status.uptime,
        count(status.entries)
    );
    for volume in &status.volumes {
        let _ = writeln!(
            out,
            "  {}  {}  {}  {} entries",
            volume.root,
            volume.mode,
            volume.state,
            count(volume.entries)
        );
    }
    let _ = writeln!(
        out,
        "  index file {}, {} changes since it was written",
        size(status.bytes),
        count(status.recent)
    );
    if !status.elevated && status.volumes.iter().any(|v| v.mode == "journal") {
        out.push_str("hint: after `trawl install` NTFS drives are read directly, which is faster and finds every folder\n");
    }
    out
}
