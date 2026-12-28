use crate::blob::Column;
use rayon::prelude::*;

pub const EDGE: u8 = 0;

pub type Groups = Vec<(u32, u64)>;

pub fn key3(a: u8, b: u8, c: u8) -> u32 {
    (a as u32) << 16 | (b as u32) << 8 | c as u32
}

fn varint(out: &mut Vec<u8>, mut value: u32) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

const SINGLE: u32 = 0;
const RUN: u32 = 1;
const BYTES: u32 = 2;

fn encode_mask(out: &mut Vec<u8>, gap: u32, mask: u64) {
    let start = mask.trailing_zeros();
    let length = mask.count_ones();
    if length == 1 {
        varint(out, gap << 2 | SINGLE);
        out.push(start as u8);
    } else if mask >> start == u64::MAX >> (64 - length) {
        varint(out, gap << 2 | RUN);
        out.extend_from_slice(&[start as u8, length as u8]);
    } else {
        varint(out, gap << 2 | BYTES);
        let bytes = mask.to_le_bytes();
        let present = (0..8).fold(0u8, |all, i| all | ((bytes[i] != 0) as u8) << i);
        out.push(present);
        out.extend(bytes.iter().filter(|&&byte| byte != 0));
    }
}

#[derive(Clone)]
pub struct Postings<'a> {
    bytes: &'a [u8],
    at: usize,
    group: u32,
}

impl<'a> Postings<'a> {
    pub fn new(bytes: &'a [u8]) -> Postings<'a> {
        Postings { bytes, at: 0, group: u32::MAX }
    }

    #[inline]
    fn byte(&mut self) -> Option<u8> {
        let byte = *self.bytes.get(self.at)?;
        self.at += 1;
        Some(byte)
    }
}

impl Iterator for Postings<'_> {
    type Item = (u32, u64);

    #[inline]
    fn next(&mut self) -> Option<(u32, u64)> {
        let mut head = self.byte()? as u32;
        if head >= 0x80 {
            head &= 0x7F;
            let mut shift = 7;
            loop {
                let next = self.byte()? as u32;
                head |= (next & 0x7F) << shift;
                if next < 0x80 || shift >= 28 {
                    break;
                }
                shift += 7;
            }
        }
        self.group = self.group.wrapping_add((head >> 2) + 1);
        let mask = match head & 3 {
            SINGLE => 1u64 << (self.byte()? & 63),
            RUN => {
                let start = self.byte()? & 63;
                let length = self.byte()?.clamp(1, 64);
                (u64::MAX >> (64 - length)) << start
            }
            _ => {
                let mut present = self.byte()?;
                let mut mask = 0u64;
                while present != 0 {
                    let at = present.trailing_zeros();
                    mask |= (self.byte()? as u64) << (8 * at);
                    present &= present - 1;
                }
                mask
            }
        };
        Some((self.group, mask))
    }
}

pub struct GramColumns {
    pub keys: Column<u32>,
    pub starts: Column<u32>,
    pub names: Column<u32>,
    pub entries: Column<u32>,
    pub data: Column<u8>,
    pub totals: Column<u32>,
}

#[derive(Clone, Copy)]
pub struct List<'a> {
    pub bytes: &'a [u8],
    pub names: u32,
    pub entries: u32,
}

impl GramColumns {
    pub fn is_sound(&self) -> bool {
        let lists = self.keys.len();
        self.starts.len() == lists + 1
            && [self.names.len(), self.entries.len()] == [lists; 2]
            && self.totals.len() == TOTALS
    }

    fn at(&self, slot: usize) -> List<'_> {
        let (from, to) = (self.starts[slot] as usize, self.starts[slot + 1] as usize);
        List { bytes: self.data.get(from..to).unwrap_or_default(), names: self.names[slot], entries: self.entries[slot] }
    }

    pub fn list(&self, key: u32) -> Option<List<'_>> {
        self.keys.binary_search(&key).ok().map(|slot| self.at(slot))
    }

    pub fn starting(&self, a: u8, b: u8) -> impl Iterator<Item = List<'_>> {
        let low = key3(a, b, 0);
        let from = self.keys.partition_point(|&key| key < low);
        let to = self.keys.partition_point(|&key| key <= low | 0xFF);
        (from..to).map(|slot| self.at(slot))
    }

    pub fn total1(&self, a: u8) -> u32 {
        self.totals[a as usize]
    }

    pub fn total2(&self, a: u8, b: u8) -> u32 {
        self.totals[256 + ((a as usize) << 8 | b as usize)]
    }
}

pub fn key1(a: u8) -> u32 {
    key3(EDGE, EDGE, a)
}

#[inline]
pub fn each_gram(folded: &[u8], mut found: impl FnMut(u32)) {
    let Some((&first, rest)) = folded.split_first() else { return };
    found(key1(first));
    let (mut a, mut b) = (EDGE, first);
    for &c in rest {
        found(key3(a, b, c));
        found(key1(c));
        (a, b) = (b, c);
    }
    found(key3(a, b, EDGE));
}

pub struct Built {
    pub keys: Vec<u32>,
    pub starts: Vec<u32>,
    pub names: Vec<u32>,
    pub entries: Vec<u32>,
    pub data: Vec<u8>,
    pub totals: Vec<u32>,
}

const NOWHERE: u32 = u32::MAX;

#[derive(Clone)]
struct Slot {
    first: u32,
    first_mask: u64,
    last: u32,
    group: u32,
    mask: u64,
    names: u32,
    entries: u32,
    data: Vec<u8>,
}

impl Slot {
    const EMPTY: Slot = Slot {
        first: NOWHERE,
        first_mask: 0,
        last: NOWHERE,
        group: NOWHERE,
        mask: 0,
        names: 0,
        entries: 0,
        data: Vec::new(),
    };

    fn flush(&mut self, entries: &impl Fn(u32) -> u32) {
        if self.mask == 0 {
            return;
        }
        self.names += self.mask.count_ones();
        let mut bits = self.mask;
        while bits != 0 {
            self.entries += entries(self.group * 64 + bits.trailing_zeros());
            bits &= bits - 1;
        }
        if self.first == NOWHERE {
            (self.first, self.first_mask) = (self.group, self.mask);
        } else {
            encode_mask(&mut self.data, self.group - self.last - 1, self.mask);
        }
        self.last = self.group;
        self.mask = 0;
    }
}

struct Part {
    slots: Vec<Slot>,
    totals: Vec<u32>,
}

const KEY_WORDS: usize = 1 << 18;
const TOTALS: usize = 256 + 65536;

pub fn build(count: usize, name: impl Fn(u32, &mut Vec<u8>) + Sync, entries: impl Fn(u32) -> u32 + Sync) -> Built {
    let workers = rayon::current_num_threads().clamp(1, 16);
    let step = count.div_ceil(workers).next_multiple_of(64).max(64);
    let ranges: Vec<(u32, u32)> =
        (0..count).step_by(step).map(|from| (from as u32, (from + step).min(count) as u32)).collect();

    let present = ranges
        .par_iter()
        .map(|&(from, to)| {
            let mut bits = vec![0u64; KEY_WORDS];
            let mut text = Vec::new();
            for id in from..to {
                text.clear();
                name(id, &mut text);
                each_gram(&text, |key| bits[key as usize >> 6] |= 1 << (key & 63));
            }
            bits
        })
        .reduce(
            || vec![0u64; KEY_WORDS],
            |mut all, some| {
                all.iter_mut().zip(&some).for_each(|(a, b)| *a |= b);
                all
            },
        );
    let mut before = Vec::with_capacity(KEY_WORDS);
    let mut keys = Vec::new();
    for (word, &bits) in present.iter().enumerate() {
        before.push(keys.len() as u32);
        let mut bits = bits;
        while bits != 0 {
            keys.push((word as u32) << 6 | bits.trailing_zeros());
            bits &= bits - 1;
        }
    }
    let slot_of = |key: u32| {
        let word = key as usize >> 6;
        (before[word] + (present[word] & ((1u64 << (key & 63)) - 1)).count_ones()) as usize
    };

    let parts: Vec<Part> = ranges
        .par_iter()
        .map(|&(from, to)| {
            let mut slots = vec![Slot::EMPTY; keys.len()];
            let mut totals = vec![0u32; TOTALS];
            let mut stamps = vec![NOWHERE; TOTALS];
            let mut text = Vec::new();
            for id in from..to {
                text.clear();
                name(id, &mut text);
                let files = entries(id);
                each_total(&text, |at| {
                    if stamps[at] != id {
                        stamps[at] = id;
                        totals[at] += files;
                    }
                });
                let (group, bit) = (id >> 6, 1u64 << (id & 63));
                each_gram(&text, |key| {
                    let slot = &mut slots[slot_of(key)];
                    if slot.group != group {
                        slot.flush(&entries);
                        slot.group = group;
                    }
                    slot.mask |= bit;
                });
            }
            slots.iter_mut().for_each(|slot| slot.flush(&entries));
            Part { slots, totals }
        })
        .collect();

    let size: usize = parts.iter().flat_map(|part| &part.slots).map(|slot| slot.data.len() + 10).sum();
    let mut built = Built {
        starts: Vec::with_capacity(keys.len() + 1),
        names: Vec::with_capacity(keys.len()),
        entries: Vec::with_capacity(keys.len()),
        data: Vec::with_capacity(size),
        totals: vec![0; TOTALS],
        keys,
    };
    for part in &parts {
        built.totals.iter_mut().zip(&part.totals).for_each(|(all, some)| *all += some);
    }
    for at in 0..built.keys.len() {
        built.starts.push(built.data.len() as u32);
        let mut last = NOWHERE;
        let (mut names, mut entries) = (0, 0);
        for slot in parts.iter().map(|part| &part.slots[at]).filter(|slot| slot.first != NOWHERE) {
            encode_mask(&mut built.data, slot.first.wrapping_sub(last) - 1, slot.first_mask);
            built.data.extend_from_slice(&slot.data);
            last = slot.last;
            names += slot.names;
            entries += slot.entries;
        }
        built.names.push(names);
        built.entries.push(entries);
    }
    built.starts.push(built.data.len() as u32);
    built
}

#[inline]
pub fn each_total(folded: &[u8], mut found: impl FnMut(usize)) {
    folded.iter().for_each(|&a| found(a as usize));
    folded.windows(2).for_each(|pair| found(256 + ((pair[0] as usize) << 8 | pair[1] as usize)));
}
