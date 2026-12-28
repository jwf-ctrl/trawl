use crate::attr::{self, DIR, EXTRA_LINK};
use crate::base::{Item, Mode, NONE, Raw, RawVolume};
use crate::bytes::{u16_at, u32_at, u64_at};
use crate::index::Meta;
use crate::win;
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{FSCTL_GET_NTFS_FILE_RECORD, FSCTL_GET_NTFS_VOLUME_DATA};

pub const RECORD_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
pub const ROOT_RECORD: u32 = 5;
pub const FIRST_USER_RECORD: u32 = 24;
const CHUNK: u64 = 4 << 20;
const DOS_NAMESPACE: u8 = 2;

const STANDARD_INFORMATION: u32 = 0x10;
const ATTRIBUTE_LIST: u32 = 0x20;
const FILE_NAME: u32 = 0x30;
const DATA: u32 = 0x80;
const END: u32 = 0xFFFF_FFFF;

pub fn apply_fixups(record: &mut [u8]) -> bool {
    if record.len() < 48 || &record[..4] != b"FILE" {
        return false;
    }
    let (Some(offset), Some(count)) = (u16_at(record, 4), u16_at(record, 6)) else { return false };
    let (offset, count) = (offset as usize, count as usize);
    if count == 0 || offset + count * 2 > record.len() || (count - 1) * 512 > record.len() {
        return false;
    }
    let check = [record[offset], record[offset + 1]];
    for sector in 1..count {
        let end = sector * 512;
        if record[end - 2..end] != check {
            return false;
        }
        record[end - 2] = record[offset + 2 * sector];
        record[end - 1] = record[offset + 2 * sector + 1];
    }
    true
}

fn attributes(record: &[u8]) -> impl Iterator<Item = (u32, &[u8])> {
    let used = u32_at(record, 24).map(|used| used as usize).unwrap_or(0).min(record.len());
    let mut at = u16_at(record, 20).map(|first| first as usize).unwrap_or(used);
    std::iter::from_fn(move || {
        let kind = u32_at(record, at)?;
        let length = u32_at(record, at.checked_add(4)?)? as usize;
        if kind == END || length < 24 || length > used || at > used - length {
            return None;
        }
        let slice = &record[at..at + length];
        at += length;
        Some((kind, slice))
    })
}

fn resident(attribute: &[u8]) -> Option<&[u8]> {
    if attribute[8] != 0 {
        return None;
    }
    let length = u32_at(attribute, 16)? as usize;
    let offset = u16_at(attribute, 20)? as usize;
    attribute.get(offset..offset.checked_add(length)?)
}

pub type Run = (Option<u64>, u64);

pub fn decode_runs(bytes: &[u8]) -> Option<Vec<Run>> {
    let (mut at, mut cluster, mut runs) = (0, 0i64, Vec::new());
    while let Some(&header) = bytes.get(at) {
        if header == 0 {
            return Some(runs);
        }
        let (length_size, offset_size) = ((header & 0xF) as usize, (header >> 4) as usize);
        if length_size == 0 || length_size > 8 || offset_size > 8 {
            return None;
        }
        at += 1;
        let fields = bytes.get(at..at + length_size + offset_size)?;
        at += length_size + offset_size;
        let mut length = [0u8; 8];
        length[..length_size].copy_from_slice(&fields[..length_size]);
        let length = u64::from_le_bytes(length);
        if offset_size == 0 {
            runs.push((None, length));
            continue;
        }
        let negative = fields[fields.len() - 1] & 0x80 != 0;
        let mut delta = [if negative { 0xFF } else { 0 }; 8];
        delta[..offset_size].copy_from_slice(&fields[length_size..]);
        cluster = cluster.checked_add(i64::from_le_bytes(delta))?;
        runs.push((Some(u64::try_from(cluster).ok()?), length));
    }
    Some(runs)
}

fn runs_of(attribute: &[u8]) -> Option<(u64, Vec<Run>)> {
    if attribute[8] == 0 {
        return None;
    }
    let first_vcn = u64_at(attribute, 16)?;
    let offset = u16_at(attribute, 32)? as usize;
    Some((first_vcn, decode_runs(attribute.get(offset..)?)?))
}

#[derive(Debug, PartialEq)]
pub struct FileName {
    pub parent: u64,
    pub namespace: u8,
    pub name: String,
}

#[derive(Debug, Default)]
pub struct Record {
    pub base: u64,
    pub dir: bool,
    pub attributes: u32,
    pub mtime: u64,
    pub ctime: u64,
    pub size: Option<u64>,
    pub names: Vec<FileName>,
}

impl Record {
    pub fn meta(&self) -> Meta {
        let dir = if self.dir { DIR } else { 0 };
        Meta {
            size: if self.dir { 0 } else { self.size.unwrap_or(0) },
            mtime: win::filetime_to_unix(self.mtime),
            ctime: win::filetime_to_unix(self.ctime),
            attributes: attr::from_windows(self.attributes) & !DIR | dir,
        }
    }
}

pub fn parse_record(record: &[u8]) -> Option<Record> {
    let flags = u16_at(record, 22)?;
    if record.get(..4)? != b"FILE" || flags & 1 == 0 {
        return None;
    }
    let mut parsed = Record { base: u64_at(record, 32)? & RECORD_MASK, dir: flags & 2 != 0, ..Record::default() };
    for (kind, attribute) in attributes(record) {
        match kind {
            STANDARD_INFORMATION => {
                if let Some(value) = resident(attribute).filter(|value| value.len() >= 36) {
                    parsed.ctime = u64_at(value, 0)?;
                    parsed.mtime = u64_at(value, 8)?;
                    parsed.attributes = u32_at(value, 32)?;
                }
            }
            FILE_NAME => {
                let Some(value) = resident(attribute).filter(|value| value.len() >= 66) else { continue };
                let units = value[64] as usize;
                let Some(raw) = value.get(66..66 + units * 2) else { continue };
                let wide: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)).collect();
                parsed.names.push(FileName {
                    parent: u64_at(value, 0)? & RECORD_MASK,
                    namespace: value[65],
                    name: String::from_utf16_lossy(&wide),
                });
            }
            DATA if attribute[9] == 0 => {
                if attribute[8] == 0 {
                    parsed.size = u32_at(attribute, 16).map(u64::from);
                } else if u64_at(attribute, 16) == Some(0) {
                    parsed.size = u64_at(attribute, 48);
                }
            }
            _ => {}
        }
    }
    parsed.names.retain(|name| name.namespace != DOS_NAMESPACE);
    Some(parsed)
}

fn listed_records(list: &[u8]) -> Vec<(u32, u64, u64)> {
    let mut at = 0;
    let mut found = Vec::new();
    while let (Some(kind), Some(length)) = (u32_at(list, at), u16_at(list, at + 4)) {
        if length < 26 {
            break;
        }
        let (Some(vcn), Some(reference)) = (u64_at(list, at + 8), u64_at(list, at + 16)) else { break };
        found.push((kind, vcn, reference & RECORD_MASK));
        at += length as usize;
    }
    found
}

#[derive(Clone, Copy)]
pub struct Geometry {
    pub sector: u64,
    pub cluster: u64,
    pub record: usize,
    pub start: u64,
    pub valid: u64,
}

pub struct Ntfs {
    file: File,
    geometry: Geometry,
    live: bool,
}

impl Ntfs {
    pub fn open(root: &str) -> io::Result<Ntfs> {
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(format!(r"\\.\{}", root.trim_end_matches('\\')))?;
        let geometry = geometry(file.as_handle())?;
        Ok(Ntfs { live: true, ..Ntfs::over(file, geometry)? })
    }

    pub fn over(file: File, geometry: Geometry) -> io::Result<Ntfs> {
        if geometry.sector == 0 || geometry.cluster == 0 || !(512..=65536).contains(&geometry.record) {
            return Err(io::Error::other("unexpected NTFS geometry"));
        }
        Ok(Ntfs { file, geometry, live: false })
    }

    pub fn handle(&self) -> BorrowedHandle<'_> {
        self.file.as_handle()
    }

    fn read_exact(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        let mut done = 0;
        while done < buffer.len() {
            let read = self.file.seek_read(&mut buffer[done..], offset + done as u64)?;
            if read == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            done += read;
        }
        Ok(())
    }

    fn read_stream(&self, runs: &[Run], offset: u64, length: usize) -> io::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(length);
        let mut start = 0;
        for &(cluster, clusters) in runs {
            let bytes = clusters * self.geometry.cluster;
            let wanted = offset + out.len() as u64;
            if out.len() < length && wanted < start + bytes {
                let into = wanted - start;
                let take = ((bytes - into) as usize).min(length - out.len());
                let align = into % self.geometry.sector;
                let span = (take as u64 + align).div_ceil(self.geometry.sector) * self.geometry.sector;
                let mut buffer = vec![0; span as usize];
                if let Some(cluster) = cluster {
                    self.read_exact(cluster * self.geometry.cluster + into - align, &mut buffer)?;
                }
                if take == length && take == buffer.len() {
                    return Ok(buffer);
                }
                out.extend_from_slice(&buffer[align as usize..align as usize + take]);
            }
            start += bytes;
        }
        if out.len() < length {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(out)
    }

    fn content_of(&self, attribute: &[u8]) -> io::Result<Vec<u8>> {
        if let Some(content) = resident(attribute) {
            return Ok(content.to_vec());
        }
        let (_, runs) = runs_of(attribute).ok_or(io::ErrorKind::InvalidData)?;
        let length = u64_at(attribute, 48).ok_or(io::ErrorKind::InvalidData)?;
        self.read_stream(&runs, 0, length.min(1 << 20) as usize)
    }

    fn layout(&self) -> io::Result<(Vec<Run>, u64)> {
        let now = if self.live { geometry(self.handle())? } else { self.geometry };
        let Geometry { start, valid, .. } = now;
        let size = self.geometry.record;
        let span = (size as u64).div_ceil(self.geometry.cluster).max(1);
        let mut record = self.read_stream(&[(Some(start), span)], 0, size)?;
        let bad = || io::Error::other("cannot read the master file table layout");
        if !apply_fixups(&mut record) {
            return Err(bad());
        }
        let mut runs = Vec::new();
        let mut list = None;
        for (kind, attribute) in attributes(&record) {
            if kind == DATA && attribute[9] == 0 {
                if let Some((0, found)) = runs_of(attribute) {
                    runs = found;
                }
            } else if kind == ATTRIBUTE_LIST {
                list = Some(attribute);
            }
        }
        if runs.is_empty() {
            return Err(bad());
        }
        if let Some(list) = list {
            let mut extents: Vec<(u64, u64)> = listed_records(&self.content_of(list)?)
                .into_iter()
                .filter(|&(kind, vcn, _)| kind == DATA && vcn > 0)
                .map(|(_, vcn, record)| (vcn, record))
                .collect();
            extents.sort_unstable();
            for (vcn, number) in extents {
                let mut extension = self.read_stream(&runs, number * size as u64, size)?;
                if !apply_fixups(&mut extension) {
                    return Err(bad());
                }
                for (kind, attribute) in attributes(&extension) {
                    if kind == DATA
                        && attribute[9] == 0
                        && let Some((first, found)) = runs_of(attribute)
                        && first == vcn
                    {
                        runs.extend(found);
                    }
                }
            }
        }
        Ok((runs, valid / size as u64))
    }

    pub fn scan(&self, root: &str, in_turn: bool, seen: &AtomicU64, is_over: &AtomicBool) -> io::Result<Raw> {
        let (runs, records) = self.layout()?;
        let size = self.geometry.record as u64;
        let step = CHUNK / size;
        let turn = Mutex::new(());
        let parts: io::Result<Vec<(u64, Part)>> = (0..records.div_ceil(step))
            .par_bridge()
            .map(|chunk| {
                let first = chunk * step;
                let count = step.min(records - first);
                let mut bytes = {
                    let _turn = in_turn.then(|| turn.lock());
                    if is_over.load(Ordering::Relaxed) {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    self.read_stream(&runs, first * size, (count * size) as usize)?
                };
                let mut part = Part::default();
                for (at, bytes) in bytes.chunks_exact_mut(size as usize).enumerate() {
                    if apply_fixups(bytes)
                        && let Some(record) = parse_record(bytes)
                    {
                        part.push((first + at as u64) as u32, record);
                    }
                }
                seen.fetch_add(part.raw.items.len() as u64, Ordering::Relaxed);
                Ok((chunk, part))
            })
            .collect();
        let mut parts = parts?;
        parts.sort_unstable_by_key(|part| part.0);
        Ok(join(parts.into_iter().map(|part| part.1).collect(), root))
    }

    pub fn raw_record(&self, number: u32) -> io::Result<Option<Vec<u8>>> {
        let input = (number as i64).to_le_bytes();
        let mut out = vec![0u8; 16 + self.geometry.record];
        control(self.handle(), FSCTL_GET_NTFS_FILE_RECORD, &input, &mut out)?;
        let found = u64_at(&out, 0).unwrap_or(0) & RECORD_MASK;
        let length = (u32_at(&out, 8).unwrap_or(0) as usize).min(self.geometry.record);
        if found != number as u64 {
            return Ok(None);
        }
        Ok(out.get(12..12 + length).map(<[u8]>::to_vec))
    }

    pub fn record(&self, number: u32) -> io::Result<Option<Record>> {
        let Some(bytes) = self.raw_record(number)? else { return Ok(None) };
        let Some(mut record) = parse_record(&bytes) else { return Ok(None) };
        let list = attributes(&bytes).find(|(kind, _)| *kind == ATTRIBUTE_LIST);
        if record.base == 0
            && let Some((_, list)) = list
        {
            let mut extensions: Vec<u64> = listed_records(&self.content_of(list)?)
                .into_iter()
                .filter(|&(kind, _, other)| (kind == FILE_NAME || kind == DATA) && other != number as u64)
                .map(|(_, _, other)| other)
                .collect();
            extensions.sort_unstable();
            extensions.dedup();
            for other in extensions {
                let Some(bytes) = self.raw_record(other as u32)? else { continue };
                if let Some(extension) = parse_record(&bytes)
                    && extension.base == number as u64
                {
                    record.size = record.size.or(extension.size);
                    record.names.extend(extension.names);
                }
            }
        }
        Ok(Some(record))
    }
}

pub fn control(handle: BorrowedHandle<'_>, code: u32, input: &[u8], output: &mut [u8]) -> io::Result<usize> {
    let mut returned = 0;
    let ok = unsafe {
        DeviceIoControl(
            handle.as_raw_handle(),
            code,
            if input.is_empty() { std::ptr::null() } else { input.as_ptr().cast() },
            input.len() as u32,
            output.as_mut_ptr().cast(),
            output.len() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(returned as usize) }
}

fn geometry(handle: BorrowedHandle<'_>) -> io::Result<Geometry> {
    let mut data = [0u8; 96];
    control(handle, FSCTL_GET_NTFS_VOLUME_DATA, &[], &mut data)?;
    let (word, half) = (|at: usize| u64_at(&data, at).unwrap_or(0), |at: usize| u32_at(&data, at).unwrap_or(0));
    Ok(Geometry {
        sector: half(40) as u64,
        cluster: half(44) as u64,
        record: half(48) as usize,
        valid: word(56),
        start: word(64),
    })
}

#[derive(Default)]
pub struct Part {
    raw: Raw,
    firsts: Vec<(u32, u32)>,
    open: Vec<(u32, Record)>,
    extensions: Vec<(u32, Record)>,
}

impl Part {
    pub fn push(&mut self, number: u32, record: Record) {
        if record.base != 0 {
            self.extensions.push((record.base as u32, record));
        } else if number >= FIRST_USER_RECORD {
            if record.names.is_empty() || (record.size.is_none() && !record.dir) {
                self.open.push((number, record));
            } else {
                self.add(number, &record);
            }
        }
    }

    fn add(&mut self, number: u32, record: &Record) {
        let meta = record.meta();
        let mut link = 0;
        for name in &record.names {
            let parent = name.parent as u32;
            if parent < FIRST_USER_RECORD && parent != ROOT_RECORD {
                continue;
            }
            let at = self.raw.push(
                &name.name,
                Item {
                    name_off: 0,
                    name_len: 0,
                    parent,
                    size: meta.size,
                    mtime: meta.mtime,
                    ctime: meta.ctime,
                    record: number,
                    attributes: meta.attributes | link,
                },
            );
            if link == 0 {
                self.firsts.push((number, at));
                link = EXTRA_LINK;
            }
        }
    }
}

pub fn join(parts: Vec<Part>, root: &str) -> Raw {
    let mut extensions: HashMap<u32, Record> = HashMap::new();
    let (mut whole, mut open) = (Part::default(), Vec::new());
    whole.raw.items.reserve(parts.iter().map(|part| part.raw.items.len()).sum::<usize>() + 1);
    whole.raw.names.reserve(parts.iter().map(|part| part.raw.names.len()).sum());
    let top = Item {
        name_off: 0,
        name_len: 0,
        parent: NONE,
        size: 0,
        mtime: 0,
        ctime: 0,
        record: ROOT_RECORD,
        attributes: DIR,
    };
    whole.raw.push(root, top);
    whole.firsts.push((ROOT_RECORD, 0));
    for part in parts {
        let (items, names) = (whole.raw.items.len() as u32, whole.raw.names.len() as u32);
        whole.raw.names.extend_from_slice(&part.raw.names);
        whole.raw.items.extend(part.raw.items.into_iter().map(|item| Item { name_off: item.name_off + names, ..item }));
        whole.firsts.extend(part.firsts.into_iter().map(|(number, at)| (number, at + items)));
        open.extend(part.open);
        for (number, record) in part.extensions {
            let merged = extensions.entry(number).or_default();
            merged.size = merged.size.or(record.size);
            merged.names.extend(record.names);
        }
    }
    let highest = whole.firsts.iter().map(|first| first.0).max().unwrap_or(0) as usize;
    let mut first = vec![NONE; highest.max(open.iter().map(|open| open.0 as usize).max().unwrap_or(0)) + 1];
    whole.firsts.iter().for_each(|&(number, at)| first[number as usize] = at);
    for (number, mut record) in open {
        if let Some(extension) = extensions.remove(&number) {
            record.size = record.size.or(extension.size);
            record.names.extend(extension.names);
        }
        let known = whole.firsts.len();
        whole.add(number, &record);
        whole.firsts[known..].iter().for_each(|&(number, at)| first[number as usize] = at);
    }
    for (number, extension) in extensions {
        let Some(&at) = first.get(number as usize).filter(|&&at| at != NONE) else { continue };
        let item = whole.raw.items[at as usize];
        for name in extension.names {
            let parent = name.parent as u32;
            if parent >= FIRST_USER_RECORD || parent == ROOT_RECORD {
                whole.raw.push(&name.name, Item { parent, attributes: item.attributes | EXTRA_LINK, ..item });
            }
        }
    }
    let mut raw = whole.raw;
    raw.items[1..].iter_mut().for_each(|item| item.parent = first.get(item.parent as usize).copied().unwrap_or(NONE));
    raw.volumes.push(RawVolume { root: 0, mode: Mode::Mft, journal_id: 0, next_usn: 0 });
    raw
}
