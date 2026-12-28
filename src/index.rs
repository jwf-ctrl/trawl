use crate::attr::{DIR, EXTRA_LINK};
use crate::base::{Base, Filing, Item, Raw, RawVolume, score_key};
use crate::fold::{collate, fold, fold_into};
use crate::grams;
use crate::rank;
use crate::win;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

pub use crate::base::{Mode, NONE};

const MAX_DEPTH: usize = 512;
const USUAL_PATH: usize = 1 << 10;
const LONGEST_PATH: usize = MOST_PATH_UNITS * UTF8_BYTES_PER_UNIT;
const MOST_PATH_UNITS: usize = 1 << 15;
const UTF8_BYTES_PER_UNIT: usize = 3;

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Meta {
    pub size: u64,
    pub mtime: u32,
    pub ctime: u32,
    pub attributes: u16,
}

impl Meta {
    pub fn is_dir(&self) -> bool {
        self.attributes & DIR != 0
    }
}

#[derive(Clone, Debug)]
pub struct Volume {
    pub root: u32,
    pub mode: Mode,
    pub journal_id: u64,
    pub next_usn: i64,
}

#[derive(Clone, Copy)]
struct Patch {
    meta: Meta,
    score: i16,
}

struct Added {
    name_at: u32,
    name_len: u16,
    folded_len: u16,
    folded_at: u32,
    parent: u32,
    dir: u32,
    slot: u32,
    rank: u32,
    key_at: u32,
    key_len: u16,
    record: u32,
    meta: Meta,
    score: i16,
    live: bool,
}

struct AddedDir {
    entry: u32,
    parent: u32,
    size: u64,
    files: u32,
    score: i16,
}

#[derive(Default)]
pub struct Ordered {
    list: Vec<(u64, u32)>,
    adds: Vec<(u64, u32)>,
    drops: Vec<(u64, u32)>,
}

impl Ordered {
    fn settle(&mut self) {
        if self.adds.is_empty() && self.drops.is_empty() {
            return;
        }
        self.adds.sort_unstable();
        self.drops.sort_unstable();
        let mut out = Vec::with_capacity(self.list.len() + self.adds.len());
        let (mut old, mut new) = (self.list.iter().copied().peekable(), self.adds.iter().copied().peekable());
        let mut drops = self.drops.iter().copied().peekable();
        while let Some(next) = match (old.peek(), new.peek()) {
            (Some(a), Some(b)) => if a <= b { old.next() } else { new.next() },
            (Some(_), None) => old.next(),
            (None, _) => new.next(),
        } {
            if drops.peek() == Some(&next) {
                drops.next();
            } else {
                out.push(next);
            }
        }
        self.list = out;
        self.adds.clear();
        self.drops.clear();
    }

    pub fn between(&self, low: u64, high: u64) -> &[(u64, u32)] {
        let from = self.list.partition_point(|item| item.0 < low);
        let to = self.list.partition_point(|item| item.0 <= high);
        self.list.get(from..to).unwrap_or_default()
    }

    pub fn all(&self) -> &[(u64, u32)] {
        &self.list
    }
}

#[derive(Default)]
pub struct Shift {
    pub left: Ordered,
    pub came: Ordered,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Key {
    Size,
    Modified,
    Created,
    Score,
}

const KEYS: [Key; 4] = [Key::Size, Key::Modified, Key::Created, Key::Score];

#[derive(Default)]
struct Bitmap(Vec<u64>);

impl Bitmap {
    fn new(count: u32) -> Bitmap {
        Bitmap(vec![0; count as usize / 64 + 1])
    }

    #[inline]
    fn has(&self, at: u32) -> bool {
        self.0[at as usize >> 6] >> (at & 63) & 1 != 0
    }

    fn set(&mut self, at: u32) {
        self.0[at as usize >> 6] |= 1 << (at & 63);
    }

    fn count(&self, from: u32, to: u32) -> u32 {
        if from >= to {
            return 0;
        }
        let (first, last) = (from as usize >> 6, (to - 1) as usize >> 6);
        let head = u64::MAX << (from & 63);
        let tail = u64::MAX >> (63 - ((to - 1) & 63));
        if first == last {
            return (self.0[first] & head & tail).count_ones();
        }
        let middle: u32 = self.0[first + 1..last].iter().map(|word| word.count_ones()).sum();
        (self.0[first] & head).count_ones() + middle + (self.0[last] & tail).count_ones()
    }
}

#[derive(Default)]
pub struct Cache {
    pub depths: OnceLock<Vec<u16>>,
    pub empty_dirs: OnceLock<Vec<u32>>,
    pub ext_ranks: OnceLock<Vec<u32>>,
}

pub struct Index {
    pub base: Base,
    pub cache: Cache,
    gone: Bitmap,
    gone_count: u32,
    moved: Bitmap,
    has_moved: bool,
    patches: HashMap<u32, Patch>,
    added: Vec<Added>,
    added_live: u32,
    names: Vec<u8>,
    folded: Vec<u8>,
    keys: Vec<u8>,
    by_name: Vec<u32>,
    unsorted: Vec<u32>,
    dirs: Vec<AddedDir>,
    dirs_live: u32,
    children: HashMap<u32, Vec<u32>>,
    dir_change: HashMap<u32, (i64, i64)>,
    shifts: [Shift; 4],
    left_folder: Ordered,
    totals: Vec<i32>,
    triples: HashMap<u32, i32>,
    exts: HashMap<Vec<u8>, i32>,
    records: HashMap<(u32, u32), Vec<u32>>,
    pub volumes: Vec<Volume>,
    pub generation: u64,
    pub changes: u64,
    now: u32,
}

impl Default for Index {
    fn default() -> Self {
        Index::over(Base::empty())
    }
}

pub fn same_name(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        return a.eq_ignore_ascii_case(b);
    }
    a.chars().flat_map(char::to_lowercase).eq(b.chars().flat_map(char::to_lowercase))
}

pub fn compare_names(a: &str, b: &str) -> Ordering {
    collate(&fold(a)).cmp(&collate(&fold(b))).then_with(|| a.cmp(b))
}

impl Index {
    pub fn over(base: Base) -> Index {
        let volumes = base
            .volumes
            .iter()
            .map(|v| Volume { root: v.root, mode: v.mode, journal_id: v.journal_id, next_usn: v.next_usn })
            .collect();
        Index {
            gone: Bitmap::new(base.count),
            moved: Bitmap::new(base.count),
            has_moved: false,
            dirs_live: base.dir_count,
            base,
            cache: Cache::default(),
            gone_count: 0,
            patches: HashMap::new(),
            added: Vec::new(),
            added_live: 0,
            names: Vec::new(),
            folded: vec![grams::EDGE],
            keys: Vec::new(),
            by_name: Vec::new(),
            unsorted: Vec::new(),
            dirs: Vec::new(),
            children: HashMap::new(),
            dir_change: HashMap::new(),
            shifts: Default::default(),
            left_folder: Ordered::default(),
            totals: vec![0; 256 + 65536],
            triples: HashMap::new(),
            exts: HashMap::new(),
            records: HashMap::new(),
            volumes,
            generation: 0,
            changes: 0,
            now: win::now(),
        }
    }

    pub fn len(&self) -> usize {
        (self.base.count - self.gone_count + self.added_live) as usize
    }

    pub fn dir_total(&self) -> usize {
        self.dirs_live as usize
    }

    pub fn overlay(&self) -> usize {
        self.added.len() + self.patches.len() + self.gone_count as usize
    }

    #[inline]
    fn plus(&self, id: u32) -> Option<&Added> {
        id.checked_sub(self.base.count).map(|at| &self.added[at as usize])
    }

    pub fn is_live(&self, id: u32) -> bool {
        match self.plus(id) {
            Some(added) => added.live,
            None => !self.gone.has(id),
        }
    }

    #[inline]
    pub fn is_gone(&self, id: u32) -> bool {
        self.gone_count != 0 && self.gone.has(id)
    }

    #[inline]
    pub fn is_moved(&self, id: u32) -> bool {
        self.has_moved && self.moved.has(id)
    }

    pub fn gone_between(&self, from: u32, to: u32) -> u32 {
        if self.gone_count == 0 { 0 } else { self.gone.count(from, to) }
    }

    pub fn shift(&self, key: Key) -> &Shift {
        &self.shifts[key as usize]
    }

    pub fn gone_inside(&self, from: u32, to: u32) -> usize {
        if from >= to { 0 } else { self.left_folder.between(from as u64, to as u64 - 1).len() }
    }

    pub fn gone_ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.left_folder.all().iter().map(|gone| gone.1)
    }

    pub fn added_ids(&self) -> impl Iterator<Item = u32> + '_ {
        let count = self.base.count;
        self.added.iter().enumerate().filter(|(_, added)| added.live).map(move |(at, _)| count + at as u32)
    }

    pub fn added_count(&self) -> usize {
        self.added_live as usize
    }

    pub fn added_text(&self) -> &[u8] {
        &self.folded
    }

    pub fn added_at(&self, place: usize) -> u32 {
        self.base.count + self.added.partition_point(|added| added.folded_at as usize <= place) as u32 - 1
    }

    pub fn added_by_name(&self) -> &[u32] {
        &self.by_name
    }

    pub fn slot(&self, id: u32) -> u32 {
        self.plus(id).map_or(id, |added| added.slot)
    }

    #[inline]
    pub fn name_key(&self, id: u32) -> u64 {
        match self.plus(id) {
            Some(added) => (added.slot as u64) << 32 | added.rank as u64,
            None => (id as u64) << 32 | u32::MAX as u64,
        }
    }

    #[inline]
    pub fn value(&self, key: Key, id: u32) -> Option<u64> {
        match key {
            Key::Size => (!self.is_dir(id)).then(|| self.size(id)),
            Key::Modified => Some(self.mtime(id) as u64),
            Key::Created => Some(self.ctime(id) as u64),
            Key::Score => Some(score_key(self.score(id)) as u64),
        }
    }

    pub fn held_order(&self, key: Key) -> &[u32] {
        match key {
            Key::Size => &self.base.by_size,
            Key::Modified => &self.base.by_mtime,
            Key::Created => &self.base.by_ctime,
            Key::Score => &self.base.by_score,
        }
    }

    #[inline]
    pub fn held_value(&self, key: Key, id: u32) -> u64 {
        match key {
            Key::Size => self.base.file_size(id),
            Key::Modified => self.base.mtime[id as usize] as u64,
            Key::Created => self.base.ctime[id as usize] as u64,
            Key::Score => score_key(self.base.score[id as usize]) as u64,
        }
    }

    pub fn spelled(&self, id: u32) -> &[u8] {
        match self.plus(id) {
            Some(added) => &self.names[added.name_at as usize..added.name_at as usize + added.name_len as usize],
            None => self.base.spelled(self.base.name_of(id)),
        }
    }

    pub fn name(&self, id: u32) -> &str {
        std::str::from_utf8(self.spelled(id)).unwrap_or("?")
    }

    pub fn folded<'a>(&'a self, id: u32, buffer: &'a mut Vec<u8>) -> &'a [u8] {
        match self.plus(id) {
            Some(added) => {
                &self.folded[added.folded_at as usize..added.folded_at as usize + added.folded_len as usize]
            }
            None => self.base.folded(self.base.name_of(id), buffer),
        }
    }

    #[inline]
    fn patch(&self, id: u32) -> Option<&Patch> {
        if self.is_moved(id) { self.patches.get(&id) } else { None }
    }

    #[inline]
    pub fn attributes(&self, id: u32) -> u16 {
        match self.plus(id) {
            Some(added) => added.meta.attributes,
            None => self.patch(id).map_or_else(|| self.base.attributes[id as usize], |patch| patch.meta.attributes),
        }
    }

    pub fn is_dir(&self, id: u32) -> bool {
        self.attributes(id) & DIR != 0
    }

    #[inline]
    pub fn mtime(&self, id: u32) -> u32 {
        match self.plus(id) {
            Some(added) => added.meta.mtime,
            None => self.patch(id).map_or_else(|| self.base.mtime[id as usize], |patch| patch.meta.mtime),
        }
    }

    #[inline]
    pub fn ctime(&self, id: u32) -> u32 {
        match self.plus(id) {
            Some(added) => added.meta.ctime,
            None => self.patch(id).map_or_else(|| self.base.ctime[id as usize], |patch| patch.meta.ctime),
        }
    }

    #[inline]
    pub fn score(&self, id: u32) -> i16 {
        match self.plus(id) {
            Some(added) => added.score,
            None => self.patch(id).map_or_else(|| self.base.score[id as usize], |patch| patch.score),
        }
    }

    #[inline]
    pub fn size(&self, id: u32) -> u64 {
        if self.is_dir(id) {
            return self.dir_size(self.dir_of(id));
        }
        match self.plus(id) {
            Some(added) => added.meta.size,
            None => self.patch(id).map_or_else(|| self.base.file_size(id), |patch| patch.meta.size),
        }
    }

    pub fn meta(&self, id: u32) -> Meta {
        let attributes = self.attributes(id);
        let size = if attributes & DIR != 0 { 0 } else { self.size(id) };
        Meta { size, mtime: self.mtime(id), ctime: self.ctime(id), attributes }
    }

    pub fn dir_of(&self, id: u32) -> u32 {
        self.plus(id).map_or_else(|| self.base.dir_of(id), |added| added.dir)
    }

    #[inline]
    pub fn is_resized(&self, dir: u32) -> bool {
        !self.dir_change.is_empty() && self.dir_change.contains_key(&dir)
    }

    pub fn resized_dirs(&self) -> impl Iterator<Item = u32> + '_ {
        let held = self.dir_change.keys().copied().filter(|&dir| self.is_live(self.dir_entry(dir)));
        let fresh = self.dirs.iter().enumerate().filter(|(_, dir)| self.is_live(dir.entry));
        held.chain(fresh.map(|(at, _)| self.base.dir_count + at as u32))
    }

    pub fn ext_rank(&self, id: u32) -> u32 {
        let base = &self.base;
        if id >= base.count {
            let mut buffer = Vec::new();
            let ext = rank::extension(self.folded(id, &mut buffer)).filter(|_| !self.is_dir(id));
            return ext.map_or(0, |ext| base.ext_rank(ext));
        }
        let ranks = self.cache.ext_ranks.get_or_init(|| base.name_ext_ranks());
        ranks[base.name_of(id) as usize]
    }

    pub fn added_dirs(&self) -> u32 {
        self.dirs.len() as u32
    }

    pub fn grown_dirs(&self) -> impl Iterator<Item = u32> + '_ {
        self.children.iter().filter(|(_, list)| !list.is_empty()).map(|(&dir, _)| dir)
    }

    pub fn shrunk_dirs(&self) -> impl Iterator<Item = u32> + '_ {
        self.left_folder.all().iter().map(|gone| gone.0 as u32).filter(|&dir| dir != NONE)
    }

    fn plus_dir(&self, dir: u32) -> Option<&AddedDir> {
        dir.checked_sub(self.base.dir_count).map(|at| &self.dirs[at as usize])
    }

    pub fn dir_entry(&self, dir: u32) -> u32 {
        self.plus_dir(dir).map_or_else(|| self.base.dir_entry[dir as usize], |added| added.entry)
    }

    pub fn dir_parent(&self, dir: u32) -> u32 {
        self.plus_dir(dir)
            .map_or_else(|| self.base.parent[self.base.dir_entry[dir as usize] as usize], |added| added.parent)
    }

    pub fn dir_size(&self, dir: u32) -> u64 {
        match self.plus_dir(dir) {
            Some(added) => added.size,
            None => {
                let change = if self.dir_change.is_empty() { None } else { self.dir_change.get(&dir) };
                self.base.dir_size[dir as usize].saturating_add_signed(change.map_or(0, |change| change.0))
            }
        }
    }

    pub fn dir_files(&self, dir: u32) -> u64 {
        match self.plus_dir(dir) {
            Some(added) => added.files as u64,
            None => {
                let change = self.dir_change.get(&dir).map_or(0, |change| change.1);
                (self.base.dir_files[dir as usize] as u64).saturating_add_signed(change)
            }
        }
    }

    fn dir_score(&self, dir: u32) -> i16 {
        self.plus_dir(dir).map_or_else(|| self.base.dir_score[dir as usize], |added| added.score)
    }

    #[inline]
    pub fn parent(&self, id: u32) -> u32 {
        self.plus(id).map_or_else(|| self.base.parent[id as usize], |added| added.parent)
    }

    pub fn inside(&self, dir: u32) -> impl Iterator<Item = u32> + '_ {
        let held: &[u32] = if dir < self.base.dir_count { self.base.inside(dir) } else { &[] };
        let more = self.children.get(&dir).map(Vec::as_slice).unwrap_or_default();
        held.iter().copied().filter(|&id| !self.gone.has(id)).chain(more.iter().copied())
    }

    pub fn child_named(&self, dir: u32, name: &str) -> Option<u32> {
        if let Some(more) = self.children.get(&dir)
            && let Some(&found) = more.iter().find(|&&id| same_name(self.name(id), name))
        {
            return Some(found);
        }
        if dir >= self.base.dir_count {
            return None;
        }
        self.held_children(dir, &fold(name)).find(|&id| same_name(self.name(id), name))
    }

    pub fn children_named(&self, dir: u32, folded: &[u8]) -> Vec<u32> {
        let mut found = Vec::new();
        if dir < self.base.dir_count {
            found.extend(self.held_children(dir, folded));
        }
        let more = self.children.get(&dir).map(Vec::as_slice).unwrap_or_default();
        found.extend(more.iter().filter(|&&id| self.folded(id, &mut Vec::new()) == folded));
        found
    }

    pub fn held_children<'a>(&'a self, dir: u32, folded: &'a [u8]) -> impl Iterator<Item = u32> + 'a {
        let held = self.base.inside(dir);
        let first = self.base.slot(&collate(folded), true, b"");
        held[held.partition_point(|&id| id < first)..]
            .iter()
            .copied()
            .take_while(move |&id| self.base.folded(self.base.name_of(id), &mut Vec::new()) == folded)
            .filter(|&id| !self.gone.has(id))
    }

    pub fn path_into(&self, id: u32, out: &mut String) {
        let mut near = [0; USUAL_PATH];
        let mut far = Vec::new();
        let start = self.path_backwards(id, &mut near).or_else(|| {
            far.resize(LONGEST_PATH, 0);
            self.path_backwards(id, &mut far)
        });
        let text = if far.is_empty() { &near[..] } else { &far[..] };
        out.clear();
        out.push_str(start.and_then(|start| std::str::from_utf8(&text[start..]).ok()).unwrap_or("?"));
    }

    fn path_backwards(&self, id: u32, buffer: &mut [u8]) -> Option<usize> {
        let mut at = buffer.len();
        let mut put = |text: &[u8]| {
            at = at.checked_sub(text.len())?;
            buffer[at..at + text.len()].copy_from_slice(text);
            Some(at)
        };
        let (name, mut dir) = (self.spelled(id), self.parent(id));
        if dir == NONE && name.ends_with(b":") {
            put(b"\\")?;
        }
        let mut start = put(name)?;
        while dir != NONE {
            let name = self.spelled(self.dir_entry(dir));
            if !name.ends_with(b"\\") {
                put(b"\\")?;
            }
            start = put(name)?;
            dir = self.dir_parent(dir);
        }
        Some(start)
    }

    pub fn path(&self, id: u32) -> String {
        let mut out = String::new();
        self.path_into(id, &mut out);
        out
    }

    pub fn depth(&self, id: u32) -> u64 {
        let depths = self.cache.depths.get_or_init(|| {
            let mut depths = vec![0u16; self.base.dir_count as usize];
            for dir in 0..self.base.dir_count {
                let above = self.base.parent[self.base.dir_entry[dir as usize] as usize];
                if above != NONE {
                    depths[dir as usize] = depths[above as usize].saturating_add(1);
                }
            }
            depths
        });
        let (mut dir, mut steps) = (self.parent(id), 0);
        while dir != NONE && steps < MAX_DEPTH as u64 {
            steps += 1;
            if let Some(&depth) = depths.get(dir as usize) {
                return steps + depth as u64;
            }
            dir = self.dir_parent(dir);
        }
        steps
    }

    pub fn dir_within(&self, dir: u32, ancestor: u32) -> bool {
        let mut at = dir;
        for _ in 0..MAX_DEPTH {
            if at == ancestor {
                return true;
            }
            if at == NONE {
                return false;
            }
            if at < self.base.dir_count {
                return ancestor < at && at < self.base.dir_end[ancestor as usize];
            }
            at = self.dir_parent(at);
        }
        false
    }

    fn volume_of_dir(&self, dir: u32) -> usize {
        let mut at = dir;
        while at != NONE && at >= self.base.dir_count {
            at = self.dir_parent(at);
        }
        self.base.volume_of_dir(at)
    }

    pub fn root_name(&self, volume: usize) -> &str {
        self.name(self.dir_entry(self.volumes[volume].root))
    }

    pub fn volume_of(&self, root: &str) -> Option<usize> {
        (0..self.volumes.len()).find(|&at| same_name(self.root_name(at), root))
    }

    pub fn volume_entries(&self, volume: usize) -> usize {
        let root = self.volumes[volume].root;
        let end = self.base.dir_end[root as usize];
        let held = self.base.dir_first[end as usize] - self.base.dir_first[root as usize];
        let added = self.added_ids().filter(|&id| self.volume_of_dir(self.parent(id)) == volume).count();
        held as usize - self.gone_inside(root, end) + added + 1
    }

    pub fn resolve(&self, path: &str) -> Option<u32> {
        let path = path.replace('/', "\\");
        let path = path.trim_end_matches('\\');
        let (volume, length) = (0..self.volumes.len())
            .filter_map(|volume| {
                let root = self.root_name(volume);
                let head = path.get(..root.len())?;
                let whole = path.len() == root.len() || path.as_bytes()[root.len()] == b'\\';
                (whole && same_name(head, root)).then_some((volume, root.len()))
            })
            .max_by_key(|found| found.1)?;
        let mut at = self.dir_entry(self.volumes[volume].root);
        for part in path[length..].split('\\').filter(|part| !part.is_empty()) {
            if !self.is_dir(at) {
                return None;
            }
            at = self.child_named(self.dir_of(at), part)?;
        }
        Some(at)
    }

    pub fn total(&self, literal: &[u8]) -> Option<usize> {
        let grams = &self.base.grams;
        let (held, change) = match *literal {
            [a] => (grams.total1(a), self.totals[a as usize]),
            [a, b] => (grams.total2(a, b), self.totals[256 + ((a as usize) << 8 | b as usize)]),
            [a, b, c] => {
                let key = grams::key3(a, b, c);
                (grams.list(key).map_or(0, |list| list.entries), self.triples.get(&key).copied().unwrap_or(0))
            }
            _ => return None,
        };
        Some((held as i64 + change as i64).max(0) as usize)
    }

    pub fn files_with(&self, ext: &[u8]) -> usize {
        let held = self.base.files_with(ext, Filing::Size).len() as i64;
        (held + self.exts.get(ext).copied().unwrap_or(0) as i64).max(0) as usize
    }

    fn count_name(&mut self, folded: &[u8], is_dir: bool, step: i32) {
        if let Some(ext) = rank::extension(folded).filter(|_| !is_dir) {
            *self.exts.entry(ext.to_vec()).or_default() += step;
        }
        let mut keys = Vec::with_capacity(folded.len() * 2);
        grams::each_total(folded, |at| keys.push(at as u32));
        keys.sort_unstable();
        keys.dedup();
        keys.iter().for_each(|&at| self.totals[at as usize] += step);
        keys.clear();
        grams::each_gram(folded, |key| keys.push(key));
        keys.sort_unstable();
        keys.dedup();
        keys.iter().for_each(|&key| *self.triples.entry(key).or_default() += step);
    }

    fn count_size(&mut self, dir: u32, size: i64, files: i64) {
        if size == 0 && files == 0 {
            return;
        }
        let mut at = dir;
        for _ in 0..MAX_DEPTH {
            if at == NONE {
                break;
            }
            if at < self.base.dir_count {
                let change = self.dir_change.entry(at).or_default();
                *change = (change.0 + size, change.1 + files);
            } else {
                let added = &mut self.dirs[(at - self.base.dir_count) as usize];
                added.size = added.size.saturating_add_signed(size);
                added.files = (added.files as i64 + files).max(0) as u32;
            }
            at = self.dir_parent(at);
        }
    }

    fn key_values(meta: &Meta, score: i16) -> [Option<u64>; 4] {
        let size = (!meta.is_dir()).then_some(meta.size);
        [size, Some(meta.mtime as u64), Some(meta.ctime as u64), Some(score_key(score) as u64)]
    }

    fn enter(&mut self, id: u32, meta: &Meta, score: i16) {
        for (key, value) in KEYS.into_iter().zip(Self::key_values(meta, score)) {
            self.shifts[key as usize].came.adds.extend(value.map(|value| (value, id)));
        }
    }

    fn leave(&mut self, id: u32, meta: &Meta, score: i16) {
        for (key, value) in KEYS.into_iter().zip(Self::key_values(meta, score)) {
            self.shifts[key as usize].came.drops.extend(value.map(|value| (value, id)));
        }
    }

    fn uproot(&mut self, id: u32) {
        let meta = self.meta(id);
        let values = Self::key_values(&meta, self.base.score[id as usize]);
        for (key, value) in KEYS.into_iter().zip(values) {
            self.shifts[key as usize].left.adds.extend(value.map(|value| (value, id)));
        }
        self.moved.set(id);
        self.has_moved = true;
    }

    pub fn add(&mut self, parent: u32, name: &str, meta: Meta, record: u32) -> u32 {
        let id = self.base.count + self.added.len() as u32;
        let mut end = name.len().min(u16::MAX as usize);
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        let name = &name[..end];
        let folded = fold(name);
        let score = rank::entry(self.dir_score(parent), &folded, meta.attributes, meta.mtime, self.now);
        let key = collate(&folded);
        let slot = self.base.slot(&key, meta.is_dir(), name.as_bytes());
        let mut dir = NONE;
        if meta.is_dir() {
            dir = self.base.dir_count + self.dirs.len() as u32;
            let depth = self.depth(self.dir_entry(parent)) as u32 + 1;
            let home = depth == 3
                && same_name(self.name(self.dir_entry(self.dir_parent(parent))), "users");
            let score = rank::folder(self.dir_score(parent), &folded, depth, home);
            self.dirs.push(AddedDir { entry: id, parent, size: 0, files: 0, score });
            self.dirs_live += 1;
        }
        self.added.push(Added {
            name_at: self.names.len() as u32,
            name_len: name.len() as u16,
            folded_at: self.folded.len() as u32,
            folded_len: folded.len() as u16,
            parent,
            dir,
            slot,
            rank: 0,
            key_at: self.keys.len() as u32,
            key_len: key.len() as u16,
            record,
            meta,
            score,
            live: true,
        });
        self.names.extend_from_slice(name.as_bytes());
        self.folded.extend_from_slice(&folded);
        self.folded.push(grams::EDGE);
        self.keys.extend_from_slice(&key);
        self.unsorted.push(id);
        self.children.entry(parent).or_default().push(id);
        self.added_live += 1;
        self.enter(id, &meta, score);
        self.count_name(&folded, meta.is_dir(), 1);
        if meta.attributes & (DIR | EXTRA_LINK) == 0 {
            self.count_size(parent, meta.size as i64, 1);
        }
        self.changes += 1;
        id
    }

    pub fn set_meta(&mut self, id: u32, meta: Meta) {
        let before = self.meta(id);
        let meta = Meta { size: if before.is_dir() { 0 } else { meta.size }, ..meta };
        if before == meta || before.is_dir() != meta.is_dir() || !self.is_live(id) {
            return;
        }
        let mut folded = Vec::new();
        fold_into(self.name(id), &mut folded);
        let parent = self.parent(id);
        let above = if parent == NONE { 0 } else { self.dir_score(parent) };
        let old_score = self.score(id);
        let score = rank::entry(above, &folded, meta.attributes, meta.mtime, self.now);
        let counted = |meta: &Meta| {
            if meta.attributes & (DIR | EXTRA_LINK) == 0 { (meta.size as i64, 1) } else { (0, 0) }
        };
        let (old, new) = (counted(&before), counted(&meta));
        self.count_size(parent, new.0 - old.0, new.1 - old.1);
        if id >= self.base.count {
            self.leave(id, &before, old_score);
            let added = &mut self.added[(id - self.base.count) as usize];
            (added.meta, added.score) = (meta, score);
        } else {
            if self.patches.contains_key(&id) {
                self.leave(id, &before, old_score);
            } else {
                self.uproot(id);
            }
            self.patches.insert(id, Patch { meta, score });
        }
        self.enter(id, &meta, score);
        self.changes += 1;
    }

    pub fn remove(&mut self, id: u32) {
        let mut queue = vec![id];
        while let Some(id) = queue.pop() {
            if !self.is_live(id) {
                continue;
            }
            if self.is_dir(id) {
                queue.extend(self.inside(self.dir_of(id)));
            }
            self.strike(id);
        }
    }

    fn strike(&mut self, id: u32) {
        let (meta, score, parent) = (self.meta(id), self.score(id), self.parent(id));
        let folded = self.folded(id, &mut Vec::new()).to_vec();
        if id >= self.base.count {
            self.leave(id, &meta, score);
            self.added[(id - self.base.count) as usize].live = false;
            self.added_live -= 1;
            if let Some(list) = self.children.get_mut(&parent) {
                list.retain(|&child| child != id);
            }
        } else {
            if self.patches.remove(&id).is_some() {
                self.leave(id, &meta, score);
            } else {
                self.uproot(id);
            }
            self.gone.set(id);
            self.gone_count += 1;
            self.left_folder.adds.push((parent as u64, id));
        }
        if meta.is_dir() {
            self.dirs_live -= 1;
        }
        self.count_name(&folded, meta.is_dir(), -1);
        if meta.attributes & (DIR | EXTRA_LINK) == 0 {
            self.count_size(parent, -(meta.size as i64), -1);
        }
        self.changes += 1;
    }

    pub fn move_to(&mut self, id: u32, parent: u32, name: &str) -> u32 {
        if self.parent(id) == parent && self.name(id) == name {
            return id;
        }
        if self.is_dir(id) && self.dir_within(parent, self.dir_of(id)) {
            return id;
        }
        let volume = self.volume_of_dir(self.parent(id)) as u32;
        let mut moved = Vec::new();
        let mut queue = vec![(id, parent, name.to_string())];
        let mut result = id;
        while let Some((old, parent, name)) = queue.pop() {
            let new = self.add(parent, &name, self.meta(old), self.record(old));
            if old == id {
                result = new;
            }
            if self.is_dir(old) {
                let dir = self.dir_of(new);
                let inside: Vec<u32> = self.inside(self.dir_of(old)).collect();
                queue.extend(inside.into_iter().map(|child| (child, dir, self.name(child).to_string())));
            }
            moved.push((old, new));
        }
        self.renumber(volume, &moved);
        moved.iter().for_each(|&(old, _)| {
            if self.is_live(old) {
                self.strike(old);
            }
        });
        result
    }

    pub fn record(&self, id: u32) -> u32 {
        self.plus(id).map_or_else(|| self.base.record_of[id as usize], |added| added.record)
    }

    fn renumber(&mut self, volume: u32, moved: &[(u32, u32)]) {
        let new_id: HashMap<u32, u32> = moved.iter().copied().collect();
        let mut touched: Vec<u32> = moved.iter().map(|&(old, _)| self.record(old)).collect();
        touched.retain(|&record| record != NONE);
        touched.sort_unstable();
        touched.dedup();
        for record in touched {
            let mut ids = self.records_of(volume as usize, record);
            ids.iter_mut().for_each(|id| *id = new_id.get(id).copied().unwrap_or(*id));
            self.assign(volume as usize, record, ids);
        }
    }

    pub fn records_of(&self, volume: usize, record: u32) -> Vec<u32> {
        let mut found = match self.records.get(&(volume as u32, record)) {
            Some(list) => list.clone(),
            None => {
                let first = self.base.records(volume).get(record as usize).copied().filter(|&id| id != NONE);
                first.into_iter().chain(self.base.links_of(volume, record)).collect()
            }
        };
        found.retain(|&id| self.is_live(id));
        found
    }

    pub fn knows_record(&self, volume: usize, record: u32) -> bool {
        match self.records.get(&(volume as u32, record)) {
            Some(list) => list.iter().any(|&id| self.is_live(id)),
            None => self.base.records(volume).get(record as usize).is_some_and(|&id| id != NONE && self.is_live(id)),
        }
    }

    pub fn assign(&mut self, volume: usize, record: u32, ids: Vec<u32>) {
        self.records.insert((volume as u32, record), ids);
    }

    pub fn settle(&mut self) {
        for shift in &mut self.shifts {
            shift.left.settle();
            shift.came.settle();
        }
        self.left_folder.settle();
        self.sort_added();
        self.now = win::now();
    }

    fn sort_added(&mut self) {
        let mut fresh = std::mem::take(&mut self.unsorted);
        let mut held = std::mem::take(&mut self.by_name);
        fresh.retain(|&id| self.is_live(id));
        held.retain(|&id| self.is_live(id));
        fresh.sort_unstable_by(|&a, &b| self.compare_added(a, b));
        let mut all = Vec::with_capacity(held.len() + fresh.len());
        let mut from = 0;
        for id in fresh {
            let to = from + held[from..].partition_point(|&other| self.compare_added(other, id) == Ordering::Less);
            all.extend_from_slice(&held[from..to]);
            all.push(id);
            from = to;
        }
        all.extend_from_slice(&held[from..]);
        for (rank, &id) in all.iter().enumerate() {
            self.added[(id - self.base.count) as usize].rank = rank as u32;
        }
        self.by_name = all;
    }

    fn compare_added(&self, a: u32, b: u32) -> Ordering {
        let added = |id: u32| &self.added[(id - self.base.count) as usize];
        let key = |added: &Added| &self.keys[added.key_at as usize..added.key_at as usize + added.key_len as usize];
        let (x, y) = (added(a), added(b));
        x.slot
            .cmp(&y.slot)
            .then_with(|| key(x).cmp(key(y)))
            .then_with(|| y.meta.is_dir().cmp(&x.meta.is_dir()))
            .then_with(|| self.spelled(a).cmp(self.spelled(b)))
            .then_with(|| self.compare_dirs(x.parent, y.parent))
            .then(a.cmp(&b))
    }

    pub fn to_raw(&self, keep: impl Fn(&str) -> bool) -> Raw {
        let kept: Vec<usize> = (0..self.volumes.len()).filter(|&at| keep(self.root_name(at))).collect();
        let mut raw = Raw::default();
        let mut dir_item = vec![NONE; self.base.dir_count as usize + self.dirs.len()];
        let wanted = |dir: u32| kept.contains(&self.volume_of_dir(dir));
        let mut last_name = NONE;
        let mut name_at = 0;
        for id in (0..self.base.count).filter(|&id| !self.gone.has(id)) {
            let parent = self.base.parent[id as usize];
            let near = if parent == NONE { self.base.dir_of(id) } else { parent };
            if !wanted(near) {
                continue;
            }
            let name = self.base.name_of(id);
            let spelled = self.base.spelled(name);
            if name != last_name {
                name_at = raw.names.len() as u32;
                raw.names.extend_from_slice(spelled);
                last_name = name;
            }
            if self.base.is_dir(id) {
                dir_item[self.base.dir_of(id) as usize] = raw.items.len() as u32;
            }
            raw.items.push(self.item(id, name_at, spelled.len()));
        }
        for id in self.added_ids().filter(|&id| wanted(self.parent(id))) {
            let spelled = self.spelled(id);
            let name_at = raw.names.len() as u32;
            raw.names.extend_from_slice(spelled);
            if self.is_dir(id) {
                dir_item[self.dir_of(id) as usize] = raw.items.len() as u32;
            }
            raw.items.push(self.item(id, name_at, spelled.len()));
        }
        let roots: HashSet<u32> = kept.iter().map(|&at| dir_item[self.volumes[at].root as usize]).collect();
        for (at, item) in raw.items.iter_mut().enumerate() {
            item.parent = if roots.contains(&(at as u32)) { NONE } else { dir_item[item.parent as usize] };
        }
        raw.volumes = kept
            .iter()
            .map(|&at| {
                let volume = &self.volumes[at];
                RawVolume {
                    root: dir_item[volume.root as usize],
                    mode: volume.mode,
                    journal_id: volume.journal_id,
                    next_usn: volume.next_usn,
                }
            })
            .collect();
        raw
    }

    fn item(&self, id: u32, name_off: u32, name_len: usize) -> Item {
        let meta = self.meta(id);
        Item {
            name_off,
            name_len: name_len as u16,
            parent: self.parent(id),
            size: meta.size,
            mtime: meta.mtime,
            ctime: meta.ctime,
            record: self.record(id),
            attributes: meta.attributes,
        }
    }

    fn compare_dirs(&self, a: u32, b: u32) -> Ordering {
        if a == b || a == NONE || b == NONE {
            return (a != NONE).cmp(&(b != NONE));
        }
        if a < self.base.dir_count && b < self.base.dir_count {
            return a.cmp(&b);
        }
        let chain = |dir: u32| {
            let mut chain = vec![dir];
            while chain.len() < MAX_DEPTH {
                match self.dir_parent(chain[chain.len() - 1]) {
                    NONE => break,
                    above => chain.push(above),
                }
            }
            chain.reverse();
            chain
        };
        let (x, y) = (chain(a), chain(b));
        let same = x.iter().zip(&y).take_while(|(a, b)| a == b).count();
        match (x.get(same), y.get(same)) {
            (Some(&p), Some(&q)) if p < self.base.dir_count && q < self.base.dir_count => p.cmp(&q),
            (Some(&p), Some(&q)) => {
                compare_names(self.name(self.dir_entry(p)), self.name(self.dir_entry(q))).then(p.cmp(&q))
            }
            (p, q) => p.is_some().cmp(&q.is_some()),
        }
    }

    pub fn compare_by_path(&self, a: u32, b: u32) -> Ordering {
        self.compare_dirs(self.parent(a), self.parent(b)).then_with(|| self.name_key(a).cmp(&self.name_key(b)))
    }
}
