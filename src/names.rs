use crate::base::{Base, hash};
use crate::fold::collate;
use crate::grams::{EDGE, Groups, List, Postings, key1, key3};
use crate::index::Index;
use crate::matcher::{Matcher, Need, View};
use crate::query::Range;
use memchr::memmem;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

const CHECK_COST: usize = 24;
const PARALLEL_CHECKS: usize = 2_000;
const BATCH: usize = 256;
const WORDS_AT_ONCE: usize = 64;
const WORDS_FETCHED: usize = 8;

pub enum NameSet {
    Few(Groups),
    Many(Vec<u64>),
}

fn words(base: &Base) -> usize {
    base.name_count as usize / 64 + 1
}

#[inline]
fn each_run(group: u32, mut mask: u64, mut run: impl FnMut(u32, u32)) {
    while mask != 0 {
        let start = mask.trailing_zeros();
        let length = (!(mask >> start)).trailing_zeros().min(64 - start);
        run(group * 64 + start, group * 64 + start + length);
        if start + length >= 64 {
            break;
        }
        mask &= u64::MAX << (start + length);
    }
}

struct Bits(u64);

impl Iterator for Bits {
    type Item = u32;

    fn next(&mut self) -> Option<u32> {
        let bit = (self.0 != 0).then(|| self.0.trailing_zeros())?;
        self.0 &= self.0 - 1;
        Some(bit)
    }
}

impl DoubleEndedIterator for Bits {
    fn next_back(&mut self) -> Option<u32> {
        let bit = (self.0 != 0).then(|| 63 - self.0.leading_zeros())?;
        self.0 &= !(1 << bit);
        Some(bit)
    }
}

impl NameSet {
    fn settle(self, base: &Base) -> NameSet {
        match self {
            NameSet::Few(groups) if groups.len() > words(base) / 2 && groups.len() > 64 => {
                NameSet::Many(fill(base, groups.into_iter()))
            }
            other => other,
        }
    }

    pub fn count(&self) -> usize {
        match self {
            NameSet::Few(groups) => groups.iter().map(|group| group.1.count_ones() as usize).sum(),
            NameSet::Many(bits) => bits.iter().map(|word| word.count_ones() as usize).sum(),
        }
    }

    #[inline]
    pub fn has(&self, name: u32) -> bool {
        match self {
            NameSet::Few(groups) => groups
                .binary_search_by_key(&(name >> 6), |group| group.0)
                .is_ok_and(|at| groups[at].1 >> (name & 63) & 1 != 0),
            NameSet::Many(bits) => bits.get(name as usize >> 6).is_some_and(|word| word >> (name & 63) & 1 != 0),
        }
    }

    pub fn groups(&self) -> Box<dyn DoubleEndedIterator<Item = (u32, u64)> + '_> {
        match self {
            NameSet::Few(groups) => Box::new(groups.iter().copied()),
            NameSet::Many(bits) => {
                Box::new(bits.iter().enumerate().filter(|(_, word)| **word != 0).map(|(at, &word)| (at as u32, word)))
            }
        }
    }

    pub fn names(&self) -> impl DoubleEndedIterator<Item = u32> + '_ {
        self.groups().flat_map(|(group, mask)| Bits(mask).map(move |bit| group * 64 + bit))
    }

    pub fn parts(&self) -> Vec<Vec<(u32, u64)>> {
        let groups: Groups = self.groups().collect();
        let size = groups.len().div_ceil(rayon::current_num_threads() * 4).max(64);
        groups.chunks(size).map(<[_]>::to_vec).collect()
    }

    pub fn entries(&self, index: &Index) -> usize {
        let base = &index.base;
        let count = |&(group, mask): &(u32, u64)| {
            let mut total = 0;
            each_run(group, mask, |from, to| {
                let (first, last) = (base.name_first[from as usize], base.name_first[to as usize]);
                total += (last - first - index.gone_between(first, last)) as usize;
            });
            total
        };
        match self {
            NameSet::Few(groups) => groups.iter().map(count).sum(),
            NameSet::Many(bits) => bits
                .par_iter()
                .enumerate()
                .with_min_len(4096)
                .filter(|(_, word)| **word != 0)
                .map(|(at, &word)| count(&(at as u32, word)))
                .sum(),
        }
    }

    fn and(self, base: &Base, other: impl Iterator<Item = (u32, u64)>) -> NameSet {
        match self {
            NameSet::Few(mut groups) => {
                intersect(&mut groups, other);
                NameSet::Few(groups)
            }
            NameSet::Many(mut bits) => {
                let mut from = 0;
                for (group, mask) in other {
                    let at = group as usize;
                    if at >= bits.len() {
                        break;
                    }
                    bits[from..at].fill(0);
                    bits[at] &= mask;
                    from = at + 1;
                }
                bits[from..].fill(0);
                NameSet::Many(bits).thin(base)
            }
        }
    }

    fn thin(self, base: &Base) -> NameSet {
        match self {
            NameSet::Many(bits) if bits.iter().filter(|&&word| word != 0).count() <= words(base) / 8 => {
                let groups = bits.iter().enumerate().filter(|(_, word)| **word != 0);
                NameSet::Few(groups.map(|(at, &word)| (at as u32, word)).collect())
            }
            other => other,
        }
    }

    fn or(self, base: &Base, other: NameSet) -> NameSet {
        let mut bits = fill(base, self.groups());
        other.groups().for_each(|(group, mask)| bits[group as usize] |= mask);
        NameSet::Many(bits).thin(base)
    }

    fn not(self, base: &Base) -> NameSet {
        let mut bits = fill(base, self.groups());
        bits.iter_mut().for_each(|word| *word = !*word);
        let used = base.name_count % 64;
        if let Some(last) = bits.last_mut() {
            *last &= (1u64 << used) - 1;
        }
        NameSet::Many(bits).thin(base)
    }

    fn keep(self, base: &Base, test: impl Fn(u32, &mut Vec<u8>) -> bool + Sync) -> NameSet {
        let is_dense = self.count() > base.name_count as usize / 2;
        let sift = |buffer: &mut Vec<u8>, groups: &mut dyn Iterator<Item = (u32, u64)>, kept: &mut Groups| {
            let from = kept.len();
            kept.extend(groups);
            let names = |&(group, mask): &(u32, u64)| Bits(mask).map(move |bit| group * 64 + bit);
            if !is_dense {
                kept[from..].iter().flat_map(names).for_each(|name| base.prefetch_start(name));
                kept[from..].iter().flat_map(names).for_each(|name| base.prefetch_text(name));
            }
            for (group, mask) in &mut kept[from..] {
                *mask = Bits(*mask).filter(|&bit| test(*group * 64 + bit, buffer)).fold(0, |all, bit| all | 1 << bit);
            }
        };
        match self {
            NameSet::Few(groups) => {
                let size = if groups.len() < PARALLEL_CHECKS { groups.len().max(1) } else { BATCH * 4 };
                let sift_part = |part: &[(u32, u64)]| {
                    let (mut buffer, mut kept) = (Vec::new(), Vec::with_capacity(part.len()));
                    part.chunks(BATCH).for_each(|batch| sift(&mut buffer, &mut batch.iter().copied(), &mut kept));
                    kept.retain(|group| group.1 != 0);
                    kept
                };
                let kept: Vec<Groups> = groups.par_chunks(size).map(sift_part).collect();
                NameSet::Few(kept.concat())
            }
            NameSet::Many(mut bits) => {
                bits.par_chunks_mut(WORDS_AT_ONCE).enumerate().for_each_init(<(Vec<u8>, Groups)>::default, |(buffer, kept), (at, part)| {
                    let first = (at * WORDS_AT_ONCE) as u32;
                    for (batch, words) in part.chunks_mut(WORDS_FETCHED).enumerate() {
                        let first = first + (batch * WORDS_FETCHED) as u32;
                        kept.clear();
                        let held = words.iter().enumerate().filter(|(_, word)| **word != 0);
                        sift(buffer, &mut held.map(|(at, &word)| (first + at as u32, word)), kept);
                        kept.iter().for_each(|&(group, mask)| words[(group - first) as usize] = mask);
                    }
                });
                NameSet::Many(bits).thin(base)
            }
        }
    }
}

fn fill(base: &Base, groups: impl Iterator<Item = (u32, u64)>) -> Vec<u64> {
    let mut bits = vec![0u64; words(base)];
    for (group, mask) in groups {
        if let Some(word) = bits.get_mut(group as usize) {
            *word |= mask;
        }
    }
    bits
}

fn grouped(names: &[u32]) -> Groups {
    let mut groups: Groups = Vec::with_capacity(names.len().min(1 << 16));
    for &name in names {
        match groups.last_mut() {
            Some(last) if last.0 == name >> 6 => last.1 |= 1 << (name & 63),
            _ => groups.push((name >> 6, 1 << (name & 63))),
        }
    }
    groups
}

fn intersect(groups: &mut Groups, other: impl Iterator<Item = (u32, u64)>) {
    let (mut at, mut kept) = (0, 0);
    for (group, mask) in other {
        while at < groups.len() && groups[at].0 < group {
            at += 1;
        }
        let Some(&(held, bits)) = groups.get(at) else { break };
        if held == group {
            groups[kept] = (group, bits & mask);
            kept += (bits & mask != 0) as usize;
            at += 1;
        }
    }
    groups.truncate(kept);
}

enum Lookup<'a> {
    Every(Vec<List<'a>>),
    Either(Vec<List<'a>>),
    Listed(&'a [u32], usize),
    Nothing,
    Unknown,
}

fn look_up<'a>(base: &'a Base, text: &[u8]) -> Lookup<'a> {
    let grams = &base.grams;
    match *text {
        [] => Lookup::Unknown,
        [a] => grams.list(key1(a)).map_or(Lookup::Nothing, |list| Lookup::Every(vec![list])),
        [_, EDGE] => Lookup::Unknown,
        [b'.', ref ext @ .., EDGE] if !ext.contains(&b'.') => {
            let (names, entries) = base.extension(ext);
            Lookup::Listed(names, entries)
        }
        [a, b] => {
            let lists: Vec<List> = grams.starting(a, b).collect();
            if lists.is_empty() { Lookup::Nothing } else { Lookup::Either(lists) }
        }
        _ => {
            let mut keys: Vec<u32> = text.windows(3).map(|w| key3(w[0], w[1], w[2])).collect();
            keys.sort_unstable();
            keys.dedup();
            let lists: Option<Vec<List>> = keys.into_iter().map(|key| grams.list(key)).collect();
            lists.map_or(Lookup::Nothing, |mut lists| {
                lists.sort_unstable_by_key(|list| list.names);
                Lookup::Every(lists)
            })
        }
    }
}

pub fn estimate(base: &Base, need: &Need) -> usize {
    let everything = base.count as usize;
    match need {
        Need::Any => everything,
        Need::Text(text) => match look_up(base, text) {
            Lookup::Every(lists) => lists[0].entries as usize,
            Lookup::Either(lists) => {
                let most: usize = lists.iter().map(|list| list.entries as usize).sum();
                if text[0] == EDGE { most } else { most.min(base.grams.total2(text[0], text[1]) as usize) }
            }
            Lookup::Listed(_, entries) => entries,
            Lookup::Nothing => 0,
            Lookup::Unknown => everything,
        },
        Need::Ext(exts) => exts.iter().map(|ext| base.extension(ext).1).sum(),
        Need::All(needs) => needs.iter().map(|need| estimate(base, need)).min().unwrap_or(everything),
        Need::One(needs) => needs.iter().map(|need| estimate(base, need)).sum::<usize>().min(everything),
    }
}

fn effort(base: &Base, need: &Need) -> usize {
    let all = base.name_count as usize;
    match need {
        Need::Any => all,
        Need::Text(text) => match look_up(base, text) {
            Lookup::Every(lists) => lists[0].bytes.len() / 32 + if text.len() > 3 { lists[0].names as usize } else { 0 },
            Lookup::Either(lists) => (all / 64 + lists.iter().map(|list| list.bytes.len()).sum::<usize>()) / 32,
            Lookup::Listed(names, _) => names.len() / 16,
            Lookup::Nothing => 0,
            Lookup::Unknown => all,
        },
        Need::Ext(exts) => exts.iter().map(|ext| base.extension(ext).0.len()).sum::<usize>() / 8,
        Need::All(needs) => needs.iter().map(|need| effort(base, need)).min().unwrap_or(all),
        Need::One(needs) => needs.iter().map(|need| effort(base, need)).sum(),
    }
}

fn candidates(base: &Base, need: &Need) -> Option<(NameSet, bool)> {
    let nothing = || Some((NameSet::Few(Vec::new()), true));
    match need {
        Need::Any => None,
        Need::Text(text) => match look_up(base, text) {
            Lookup::Unknown => None,
            Lookup::Nothing => nothing(),
            Lookup::Listed(names, _) => Some((NameSet::Few(grouped(names)).settle(base), true)),
            Lookup::Either(lists) => Some((NameSet::Many(united(base, &lists)).thin(base), true)),
            Lookup::Every(lists) => {
                let postings = Postings::new(lists[0].bytes);
                let set = if lists[0].names as usize > words(base) {
                    NameSet::Many(fill(base, postings))
                } else {
                    let mut groups = Vec::with_capacity(lists[0].names as usize);
                    groups.extend(postings);
                    NameSet::Few(groups)
                };
                Some((narrowed(base, set, &lists[1..]), lists.len() == 1 && text.len() <= 3))
            }
        },
        Need::Ext(exts) => {
            let mut names: Vec<u32> = exts.iter().flat_map(|ext| base.extension(ext).0).copied().collect();
            if exts.len() > 1 {
                names.sort_unstable();
            }
            let mut groups = grouped(&names);
            groups.iter_mut().for_each(|(group, mask)| *mask &= !base.dir_names[*group as usize]);
            groups.retain(|group| group.1 != 0);
            Some((NameSet::Few(groups).settle(base), true))
        }
        Need::All(needs) => {
            let mut order: Vec<(usize, &Need)> = needs.iter().map(|need| (estimate(base, need), need)).collect();
            order.sort_by_key(|(size, _)| *size);
            let (mut set, mut exact) = candidates(base, order[0].1)?;
            for (_, need) in &order[1..] {
                let left = set.count();
                if left == 0 {
                    break;
                }
                let sure = match need {
                    Need::Text(text) => match look_up(base, text) {
                        Lookup::Every(lists) => {
                            let all = lists.iter().all(|list| left * CHECK_COST >= list.bytes.len());
                            set = narrowed(base, set, &lists);
                            all && lists.len() == 1 && text.len() <= 3
                        }
                        Lookup::Listed(names, _) => {
                            set = set.and(base, grouped(names).into_iter());
                            true
                        }
                        Lookup::Nothing => return nothing(),
                        Lookup::Either(_) | Lookup::Unknown => false,
                    },
                    need => match candidates(base, need) {
                        Some((other, sure)) => {
                            set = set.and(base, other.groups());
                            sure
                        }
                        None => false,
                    },
                };
                exact &= sure;
            }
            Some((set, exact))
        }
        Need::One(needs) => {
            let mut all: Option<(NameSet, bool)> = None;
            for need in needs {
                let (set, sure) = candidates(base, need)?;
                all = Some(match all {
                    None => (set, sure),
                    Some((held, exact)) => (held.or(base, set), exact && sure),
                });
            }
            all
        }
    }
}

fn united(base: &Base, lists: &[List]) -> Vec<u64> {
    let mut bits = vec![0u64; words(base)];
    for (group, mask) in lists.iter().flat_map(|list| Postings::new(list.bytes)) {
        if let Some(word) = bits.get_mut(group as usize) {
            *word |= mask;
        }
    }
    bits
}

fn narrowed(base: &Base, mut set: NameSet, lists: &[List]) -> NameSet {
    for list in lists {
        if set.count() * CHECK_COST < list.bytes.len() {
            break;
        }
        set = set.and(base, Postings::new(list.bytes));
    }
    set
}

pub enum NameNode<'a> {
    All(Vec<NameNode<'a>>),
    Any(Vec<NameNode<'a>>),
    Not(Box<NameNode<'a>>),
    Text(&'a Matcher),
    Part(Matcher),
    Ext(&'a [Vec<u8>]),
    Dir(bool),
    Length(Range),
    Shared,
    SharedStem,
}

pub struct Name<'a> {
    index: &'a Index,
    id: Id,
    buffer: &'a mut Vec<u8>,
    is_folded: bool,
}

#[derive(Clone, Copy)]
enum Id {
    Held(u32),
    Added(u32),
}

impl Name<'_> {
    fn is_folder(&self) -> bool {
        match self.id {
            Id::Held(name) => self.index.base.is_dir_name(name),
            Id::Added(id) => self.index.is_dir(id),
        }
    }

    fn spelled(&self) -> &[u8] {
        match self.id {
            Id::Held(name) => self.index.base.spelled(name),
            Id::Added(id) => self.index.spelled(id),
        }
    }

    fn folded(&mut self) -> &[u8] {
        match self.id {
            Id::Added(id) => self.index.folded(id, self.buffer),
            Id::Held(name) => {
                if self.is_folded && !self.index.base.is_special(name) {
                    return self.buffer;
                }
                self.is_folded = true;
                self.index.base.folded(name, self.buffer)
            }
        }
    }

    #[inline]
    fn matches(&mut self, matcher: &Matcher) -> bool {
        if let Id::Held(name) = self.id
            && !self.index.base.is_special(name)
        {
            let (text, range) = self.index.base.place_of(name);
            if range.len() < matcher.least {
                return false;
            }
            if let Some(run) = &matcher.run {
                let has = run.is_in(text, range.clone());
                if !has || run.is_enough {
                    return has;
                }
            }
            if let Some(answer) = matcher.test_ascii(text, range) {
                return answer;
            }
        }
        match matcher.view {
            View::Folded => matcher.test(b"", self.folded()),
            _ => matcher.test(self.spelled(), b""),
        }
    }
}

impl NameNode<'_> {
    fn test(&self, name: &mut Name, shared: &Twins) -> bool {
        match self {
            NameNode::All(nodes) => nodes.iter().all(|node| node.test(name, shared)),
            NameNode::Any(nodes) => nodes.iter().any(|node| node.test(name, shared)),
            NameNode::Not(node) => !node.test(name, shared),
            NameNode::Text(matcher) => name.matches(matcher),
            NameNode::Part(matcher) => name.matches(matcher),
            NameNode::Ext(exts) => {
                let is_listed = |ext: &[u8]| exts.iter().any(|wanted| wanted == ext);
                !name.is_folder() && crate::rank::extension(name.folded()).is_some_and(is_listed)
            }
            NameNode::Dir(wanted) => name.is_folder() == *wanted,
            NameNode::Length(range) => {
                let length = match name.id {
                    Id::Held(held) if !name.index.base.is_special(held) => name.index.base.place_of(held).1.len(),
                    _ => name.spelled().iter().filter(|&&byte| byte & 0xC0 != 0x80).count(),
                };
                range.holds(length as u64)
            }
            NameNode::Shared | NameNode::SharedStem => self.twins(shared).is_some_and(|twins| match name.id {
                Id::Held(name) => twins.held[name as usize >> 6] >> (name & 63) & 1 != 0,
                Id::Added(_) => twins.added.contains(self.shareable(name.folded())),
            }),
        }
    }

    fn need(&self) -> Need {
        match self {
            NameNode::Text(matcher) => matcher.need.clone(),
            NameNode::Part(matcher) => matcher.need.clone(),
            NameNode::Ext(exts) => Need::Ext(exts.to_vec()),
            NameNode::All(nodes) => Need::all(nodes.iter().map(NameNode::need).collect()),
            NameNode::Any(nodes) => Need::one(nodes.iter().map(NameNode::need).collect()),
            _ => Need::Any,
        }
    }

    fn is_need_enough(&self) -> bool {
        match self {
            NameNode::Text(matcher) => matcher.is_need_enough(),
            NameNode::Part(matcher) => matcher.is_need_enough(),
            NameNode::Ext(_) => true,
            NameNode::All(nodes) | NameNode::Any(nodes) => nodes.iter().all(NameNode::is_need_enough),
            _ => false,
        }
    }

    fn twins<'t>(&self, twins: &'t Twins) -> Option<&'t Shared> {
        if matches!(self, NameNode::SharedStem) { twins.stems.as_ref() } else { twins.names.as_ref() }
    }

    fn shareable<'n>(&self, folded: &'n [u8]) -> &'n [u8] {
        if matches!(self, NameNode::SharedStem) { stem(folded) } else { folded }
    }

    fn has(&self, is_it: fn(&NameNode) -> bool) -> bool {
        match self {
            NameNode::All(nodes) | NameNode::Any(nodes) => nodes.iter().any(|node| node.has(is_it)),
            NameNode::Not(node) => node.has(is_it),
            node => is_it(node),
        }
    }
}

pub struct NameTree<'a> {
    index: &'a Index,
    node: NameNode<'a>,
    pub need: Need,
    set: OnceLock<NameSet>,
    twins: Twins,
}

impl<'a> NameTree<'a> {
    pub fn new(index: &'a Index, node: NameNode<'a>) -> NameTree<'a> {
        let twins = Twins {
            names: node.has(|node| matches!(node, NameNode::Shared)).then(|| Shared::new(index)),
            stems: node.has(|node| matches!(node, NameNode::SharedStem)).then(|| Shared::stems(index)),
        };
        NameTree { index, need: node.need(), node, set: OnceLock::new(), twins }
    }

    pub fn extensions(&self) -> Option<&'a [Vec<u8>]> {
        match &self.node {
            NameNode::Ext(exts) => Some(exts),
            NameNode::All(nodes) => match nodes.as_slice() {
                [NameNode::Ext(exts), NameNode::Dir(false)] | [NameNode::Dir(false), NameNode::Ext(exts)] => Some(exts),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn estimate(&self) -> usize {
        let base = &self.index.base;
        if let NameNode::Dir(wanted) = self.node {
            return if wanted { base.dir_count as usize } else { (base.count - base.dir_count) as usize };
        }
        estimate(base, &self.need) + self.index.added_count()
    }

    pub fn prepare(&self, tests: usize) {
        if tests > 64 + effort(&self.index.base, &self.need) {
            self.set();
        }
    }

    pub fn is_ready(&self) -> bool {
        self.set.get().is_some()
    }

    pub fn count(&self) -> usize {
        self.extensions().map_or_else(|| self.count_node(&self.node), |exts| files_with(self.index, exts))
    }

    fn count_node(&self, node: &NameNode) -> usize {
        let index = self.index;
        let short = |matcher: &Matcher| match &matcher.need {
            Need::Text(text) if matcher.is_need_enough() && (text.len() == 3 || !text.contains(&EDGE)) => {
                index.total(text)
            }
            _ => None,
        };
        let known = match node {
            NameNode::Not(inner) => Some(index.len() - self.count_node(inner)),
            NameNode::Dir(true) => Some(index.dir_total()),
            NameNode::Dir(false) => Some(index.len() - index.dir_total()),
            NameNode::Text(matcher) => short(matcher),
            NameNode::Part(matcher) => short(matcher),
            NameNode::Ext(exts) => Some(files_with(index, exts)),
            _ => None,
        };
        known.unwrap_or_else(|| {
            let added = self.added_for(node).len();
            let whole = std::ptr::eq(node, &self.node);
            added + if whole { self.set().entries(index) } else { self.solve(node).entries(index) }
        })
    }

    fn test_with(&self, node: &NameNode, name: u32, buffer: &mut Vec<u8>) -> bool {
        let mut name = Name { index: self.index, id: Id::Held(name), buffer, is_folded: false };
        node.test(&mut name, &self.twins)
    }

    #[inline]
    pub fn test_name(&self, name: u32, buffer: &mut Vec<u8>) -> bool {
        match self.set.get() {
            Some(set) => set.has(name),
            None => self.test_with(&self.node, name, buffer),
        }
    }

    pub fn test_added(&self, id: u32) -> bool {
        self.test_added_with(&self.node, id)
    }

    fn test_added_with(&self, node: &NameNode, id: u32) -> bool {
        let mut name = Name { index: self.index, id: Id::Added(id), buffer: &mut Vec::new(), is_folded: false };
        node.test(&mut name, &self.twins)
    }

    pub fn added(&self) -> Vec<u32> {
        self.added_for(&self.node)
    }

    fn added_for(&self, node: &NameNode) -> Vec<u32> {
        let index = self.index;
        if index.added_count() == 0 {
            return Vec::new();
        }
        fn literal(need: &Need) -> Option<&[u8]> {
            match need {
                Need::Text(text) => Some(text),
                Need::All(needs) => needs.iter().filter_map(literal).max_by_key(|text| text.len()),
                _ => None,
            }
        }
        let need = node.need();
        let Some(text) = literal(&need) else {
            return index.added_ids().filter(|&id| self.test_added_with(node, id)).collect();
        };
        let mut found = Vec::new();
        let finder = memmem::Finder::new(text);
        let mut from = 0;
        while let Some(place) = finder.find(&index.added_text()[from..]).map(|at| from + at) {
            from = place + 1;
            let id = index.added_at(place + (text[0] == EDGE) as usize);
            if found.last() != Some(&id) && index.is_live(id) && self.test_added_with(node, id) {
                found.push(id);
            }
        }
        found
    }

    pub fn set(&self) -> &NameSet {
        self.set.get_or_init(|| self.solve(&self.node))
    }

    fn solve(&self, node: &NameNode) -> NameSet {
        let base = &self.index.base;
        match node {
            NameNode::Not(inner) => self.solve(inner).not(base),
            NameNode::Dir(true) => NameSet::Many(base.dir_names.to_vec()),
            NameNode::Dir(false) => NameSet::Many(base.dir_names.to_vec()).not(base),
            NameNode::Shared | NameNode::SharedStem => {
                NameSet::Many(node.twins(&self.twins).map_or_else(|| vec![0; words(base)], |twins| twins.held.clone()))
            }
            NameNode::Any(nodes) => {
                let sets = nodes.iter().map(|node| self.solve(node));
                sets.reduce(|all, set| all.or(base, set)).unwrap_or(NameSet::Few(Vec::new()))
            }
            NameNode::All(nodes) if estimate(base, &node.need()) > base.count as usize / 4 => {
                let sets = nodes.iter().map(|node| self.solve(node));
                sets.reduce(|all, set| all.and(base, set.groups()))
                    .unwrap_or_else(|| NameSet::Few(Vec::new()).not(base))
            }
            _ => {
                let everything = || (NameSet::Few(Vec::new()).not(base), false);
                let (set, exact) = candidates(base, &node.need()).unwrap_or_else(everything);
                if exact && node.is_need_enough() {
                    return set;
                }
                set.keep(base, |name, buffer| self.test_with(node, name, buffer))
            }
        }
    }
}

fn files_with(index: &Index, exts: &[Vec<u8>]) -> usize {
    let mut exts: Vec<&Vec<u8>> = exts.iter().collect();
    exts.sort_unstable();
    exts.dedup();
    exts.into_iter().map(|ext| index.files_with(ext)).sum()
}

struct Twins {
    names: Option<Shared>,
    stems: Option<Shared>,
}

fn stem(name: &[u8]) -> &[u8] {
    match name.iter().rposition(|&byte| byte == b'.') {
        Some(dot @ 1..) => &name[..dot],
        _ => name,
    }
}

struct Shared {
    held: Vec<u64>,
    added: HashSet<Vec<u8>>,
}

impl Shared {
    fn new(index: &Index) -> Shared {
        let base = &index.base;
        let mut held = base.shared_names.to_vec();
        let mut touched: HashMap<Vec<u8>, usize> = HashMap::new();
        let mut buffer = Vec::new();
        for id in index.gone_ids() {
            touched.entry(index.folded(id, &mut buffer).to_vec()).or_default();
        }
        for id in index.added_ids() {
            *touched.entry(index.folded(id, &mut buffer).to_vec()).or_default() += 1;
        }
        let mut added = HashSet::new();
        for (folded, more) in touched {
            let slot = base.slot(&collate(&folded), true, b"");
            let first = if slot < base.count { base.name_of(slot) } else { base.name_count };
            let family = (first..base.name_count).take_while(|&name| base.folded(name, &mut Vec::new()) == folded);
            let names: Vec<u32> = family.collect();
            let live = |name: &u32| {
                let entries = base.entries_of(*name);
                (entries.len() as u32 - index.gone_between(entries.start, entries.end)) as usize
            };
            let shared = names.iter().map(live).sum::<usize>() + more > 1;
            for name in names {
                let word = &mut held[name as usize >> 6];
                *word = *word & !(1 << (name & 63)) | (shared as u64) << (name & 63);
            }
            if shared && more > 0 {
                added.insert(folded);
            }
        }
        Shared { held, added }
    }

    fn stems(index: &Index) -> Shared {
        let base = &index.base;
        let of_held = |buffer: &mut Vec<u8>, name: u32| {
            let entries = base.entries_of(name);
            let live = entries.len() as u32 - index.gone_between(entries.start, entries.end);
            (hash(stem(base.folded(name, buffer)), 1), name, live)
        };
        let mut all: Vec<(u64, u32, u32)> =
            (0..base.name_count).into_par_iter().map_init(Vec::new, of_held).collect();
        let mut buffer = Vec::new();
        let came: Vec<Vec<u8>> = index.added_ids().map(|id| stem(index.folded(id, &mut buffer)).to_vec()).collect();
        all.extend(came.iter().enumerate().map(|(at, stem)| (hash(stem, 1), base.name_count + at as u32, 1)));
        all.par_sort_unstable();
        let mut held = vec![0u64; words(base)];
        let mut added = HashSet::new();
        for same in all.chunk_by(|a, b| a.0 == b.0) {
            if same.iter().map(|one| one.2).sum::<u32>() < 2 {
                continue;
            }
            for &(_, name, _) in same {
                match name.checked_sub(base.name_count) {
                    None => held[name as usize >> 6] |= 1 << (name & 63),
                    Some(at) => {
                        added.insert(came[at as usize].clone());
                    }
                }
            }
        }
        Shared { held, added }
    }
}
