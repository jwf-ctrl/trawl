use crate::attr::{DIR, EXTRA_LINK};
use crate::blob::{Blob, Column, Plain, Sink, bytes_of};
use crate::fold::{collate_into, fold, fold_into};
use crate::grams::{self, GramColumns};
use crate::rank;
use rayon::prelude::*;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::io;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

pub const NONE: u32 = u32::MAX;
const MAGIC: u64 = u64::from_le_bytes(*b"TRAWL\0\0\x06");
const HUGE: u32 = u32::MAX;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Mft,
    Journal,
    Walk,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Filing {
    Size,
    Mtime,
    Dir,
}

#[derive(Clone, Copy)]
pub struct Item {
    pub name_off: u32,
    pub parent: u32,
    pub size: u64,
    pub mtime: u32,
    pub ctime: u32,
    pub record: u32,
    pub name_len: u16,
    pub attributes: u16,
}

#[derive(Clone, Debug)]
pub struct RawVolume {
    pub root: u32,
    pub mode: Mode,
    pub journal_id: u64,
    pub next_usn: i64,
}

#[derive(Default, Clone)]
pub struct Raw {
    pub names: Vec<u8>,
    pub items: Vec<Item>,
    pub volumes: Vec<RawVolume>,
}

impl Raw {
    pub fn push(&mut self, name: &str, item: Item) -> u32 {
        let mut end = name.len().min(u16::MAX as usize);
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        let name_off = self.names.len() as u32;
        self.names.extend_from_slice(&name.as_bytes()[..end]);
        self.items.push(Item { name_off, name_len: end as u16, ..item });
        self.items.len() as u32 - 1
    }

    pub fn name(&self, item: &Item) -> &[u8] {
        &self.names[item.name_off as usize..item.name_off as usize + item.name_len as usize]
    }

    fn text(&self, item: &Item) -> &str {
        std::str::from_utf8(self.name(item)).unwrap_or("?")
    }

    pub fn absorb(&mut self, other: Raw) {
        let (base, name_base) = (self.items.len() as u32, self.names.len() as u32);
        self.names.extend_from_slice(&other.names);
        self.items.extend(other.items.into_iter().map(|mut item| {
            item.name_off += name_base;
            if item.parent != NONE {
                item.parent += base;
            }
            item
        }));
        self.volumes.extend(other.volumes.into_iter().map(|volume| RawVolume { root: volume.root + base, ..volume }));
    }
}

pub fn hash(bytes: &[u8], seed: u64) -> u64 {
    let mut state = seed ^ 0x9E37_79B9_7F4A_7C15 ^ bytes.len() as u64;
    let mut mix = |word: u64| {
        let wide = (state ^ word) as u128 * 0xA076_1D64_78BD_642F_u128;
        state = wide as u64 ^ (wide >> 64) as u64;
    };
    let (words, rest) = bytes.as_chunks::<8>();
    words.iter().for_each(|&word| mix(u64::from_le_bytes(word)));
    let mut last = [0u8; 8];
    last[..rest.len()].copy_from_slice(rest);
    mix(u64::from_le_bytes(last));
    state
}

struct Sorted {
    name_of: Vec<u32>,
    carrier: Vec<u32>,
}

const SHARDS: usize = 64;

fn distinct_names(raw: &Raw, live: &[u32]) -> (Vec<u32>, Vec<u32>) {
    let kind = |item: &Item| (item.attributes & DIR) as u64;
    let hashes: Vec<u64> = live
        .par_iter()
        .map(|&at| {
            let item = &raw.items[at as usize];
            hash(raw.name(item), kind(item))
        })
        .collect();
    let shard_of = |hash: u64| (hash >> 58) as usize;
    let mut starts = [0usize; SHARDS + 1];
    hashes.iter().for_each(|&h| starts[shard_of(h) + 1] += 1);
    for shard in 0..SHARDS {
        starts[shard + 1] += starts[shard];
    }
    let mut fill = starts;
    let mut order = vec![0u32; live.len()];
    for (position, &h) in hashes.iter().enumerate() {
        order[fill[shard_of(h)]] = position as u32;
        fill[shard_of(h)] += 1;
    }
    let first_of: Vec<AtomicU32> = raw.items.iter().map(|_| AtomicU32::new(NONE)).collect();
    let firsts: Vec<Vec<u32>> = (0..SHARDS)
        .into_par_iter()
        .map(|shard| {
            let members = &order[starts[shard]..starts[shard + 1]];
            let mask = (members.len() * 2).next_power_of_two().max(4) - 1;
            let mut table = vec![(0u64, NONE); mask + 1];
            let mut found = Vec::new();
            for &position in members {
                let h = hashes[position as usize];
                let at = live[position as usize];
                let item = &raw.items[at as usize];
                let mut slot = h as usize & mask;
                let first = loop {
                    let (known, holder) = table[slot];
                    if holder == NONE {
                        table[slot] = (h, at);
                        found.push(at);
                        break at;
                    }
                    let other = &raw.items[holder as usize];
                    if known == h && kind(other) == kind(item) && raw.name(other) == raw.name(item) {
                        break holder;
                    }
                    slot = (slot + 1) & mask;
                };
                first_of[at as usize].store(first, Relaxed);
            }
            found
        })
        .collect();
    (first_of.into_iter().map(AtomicU32::into_inner).collect(), firsts.concat())
}

struct Keyed {
    head: u64,
    at: u32,
    length: u16,
    folder: bool,
    carrier: u32,
}

fn sort_names(raw: &Raw, live: &[u32]) -> Sorted {
    let (mut name_of, firsts) = distinct_names(raw, live);
    let keyed: Vec<(Vec<u8>, Vec<Keyed>)> = firsts
        .par_chunks(1 << 14)
        .map(|chunk| {
            let (mut keys, mut list, mut folded) = (Vec::new(), Vec::with_capacity(chunk.len()), Vec::new());
            for &carrier in chunk {
                let item = &raw.items[carrier as usize];
                folded.clear();
                fold_into(raw.text(item), &mut folded);
                let at = keys.len();
                collate_into(&folded, &mut keys);
                let key = &keys[at..];
                let mut head = [0u8; 8];
                let short = key.len().min(8);
                head[..short].copy_from_slice(&key[..short]);
                list.push(Keyed {
                    head: u64::from_be_bytes(head),
                    at: at as u32,
                    length: key.len().min(u16::MAX as usize) as u16,
                    folder: item.attributes & DIR != 0,
                    carrier,
                });
            }
            (keys, list)
        })
        .collect();
    let mut sorted: Vec<(u64, u32, u32)> = Vec::with_capacity(firsts.len());
    for (chunk, (_, list)) in keyed.iter().enumerate() {
        sorted.extend(list.iter().enumerate().map(|(at, k)| (k.head, chunk as u32, at as u32)));
    }
    let find = |chunk: u32, at: u32| {
        let (keys, list) = &keyed[chunk as usize];
        let k = &list[at as usize];
        (&keys[k.at as usize..k.at as usize + k.length as usize], k)
    };
    sorted.par_sort_unstable_by(|a, b| {
        a.0.cmp(&b.0).then_with(|| {
            let ((x_key, x), (y_key, y)) = (find(a.1, a.2), find(b.1, b.2));
            let spelled = |k: &Keyed| raw.name(&raw.items[k.carrier as usize]);
            x_key.cmp(y_key).then_with(|| y.folder.cmp(&x.folder)).then_with(|| spelled(x).cmp(spelled(y)))
        })
    });
    let carrier: Vec<u32> = sorted.par_iter().map(|&(_, chunk, at)| find(chunk, at).1.carrier).collect();
    let mut rank = vec![NONE; raw.items.len()];
    carrier.iter().enumerate().for_each(|(number, &at)| rank[at as usize] = number as u32);
    name_of.par_iter_mut().filter(|name| **name != NONE).for_each(|name| *name = rank[*name as usize]);
    Sorted { name_of, carrier }
}

fn attached(raw: &Raw) -> Vec<u32> {
    #[derive(Clone, Copy, PartialEq)]
    enum Fate {
        Unknown,
        Visiting,
        Kept,
        Dropped,
    }
    let mut fate = vec![Fate::Unknown; raw.items.len()];
    raw.volumes.iter().for_each(|volume| fate[volume.root as usize] = Fate::Kept);
    let mut chain = Vec::new();
    for start in 0..raw.items.len() {
        let mut at = start;
        let verdict = loop {
            match fate[at] {
                Fate::Unknown => {}
                Fate::Kept => break Fate::Kept,
                _ => break Fate::Dropped,
            }
            fate[at] = Fate::Visiting;
            chain.push(at);
            let parent = raw.items[at].parent as usize;
            // Record numbers are used again, so what was a folder a moment ago may be a file.
            if raw.items.get(parent).is_none_or(|parent| parent.attributes & DIR == 0) {
                break Fate::Dropped;
            }
            at = parent;
        };
        chain.drain(..).for_each(|at| fate[at] = verdict);
    }
    (0..raw.items.len() as u32).filter(|&at| fate[at as usize] == Fate::Kept).collect()
}

fn counting_sort(
    items: impl Iterator<Item = u32> + Clone,
    keys: usize,
    key: impl Fn(u32) -> u32,
) -> (Vec<u32>, Vec<u32>) {
    let mut starts = vec![0u32; keys + 1];
    items.clone().for_each(|item| starts[key(item) as usize + 1] += 1);
    for at in 0..keys {
        starts[at + 1] += starts[at];
    }
    let mut fill = starts.clone();
    let mut out = vec![0u32; starts[keys] as usize];
    for item in items {
        let place = &mut fill[key(item) as usize];
        out[*place as usize] = item;
        *place += 1;
    }
    (out, starts)
}

fn by_extension(order: &[u32], ext_of: &[u32], exts: usize) -> (Vec<u32>, Vec<u32>) {
    let files = order.iter().copied().filter(|&id| ext_of[id as usize] != 0);
    counting_sort(files, exts, |id| ext_of[id as usize] - 1)
}

fn order_by(count: usize, keep: impl Fn(u32) -> bool + Sync, key: impl Fn(u32) -> u32 + Sync) -> Vec<u32> {
    let mut keyed: Vec<u64> = (0..count as u32)
        .into_par_iter()
        .filter(|&id| keep(id))
        .map(|id| (key(id) as u64) << 32 | id as u64)
        .collect();
    keyed.par_sort_unstable();
    keyed.into_par_iter().map(|both| both as u32).collect()
}

pub fn score_key(score: i16) -> u32 {
    (i16::MAX as i32 - score as i32) as u32
}

struct Bits {
    words: Vec<u64>,
    before: Vec<u32>,
}

impl Bits {
    fn new(count: usize, set: impl Iterator<Item = u32>) -> Bits {
        let mut words = vec![0u64; count / 64 + 1];
        set.for_each(|at| words[at as usize >> 6] |= 1 << (at & 63));
        let mut total = 0;
        let before = words
            .iter()
            .map(|word| {
                let here = total;
                total += word.count_ones();
                here
            })
            .collect();
        Bits { words, before }
    }
}

#[derive(Clone, Copy)]
#[repr(usize)]
enum At {
    Names,
    NameStarts,
    NameFirst,
    DirNames,
    SharedNames,
    SpecialBits,
    SpecialBefore,
    SpecialStarts,
    SpecialText,
    FirstBits,
    FirstBefore,
    Parent,
    Size,
    Mtime,
    Ctime,
    Attributes,
    Score,
    ByPath,
    BySize,
    ByMtime,
    ByCtime,
    ByScore,
    SharedSizes,
    ByWeight,
    DirEntry,
    DirEnd,
    DirFirst,
    DirSize,
    DirFiles,
    DirScore,
    HugeId,
    HugeSize,
    ExtText,
    ExtStarts,
    ExtFirst,
    ExtNames,
    ExtEntries,
    ExtFiles,
    ExtBySize,
    ExtByMtime,
    ExtByDir,
    GramKeys,
    GramStarts,
    GramNames,
    GramEntries,
    GramData,
    GramTotals,
    RecordOf,
    RecordStarts,
    Records,
    LinkStarts,
    LinkRecord,
    LinkEntry,
    Volumes,
    Count,
}

const SECTIONS: usize = At::Count as usize;
const HEADER: usize = 8 * (3 + SECTIONS * 2);

struct Writer {
    sink: Sink,
    table: [(u64, u64); SECTIONS],
    check: u64,
}

impl Writer {
    fn put<T: Plain>(&mut self, at: At, values: &[T]) -> io::Result<()> {
        let bytes = bytes_of(values);
        self.check = checksum(self.check, bytes);
        self.table[at as usize] = self.sink.section(bytes)?;
        Ok(())
    }
}

fn checksum(state: u64, bytes: &[u8]) -> u64 {
    let parts: Vec<u64> = bytes.par_chunks(1 << 20).map(|piece| hash(piece, 7)).collect();
    parts.iter().fold(hash(&(bytes.len() as u64).to_le_bytes(), state), |all, part| hash(&part.to_le_bytes(), all))
}

#[derive(Clone, Debug)]
pub struct BaseVolume {
    pub root: u32,
    pub mode: Mode,
    pub journal_id: u64,
    pub next_usn: i64,
}

pub struct Base {
    pub count: u32,
    pub name_count: u32,
    pub dir_count: u32,
    pub volumes: Vec<BaseVolume>,
    names: Column<u8>,
    name_starts: Column<u32>,
    pub name_first: Column<u32>,
    pub dir_names: Column<u64>,
    pub shared_names: Column<u64>,
    special_bits: Column<u64>,
    special_before: Column<u32>,
    special_starts: Column<u32>,
    special_text: Column<u8>,
    first_bits: Column<u64>,
    first_before: Column<u32>,
    pub parent: Column<u32>,
    size: Column<u32>,
    pub mtime: Column<u32>,
    pub ctime: Column<u32>,
    pub attributes: Column<u16>,
    pub score: Column<i16>,
    pub by_path: Column<u32>,
    pub by_size: Column<u32>,
    pub by_mtime: Column<u32>,
    pub by_ctime: Column<u32>,
    pub by_score: Column<u32>,
    pub shared_sizes: Column<u64>,
    pub by_weight: Column<u32>,
    pub dir_entry: Column<u32>,
    pub dir_end: Column<u32>,
    pub dir_first: Column<u32>,
    pub dir_size: Column<u64>,
    pub dir_files: Column<u32>,
    pub dir_score: Column<i16>,
    huge_id: Column<u32>,
    huge_size: Column<u64>,
    ext_text: Column<u8>,
    ext_starts: Column<u32>,
    ext_first: Column<u32>,
    pub ext_names: Column<u32>,
    ext_entries: Column<u32>,
    ext_files: Column<u32>,
    ext_by_size: Column<u32>,
    ext_by_mtime: Column<u32>,
    ext_by_dir: Column<u32>,
    pub grams: GramColumns,
    pub record_of: Column<u32>,
    record_starts: Column<u32>,
    records: Column<u32>,
    link_starts: Column<u32>,
    link_record: Column<u32>,
    link_entry: Column<u32>,
    blob: Blob,
}

fn encode_volume(volume: &RawVolume, root: u32) -> [u64; 4] {
    let mode = match volume.mode {
        Mode::Mft => 0,
        Mode::Journal => 1,
        Mode::Walk => 2,
    };
    [root as u64, mode, volume.journal_id, volume.next_usn as u64]
}

fn decode_volume(&[root, mode, journal_id, next_usn]: &[u64; 4]) -> BaseVolume {
    let mode = match mode {
        0 => Mode::Mft,
        1 => Mode::Journal,
        _ => Mode::Walk,
    };
    BaseVolume { root: root as u32, mode, journal_id, next_usn: next_usn as i64 }
}

struct Plan<'a> {
    raw: &'a Raw,
    carrier: Vec<u32>,
    name_first: Vec<u32>,
    order: Vec<u32>,
    dir_of: Vec<u32>,
    dirs: Vec<u32>,
}

impl<'a> Plan<'a> {
    fn new(raw: &'a Raw) -> Plan<'a> {
        let live = attached(raw);
        let Sorted { name_of, carrier } = sort_names(raw, &live);
        let item = |at: u32| &raw.items[at as usize];

        let mut folders: Vec<u32> =
            live.iter().copied().filter(|&at| item(at).attributes & DIR != 0).collect();
        folders.par_sort_unstable_by_key(|&at| {
            ((item(at).parent.wrapping_add(1) as u64) << 32 | name_of[at as usize] as u64, at)
        });
        let mut first_child = vec![NONE; raw.items.len()];
        for (place, &at) in folders.iter().enumerate().rev() {
            if item(at).parent != NONE {
                first_child[item(at).parent as usize] = place as u32;
            }
        }
        let mut dir_of = vec![NONE; raw.items.len()];
        let mut dirs = Vec::with_capacity(folders.len());
        let roots = folders.iter().take_while(|&&at| item(at).parent == NONE).count();
        let mut stack: Vec<u32> = (0..roots as u32).rev().collect();
        while let Some(place) = stack.pop() {
            let at = folders[place as usize];
            dir_of[at as usize] = dirs.len() as u32;
            dirs.push(at);
            let first = first_child[at as usize];
            if first != NONE {
                let from = stack.len();
                let children = folders[first as usize..].iter().take_while(|&&next| item(next).parent == at).count();
                stack.extend(first..first + children as u32);
                stack[from..].reverse();
            }
        }
        let mut plan = Plan { raw, carrier, name_first: Vec::new(), order: Vec::new(), dir_of, dirs };
        let (by_folder, _) = counting_sort(live.iter().copied(), plan.dirs.len() + 1, |at| plan.parent(at).wrapping_add(1));
        (plan.order, plan.name_first) =
            counting_sort(by_folder.iter().copied(), plan.carrier.len(), |at| name_of[at as usize]);
        plan
    }

    fn item(&self, at: u32) -> &'a Item {
        &self.raw.items[at as usize]
    }

    fn is_dir(&self, at: u32) -> bool {
        self.item(at).attributes & DIR != 0
    }

    fn parent(&self, at: u32) -> u32 {
        match self.item(at).parent {
            NONE => NONE,
            parent => self.dir_of[parent as usize],
        }
    }

    fn fold_name(&self, at: u32, out: &mut Vec<u8>) {
        fold_into(self.raw.text(self.item(at)), out);
    }

    fn write_names(&self, out: &mut Writer) -> io::Result<()> {
        let names = self.carrier.len();
        let mut text = Vec::with_capacity(names * 32);
        let mut starts = Vec::with_capacity(names + 1);
        let (mut special, mut special_text, mut special_starts) = (Vec::new(), Vec::new(), vec![0u32]);
        for (number, &at) in self.carrier.iter().enumerate() {
            let name = self.raw.text(self.item(at));
            starts.push(text.len() as u32);
            text.extend_from_slice(name.as_bytes());
            if !name.is_ascii() {
                special.push(number as u32);
                fold_into(name, &mut special_text);
                special_starts.push(special_text.len() as u32);
            }
        }
        starts.push(text.len() as u32);
        let special_bits = Bits::new(names, special.into_iter());
        let dirs = (0..names as u32).filter(|&name| self.is_dir(self.carrier[name as usize]));
        out.put(At::Names, &text)?;
        out.put(At::NameStarts, &starts)?;
        out.put(At::NameFirst, &self.name_first)?;
        out.put(At::DirNames, &Bits::new(names, dirs).words)?;
        out.put(At::SharedNames, &self.shared_names())?;
        out.put(At::SpecialBits, &special_bits.words)?;
        out.put(At::SpecialBefore, &special_bits.before)?;
        out.put(At::SpecialStarts, &special_starts)?;
        out.put(At::SpecialText, &special_text)?;
        let firsts = Bits::new(self.order.len(), self.name_first[..names].iter().copied());
        out.put(At::FirstBits, &firsts.words)?;
        out.put(At::FirstBefore, &firsts.before)
    }

    fn shared_names(&self) -> Vec<u64> {
        let equal = |a: usize, b: usize| {
            let (x, y) = (self.raw.text(self.item(self.carrier[a])), self.raw.text(self.item(self.carrier[b])));
            if x.is_ascii() && y.is_ascii() { x.eq_ignore_ascii_case(y) } else { fold(x) == fold(y) }
        };
        let mut bits = vec![0u64; self.carrier.len() / 64 + 1];
        for name in 0..self.carrier.len() {
            if self.name_first[name + 1] - self.name_first[name] > 1 {
                bits[name >> 6] |= 1 << (name & 63);
            }
            if name > 0 && equal(name - 1, name) {
                bits[(name - 1) >> 6] |= 1 << ((name - 1) & 63);
                bits[name >> 6] |= 1 << (name & 63);
            }
        }
        bits
    }

    fn write_extensions(&self, out: &mut Writer) -> io::Result<Vec<u32>> {
        let mut by_ext: HashMap<Vec<u8>, Vec<u32>> = HashMap::new();
        let mut folded = Vec::new();
        for (number, &at) in self.carrier.iter().enumerate() {
            folded.clear();
            self.fold_name(at, &mut folded);
            let Some(ext) = rank::extension(&folded) else { continue };
            match by_ext.get_mut(ext) {
                Some(list) => list.push(number as u32),
                None => drop(by_ext.insert(ext.to_vec(), vec![number as u32])),
            }
        }
        let mut exts: Vec<(&Vec<u8>, &Vec<u32>)> = by_ext.iter().collect();
        exts.sort_unstable();
        let (mut text, mut starts, mut first) = (Vec::new(), vec![0u32], vec![0u32]);
        let (mut names, mut entries) = (Vec::with_capacity(self.carrier.len()), Vec::new());
        let mut ext_of = vec![0u32; self.order.len()];
        for (ext, list) in exts {
            for &name in list.iter().filter(|&&name| !self.is_dir(self.carrier[name as usize])) {
                let carried = self.name_first[name as usize] as usize..self.name_first[name as usize + 1] as usize;
                ext_of[carried].fill(starts.len() as u32);
            }
            let carried = |&name: &u32| self.name_first[name as usize + 1] - self.name_first[name as usize];
            entries.push(list.iter().map(carried).sum::<u32>());
            text.extend_from_slice(ext);
            starts.push(text.len() as u32);
            names.extend_from_slice(list);
            first.push(names.len() as u32);
        }
        out.put(At::ExtText, &text)?;
        out.put(At::ExtStarts, &starts)?;
        out.put(At::ExtFirst, &first)?;
        out.put(At::ExtNames, &names)?;
        out.put(At::ExtEntries, &entries)?;
        let (_, files) = by_extension(&(0..self.order.len() as u32).collect::<Vec<u32>>(), &ext_of, entries.len());
        out.put(At::ExtFiles, &files)?;
        Ok(ext_of)
    }

    fn write_grams(&self, out: &mut Writer) -> io::Result<()> {
        let built = grams::build(
            self.carrier.len(),
            |number, into| self.fold_name(self.carrier[number as usize], into),
            |number| self.name_first[number as usize + 1] - self.name_first[number as usize],
        );
        out.put(At::GramKeys, &built.keys)?;
        out.put(At::GramStarts, &built.starts)?;
        out.put(At::GramNames, &built.names)?;
        out.put(At::GramEntries, &built.entries)?;
        out.put(At::GramData, &built.data)?;
        out.put(At::GramTotals, &built.totals)
    }

    fn write_entries(&self, out: &mut Writer, ext_of: &[u32], now: u32) -> io::Result<()> {
        let count = self.order.len();
        let exts = ext_of.par_iter().copied().max().unwrap_or(0) as usize;
        let column = |value: &(dyn Fn(u32) -> u32 + Sync)| -> Vec<u32> {
            self.order.par_iter().map(|&at| value(at)).collect()
        };
        let parent = column(&|at| self.parent(at));
        let mtime = column(&|at| self.item(at).mtime);
        let ctime = column(&|at| self.item(at).ctime);
        let size = column(&|at| {
            if self.is_dir(at) { self.dir_of[at as usize] } else { self.item(at).size.min(HUGE as u64) as u32 }
        });
        let attributes: Vec<u16> = self.order.par_iter().map(|&at| self.item(at).attributes).collect();
        let is_file = |id: u32| attributes[id as usize] & DIR == 0;
        let real_size = |id: u32| self.item(self.order[id as usize]).size;
        let huge: Vec<u32> = (0..count as u32).filter(|&id| is_file(id) && size[id as usize] == HUGE).collect();
        out.put(At::Parent, &parent)?;
        out.put(At::Mtime, &mtime)?;
        out.put(At::Ctime, &ctime)?;
        out.put(At::Size, &size)?;
        out.put(At::Attributes, &attributes)?;
        out.put(At::HugeId, &huge)?;
        out.put(At::HugeSize, &huge.iter().map(|&id| real_size(id)).collect::<Vec<u64>>())?;

        let (by_path, starts) =
            counting_sort(0..count as u32, self.dirs.len() + 1, |id| parent[id as usize].wrapping_add(1));
        out.put(At::ByPath, &by_path)?;
        out.put(At::DirFirst, &starts[1..])?;
        out.put(At::ExtByDir, &by_extension(&by_path, ext_of, exts).0)?;
        drop((by_path, starts));
        let dir_score = self.write_folders(out, &parent, &size, &attributes)?;
        let score: Vec<i16> = self
            .order
            .par_iter()
            .enumerate()
            .map_init(Vec::new, |folded, (id, &at)| {
                folded.clear();
                self.fold_name(at, folded);
                let above = dir_score.get(parent[id] as usize).copied().unwrap_or(0);
                rank::entry(above, folded, attributes[id], mtime[id], now)
            })
            .collect();
        out.put(At::Score, &score)?;

        let mut by_size = order_by(count, is_file, |id| size[id as usize]);
        let tail = by_size.partition_point(|&id| size[id as usize] != HUGE);
        by_size[tail..].sort_by_key(|&id| (real_size(id), id));
        out.put(At::BySize, &by_size)?;
        out.put(At::ExtBySize, &by_extension(&by_size, ext_of, exts).0)?;
        let mut shared = vec![0u64; count / 64 + 1];
        for pair in by_size.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            let same = size[a as usize] == size[b as usize];
            if same && (size[a as usize] != HUGE || real_size(a) == real_size(b)) {
                shared[a as usize >> 6] |= 1 << (a & 63);
                shared[b as usize >> 6] |= 1 << (b & 63);
            }
        }
        out.put(At::SharedSizes, &shared)?;
        drop((by_size, shared));
        let by_mtime = order_by(count, |_| true, |id| mtime[id as usize]);
        out.put(At::ByMtime, &by_mtime)?;
        out.put(At::ExtByMtime, &by_extension(&by_mtime, ext_of, exts).0)?;
        drop(by_mtime);
        out.put(At::ByCtime, &order_by(count, |_| true, |id| ctime[id as usize]))?;
        out.put(At::ByScore, &order_by(count, |_| true, |id| score_key(score[id as usize])))?;
        self.write_records(out, |id| if is_file(id) { parent[id as usize] } else { size[id as usize] })
    }

    fn write_folders(&self, out: &mut Writer, parent: &[u32], size: &[u32], attributes: &[u16]) -> io::Result<Vec<i16>> {
        let (count, dirs) = (self.order.len(), self.dirs.len());
        let mut entry = vec![NONE; dirs];
        let (mut total, mut files) = (vec![0u64; dirs], vec![0u32; dirs]);
        for id in 0..count {
            if attributes[id] & DIR != 0 {
                entry[size[id] as usize] = id as u32;
            } else if attributes[id] & EXTRA_LINK == 0 && parent[id] != NONE {
                let dir = parent[id] as usize;
                total[dir] = total[dir].saturating_add(self.item(self.order[id]).size);
                files[dir] += 1;
            }
        }
        let above = |dir: usize| Some(self.parent(self.dirs[dir]) as usize).filter(|&above| above < dirs);
        let mut end: Vec<u32> = (1..=dirs as u32).collect();
        for dir in (0..dirs).rev() {
            if let Some(above) = above(dir) {
                end[above] = end[above].max(end[dir]);
                total[above] = total[above].saturating_add(total[dir]);
                files[above] += files[dir];
            }
        }
        let mut score = vec![0i16; dirs];
        let mut depth = vec![0u32; dirs];
        let mut home = vec![false; dirs];
        let mut folded = Vec::new();
        for dir in 0..dirs {
            let Some(above) = above(dir) else { continue };
            folded.clear();
            self.fold_name(self.dirs[dir], &mut folded);
            depth[dir] = depth[above] + 1;
            home[dir] = depth[dir] == 2 && self.raw.name(self.item(self.dirs[above])).eq_ignore_ascii_case(b"users");
            score[dir] = rank::folder(score[above], &folded, depth[dir], home[above]);
        }
        let mut by_weight: Vec<(u64, u32)> = total.iter().copied().zip(entry.iter().copied()).collect();
        by_weight.par_sort_unstable();
        out.put(At::ByWeight, &by_weight.into_iter().map(|item| item.1).collect::<Vec<u32>>())?;
        out.put(At::DirEntry, &entry)?;
        out.put(At::DirEnd, &end)?;
        out.put(At::DirSize, &total)?;
        out.put(At::DirFiles, &files)?;
        out.put(At::DirScore, &score)?;
        Ok(score)
    }

    fn write_records(&self, out: &mut Writer, dir_near: impl Fn(u32) -> u32) -> io::Result<()> {
        let mut volumes: Vec<(u32, &RawVolume)> =
            self.raw.volumes.iter().map(|volume| (self.dir_of[volume.root as usize], volume)).collect();
        volumes.retain(|volume| volume.0 != NONE);
        volumes.sort_unstable_by_key(|volume| volume.0);
        let mut records: Vec<Vec<u32>> = vec![Vec::new(); volumes.len()];
        let mut links: Vec<Vec<(u32, u32)>> = vec![Vec::new(); volumes.len()];
        for id in 0..self.order.len() as u32 {
            let dir = dir_near(id);
            let volume = volumes.partition_point(|volume| volume.0 <= dir) - 1;
            if volumes[volume].1.mode == Mode::Walk {
                continue;
            }
            let item = self.item(self.order[id as usize]);
            if item.record == NONE {
                continue;
            }
            let (record, held) = (item.record as usize, &mut records[volume]);
            if record >= held.len() {
                held.resize(record + 1, NONE);
            }
            let before = held[record];
            if before == NONE {
                held[record] = id;
            } else if item.attributes & EXTRA_LINK == 0 {
                links[volume].push((item.record, before));
                held[record] = id;
            } else {
                links[volume].push((item.record, id));
            }
        }
        let starts = |lengths: Vec<usize>| {
            let mut starts = vec![0u32];
            lengths.iter().for_each(|&length| starts.push(starts[starts.len() - 1] + length as u32));
            starts
        };
        links.iter_mut().for_each(|links| links.sort_unstable());
        let record_of: Vec<u32> = self.order.par_iter().map(|&at| self.item(at).record).collect();
        out.put(At::RecordOf, &record_of)?;
        out.put(At::RecordStarts, &starts(records.iter().map(Vec::len).collect()))?;
        out.put(At::Records, &records.concat())?;
        out.put(At::LinkStarts, &starts(links.iter().map(Vec::len).collect()))?;
        let (record, entry): (Vec<u32>, Vec<u32>) = links.into_iter().flatten().unzip();
        out.put(At::LinkRecord, &record)?;
        out.put(At::LinkEntry, &entry)?;
        let packed: Vec<u64> = volumes.iter().flat_map(|(root, volume)| encode_volume(volume, *root)).collect();
        out.put(At::Volumes, &packed)
    }
}

impl Base {
    pub fn empty() -> Base {
        match Base::build(&Raw::default(), Sink::Memory(Vec::new()), 0) {
            Ok(base) => base,
            Err(error) => unreachable!("an empty index is always valid: {error}"),
        }
    }

    pub fn build(raw: &Raw, mut sink: Sink, now: u32) -> io::Result<Base> {
        sink.write(&[0; HEADER])?;
        let mut out = Writer { sink, table: [(0, 0); SECTIONS], check: 0 };
        let plan = Plan::new(raw);
        plan.write_names(&mut out)?;
        let ext_of = plan.write_extensions(&mut out)?;
        plan.write_grams(&mut out)?;
        plan.write_entries(&mut out, &ext_of, now)?;
        drop(plan);
        let mut header = vec![MAGIC, out.check];
        out.table.iter().for_each(|&(start, bytes)| header.extend([start, bytes]));
        header.push(hash(bytes_of(&header), 1));
        Base::over(out.sink.finish(bytes_of(&header))?)
    }

    pub fn open(path: &Path) -> io::Result<Base> {
        Base::over(Blob::map(path)?)
    }

    fn over(blob: Blob) -> io::Result<Base> {
        let bad = || io::Error::from(io::ErrorKind::InvalidData);
        let header = header_of(&blob)?;
        let (seal, sealed) = header.split_last().ok_or_else(bad)?;
        if header[0] != MAGIC || *seal != hash(bytes_of(sealed), 1) {
            return Err(bad());
        }
        fn column<T: Plain>(blob: &Blob, at: At) -> io::Result<Column<T>> {
            let (start, bytes) = section(&header_of(blob)?, at as usize);
            blob.column(start, bytes)
        }
        let volumes = column::<u64>(&blob, At::Volumes)?.as_chunks::<4>().0.iter().map(decode_volume).collect();
        let base = Base {
            count: 0,
            name_count: 0,
            dir_count: 0,
            volumes,
            names: column(&blob, At::Names)?,
            name_starts: column(&blob, At::NameStarts)?,
            name_first: column(&blob, At::NameFirst)?,
            dir_names: column(&blob, At::DirNames)?,
            shared_names: column(&blob, At::SharedNames)?,
            special_bits: column(&blob, At::SpecialBits)?,
            special_before: column(&blob, At::SpecialBefore)?,
            special_starts: column(&blob, At::SpecialStarts)?,
            special_text: column(&blob, At::SpecialText)?,
            first_bits: column(&blob, At::FirstBits)?,
            first_before: column(&blob, At::FirstBefore)?,
            parent: column(&blob, At::Parent)?,
            size: column(&blob, At::Size)?,
            mtime: column(&blob, At::Mtime)?,
            ctime: column(&blob, At::Ctime)?,
            attributes: column(&blob, At::Attributes)?,
            score: column(&blob, At::Score)?,
            by_path: column(&blob, At::ByPath)?,
            by_size: column(&blob, At::BySize)?,
            by_mtime: column(&blob, At::ByMtime)?,
            by_ctime: column(&blob, At::ByCtime)?,
            by_score: column(&blob, At::ByScore)?,
            shared_sizes: column(&blob, At::SharedSizes)?,
            by_weight: column(&blob, At::ByWeight)?,
            dir_entry: column(&blob, At::DirEntry)?,
            dir_end: column(&blob, At::DirEnd)?,
            dir_first: column(&blob, At::DirFirst)?,
            dir_size: column(&blob, At::DirSize)?,
            dir_files: column(&blob, At::DirFiles)?,
            dir_score: column(&blob, At::DirScore)?,
            huge_id: column(&blob, At::HugeId)?,
            huge_size: column(&blob, At::HugeSize)?,
            ext_text: column(&blob, At::ExtText)?,
            ext_starts: column(&blob, At::ExtStarts)?,
            ext_first: column(&blob, At::ExtFirst)?,
            ext_names: column(&blob, At::ExtNames)?,
            ext_entries: column(&blob, At::ExtEntries)?,
            ext_files: column(&blob, At::ExtFiles)?,
            ext_by_size: column(&blob, At::ExtBySize)?,
            ext_by_mtime: column(&blob, At::ExtByMtime)?,
            ext_by_dir: column(&blob, At::ExtByDir)?,
            grams: GramColumns {
                keys: column(&blob, At::GramKeys)?,
                starts: column(&blob, At::GramStarts)?,
                names: column(&blob, At::GramNames)?,
                entries: column(&blob, At::GramEntries)?,
                data: column(&blob, At::GramData)?,
                totals: column(&blob, At::GramTotals)?,
            },
            record_of: column(&blob, At::RecordOf)?,
            record_starts: column(&blob, At::RecordStarts)?,
            records: column(&blob, At::Records)?,
            link_starts: column(&blob, At::LinkStarts)?,
            link_record: column(&blob, At::LinkRecord)?,
            link_entry: column(&blob, At::LinkEntry)?,
            blob,
        };
        let (count, names, dirs) = (base.parent.len(), base.name_first.len().saturating_sub(1), base.dir_entry.len());
        let per_entry =
            [&base.mtime, &base.ctime, &base.size, &base.record_of].map(|column| column.len());
        let per_dir = [base.dir_end.len(), base.dir_size.len(), base.dir_files.len(), base.dir_score.len()];
        let sound = per_entry == [count; 4]
            && [base.attributes.len(), base.score.len()] == [count; 2]
            && per_dir == [dirs; 4]
            && [base.by_path.len(), base.by_mtime.len(), base.by_ctime.len(), base.by_score.len()] == [count; 4]
            && [base.name_starts.len(), base.name_first.len()] == [names + 1; 2]
            && [base.special_bits.len(), base.special_before.len(), base.shared_names.len(), base.dir_names.len()]
                == [names / 64 + 1; 4]
            && [base.first_bits.len(), base.first_before.len(), base.shared_sizes.len()] == [count / 64 + 1; 3]
            && base.dir_first.len() == dirs + 1
            && base.by_weight.len() == dirs
            && base.huge_id.len() == base.huge_size.len()
            && base.ext_starts.len() == base.ext_first.len()
            && base.ext_starts.len() == base.ext_entries.len() + 1
            && base.ext_files.len() == base.ext_starts.len()
            && [base.ext_by_size.len(), base.ext_by_mtime.len(), base.ext_by_dir.len()]
                == [base.ext_files.last().map_or(0, |&end| end as usize); 3]
            && base.grams.is_sound()
            && [base.record_starts.len(), base.link_starts.len()] == [base.volumes.len() + 1; 2]
            && base.link_record.len() == base.link_entry.len()
            && count < NONE as usize;
        if !sound {
            return Err(bad());
        }
        Ok(Base { count: count as u32, name_count: names as u32, dir_count: dirs as u32, ..base })
    }

    pub fn verify(&self) -> bool {
        let Ok(header) = header_of(&self.blob) else { return false };
        let mut sections: Vec<(u64, u64)> = (0..SECTIONS).map(|at| section(&header, at)).collect();
        sections.sort_unstable();
        let bytes = self.blob.bytes();
        let sum = sections
            .iter()
            .fold(0, |all, &(start, length)| checksum(all, &bytes[start as usize..(start + length) as usize]));
        sum == header[1]
    }

    pub fn file(&self) -> Option<&Path> {
        self.blob.path.as_deref()
    }

    pub fn bytes(&self) -> usize {
        self.blob.bytes().len()
    }

    #[inline]
    pub fn name_of(&self, id: u32) -> u32 {
        let word = id as usize >> 6;
        let below = u64::MAX >> (63 - (id & 63));
        self.first_before[word] + (self.first_bits[word] & below).count_ones() - 1
    }

    #[inline]
    pub fn entries_of(&self, name: u32) -> Range<u32> {
        self.name_first[name as usize]..self.name_first[name as usize + 1]
    }

    #[inline]
    pub fn spelled(&self, name: u32) -> &[u8] {
        &self.names[self.name_starts[name as usize] as usize..self.name_starts[name as usize + 1] as usize]
    }

    #[inline]
    pub fn place_of(&self, name: u32) -> (&[u8], Range<usize>) {
        (&self.names, self.name_starts[name as usize] as usize..self.name_starts[name as usize + 1] as usize)
    }

    #[inline]
    pub fn prefetch_start(&self, name: u32) {
        fetch(&self.name_starts, name as usize);
    }

    #[inline]
    pub fn prefetch_text(&self, name: u32) {
        fetch(&self.names, self.name_starts[name as usize] as usize);
    }

    #[inline]
    pub fn is_dir_name(&self, name: u32) -> bool {
        self.dir_names[name as usize >> 6] >> (name & 63) & 1 != 0
    }

    #[inline]
    pub fn is_special(&self, name: u32) -> bool {
        self.special_bits[name as usize >> 6] >> (name & 63) & 1 != 0
    }

    #[inline]
    pub fn folded<'a>(&'a self, name: u32, buffer: &'a mut Vec<u8>) -> &'a [u8] {
        if self.is_special(name) {
            let word = name as usize >> 6;
            let below = (1u64 << (name & 63)) - 1;
            let at = (self.special_before[word] + (self.special_bits[word] & below).count_ones()) as usize;
            return &self.special_text[self.special_starts[at] as usize..self.special_starts[at + 1] as usize];
        }
        buffer.clear();
        buffer.extend_from_slice(self.spelled(name));
        buffer.make_ascii_lowercase();
        buffer
    }

    #[inline]
    pub fn is_dir(&self, id: u32) -> bool {
        self.attributes[id as usize] & DIR != 0
    }

    #[inline]
    pub fn dir_of(&self, id: u32) -> u32 {
        self.size[id as usize]
    }

    pub fn fetch_size(&self, id: u32) {
        fetch(&self.size, id as usize);
        fetch(&self.attributes, id as usize);
    }

    #[inline]
    pub fn file_size(&self, id: u32) -> u64 {
        match self.size[id as usize] {
            HUGE => self.huge_id.binary_search(&id).map_or(HUGE as u64, |at| self.huge_size[at]),
            size => size as u64,
        }
    }

    pub fn slot(&self, key: &[u8], folder: bool, spelled: &[u8]) -> u32 {
        let (mut low, mut high) = (0, self.name_count);
        let (mut folded, mut other) = (Vec::new(), Vec::new());
        while low < high {
            let middle = low + (high - low) / 2;
            other.clear();
            collate_into(self.folded(middle, &mut folded), &mut other);
            let order = other
                .as_slice()
                .cmp(key)
                .then_with(|| folder.cmp(&self.is_dir_name(middle)))
                .then_with(|| self.spelled(middle).cmp(spelled));
            if order == Ordering::Less { low = middle + 1 } else { high = middle }
        }
        self.name_first[low as usize]
    }

    pub fn ext_rank(&self, ext: &[u8]) -> u32 {
        let (mut low, mut high) = (0, self.ext_starts.len() - 1);
        while low < high {
            let middle = (low + high) / 2;
            if self.ext_text(middle) < ext { low = middle + 1 } else { high = middle }
        }
        let known = low + 1 < self.ext_starts.len() && self.ext_text(low) == ext;
        low as u32 * 2 + 1 + known as u32
    }

    fn ext_text(&self, at: usize) -> &[u8] {
        &self.ext_text[self.ext_starts[at] as usize..self.ext_starts[at + 1] as usize]
    }

    fn find_extension(&self, ext: &[u8]) -> Option<usize> {
        let count = self.ext_starts.len() - 1;
        let (mut low, mut high) = (0, count);
        while low < high {
            let middle = (low + high) / 2;
            if self.ext_text(middle) < ext { low = middle + 1 } else { high = middle }
        }
        (low < count && self.ext_text(low) == ext).then_some(low)
    }

    pub fn extension(&self, ext: &[u8]) -> (&[u32], usize) {
        self.find_extension(ext).map_or((&[], 0), |at| {
            let names = &self.ext_names[self.ext_first[at] as usize..self.ext_first[at + 1] as usize];
            (names, self.ext_entries[at] as usize)
        })
    }

    pub fn files_with(&self, ext: &[u8], order: Filing) -> &[u32] {
        let list = match order {
            Filing::Size => &self.ext_by_size,
            Filing::Mtime => &self.ext_by_mtime,
            Filing::Dir => &self.ext_by_dir,
        };
        let range = |at: usize| self.ext_files[at] as usize..self.ext_files[at + 1] as usize;
        self.find_extension(ext).map_or(&[], |at| &list[range(at)])
    }

    pub fn name_ext_ranks(&self) -> Vec<u32> {
        let mut ranks = vec![0; self.name_count as usize];
        for (at, range) in self.ext_first.windows(2).enumerate() {
            let names = &self.ext_names[range[0] as usize..range[1] as usize];
            let files = names.iter().filter(|&&name| !self.is_dir_name(name));
            files.for_each(|&name| ranks[name as usize] = at as u32 * 2 + 2);
        }
        ranks
    }

    pub fn inside(&self, dir: u32) -> &[u32] {
        &self.by_path[self.dir_first[dir as usize] as usize..self.dir_first[dir as usize + 1] as usize]
    }

    pub fn volume_of_dir(&self, dir: u32) -> usize {
        self.volumes.partition_point(|volume| volume.root <= dir).saturating_sub(1)
    }

    pub fn records(&self, volume: usize) -> &[u32] {
        &self.records[self.record_starts[volume] as usize..self.record_starts[volume + 1] as usize]
    }

    pub fn links_of(&self, volume: usize, record: u32) -> impl Iterator<Item = u32> {
        let range = self.link_starts[volume] as usize..self.link_starts[volume + 1] as usize;
        let held = &self.link_record[range.clone()];
        let from = range.start + held.partition_point(|&other| other < record);
        let to = range.start + held.partition_point(|&other| other <= record);
        (from..to).map(|at| self.link_entry[at])
    }
}

#[inline]
pub fn fetch<T>(values: &[T], at: usize) {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
        _mm_prefetch::<_MM_HINT_T0>(values.as_ptr().wrapping_add(at).cast());
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (values, at);
}

fn header_of(blob: &Blob) -> io::Result<Column<u64>> {
    blob.column(0, HEADER as u64)
}

fn section(header: &[u64], at: usize) -> (u64, u64) {
    (header[2 + at * 2], header[3 + at * 2])
}
