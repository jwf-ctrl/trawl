use crate::attr::EXTRA_LINK;
use crate::base::{NONE, score_key};
use crate::index::{Index, Key};
use crate::matcher::{Matcher, Place, View};
use crate::names::{NameNode, NameTree};
use crate::plan::{Dirs, Scratch, Test, compile, filed_by, held_range, matching};
use crate::query::{Query, Range};
use crate::rank;
use memchr::memmem::Finder;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, Ordering as Atomic};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sort {
    #[default]
    Relevance,
    Name,
    Path,
    Size,
    Extension,
    Modified,
    Created,
}

impl Sort {
    pub fn parse(text: &str) -> Option<Sort> {
        Some(match text {
            "relevance" | "rel" => Sort::Relevance,
            "name" => Sort::Name,
            "path" => Sort::Path,
            "size" => Sort::Size,
            "extension" | "ext" | "type" => Sort::Extension,
            "modified" | "dm" | "date" => Sort::Modified,
            "created" | "dc" => Sort::Created,
            _ => return None,
        })
    }

    pub fn starts_with_the_biggest(self) -> bool {
        matches!(self, Sort::Size | Sort::Modified | Sort::Created)
    }

    fn key(self) -> Option<Key> {
        match self {
            Sort::Relevance => Some(Key::Score),
            Sort::Size => Some(Key::Size),
            Sort::Modified => Some(Key::Modified),
            Sort::Created => Some(Key::Created),
            Sort::Name | Sort::Path | Sort::Extension => None,
        }
    }
}

const PARALLEL: usize = 16_384;
const EVERYTHING: Range = Range { low: 0, high: u64::MAX };

pub struct Search<'a> {
    index: &'a Index,
    test: Test<'a>,
    words: Vec<Finder<'a>>,
    total: OnceLock<usize>,
    found: OnceLock<Vec<u32>>,
}

struct Best {
    want: usize,
    heap: BinaryHeap<(i32, u64, u32)>,
}

impl Best {
    fn new(want: usize) -> Best {
        Best { want, heap: BinaryHeap::new() }
    }

    fn floor(&self) -> i32 {
        match self.heap.peek() {
            Some(worst) if self.heap.len() >= self.want => -worst.0,
            _ => i32::MIN,
        }
    }

    fn push(&mut self, points: i32, place: u64, id: u32) {
        let item = (-points, place, id);
        if self.heap.len() < self.want {
            self.heap.push(item);
        } else if let Some(mut worst) = self.heap.peek_mut()
            && item < *worst
        {
            *worst = item;
        }
    }

    fn merge(mut self, other: Best) -> Best {
        other.heap.into_iter().for_each(|(points, place, id)| self.push(-points, place, id));
        self
    }

    fn finish(self) -> Vec<u32> {
        self.heap.into_sorted_vec().into_iter().map(|item| item.2).collect()
    }
}

struct Lane<'l> {
    held: &'l [u32],
    came: Vec<(u64, u32)>,
    value: &'l dyn Fn(u32) -> u64,
    skip: &'l dyn Fn(u32) -> bool,
}

impl<'l> Lane<'l> {
    fn next_value(&self, backwards: bool) -> Option<u64> {
        let (held, came) = if backwards {
            (self.held.last(), self.came.last())
        } else {
            (self.held.first(), self.came.first())
        };
        let (held, came) = (held.map(|&id| (self.value)(id)), came.map(|item| item.0));
        match (held, came) {
            (Some(a), Some(b)) => Some(if backwards { a.max(b) } else { a.min(b) }),
            (a, b) => a.or(b),
        }
    }

    fn take(&mut self, value: u64, backwards: bool, index: &Index) -> (&'l [u32], Vec<u32>) {
        let same = |id: &u32| (self.value)(*id) == value;
        let mut came: Vec<u32>;
        let run;
        if backwards {
            let mut step = 1;
            let mut start = self.held.len();
            while start > 0 && same(&self.held[start.saturating_sub(step)]) {
                start = start.saturating_sub(step);
                step *= 2;
            }
            let low = start.saturating_sub(step);
            start = low + self.held[low..start].partition_point(|id| !same(id));
            (self.held, run) = self.held.split_at(start);
            let start = self.came.partition_point(|item| item.0 < value);
            came = self.came.drain(start..).map(|item| item.1).collect();
        } else {
            let mut step = 1;
            while step < self.held.len() && same(&self.held[step - 1]) {
                step *= 2;
            }
            let end = self.held[..step.min(self.held.len())].partition_point(same);
            (run, self.held) = self.held.split_at(end);
            let end = self.came.partition_point(|item| item.0 == value);
            came = self.came.drain(..end).map(|item| item.1).collect();
        }
        came.sort_unstable_by_key(|&id| index.name_key(id));
        (run, came)
    }
}

fn smallest<T: Copy + Send>(mut items: Vec<T>, want: usize, compare: impl Fn(&T, &T) -> Ordering + Sync) -> Vec<T> {
    if want == 0 {
        return Vec::new();
    }
    if want < items.len() {
        items.select_nth_unstable_by(want - 1, &compare);
        items.truncate(want);
    }
    if items.len() < PARALLEL { items.sort_unstable_by(compare) } else { items.par_sort_unstable_by(compare) }
    items
}

fn merged(a: Vec<u32>, b: Vec<u32>, compare: impl Fn(u32, u32) -> Ordering) -> impl Iterator<Item = u32> {
    let (mut a, mut b) = (a.into_iter().peekable(), b.into_iter().peekable());
    std::iter::from_fn(move || match (a.peek(), b.peek()) {
        (Some(&x), Some(&y)) if compare(y, x) == Ordering::Less => b.next(),
        (Some(_), _) => a.next(),
        (None, _) => b.next(),
    })
}

impl<'a> Search<'a> {
    pub fn new(index: &'a Index, query: &'a Query) -> Search<'a> {
        let words = query.words.iter().map(Finder::new).collect();
        Search { index, test: compile(index, &query.node), words, total: OnceLock::new(), found: OnceLock::new() }
    }

    fn tests(&self) -> &[Test<'a>] {
        match &self.test {
            Test::All(tests) => tests,
            only => std::slice::from_ref(only),
        }
    }

    pub fn holds(&self, id: u32) -> bool {
        self.test.holds(self.index, id, &mut Scratch::default())
    }

    pub fn total(&self) -> usize {
        *self.total.get_or_init(|| self.test.quick_count(self.index).unwrap_or_else(|| self.found().len()))
    }

    fn found(&self) -> &[u32] {
        self.found.get_or_init(|| matching(self.index, &self.test))
    }

    pub fn page(&self, sort: Sort, reverse: bool, offset: usize, limit: usize) -> Vec<u32> {
        let total = self.total();
        let want = offset.saturating_add(limit).min(total);
        if offset >= want {
            return Vec::new();
        }
        let ranked = sort == Sort::Relevance && !self.words.is_empty();
        let mut ids = if ranked && !reverse { self.best(want) } else { self.ordered(sort, reverse, want) };
        ids.drain(..offset.min(ids.len()));
        ids
    }

    fn ordered(&self, sort: Sort, reverse: bool, want: usize) -> Vec<u32> {
        let ranked = sort == Sort::Relevance && !self.words.is_empty();
        let backwards = reverse != sort.starts_with_the_biggest();
        if sort != Sort::Extension && !ranked && let Some(ids) = self.walked(sort, backwards, want) {
            return ids;
        }
        self.selected(sort, backwards, want)
    }

    fn range_of(&self, key: Key) -> Range {
        let ranges = self.tests().iter().filter_map(|test| match test {
            Test::Value(other, range) if *other == key => Some(*range),
            _ => None,
        });
        ranges.fold(EVERYTHING, |a, b| Range { low: a.low.max(b.low), high: a.high.min(b.high) })
    }

    fn filed(&self, key: Key, range: &Range) -> Option<Vec<&'a [u32]>> {
        let exts = self.tests().iter().find_map(|test| match test {
            Test::Name(tree) => tree.extensions(),
            _ => None,
        })?;
        filed_by(self.index, exts, key, range)
    }

    fn ready_names(&self) -> Option<&NameTree<'a>> {
        self.tests().iter().find_map(|test| match test {
            Test::Name(tree) if tree.is_ready() => Some(tree),
            _ => None,
        })
    }

    fn walked(&self, sort: Sort, backwards: bool, want: usize) -> Option<Vec<u32>> {
        let (index, total) = (self.index, self.total());
        if sort == Sort::Name {
            self.test.prepare(want.saturating_mul(index.len()) / total);
        }
        let lane = match sort {
            Sort::Name if self.listed().is_some() => self.listed().map_or(0, <[u32]>::len),
            Sort::Name => self.ready_names().map_or(index.len(), NameTree::estimate),
            Sort::Path => self.inside().map_or(index.len(), |dirs| dirs.estimate(index)),
            _ => sort.key().map_or(index.len(), |key| {
                let range = self.range_of(key);
                let came = index.shift(key).came.all().len();
                match self.filed(key, &range) {
                    Some(slices) => slices.iter().map(|slice| slice.len()).sum::<usize>() + came,
                    None if range == EVERYTHING => index.len(),
                    None => held_range(index, key, &range).len() + came,
                }
            }),
        };
        let steps = (want as f64 * lane.max(total) as f64 / total as f64) as usize;
        let worth = if self.found.get().is_some() { total / 16 } else { total / 8 } + 1_000;
        if steps > worth {
            return None;
        }
        self.test.prepare(steps);
        let mut budget = (steps * 4 + 1_000).max(worth);
        let (mut found, mut scratch) = (Vec::with_capacity(want), Scratch::default());
        let mut visit = |id: u32| {
            if budget == 0 {
                return false;
            }
            budget -= 1;
            if self.test.holds(index, id, &mut scratch) {
                found.push(id);
            }
            found.len() < want
        };
        match sort {
            Sort::Name => self.walk_names(backwards, &mut visit),
            Sort::Path => self.walk_folders(backwards, &mut visit),
            _ => self.walk_values(sort.key()?, backwards, &mut visit),
        }
        (found.len() == want).then_some(found)
    }

    fn listed(&self) -> Option<&[u32]> {
        self.tests().iter().find_map(|test| match test {
            Test::Among(list) => Some(list.as_slice()),
            _ => None,
        })
    }

    fn inside(&self) -> Option<&Dirs> {
        self.tests().iter().find_map(|test| match test {
            Test::Inside(dirs) => Some(dirs),
            _ => None,
        })
    }

    fn walk_names(&self, backwards: bool, visit: &mut dyn FnMut(u32) -> bool) {
        let index = self.index;
        let base = &index.base;
        let mut added: Box<dyn Iterator<Item = u32>> = if backwards {
            Box::new(index.added_by_name().iter().rev().copied())
        } else {
            Box::new(index.added_by_name().iter().copied())
        };
        let mut next_added = added.next();
        let mut step = |id: u32| {
            while let Some(extra) = next_added.filter(|&extra| (index.slot(extra) <= id) != backwards) {
                next_added = added.next();
                if !visit(extra) {
                    return false;
                }
            }
            index.is_gone(id) || visit(id)
        };
        let whole = match (self.listed(), self.ready_names()) {
            (Some(list), _) => {
                let held = &list[..list.partition_point(|&id| id < base.count)];
                if backwards { held.iter().rev().copied().all(&mut step) } else { held.iter().copied().all(&mut step) }
            }
            (None, Some(tree)) => {
                let names = tree.set().names();
                if backwards {
                    names.rev().flat_map(|name| base.entries_of(name).rev()).all(&mut step)
                } else {
                    names.flat_map(|name| base.entries_of(name)).all(&mut step)
                }
            }
            (None, None) if backwards => (0..base.count).rev().all(&mut step),
            (None, None) => (0..base.count).all(&mut step),
        };
        if whole {
            let _ = next_added.is_none_or(&mut *visit) && added.all(visit);
        }
    }

    fn walk_folders(&self, backwards: bool, visit: &mut dyn FnMut(u32) -> bool) {
        let index = self.index;
        let base = &index.base;
        let mut added = self.added();
        added.sort_unstable_by(|&a, &b| index.compare_by_path(a, b));
        let whole = [(0, base.count)];
        let first = |dir: u32| base.dir_first[dir as usize];
        let spans: Vec<(u32, u32)> = match self.inside() {
            Some(dirs) => dirs.spans.iter().map(|&(from, to)| (first(from), first(to))).collect(),
            None => whole.to_vec(),
        };
        let place = |id: u32| {
            base.by_path.partition_point(|&held| index.compare_by_path(held, id) == Ordering::Less) as u32
        };
        let mut added: Vec<(u32, u32)> = added.into_iter().map(|id| (place(id), id)).collect();
        if !backwards {
            added.reverse();
        }
        let mut step = |at: u32| {
            while let Some(&(_, id)) = added.last().filter(|extra| (extra.0 <= at) != backwards) {
                added.pop();
                if !visit(id) {
                    return false;
                }
            }
            let id = base.by_path[at as usize];
            index.is_gone(id) || visit(id)
        };
        let whole = if backwards {
            spans.iter().rev().flat_map(|&(from, to)| (from..to).rev()).all(&mut step)
        } else {
            spans.iter().flat_map(|&(from, to)| from..to).all(&mut step)
        };
        if whole {
            added.into_iter().rev().all(|extra| visit(extra.1));
        }
    }

    fn added(&self) -> Vec<u32> {
        let mut scratch = Scratch::default();
        self.index.added_ids().filter(|&id| self.test.holds(self.index, id, &mut scratch)).collect()
    }

    fn walk_values(&self, key: Key, backwards: bool, visit: &mut dyn FnMut(u32) -> bool) {
        let index = self.index;
        let base = &index.base;
        let range = self.range_of(key);
        let (held_value, is_moved) = (|id: u32| index.held_value(key, id), |id: u32| index.is_moved(id));
        let filed = self.filed(key, &range);
        let is_filed = filed.is_some();
        let held = filed.unwrap_or_else(|| vec![held_range(index, key, &range)]);
        let lane = |held| Lane { held, came: Vec::new(), value: &held_value as &dyn Fn(u32) -> u64, skip: &is_moved };
        let mut lanes: Vec<Lane> = held.into_iter().map(lane).collect();
        lanes.push(Lane { came: index.shift(key).came.between(range.low, range.high).to_vec(), ..lane(&[]) });
        let entry_of = |dir: u32| index.dir_entry(dir);
        let weight = |id: u32| base.dir_size[base.dir_of(id) as usize];
        let is_stale = |id: u32| index.is_gone(id) || index.is_resized(base.dir_of(id));
        if key == Key::Size && range == EVERYTHING && !is_filed {
            let mut came: Vec<(u64, u32)> = index.resized_dirs().map(|dir| (index.dir_size(dir), entry_of(dir))).collect();
            came.sort_unstable();
            lanes.push(Lane { held: &base.by_weight, came, value: &weight, skip: &is_stale });
        }
        loop {
            let values = lanes.iter().filter_map(|lane| lane.next_value(backwards));
            let Some(value) = (if backwards { values.max() } else { values.min() }) else { return };
            let mut runs: Vec<Vec<u32>> = Vec::new();
            let mut held: Vec<(&[u32], &dyn Fn(u32) -> bool)> = Vec::new();
            for lane in &mut lanes {
                if lane.next_value(backwards) != Some(value) {
                    continue;
                }
                let skip = lane.skip;
                let (run, came) = lane.take(value, backwards, index);
                held.push((run, skip));
                runs.push(came);
            }
            let mut sources: Vec<_> = held
                .into_iter()
                .map(|(run, skip)| Box::new(run.iter().copied().filter(move |&id| !skip(id))) as Box<dyn Iterator<Item = u32>>)
                .chain(runs.into_iter().filter(|came| !came.is_empty()).map(|came| Box::new(came.into_iter()) as _))
                .map(Iterator::peekable)
                .collect();
            if let [only] = sources.as_mut_slice() {
                if !only.all(&mut *visit) {
                    return;
                }
                continue;
            }
            while let Some(first) = sources
                .iter_mut()
                .filter_map(|source| source.peek().map(|&id| index.name_key(id)).map(|place| (place, source)))
                .min_by_key(|(place, _)| *place)
                .and_then(|(_, source)| source.next())
            {
                if !visit(first) {
                    return;
                }
            }
        }
    }

    fn selected(&self, sort: Sort, backwards: bool, want: usize) -> Vec<u32> {
        let index = self.index;
        let ids = self.found();
        if sort == Sort::Path {
            return self.selected_by_path(ids, backwards, want);
        }
        if sort == Sort::Name {
            return self.selected_by_name(ids, backwards, want);
        }
        let value = |id: u32, buffer: &mut Vec<u8>| match sort {
            Sort::Relevance => (i16::MAX as i64 * 2 - self.points(id, buffer) as i64) as u64,
            Sort::Size => index.size(id),
            Sort::Modified => index.mtime(id) as u64,
            Sort::Created => index.ctime(id) as u64,
            Sort::Extension => index.ext_rank(id) as u64,
            Sort::Name | Sort::Path => 0,
        };
        let key = |buffer: &mut Vec<u8>, &id: &u32| {
            let value = value(id, buffer);
            (if backwards { u64::MAX - value } else { value }, index.name_key(id), id)
        };
        let keyed: Vec<(u64, u64, u32)> = if ids.len() < PARALLEL {
            let mut buffer = Vec::new();
            ids.iter().map(|id| key(&mut buffer, id)).collect()
        } else {
            ids.par_iter().with_min_len(4096).map_init(Vec::new, key).collect()
        };
        smallest(keyed, want, |a, b| a.cmp(b)).into_iter().map(|item| item.2).collect()
    }

    fn selected_by_name(&self, ids: &[u32], backwards: bool, want: usize) -> Vec<u32> {
        let index = self.index;
        let count = index.base.count;
        let turn = |order: Ordering| if backwards { order.reverse() } else { order };
        let held: Vec<u32> = ids.iter().copied().filter(|&id| id < count).collect();
        let held = match held.is_sorted() {
            true if backwards => held[held.len().saturating_sub(want)..].iter().rev().copied().collect(),
            true => held[..want.min(held.len())].to_vec(),
            false => smallest(held, want, |a, b| turn(a.cmp(b))),
        };
        let by_name = |a: u32, b: u32| turn(index.name_key(a).cmp(&index.name_key(b)));
        let added: Vec<u32> = ids.iter().copied().filter(|&id| id >= count).collect();
        let added = smallest(added, want, |&a, &b| by_name(a, b));
        merged(held, added, by_name).take(want).collect()
    }

    fn selected_by_path(&self, ids: &[u32], backwards: bool, want: usize) -> Vec<u32> {
        let index = self.index;
        let count = index.base.count;
        let turn = |order: Ordering| if backwards { order.reverse() } else { order };
        let held = ids.iter().filter(|&&id| id < count);
        let held: Vec<u64> =
            held.map(|&id| (index.base.parent[id as usize].wrapping_add(1) as u64) << 32 | id as u64).collect();
        let held = smallest(held, want, |a, b| turn(a.cmp(b)));
        let added: Vec<u32> = ids.iter().copied().filter(|&id| id >= count).collect();
        let added = smallest(added, want, |&a, &b| turn(index.compare_by_path(a, b)));
        let held = held.into_iter().map(|both| both as u32).collect();
        merged(held, added, |a, b| turn(index.compare_by_path(a, b))).take(want).collect()
    }

    fn quality(&self, id: u32, buffer: &mut Vec<u8>) -> i32 {
        if self.words.is_empty() {
            return 0;
        }
        let name = self.index.folded(id, buffer);
        self.words.iter().map(|word| rank::quality(name, word)).sum::<i32>() / self.words.len() as i32
    }

    fn points(&self, id: u32, buffer: &mut Vec<u8>) -> i32 {
        self.index.score(id) as i32 + self.quality(id, buffer)
    }

    fn best(&self, want: usize) -> Vec<u32> {
        let index = self.index;
        let (mut scratch, mut buffer) = (Scratch::default(), Vec::new());
        let mut best = Best::new(want);
        let mut seen: Vec<Test> = Vec::new();
        let mut bound = rank::EXACT;
        let mut prefixed = 0;
        for (endings, next_bound) in [(&[("", true), (".", false)][..], rank::PREFIX), (&[("", false)], rank::WORD)] {
            let starts = |word: &Finder| {
                let word = String::from_utf8_lossy(word.needle()).into_owned();
                endings.iter().map(move |(dot, end)| {
                    let place = Place { start: true, end: *end, word: false };
                    NameNode::Part(Matcher::text(&format!("{word}{dot}"), View::Folded, place))
                })
            };
            let good = NameTree::new(index, NameNode::Any(self.words.iter().flat_map(starts).collect()));
            if self.promising(&best, bound, good.estimate()) < good.estimate() / 8 {
                prefixed = good.estimate();
                break;
            }
            let good = Test::Name(good);
            for id in matching(index, &good) {
                let score = index.score(id) as i32;
                let is_new = |scratch: &mut Scratch| !seen.iter().any(|test| test.holds(index, id, scratch));
                if score + bound >= best.floor() && self.test.holds(index, id, &mut scratch) && is_new(&mut scratch) {
                    best.push(score + self.quality(id, &mut buffer), index.name_key(id), id);
                }
            }
            seen.push(good);
            bound = next_bound;
        }
        let promising = self.promising(&best, bound, prefixed);
        let worth = if self.found.get().is_some() { self.total() / 8 } else { self.total() / 2 };
        if promising < worth {
            let mut walked = Best { want, heap: best.heap.clone() };
            let mut budget = promising * 4 + 1_000;
            self.walk_values(Key::Score, false, &mut |id| {
                let score = index.score(id) as i32;
                if budget == 0 || score + bound < walked.floor() {
                    return false;
                }
                budget -= 1;
                if self.test.holds(index, id, &mut scratch) && !seen.iter().any(|test| test.holds(index, id, &mut scratch)) {
                    walked.push(score + self.quality(id, &mut buffer), index.name_key(id), id);
                }
                true
            });
            if budget > 0 {
                return walked.finish();
            }
        }
        self.best_of(self.found(), best, bound, &seen).finish()
    }

    fn promising(&self, best: &Best, bound: i32, prefixed: usize) -> usize {
        let index = self.index;
        let order = index.held_order(Key::Score);
        let filled = |count: usize, quality: i32| {
            let place = (best.want as f64 * order.len() as f64 / count.max(1) as f64) as usize;
            order.get(place).map_or(i32::MIN, |&id| index.base.score[id as usize] as i32 + quality)
        };
        let floor = best.floor().max(filled(self.total(), rank::INSIDE)).max(filled(prefixed, rank::PREFIX));
        if floor == i32::MIN {
            return index.len();
        }
        let least = (floor - bound).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let range = Range { low: 0, high: score_key(least) as u64 };
        held_range(index, Key::Score, &range).len() + index.shift(Key::Score).came.between(range.low, range.high).len()
    }

    fn best_of(&self, ids: &[u32], best: Best, bound: i32, seen: &[Test]) -> Best {
        let (index, want) = (self.index, best.want);
        let shared_floor = AtomicI32::new(best.floor());
        let judge = |mut best: Best, piece: &[u32]| {
            let (mut buffer, mut scratch) = (Vec::new(), Scratch::default());
            let mut floor = shared_floor.load(Atomic::Relaxed).max(best.floor());
            for &id in piece {
                let score = index.score(id) as i32;
                if score + bound < floor || seen.iter().any(|test| test.holds(index, id, &mut scratch)) {
                    continue;
                }
                best.push(score + self.quality(id, &mut buffer), index.name_key(id), id);
                floor = floor.max(best.floor());
            }
            shared_floor.fetch_max(floor, Atomic::Relaxed);
            best
        };
        if ids.len() < PARALLEL {
            return judge(best, ids);
        }
        ids.par_chunks(4096).fold(|| Best::new(want), judge).reduce(|| Best::new(want), Best::merge).merge(best)
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct UsageRow {
    pub path: String,
    pub size: u64,
    pub files: u64,
    pub dir: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Usage {
    pub path: Option<String>,
    pub size: u64,
    pub files: u64,
    pub folders: Vec<UsageRow>,
    pub largest: Vec<UsageRow>,
}

pub fn usage(index: &Index, path: Option<&str>, limit: usize) -> Result<Usage, String> {
    let target = match path {
        Some(path) => {
            let id = index.resolve(path).ok_or_else(|| format!("folder not found in the index: {path}"))?;
            if !index.is_dir(id) {
                return Err(format!("not a folder: {path}"));
            }
            Some(index.dir_of(id))
        }
        None => None,
    };
    let row = |id: u32| {
        let dir = index.is_dir(id);
        let files = if dir { index.dir_files(index.dir_of(id)) } else { 1 };
        UsageRow { path: index.path(id), size: index.size(id), files, dir }
    };
    let roots = || index.volumes.iter().map(|volume| volume.root);
    let children: Vec<u32> = match target {
        Some(dir) => index.inside(dir).filter(|&id| index.is_dir(id)).collect(),
        None => roots().map(|root| index.dir_entry(root)).collect(),
    };
    let sized = children.into_iter().map(|id| (Reverse(index.size(id)), index.name_key(id), id)).collect();
    let folders = smallest(sized, limit, |a, b| a.cmp(b)).into_iter().map(|item| row(item.2)).collect();

    let mut tests = vec![
        Test::Not(Box::new(Test::Attributes(EXTRA_LINK))),
        Test::Name(NameTree::new(index, NameNode::Dir(false))),
    ];
    tests.extend(target.map(|dir| Test::Inside(Dirs::new(index, vec![dir], false))));
    let search =
        Search { index, test: Test::All(tests), words: Vec::new(), total: OnceLock::new(), found: OnceLock::new() };
    let largest = search.page(Sort::Size, false, 0, limit).into_iter().map(row).collect();
    let (size, files) = match target {
        Some(dir) => (index.dir_size(dir), index.dir_files(dir)),
        None => roots().fold((0, 0), |sum, root| (sum.0 + index.dir_size(root), sum.1 + index.dir_files(root))),
    };
    let path = target.filter(|&dir| dir != NONE).map(|dir| index.path(index.dir_entry(dir)));
    Ok(Usage { path, size, files, folders, largest })
}
