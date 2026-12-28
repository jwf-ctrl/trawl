use crate::base::{Filing, NONE, fetch};
use crate::fold::fold_into;
use crate::index::{Index, Key, Ordered};
use crate::matcher::{Matcher, Need, Place, View};
use crate::names::{NameNode, NameTree};
use crate::query::{Kids, Node, Pred, Range};
use rayon::prelude::*;
use std::sync::atomic::{AtomicU64, Ordering};

const PARALLEL: usize = 16_384;
const PIECE: usize = 4_096;
const FEW_SPANS: usize = 6;
const BATCH: usize = 128;

#[derive(Default)]
pub struct Scratch {
    pub name: Vec<u8>,
    path: String,
    folded: Vec<u8>,
}

pub struct Dirs {
    pub spans: Vec<(u32, u32)>,
    bits: Vec<u64>,
    added: Vec<bool>,
}

impl Dirs {
    pub fn new(index: &Index, mut roots: Vec<u32>, direct: bool) -> Dirs {
        let base = &index.base;
        roots.sort_unstable();
        roots.dedup();
        let held = roots.partition_point(|&dir| dir < base.dir_count);
        let mut spans: Vec<(u32, u32)> = Vec::new();
        for &dir in &roots[..held] {
            let end = if direct { dir + 1 } else { base.dir_end[dir as usize] };
            match spans.last_mut() {
                Some(last) if dir <= last.1 => last.1 = last.1.max(end),
                _ => spans.push((dir, end)),
            }
        }
        let mut bits = Vec::new();
        if spans.len() > FEW_SPANS {
            bits = vec![0u64; base.dir_count as usize / 64 + 1];
            spans.iter().for_each(|&(from, to)| fill(&mut bits, from, to));
        }
        let mut dirs = Dirs { spans, bits, added: vec![false; index.added_dirs() as usize] };
        roots[held..].iter().for_each(|&dir| dirs.added[(dir - base.dir_count) as usize] = true);
        if !direct {
            for at in 0..dirs.added.len() {
                let dir = base.dir_count + at as u32;
                let above = index.dir_parent(dir);
                debug_assert!(above < dir, "a folder is numbered after the one it lies in");
                dirs.added[at] = dirs.added[at] || dirs.has(index, above);
            }
        }
        dirs
    }

    #[inline]
    pub fn has(&self, index: &Index, dir: u32) -> bool {
        if dir < index.base.dir_count {
            if self.bits.is_empty() {
                return self.spans.iter().any(|span| span.0 <= dir && dir < span.1);
            }
            return self.bits[dir as usize >> 6] >> (dir & 63) & 1 != 0;
        }
        dir != NONE && self.added.get((dir - index.base.dir_count) as usize).copied().unwrap_or(false)
    }

    fn slices<'a>(&'a self, index: &'a Index) -> impl Iterator<Item = &'a [u32]> {
        let first = &index.base.dir_first;
        self.spans.iter().map(move |&(from, to)| {
            &index.base.by_path[first[from as usize] as usize..first[to as usize] as usize]
        })
    }

    pub fn estimate(&self, index: &Index) -> usize {
        self.slices(index).map(<[u32]>::len).sum::<usize>() + index.added_count()
    }

    fn count(&self, index: &Index) -> usize {
        let gone: usize = self.spans.iter().map(|&(from, to)| index.gone_inside(from, to)).sum();
        let held: usize = self.slices(index).map(<[u32]>::len).sum();
        held - gone + index.added_ids().filter(|&id| self.has(index, index.parent(id))).count()
    }
}

fn fill(bits: &mut [u64], from: u32, to: u32) {
    let (first, last) = (from as usize >> 6, (to - 1) as usize >> 6);
    let (head, tail) = (u64::MAX << (from & 63), u64::MAX >> (63 - ((to - 1) & 63)));
    if first == last {
        bits[first] |= head & tail;
        return;
    }
    bits[first] |= head;
    bits[first + 1..last].fill(u64::MAX);
    bits[last] |= tail;
}

pub enum Test<'a> {
    All(Vec<Test<'a>>),
    Any(Vec<Test<'a>>),
    Not(Box<Test<'a>>),
    Name(NameTree<'a>),
    Value(Key, Range),
    Weight(Range),
    Depth(Range),
    Attributes(u16),
    Inside(Dirs),
    Among(Vec<u32>),
    Path(Box<Test<'a>>, &'a Matcher),
    Children(Kids, Range),
    Same(Key, Vec<u64>),
    Filed(Filed<'a>),
}

pub struct Filed<'a> {
    slices: Vec<&'a [u32]>,
    count: usize,
    name: usize,
    value: usize,
}

const MANY_SLICES: usize = 512;

fn cut<'a>(
    index: &'a Index,
    exts: &[Vec<u8>],
    filing: Filing,
    (from, to): (u64, u64),
    value: impl Fn(u32) -> u64,
) -> Vec<&'a [u32]> {
    let mut exts: Vec<&Vec<u8>> = exts.iter().collect();
    exts.sort_unstable();
    exts.dedup();
    let slices = exts.into_iter().map(|ext| {
        let list = index.base.files_with(ext, filing);
        let start = list.partition_point(|&id| value(id) < from);
        &list[start..start + list[start..].partition_point(|&id| value(id) <= to)]
    });
    slices.filter(|slice| !slice.is_empty()).collect()
}

pub fn filed_by<'a>(index: &'a Index, exts: &[Vec<u8>], key: Key, range: &Range) -> Option<Vec<&'a [u32]>> {
    let filing = match key {
        Key::Size => Filing::Size,
        Key::Modified => Filing::Mtime,
        Key::Created | Key::Score => return None,
    };
    Some(cut(index, exts, filing, (range.low, range.high), |id| index.held_value(key, id)))
}

impl<'a> Filed<'a> {
    fn new(index: &'a Index, tests: &[Test<'a>]) -> Option<Filed<'a>> {
        let base = &index.base;
        let (name, exts) = tests.iter().enumerate().find_map(|(at, test)| match test {
            Test::Name(tree) => Some((at, tree.extensions()?)),
            _ => None,
        })?;
        let options = tests.iter().enumerate().filter_map(|(value, test)| {
            let slices = match test {
                Test::Value(key, range) => filed_by(index, exts, *key, range)?,
                Test::Inside(dirs) if dirs.spans.len() * exts.len() <= MANY_SLICES => {
                    let above = |id: u32| base.parent[id as usize] as u64;
                    let spans = dirs.spans.iter().filter(|(from, to)| from < to);
                    let inside = |&(from, to): &(u32, u32)| cut(index, exts, Filing::Dir, (from as u64, to as u64 - 1), above);
                    spans.flat_map(inside).collect()
                }
                _ => return None,
            };
            let count = slices.iter().map(|slice| slice.len()).sum();
            Some(Filed { slices, count, name, value })
        });
        options.min_by_key(|filed| filed.count)
    }

    fn covers(&self, place: usize) -> bool {
        place == self.name || place == self.value
    }

    fn shifts(&self, index: &Index, tests: &[Test]) -> (Vec<u32>, Vec<u32>) {
        let mut scratch = Scratch::default();
        let mut has_name = |id: &u32| tests[self.name].holds(index, *id, &mut scratch);
        match &tests[self.value] {
            Test::Value(key, range) => {
                let shift = index.shift(*key);
                let mut ids = |list: &Ordered| -> Vec<u32> {
                    list.between(range.low, range.high).iter().map(|item| item.1).filter(&mut has_name).collect()
                };
                (ids(&shift.left), ids(&shift.came))
            }
            Test::Inside(dirs) => {
                let was_inside = |id: &u32| dirs.has(index, index.base.parent[*id as usize]);
                let left = index.gone_ids().filter(was_inside).filter(&mut has_name).collect();
                let is_inside = |id: &u32| dirs.has(index, index.parent(*id));
                (left, index.added_ids().filter(is_inside).filter(&mut has_name).collect())
            }
            _ => (Vec::new(), Vec::new()),
        }
    }
}

fn is_about_names(node: &Node) -> bool {
    match node {
        Node::All(nodes) | Node::Any(nodes) => nodes.iter().all(is_about_names),
        Node::Not(node) => is_about_names(node),
        Node::Leaf(pred) => matches!(
            pred,
            Pred::Text { path: false, .. } | Pred::Ext(_) | Pred::Dir(_) | Pred::Length(_) | Pred::SameName
                | Pred::SameStem
        ),
    }
}

fn name_node(node: &Node) -> NameNode<'_> {
    match node {
        Node::All(nodes) => NameNode::All(nodes.iter().map(name_node).collect()),
        Node::Any(nodes) => NameNode::Any(nodes.iter().map(name_node).collect()),
        Node::Not(node) => NameNode::Not(Box::new(name_node(node))),
        Node::Leaf(Pred::Text { matcher, .. }) => NameNode::Text(matcher),
        Node::Leaf(Pred::Ext(exts)) => NameNode::Ext(exts),
        Node::Leaf(Pred::Dir(wanted)) => NameNode::Dir(*wanted),
        Node::Leaf(Pred::Length(range)) => NameNode::Length(*range),
        Node::Leaf(Pred::SameStem) => NameNode::SharedStem,
        Node::Leaf(_) => NameNode::Shared,
    }
}

fn flatten<'a>(node: &'a Node, out: &mut Vec<&'a Node>) {
    match node {
        Node::All(inner) => inner.iter().for_each(|node| flatten(node, out)),
        other => out.push(other),
    }
}

fn names<'a>(index: &'a Index, nodes: Vec<&'a Node>, join: fn(Vec<NameNode<'a>>) -> NameNode<'a>) -> Test<'a> {
    let mut nodes: Vec<NameNode> = nodes.into_iter().map(name_node).collect();
    let node = if nodes.len() == 1 { nodes.remove(0) } else { join(nodes) };
    Test::Name(NameTree::new(index, node))
}

pub fn compile<'a>(index: &'a Index, node: &'a Node) -> Test<'a> {
    let mut parts = Vec::new();
    flatten(node, &mut parts);
    let (about_names, others): (Vec<&Node>, Vec<&Node>) = parts.into_iter().partition(|node| is_about_names(node));
    let mut tests: Vec<Test> = others.into_iter().map(|node| compile_one(index, node)).collect();
    if !about_names.is_empty() {
        tests.push(names(index, about_names, NameNode::All));
    }
    tests.sort_by_key(Test::cost);
    if let Some(filed) = Filed::new(index, &tests) {
        tests.push(Test::Filed(filed));
    }
    Test::All(tests)
}

fn compile_one<'a>(index: &'a Index, node: &'a Node) -> Test<'a> {
    let pred = match node {
        node if is_about_names(node) => return names(index, vec![node], NameNode::All),
        Node::All(_) => return compile(index, node),
        Node::Not(inner) => return Test::Not(Box::new(compile_one(index, inner))),
        Node::Any(nodes) => {
            let (about_names, others): (Vec<&Node>, Vec<&Node>) = nodes.iter().partition(|node| is_about_names(node));
            let mut tests: Vec<Test> = others.into_iter().map(|node| compile_one(index, node)).collect();
            if !about_names.is_empty() {
                tests.push(names(index, about_names, NameNode::Any));
            }
            tests.sort_by_key(Test::cost);
            return Test::Any(tests);
        }
        Node::Leaf(pred) => pred,
    };
    match pred {
        Pred::Text { matcher, .. } => path_term(index, matcher),
        Pred::Size(range) => Test::Value(Key::Size, *range),
        Pred::FolderSize(range) => Test::Weight(*range),
        Pred::Modified(range) => Test::Value(Key::Modified, *range),
        Pred::Created(range) => Test::Value(Key::Created, *range),
        Pred::Depth(range) => Test::Depth(*range),
        Pred::Attributes(mask) => Test::Attributes(*mask),
        Pred::Below { direct, dir, .. } => Test::Inside(Dirs::new(index, vec![*dir], *direct)),
        Pred::Empty => Test::Among(empty_folders(index)),
        Pred::Children(kids, range) => Test::Children(*kids, *range),
        Pred::ChildNamed(matcher) => Test::Among(folders_holding(index, matcher)),
        Pred::Same(key) => Test::Same(*key, shared_values(index, *key)),
        Pred::Ext(_) | Pred::Dir(_) | Pred::Length(_) | Pred::SameName | Pred::SameStem => Test::All(Vec::new()),
    }
}

fn folders_holding(index: &Index, child: &Matcher) -> Vec<u32> {
    let children = matching(index, &Test::Name(NameTree::new(index, NameNode::Text(child))));
    let mut dirs: Vec<u32> = children.into_iter().map(|id| index.parent(id)).filter(|&dir| dir != NONE).collect();
    dirs.sort_unstable();
    dirs.dedup();
    let mut found: Vec<u32> = dirs.into_iter().map(|dir| index.dir_entry(dir)).collect();
    found.sort_unstable();
    found
}

fn empty_folders(index: &Index) -> Vec<u32> {
    let base = &index.base;
    let held: &[u32] = index.cache.empty_dirs.get_or_init(|| {
        let empty = (0..base.dir_count as usize).filter(|&dir| base.dir_first[dir] == base.dir_first[dir + 1]);
        let mut found: Vec<u32> = empty.map(|dir| base.dir_entry[dir]).collect();
        found.sort_unstable();
        found
    });
    if index.overlay() == 0 {
        return held.to_vec();
    }
    let mut grown: Vec<u32> = index.grown_dirs().map(|dir| index.dir_entry(dir)).collect();
    grown.sort_unstable();
    let mut drops = grown.iter().copied().peekable();
    let mut found = Vec::with_capacity(held.len());
    for &id in held {
        while drops.next_if(|&drop| drop < id).is_some() {}
        if drops.peek() != Some(&id) && !index.is_gone(id) {
            found.push(id);
        }
    }
    let mut shrunk: Vec<u32> = index.shrunk_dirs().filter(|&dir| dir < base.dir_count).collect();
    shrunk.dedup();
    let is_empty = |dir: u32| index.inside(dir).next().is_none();
    let emptied = |&dir: &u32| index.is_live(index.dir_entry(dir)) && is_empty(dir);
    found.extend(shrunk.into_iter().filter(emptied).map(|dir| index.dir_entry(dir)));
    found.extend(index.added_ids().filter(|&id| index.is_dir(id) && is_empty(index.dir_of(id))));
    found.sort_unstable();
    found
}

fn shared_by(index: &Index, key: Key, value: u64) -> (&[u32], usize) {
    let shift = index.shift(key);
    let held = held_range(index, key, &Range { low: value, high: value });
    (held, held.len() - shift.left.between(value, value).len() + shift.came.between(value, value).len())
}

fn held_twins(index: &Index, key: Key) -> Vec<u64> {
    if key == Key::Size {
        return index.base.shared_sizes.to_vec();
    }
    let bits: Vec<AtomicU64> = (0..index.base.count / 64 + 1).map(|_| AtomicU64::new(0)).collect();
    let mark = |id: u32| bits[id as usize >> 6].fetch_or(1 << (id & 63), Ordering::Relaxed);
    index.held_order(key).par_windows(2).with_min_len(PIECE).for_each(|pair| {
        if index.held_value(key, pair[0]) == index.held_value(key, pair[1]) {
            pair.iter().for_each(|&id| {
                mark(id);
            });
        }
    });
    bits.into_iter().map(AtomicU64::into_inner).collect()
}

fn shared_values(index: &Index, key: Key) -> Vec<u64> {
    let mut bits = held_twins(index, key);
    let shift = index.shift(key);
    let mut touched: Vec<u64> = shift.left.all().iter().chain(shift.came.all()).map(|item| item.0).collect();
    touched.sort_unstable();
    touched.dedup();
    for value in touched {
        let (run, live) = shared_by(index, key, value);
        for &id in run {
            let word = &mut bits[id as usize >> 6];
            *word = *word & !(1 << (id & 63)) | ((live > 1) as u64) << (id & 63);
        }
    }
    bits
}

fn path_term<'a>(index: &'a Index, matcher: &'a Matcher) -> Test<'a> {
    fn rough<'a>(index: &'a Index, need: &Need) -> Test<'a> {
        match need {
            Need::Text(text) => {
                let bare = text.strip_prefix(&[0]).unwrap_or(text);
                path_text(index, bare.strip_suffix(&[0]).unwrap_or(bare))
            }
            Need::All(needs) => Test::All(needs.iter().map(|need| rough(index, need)).collect()),
            Need::One(needs) => Test::Any(needs.iter().map(|need| rough(index, need)).collect()),
            Need::Any | Need::Ext(_) => Test::All(Vec::new()),
        }
    }
    match &matcher.need {
        Need::Text(text) if matcher.is_need_enough() && !text.contains(&0) => path_text(index, text),
        need => Test::Path(Box::new(rough(index, need)), matcher),
    }
}

fn part<'a>(index: &'a Index, text: &str, start: bool, end: bool) -> NameTree<'a> {
    let matcher = Matcher::text(text, View::Folded, Place { start, end, word: false });
    NameTree::new(index, NameNode::Part(matcher))
}

fn folders_named(index: &Index, tree: &NameTree) -> Vec<u32> {
    let base = &index.base;
    let mut found = Vec::new();
    for (group, mut mask) in tree.set().groups() {
        while mask != 0 {
            let name = group * 64 + mask.trailing_zeros();
            mask &= mask - 1;
            if base.is_dir_name(name) {
                found.extend(base.entries_of(name).filter(|&id| !index.is_gone(id)).map(|id| base.dir_of(id)));
            }
        }
    }
    found.extend(tree.added().into_iter().filter(|&id| index.is_dir(id)).map(|id| index.dir_of(id)));
    found
}

struct Trail<'t> {
    text: &'t str,
    parts: Vec<&'t str>,
    ends: Vec<usize>,
}

impl Trail<'_> {
    fn leads_to(&self, index: &Index, dir: u32, upto: usize, buffer: &mut Vec<u8>) -> bool {
        let mut at = dir;
        for part in (0..=upto).rev() {
            if at == NONE {
                return false;
            }
            let above = index.dir_parent(at);
            let name = index.folded(index.dir_entry(at), buffer);
            if above == NONE || part == 0 {
                return name.ends_with(&self.text.as_bytes()[..self.ends[part]]);
            }
            if name != self.parts[part].as_bytes() {
                return false;
            }
            at = above;
        }
        true
    }
}

fn path_text<'a>(index: &'a Index, text: &[u8]) -> Test<'a> {
    let Ok(text) = std::str::from_utf8(text) else { return Test::Any(Vec::new()) };
    if text.is_empty() {
        return Test::All(Vec::new());
    }
    let volume_roots: Vec<u32> = index.volumes.iter().map(|volume| volume.root).collect();
    let mut buffer = Vec::new();
    let mut root_has = |root: u32, part: &[u8]| {
        memchr::memmem::find(index.folded(index.dir_entry(root), &mut buffer), part).is_some()
    };
    let deep_roots: Vec<u32> = volume_roots.iter().copied().filter(|&root| root_has(root, b"\\")).collect();
    let mut tops: Vec<u32> = deep_roots.iter().copied().filter(|&root| root_has(root, text.as_bytes())).collect();
    let mut own: Vec<u32> = tops.iter().map(|&root| index.dir_entry(root)).collect();

    let parts: Vec<&str> = text.split('\\').collect();
    let last = parts.len() - 1;
    if last == 0 {
        let tree = part(index, text, false, false);
        tops.extend(folders_named(index, &tree));
        return Test::Any(vec![Test::Inside(Dirs::new(index, tops, false)), Test::Name(tree)]);
    }
    let mut ends = Vec::with_capacity(parts.len());
    parts.iter().fold(0, |start, part| {
        ends.push(start + part.len());
        start + part.len() + 1
    });
    let trail = Trail { text, ends, parts };
    let end = trail.parts[last];
    let above = folders_ending(index, &trail, last - 1, &deep_roots);
    if end.is_empty() {
        let above = above.unwrap_or_else(|| volume_roots.clone());
        let is_drive = |dir: &u32| volume_roots.contains(dir) && index.name(index.dir_entry(*dir)).ends_with(':');
        own.extend(above.iter().copied().filter(is_drive).map(|dir| index.dir_entry(dir)));
        own.sort_unstable();
        own.dedup();
        tops.extend(above);
        return Test::Any(vec![Test::Inside(Dirs::new(index, tops, false)), Test::Among(own)]);
    }
    let above = above.map_or_else(|| Dirs::new(index, volume_roots, false), |dirs| Dirs::new(index, dirs, true));
    own.extend(children_starting(index, above, end));
    own.sort_unstable();
    own.dedup();
    tops.extend(own.iter().filter(|&&id| index.is_dir(id)).map(|&id| index.dir_of(id)));
    Test::Any(vec![Test::Inside(Dirs::new(index, tops, false)), Test::Among(own)])
}

fn children_starting(index: &Index, above: Dirs, start: &str) -> Vec<u32> {
    let tree = part(index, start, true, false);
    if above.estimate(index) >= tree.estimate() {
        return matching(index, &Test::All(vec![Test::Name(tree), Test::Inside(above)]));
    }
    let held = sift(above.slices(index), |id, scratch| {
        !index.is_gone(id) && index.folded(id, &mut scratch.name).starts_with(start.as_bytes())
    });
    let added = tree.added().into_iter().filter(|&id| above.has(index, index.parent(id)));
    held.into_iter().chain(added).collect()
}

fn folders_ending(index: &Index, trail: &Trail, upto: usize, deep_roots: &[u32]) -> Option<Vec<u32>> {
    let mut buffer = Vec::new();
    let mut open: Vec<(u32, usize)> = Vec::new();
    let mut from = 0;
    if !(1..=upto).any(|at| trail.parts[at].is_empty()) {
        let (pivot, tree) = (0..=upto)
            .filter(|&at| !trail.parts[at].is_empty())
            .map(|at| (at, part(index, trail.parts[at], at > 0, true)))
            .min_by_key(|(_, tree)| tree.estimate())?;
        open.extend(folders_named(index, &tree).into_iter().map(|dir| (dir, pivot)));
        open.retain(|&(dir, at)| trail.leads_to(index, dir, at, &mut buffer));
        from = pivot + 1;
    }
    for &root in deep_roots {
        open.extend((from..=upto).filter(|&at| trail.leads_to(index, root, at, &mut buffer)).map(|at| (root, at)));
    }
    let mut found = Vec::new();
    while let Some((dir, at)) = open.pop() {
        if at == upto {
            found.push(dir);
            continue;
        }
        let children = index.children_named(dir, trail.parts[at + 1].as_bytes());
        open.extend(children.into_iter().filter(|&id| index.is_dir(id)).map(|id| (index.dir_of(id), at + 1)));
    }
    Some(found)
}

impl Test<'_> {
    fn cost(&self) -> u32 {
        match self {
            Test::Value(..) | Test::Attributes(_) | Test::Weight(_) | Test::Inside(_) | Test::Same(..) => 1,
            Test::Among(_) | Test::Depth(_) => 3,
            Test::Name(_) => 5,
            Test::Children(..) => 20,
            Test::Path(..) => 50,
            Test::Filed(_) => 0,
            Test::Not(test) => test.cost(),
            Test::All(tests) | Test::Any(tests) => tests.iter().map(Test::cost).sum::<u32>() + 1,
        }
    }

    pub fn prepare(&self, calls: usize) {
        match self {
            Test::Name(tree) => tree.prepare(calls),
            Test::All(tests) | Test::Any(tests) => tests.iter().for_each(|test| test.prepare(calls)),
            Test::Not(test) | Test::Path(test, _) => test.prepare(calls),
            _ => {}
        }
    }

    fn fetch(&self, index: &Index, id: u32) {
        let base = &index.base;
        match self {
            Test::Value(Key::Size, _) | Test::Weight(_) => base.fetch_size(id),
            Test::Value(Key::Modified, _) => fetch(&base.mtime, id as usize),
            Test::Value(Key::Created, _) => fetch(&base.ctime, id as usize),
            Test::Attributes(_) => fetch(&base.attributes, id as usize),
            Test::Inside(_) | Test::Depth(_) => fetch(&base.parent, id as usize),
            Test::Not(test) | Test::Path(test, _) => test.fetch(index, id),
            Test::All(tests) | Test::Any(tests) => tests.iter().for_each(|test| test.fetch(index, id)),
            _ => {}
        }
    }

    pub fn holds(&self, index: &Index, id: u32, scratch: &mut Scratch) -> bool {
        match self {
            Test::All(tests) => tests.iter().all(|test| test.holds(index, id, scratch)),
            Test::Any(tests) => tests.iter().any(|test| test.holds(index, id, scratch)),
            Test::Not(test) => !test.holds(index, id, scratch),
            Test::Name(tree) if id < index.base.count => tree.test_name(index.base.name_of(id), &mut scratch.name),
            Test::Name(tree) => tree.test_added(id),
            Test::Value(key, range) => index.value(*key, id).is_some_and(|value| range.holds(value)),
            Test::Weight(range) => range.holds(index.size(id)),
            Test::Depth(range) => range.holds(index.depth(id)),
            Test::Attributes(mask) => index.attributes(id) & mask == *mask,
            Test::Inside(dirs) => dirs.has(index, index.parent(id)),
            Test::Among(list) => list.binary_search(&id).is_ok(),
            Test::Path(rough, matcher) => {
                if !rough.holds(index, id, scratch) {
                    return false;
                }
                index.path_into(id, &mut scratch.path);
                scratch.folded.clear();
                fold_into(&scratch.path, &mut scratch.folded);
                matcher.test(scratch.path.as_bytes(), &scratch.folded)
            }
            Test::Children(kids, range) => {
                let counts = |id: u32| match kids {
                    Kids::Any => true,
                    Kids::Files => !index.is_dir(id),
                    Kids::Folders => index.is_dir(id),
                };
                index.is_dir(id) && {
                    let children = index.inside(index.dir_of(id));
                    range.holds(children.filter(|&child| counts(child)).count() as u64)
                }
            }
            Test::Filed(_) => true,
            Test::Same(key, bits) => {
                if id < index.base.count && !index.is_moved(id) {
                    return bits[id as usize >> 6] >> (id & 63) & 1 != 0;
                }
                index.value(*key, id).is_some_and(|value| shared_by(index, *key, value).1 > 1)
            }
        }
    }

    pub fn estimate(&self, index: &Index) -> usize {
        match self {
            Test::All(tests) => tests.iter().map(|test| test.estimate(index)).min().unwrap_or(index.len()),
            Test::Any(tests) => tests.iter().map(|test| test.estimate(index)).sum::<usize>().min(index.len()),
            Test::Name(tree) => tree.estimate(),
            Test::Value(key, range) => {
                held_range(index, *key, range).len() + index.shift(*key).came.between(range.low, range.high).len()
            }
            Test::Inside(dirs) => dirs.estimate(index),
            Test::Among(list) => list.len(),
            Test::Path(rough, _) => rough.estimate(index),
            Test::Children(..) => index.dir_total(),
            Test::Filed(filed) => filed.count + index.overlay(),
            Test::Not(_) | Test::Weight(_) | Test::Depth(_) | Test::Attributes(_) | Test::Same(..) => index.len(),
        }
    }

    pub fn quick_count(&self, index: &Index) -> Option<usize> {
        match self {
            Test::All(tests) => match tests.as_slice() {
                [] => Some(index.len()),
                [only] => only.quick_count(index),
                [_, _, Test::Filed(filed)] => {
                    let (left, came) = filed.shifts(index, tests);
                    Some(filed.count - left.len() + came.len())
                }
                _ => None,
            },
            Test::Name(tree) => Some(tree.count()),
            Test::Value(key, range) => {
                let shift = index.shift(*key);
                let left = shift.left.between(range.low, range.high).len();
                Some(held_range(index, *key, range).len() - left + shift.came.between(range.low, range.high).len())
            }
            Test::Inside(dirs) => Some(dirs.count(index)),
            Test::Among(list) => Some(list.len()),
            Test::Not(test) => Some(index.len() - test.quick_count(index)?),
            Test::Any(tests) => {
                let (big, first) = tests.iter().enumerate().max_by_key(|(_, test)| test.estimate(index))?;
                let rest = || tests.iter().enumerate().filter(|(at, _)| *at != big).map(|(_, test)| test);
                if rest().map(|test| test.estimate(index)).sum::<usize>() > index.len() / 2 {
                    return None;
                }
                let count = first.quick_count(index)?;
                let lacks = |id: u32, scratch: &mut Scratch| !first.holds(index, id, scratch);
                let mut found: Vec<u32> = rest().flat_map(|test| gather(index, test, &lacks)).collect();
                if tests.len() > 2 {
                    found.par_sort_unstable();
                    found.dedup();
                }
                Some(count + found.len())
            }
            _ => None,
        }
    }
}

pub fn held_range<'a>(index: &'a Index, key: Key, range: &Range) -> &'a [u32] {
    let order = index.held_order(key);
    let from = order.partition_point(|&id| index.held_value(key, id) < range.low);
    let to = from + order[from..].partition_point(|&id| index.held_value(key, id) <= range.high);
    &order[from..to]
}

type Ahead<'k> = &'k (dyn Fn(u32) + Sync);
type Keep<'k> = &'k (dyn Fn(u32, &mut Scratch) -> bool + Sync);

fn sift<'s>(slices: impl Iterator<Item = &'s [u32]>, keep: impl Fn(u32, &mut Scratch) -> bool + Sync) -> Vec<u32> {
    let slices: Vec<&[u32]> = slices.filter(|slice| !slice.is_empty()).collect();
    if slices.iter().map(|slice| slice.len()).sum::<usize>() < PARALLEL {
        let mut scratch = Scratch::default();
        return slices.into_iter().flatten().copied().filter(|&id| keep(id, &mut scratch)).collect();
    }
    let pieces: Vec<&[u32]> = slices.into_iter().flat_map(|slice| slice.chunks(PIECE)).collect();
    let found: Vec<Vec<u32>> = pieces
        .into_par_iter()
        .map_init(Scratch::default, |scratch, piece| piece.iter().copied().filter(|&id| keep(id, scratch)).collect())
        .collect();
    found.concat()
}

fn gather_named(index: &Index, tree: &NameTree, keep: Keep, ahead: Ahead) -> Vec<u32> {
    let base = &index.base;
    let set = tree.set();
    let is_big = || tree.estimate() > PARALLEL && set.entries(index) > PARALLEL;
    let collect = |groups: &mut dyn Iterator<Item = (u32, u64)>, scratch: &mut Scratch| {
        let mut found = Vec::new();
        let mut names = Vec::with_capacity(BATCH + 64);
        loop {
            names.clear();
            for (group, mut mask) in &mut *groups {
                fetch(&base.name_first, group as usize * 64 + mask.trailing_zeros() as usize);
                while mask != 0 {
                    names.push(group * 64 + mask.trailing_zeros());
                    mask &= mask - 1;
                }
                if names.len() >= BATCH {
                    break;
                }
            }
            if names.is_empty() {
                return found;
            }
            names.iter().for_each(|&name| ahead(base.name_first[name as usize]));
            for &name in &names {
                found.extend(base.entries_of(name).filter(|&id| !index.is_gone(id) && keep(id, scratch)));
            }
        }
    };
    let mut own = Scratch::default();
    let mut found = if !is_big() {
        collect(&mut set.groups(), &mut own)
    } else {
        let found: Vec<Vec<u32>> = set
            .parts()
            .par_iter()
            .map_init(Scratch::default, |scratch, part| collect(&mut part.iter().copied(), scratch))
            .collect();
        found.concat()
    };
    found.extend(tree.added().into_iter().filter(|&id| keep(id, &mut own)));
    found
}

fn gather(index: &Index, test: &Test, keep: Keep) -> Vec<u32> {
    let mut own = Scratch::default();
    match test {
        Test::Name(tree) => gather_named(index, tree, keep, &|_| {}),
        Test::Value(key, range) => {
            let held = held_range(index, *key, range);
            let mut found = sift(std::iter::once(held), |id, scratch| !index.is_moved(id) && keep(id, scratch));
            let came = index.shift(*key).came.between(range.low, range.high);
            found.extend(came.iter().map(|item| item.1).filter(|&id| keep(id, &mut own)));
            found
        }
        Test::Inside(dirs) => {
            let mut found = sift(dirs.slices(index), |id, scratch| !index.is_gone(id) && keep(id, scratch));
            let added = index.added_ids().filter(|&id| dirs.has(index, index.parent(id)));
            found.extend(added.filter(|&id| keep(id, &mut own)));
            found
        }
        Test::Among(list) => sift(std::iter::once(list.as_slice()), keep),
        Test::Path(rough, _) => gather(index, rough, &|id, scratch| test.holds(index, id, scratch) && keep(id, scratch)),
        Test::Any(tests) => {
            let mut found = Vec::new();
            for (at, test) in tests.iter().enumerate() {
                let is_new = |id: u32, scratch: &mut Scratch| !tests[..at].iter().any(|test| test.holds(index, id, scratch));
                found.extend(gather(index, test, &|id, scratch| keep(id, scratch) && is_new(id, scratch)));
            }
            found
        }
        Test::All(tests) if !tests.is_empty() => {
            let sizes: Vec<usize> = tests.iter().map(|test| test.estimate(index)).collect();
            let driver = (0..tests.len()).min_by_key(|&at| sizes[at]).unwrap_or(0);
            let filed = match &tests[driver] {
                Test::Filed(filed) => Some(filed),
                _ => None,
            };
            let is_needed = |at: usize| at != driver && !filed.is_some_and(|filed| filed.covers(at));
            let others: Vec<&Test> =
                tests.iter().enumerate().filter(|(at, _)| is_needed(*at)).map(|(_, test)| test).collect();
            others.iter().for_each(|test| test.prepare(sizes[driver]));
            let all = |id: u32, scratch: &mut Scratch| {
                others.iter().all(|test| test.holds(index, id, scratch)) && keep(id, scratch)
            };
            match &tests[driver] {
                Test::Name(tree) => {
                    gather_named(index, tree, &all, &|id| others.iter().for_each(|test| test.fetch(index, id)))
                }
                Test::Filed(filed) => {
                    let is_gone = |id: u32| match tests[filed.value] {
                        Test::Value(..) => index.is_moved(id),
                        _ => index.is_gone(id),
                    };
                    let mut found =
                        sift(filed.slices.iter().copied(), |id, scratch| !is_gone(id) && all(id, scratch));
                    found.extend(filed.shifts(index, tests).1.into_iter().filter(|&id| all(id, &mut own)));
                    found
                }
                other => gather(index, other, &all),
            }
        }
        _ => {
            test.prepare(index.len());
            let passes = |id: u32, scratch: &mut Scratch| test.holds(index, id, scratch) && keep(id, scratch);
            let count = index.base.count;
            let starts: Vec<u32> = (0..count).step_by(PIECE).collect();
            let held: Vec<Vec<u32>> = starts
                .into_par_iter()
                .map_init(Scratch::default, |scratch, from| {
                    let ids = from..(from + PIECE as u32).min(count);
                    ids.filter(|&id| !index.is_gone(id) && passes(id, scratch)).collect()
                })
                .collect();
            let mut found = held.concat();
            found.extend(index.added_ids().filter(|&id| passes(id, &mut own)));
            found
        }
    }
}

pub fn matching(index: &Index, test: &Test) -> Vec<u32> {
    gather(index, test, &|_, _| true)
}
