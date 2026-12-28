use crate::attr::{DIR, EXTRA_LINK, REPARSE};
use crate::base::{Mode, NONE, Raw};
use crate::byid::ById;
use crate::index::{Index, Meta};
use crate::ntfs::{FIRST_USER_RECORD, Ntfs, ROOT_RECORD, Record};
use crate::usn::{self, Rights, Touch, Touched};
use crate::walk::{self, Pace};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::io;
use std::os::windows::io::BorrowedHandle;

const MANY: usize = 64;
const QUICKLY: Pace = Pace { threads: 4, gently: false };

pub type Records = HashMap<u32, Option<Record>>;

pub enum Source {
    Table(Ntfs),
    Ids(ById),
}

impl Source {
    pub fn volume(&self) -> BorrowedHandle<'_> {
        match self {
            Source::Table(ntfs) => ntfs.handle(),
            Source::Ids(files) => files.volume(),
        }
    }

    pub fn rights(&self) -> Rights {
        match self {
            Source::Table(_) => Rights::Full,
            Source::Ids(_) => Rights::Unprivileged,
        }
    }

    pub fn mode(&self) -> Mode {
        match self {
            Source::Table(_) => Mode::Mft,
            Source::Ids(_) => Mode::Journal,
        }
    }

    fn record(&self, number: u32, touch: Touch) -> Option<Option<Record>> {
        match self {
            Source::Table(ntfs) => ntfs.record(number).ok(),
            Source::Ids(files) => files.record(touch.id, touch.parent).ok(),
        }
    }

    fn children_if_allowed(&self, folder: u64) -> Vec<(u64, Record)> {
        let Source::Ids(files) = self else { return Vec::new() };
        let Ok(children) = files.children(folder) else { return Vec::new() };
        children
    }
}

pub fn gather(
    touched: &Touched,
    known: impl Fn(u32) -> bool,
    mut read: impl FnMut(u32, Touch) -> Option<Option<Record>>,
    mut inside: impl FnMut(u64) -> Vec<(u64, Record)>,
) -> Records {
    let mut records = Records::new();
    let mut seen = HashSet::new();
    let mut queue: Vec<u64> = touched.values().map(|touch| touch.id).collect();
    while let Some(id) = queue.pop() {
        let number = id as u32;
        if number < FIRST_USER_RECORD || records.contains_key(&number) || !seen.insert(number) {
            continue;
        }
        let touch = touched.get(&number).copied().unwrap_or(Touch { id, parent: None });
        let Some(record) = read(number, touch) else { continue };
        if let Some(found) = &record {
            if found.base != 0 {
                queue.push(found.base);
                if known(number) {
                    records.insert(number, None);
                }
                continue;
            }
            queue.extend(found.names.iter().map(|name| name.parent).filter(|&parent| !known(parent as u32)));
            if found.dir && !known(number) && found.attributes as u16 & REPARSE == 0 {
                let mut folders = vec![touch.id];
                while let Some(folder) = folders.pop() {
                    for (id, record) in inside(folder) {
                        if known(id as u32) || records.contains_key(&(id as u32)) {
                            continue;
                        }
                        if record.dir && record.attributes as u16 & REPARSE == 0 {
                            folders.push(id);
                        }
                        records.insert(id as u32, Some(record));
                    }
                }
            }
        }
        records.insert(number, record);
    }
    records
}

fn reconcile(index: &mut Index, volume: usize, number: u32, record: &Option<Record>) {
    let mut existing = index.records_of(volume, number);
    let mut ids = Vec::new();
    if let Some(record) = record {
        for id in existing.extract_if(.., |id| index.is_dir(*id) != record.dir).collect::<Vec<_>>() {
            index.remove(id);
        }
        for name in &record.names {
            let above = name.parent as u32;
            if above < FIRST_USER_RECORD && above != ROOT_RECORD {
                continue;
            }
            let Some(folder) = index.records_of(volume, above).first().copied().filter(|&id| index.is_dir(id)) else { continue };
            let parent = index.dir_of(folder);
            let mut meta = record.meta();
            if !ids.is_empty() {
                meta.attributes |= EXTRA_LINK;
            }
            let same = existing.iter().position(|&id| index.parent(id) == parent && index.name(id) == name.name);
            let id = match same.or_else(|| (!existing.is_empty()).then_some(0)) {
                Some(place) => {
                    let id = index.move_to(existing.remove(place), parent, &name.name);
                    index.set_meta(id, meta);
                    id
                }
                None => index.add(parent, &name.name, meta, number),
            };
            ids.push(id);
        }
    }
    for stale in existing {
        index.remove(stale);
    }
    index.assign(volume, number, ids);
}

pub fn in_order(records: &Records) -> Vec<u32> {
    enum Step {
        Look(u32),
        Take(u32),
    }
    let mut numbers: Vec<u32> = records.keys().copied().collect();
    numbers.sort_unstable_by_key(|number| (records[number].as_ref().is_none_or(|record| !record.dir), *number));
    let mut parents_first = Vec::with_capacity(numbers.len());
    let mut seen = HashSet::from([ROOT_RECORD]);
    let mut steps: Vec<Step> = numbers.into_iter().rev().map(Step::Look).collect();
    while let Some(step) = steps.pop() {
        match step {
            Step::Take(number) => parents_first.push(number),
            Step::Look(number) if seen.insert(number) => {
                steps.push(Step::Take(number));
                let parents = records[&number].iter().flat_map(|record| &record.names).map(|name| name.parent as u32);
                steps.extend(parents.filter(|parent| matches!(records.get(parent), Some(Some(_)))).map(Step::Look));
            }
            Step::Look(_) => {}
        }
    }
    parents_first
}

pub fn apply_records(index: &mut Index, volume: usize, records: &Records, numbers: &[u32]) {
    numbers.iter().for_each(|&number| reconcile(index, volume, number, &records[&number]));
}

pub fn collect(index: &Index, volume: usize, source: &Source) -> io::Result<Option<(Records, i64)>> {
    let tracked = &index.volumes[volume];
    let mut touched = Touched::new();
    let next = usn::read(source.volume(), source.rights(), tracked.journal_id, tracked.next_usn, &mut touched)?;
    if next == tracked.next_usn {
        return Ok(None);
    }
    let mut ahead: HashMap<u32, Option<Option<Record>>> = if touched.len() < MANY {
        HashMap::new()
    } else {
        touched.par_iter().map(|(&number, &touch)| (number, source.record(number, touch))).collect()
    };
    let read = |number: u32, touch: Touch| ahead.remove(&number).unwrap_or_else(|| source.record(number, touch));
    let known = |number: u32| index.knows_record(volume, number);
    Ok(Some((gather(&touched, known, read, |folder| source.children_if_allowed(folder)), next)))
}

pub fn commit(index: &mut Index, volume: usize, records: &Records, next: i64) {
    apply_records(index, volume, records, &in_order(records));
    index.volumes[volume].next_usn = next;
    index.settle();
}

fn graft(index: &mut Index, parent: u32, raw: &Raw) {
    let mut inside: HashMap<u32, Vec<u32>> = HashMap::new();
    for (at, item) in raw.items.iter().enumerate().skip(1) {
        inside.entry(item.parent).or_default().push(at as u32);
    }
    let mut queue = vec![(0u32, parent)];
    while let Some((at, parent)) = queue.pop() {
        let item = &raw.items[at as usize];
        let meta = Meta { size: item.size, mtime: item.mtime, ctime: item.ctime, attributes: item.attributes };
        let id = index.add(parent, &String::from_utf8_lossy(raw.name(item)), meta, NONE);
        if let Some(children) = inside.remove(&at) {
            let dir = index.dir_of(id);
            queue.extend(children.into_iter().map(|child| (child, dir)));
        }
    }
}

fn prune(index: &mut Index, folder: &str) {
    let Some(id) = index.resolve(folder).filter(|&id| index.is_dir(id)) else { return };
    let present: HashSet<String> = walk::list(folder).into_iter().map(|(name, ..)| name.to_lowercase()).collect();
    let children: Vec<u32> = index.inside(index.dir_of(id)).collect();
    for child in children {
        if !present.contains(&index.name(child).to_lowercase()) {
            index.remove(child);
        }
    }
}

fn long_relative(root: &str, relative: &str) -> Option<String> {
    let long = walk::long_path(&walk::join(root, relative))?;
    let base = walk::long_path(&walk::join(root, ""))?;
    Some(long.get(base.trim_end_matches('\\').len()..)?.trim_start_matches('\\').to_string())
}

pub fn apply_path(index: &mut Index, root: &str, relative: &str, appeared: bool) {
    let expanded;
    let mut relative = relative;
    if relative.contains('~') {
        match long_relative(root, relative) {
            Some(long) => {
                expanded = long;
                relative = &expanded;
            }
            None => {
                let folder = relative.rsplit_once('\\').map(|(folder, _)| folder).unwrap_or_default();
                let folder = long_relative(root, folder).unwrap_or_else(|| folder.to_string());
                prune(index, walk::join(root, &folder).trim_end_matches('\\'));
            }
        }
    }
    let Some(volume) = index.volume_of(root) else { return };
    let mut current = index.volumes[volume].root;
    let mut path = root.to_string();
    let mut parts = relative.split('\\').filter(|part| !part.is_empty()).peekable();
    while let Some(part) = parts.next() {
        path = walk::join(&path, part);
        let is_last = parts.peek().is_none();
        let known = index.child_named(current, part);
        if !is_last && let Some(id) = known.filter(|&id| index.is_dir(id)) {
            current = index.dir_of(id);
            continue;
        }
        let meta = match walk::stat(&path) {
            Ok(meta) => meta,
            Err(error) => {
                if let Some(id) = known.filter(|_| error.kind() == io::ErrorKind::NotFound) {
                    index.remove(id);
                }
                return;
            }
        };
        if let Some(id) = known {
            if index.is_dir(id) == meta.is_dir() && !(appeared && meta.is_dir()) {
                let id = index.move_to(id, current, part);
                index.set_meta(id, meta);
                return;
            }
            index.remove(id);
        }
        if meta.attributes & (DIR | REPARSE) == DIR {
            graft(index, current, &walk::tree(&path, part, meta, 0, false, QUICKLY));
        } else {
            index.add(current, part, meta, NONE);
        }
        return;
    }
}
