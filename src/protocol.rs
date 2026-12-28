use crate::attr::{DIR, HIDDEN};
pub use crate::search::{Sort, Usage, UsageRow};
use crate::win::Place;
use serde::{Deserialize, Serialize};
use std::io;

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Request {
    Search {
        query: String,
        sort: Sort,
        reverse: bool,
        offset: usize,
        limit: usize,
        #[serde(default)]
        near: bool,
    },
    Open {
        query: String,
        sort: Sort,
        reverse: bool,
        limit: usize,
        #[serde(default)]
        first: Vec<String>,
        #[serde(default)]
        near: bool,
    },
    Rows { handle: u64, offset: usize, limit: usize },
    Wait { changes: u64, ms: u64 },
    Count { queries: Vec<String> },
    Du { path: Option<String>, limit: usize },
    Status,
    Drives,
    Drive { root: String, on: bool },
    Reindex,
    Stop,
}

impl Request {
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        Ok(serde_json::to_vec(self)?)
    }

    pub fn decode(bytes: &[u8]) -> io::Result<Request> {
        Ok(serde_json::from_slice(bytes)?)
    }
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Row {
    pub path: String,
    pub size: u64,
    pub mtime: u32,
    pub ctime: u32,
    pub dir: bool,
    pub hidden: bool,
    #[serde(default)]
    pub attributes: u16,
}

fn take<const N: usize>(bytes: &mut &[u8]) -> io::Result<[u8; N]> {
    let (head, rest) = bytes.split_first_chunk().ok_or(io::ErrorKind::InvalidData)?;
    *bytes = rest;
    Ok(*head)
}

impl Row {
    fn encode_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.size.to_le_bytes());
        out.extend_from_slice(&self.mtime.to_le_bytes());
        out.extend_from_slice(&self.ctime.to_le_bytes());
        out.extend_from_slice(&self.attributes.to_le_bytes());
        out.extend_from_slice(&(self.path.len() as u32).to_le_bytes());
        out.extend_from_slice(self.path.as_bytes());
    }

    fn decode(bytes: &mut &[u8]) -> io::Result<Row> {
        let size = u64::from_le_bytes(take(bytes)?);
        let mtime = u32::from_le_bytes(take(bytes)?);
        let ctime = u32::from_le_bytes(take(bytes)?);
        let attributes = u16::from_le_bytes(take(bytes)?);
        let length = u32::from_le_bytes(take(bytes)?) as usize;
        let (path, rest) = bytes.split_at_checked(length).ok_or(io::ErrorKind::InvalidData)?;
        *bytes = rest;
        let path = std::str::from_utf8(path).map_err(io::Error::other)?.to_string();
        Ok(Row { path, size, mtime, ctime, dir: attributes & DIR != 0, hidden: attributes & HIDDEN != 0, attributes })
    }
}

#[derive(Serialize, Deserialize, Default)]
pub struct Found {
    pub total: usize,
    #[serde(skip)]
    pub rows: Vec<Row>,
    pub ms: f64,
    pub handle: u64,
    pub changes: u64,
    #[serde(default)]
    pub words: Vec<String>,
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instead: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct VolumeStatus {
    pub root: String,
    pub mode: String,
    pub state: String,
    pub entries: u64,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct DriveChoice {
    pub root: String,
    pub label: String,
    pub place: Place,
    pub on: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Status {
    pub version: String,
    pub pid: u32,
    pub elevated: bool,
    pub uptime: u64,
    pub entries: u64,
    pub changes: u64,
    #[serde(default)]
    pub recent: u64,
    #[serde(default)]
    pub bytes: u64,
    pub volumes: Vec<VolumeStatus>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "lowercase")]
pub enum Reply {
    Found(Found),
    Usage { usage: Usage, ms: f64, note: Option<String> },
    Status(Status),
    Drives { drives: Vec<DriveChoice> },
    Changed { changes: u64 },
    Counts { counts: Vec<usize> },
    Ok,
    Error { message: String },
}

impl Reply {
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let mut out = vec![0; 4];
        serde_json::to_writer(&mut out, self)?;
        let length = (out.len() - 4) as u32;
        out[..4].copy_from_slice(&length.to_le_bytes());
        if let Reply::Found(found) = self {
            found.rows.iter().for_each(|row| row.encode_into(&mut out));
        }
        Ok(out)
    }

    pub fn decode(mut bytes: &[u8]) -> io::Result<Reply> {
        let length = u32::from_le_bytes(take(&mut bytes)?) as usize;
        let (json, mut rest) = bytes.split_at_checked(length).ok_or(io::ErrorKind::InvalidData)?;
        let mut reply = serde_json::from_slice(json)?;
        if let Reply::Found(found) = &mut reply {
            while !rest.is_empty() {
                found.rows.push(Row::decode(&mut rest)?);
            }
        }
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_survive_the_way() {
        let row = |path: &str, attributes: u16| Row {
            path: path.into(),
            size: 5 << 33,
            mtime: 7,
            ctime: 8,
            dir: attributes & DIR != 0,
            hidden: attributes & HIDDEN != 0,
            attributes,
        };
        let rows = vec![row(r"C:\Übersicht.txt", HIDDEN), row("", DIR)];
        let found = Found {
            total: 2,
            rows,
            ms: 0.5,
            handle: 1,
            changes: 2,
            words: vec!["ü".into()],
            note: None,
            instead: None,
        };
        let bytes = Reply::Found(found).encode().unwrap();
        let Ok(Reply::Found(back)) = Reply::decode(&bytes) else { panic!("not decoded") };
        let shown: Vec<_> = back.rows.iter().map(|row| (row.path.as_str(), row.size, row.dir, row.hidden)).collect();
        assert_eq!(shown, [(r"C:\Übersicht.txt", 5 << 33, false, true), ("", 5 << 33, true, false)]);
        assert!((0..bytes.len()).all(|end| end == bytes.len() || !matches!(Reply::decode(&bytes[..end]), Ok(Reply::Found(cut)) if cut.rows.len() == 2)));
    }
}
