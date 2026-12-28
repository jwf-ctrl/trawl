use crate::bytes::{u16_at, u32_at, u64_at};
use crate::ntfs::{RECORD_MASK, control};
use std::collections::BTreeMap;
use std::io;
use std::os::windows::io::BorrowedHandle;
use windows_sys::Win32::System::Ioctl::{FSCTL_CREATE_USN_JOURNAL, FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL};

/// `FSCTL_READ_UNPRIVILEGED_USN_JOURNAL`: the same without file names, for everybody.
const READ_UNPRIVILEGED: u32 = 0x0009_03AB;
const CREATE_DELETE_RENAME: u32 = 0x100 | 0x200 | 0x1000 | 0x2000 | 0x10000;
const REPLAY: i64 = 4 << 20;
const BUFFER: usize = 1 << 16;
const SHORTEST_RECORD: u32 = 60;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Rights {
    Full,
    Unprivileged,
}

#[derive(Debug)]
pub struct Journal {
    pub id: u64,
    pub lowest: i64,
    pub next: i64,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Touch {
    pub id: u64,
    pub parent: Option<u64>,
}

pub type Touched = BTreeMap<u32, Touch>;

fn position(bytes: &[u8], at: usize) -> io::Result<i64> {
    u64_at(bytes, at).map(|position| position as i64).ok_or(io::ErrorKind::InvalidData.into())
}

pub fn query(handle: BorrowedHandle<'_>) -> io::Result<Journal> {
    let mut out = [0u8; 80];
    control(handle, FSCTL_QUERY_USN_JOURNAL, &[], &mut out)?;
    Ok(Journal {
        id: position(&out, 0)? as u64,
        lowest: position(&out, 8)?.max(position(&out, 24)?),
        next: position(&out, 16)?,
    })
}

pub fn create(handle: BorrowedHandle<'_>) -> io::Result<()> {
    let sizes = [32u64 << 20, 4 << 20];
    let input: Vec<u8> = sizes.iter().flat_map(|size| size.to_le_bytes()).collect();
    control(handle, FSCTL_CREATE_USN_JOURNAL, &input, &mut []).map(|_| ())
}

pub fn parse(records: &[u8], touched: &mut Touched) {
    let mut rest = records;
    while let Some(length) = u32_at(rest, 0).filter(|&length| length >= SHORTEST_RECORD)
        && let Some((record, after)) = rest.split_at_checked(length as usize)
    {
        rest = after;
        if u16_at(record, 4) == Some(2)
            && let (Some(id), Some(parent), Some(reason)) = (u64_at(record, 8), u64_at(record, 16), u32_at(record, 40))
        {
            // The latest mention counts, because record numbers are used again for new files.
            touched.insert((id & RECORD_MASK) as u32, Touch { id, parent: Some(parent) });
            if reason & CREATE_DELETE_RENAME != 0 {
                let folder = touched.entry((parent & RECORD_MASK) as u32).or_insert(Touch { id: parent, parent: None });
                folder.id = parent;
            }
        }
    }
}

fn request(
    handle: BorrowedHandle<'_>,
    rights: Rights,
    journal: u64,
    from: i64,
    wait: bool,
    out: &mut [u8],
) -> io::Result<usize> {
    let mut input = [0u8; 40];
    input[..8].copy_from_slice(&from.to_le_bytes());
    input[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    input[24..32].copy_from_slice(&(wait as u64).to_le_bytes());
    input[32..40].copy_from_slice(&journal.to_le_bytes());
    let code = if rights == Rights::Full { FSCTL_READ_USN_JOURNAL } else { READ_UNPRIVILEGED };
    control(handle, code, &input, out)
}

/// Windows writes the master file table late, so a scan can miss changes that the journal already holds.
pub fn replay_from(handle: BorrowedHandle<'_>, rights: Rights, journal: &Journal) -> i64 {
    let from = (journal.next.saturating_sub(REPLAY) & !4095).max(journal.lowest);
    let mut out = vec![0u8; BUFFER];
    if request(handle, rights, journal.id, from, false, &mut out).is_ok() { from } else { journal.next }
}

pub fn read(
    handle: BorrowedHandle<'_>,
    rights: Rights,
    journal: u64,
    from: i64,
    touched: &mut Touched,
) -> io::Result<i64> {
    let mut out = vec![0u8; BUFFER];
    let mut start = from;
    for _ in 0..4096 {
        let length = request(handle, rights, journal, start, false, &mut out)?;
        if length < 8 {
            break;
        }
        let next = position(&out, 0)?;
        parse(&out[8..length], touched);
        let done = length == 8 || next == start;
        start = next;
        if done {
            break;
        }
    }
    Ok(start)
}

pub fn wait(handle: BorrowedHandle<'_>, rights: Rights, journal: u64, from: i64) -> io::Result<i64> {
    let mut out = vec![0u8; BUFFER];
    let length = request(handle, rights, journal, from, true, &mut out)?;
    if length < 8 { Ok(from) } else { position(&out, 0) }
}
