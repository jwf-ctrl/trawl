use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use crate::attr::{DIR, EXTRA_LINK, HIDDEN, READONLY, SYSTEM};
use crate::base::{Base, Item, Mode, NONE, Raw, RawVolume};
use crate::blob::Sink;
use crate::fold::{collate, fold};
use crate::index::{Index, Key, Meta, same_name};
use crate::query::{Kids, Node, Pred, Query};
use crate::rank;
use crate::search::{Search, Sort};

const NOW: u32 = 1_780_000_000;

const NAMES: [&str; 46] = [
    "report.txt", "Report.TXT", "report", "rep.pdf", "Über.txt", "uber.txt", "a", "A.log", "b.log", "node_modules",
    "index.js", "index.html", "v1.2.zip", "v10.2.zip", "v2.zip", "Windows", "System32", "my-art.png", "start_art",
    "日本.txt", "日本語", "x y.doc", "007.txt", "7.txt", "07.txt", "file (1).jpg", "file 10.jpg", "file 9.jpg", ".git",
    "no ext", "test", "Test.case", "testing.rs", "contest", "e\u{301}te.txt", "ete.txt", "İstanbul", "straße.md",
    "STRASSE.md", "a.b.c", "users", "documents", "config.json", "json", "trailing.", "aaaaaaaaaaaaaaaaaaaaab",
];

const TERMS: [&str; 106] = [
    "a", "re", "rep", "report", "txt", ".txt", "t", "e", "ab", "aaa", "zzqq", "ü", "über", "日", "本.", "ete", "é",
    "*.log", "*.txt", "v?.zip", "v*.zip", "*a*b*", "report*", "?", "file (1)", "\"x y\"", "\"file 1\"", "ss", "ß",
    "ext:txt", "ext:txt;log;zip", "ext:js,html", "file:", "folder:", "file:a", "folder:a", "folder:test", "case:Report",
    "case:report", "accents:uber", "ww:art", "ww:test", "ww:a", "exact:a", "exact:report.txt", "startwith:re",
    "endwith:txt", "startwith:v1", "size:0", "size:>5", "size:3..9", "size:<4", "size:empty", "dm:>2026-06", "dm:2026",
    "dm:<2026-05-20", "dc:2026-05", "rc:>2026-06-01", "len:>10", "len:1", "len:4..6", "depth:1", "depth:>3", "root:",
    "attrib:h", "attrib:rs", "attrib:d", "empty:", "childcount:0", "childcount:>3", "childfilecount:1",
    "childfoldercount:>1", "child:report.txt", "child:*.log", "dupe:", "sizedupe:", "dmdupe:", "dcdupe:", "namepartdupe:",
    "filelist:report.txt;A.log;7.txt", "regex:^v\\d+", "regex:(foo|rep).*t",
    "regex:^a$", "regex:t$", "type:doc", "audio:", "doc:rep", "archive:", "path:report", "path:node_modules",
    "path:*test*log", "literal:a.b", "similar:reprot", "similar:tset", "path:similar:dcouments", "ext:txt;txt",
    "file:ext:txt", "regex:[a-z]{12}", "regex:(?i)STRASSE",
    "regex:[a-z]{4,}", "regex:^[a-z]{4}\\.", "regex:[a-z0-9]{3}-[a-z]{2}", "r*r*t", "*r*.t*t", "folder:*e*t*", "case:*R*T*",
];

const FILED: [&str; 8] =
    ["size:>3", "size:0", "size:3..9", "dm:>2026-06", "dm:<2026-05-20", "in:C:\\", "parent:C:\\", "size:<5 dm:>2026-05"];

const PATHS: [&str; 26] = [
    "a\\", "\\a", "\\a\\", "a\\b", "users\\", "test\\report", "C:\\", "c:\\a", "windows\\system32", "\\\\nas\\share",
    "nas\\share\\a", "share\\", "deep\\root\\", "deep\\root\\a", "root\\", "p\\r", "E:\\de", "\\re", "s\\t", "path:\\",
    "path:regex:^c:.*txt$", "path:C:", "*\\a", "c:\\*.txt", "path:case:Report", "\\\\",
];

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 16
    }

    fn below(&mut self, end: usize) -> usize {
        (self.next() % end as u64) as usize
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }

    fn name(&mut self) -> String {
        if self.below(4) > 0 {
            return self.pick(&NAMES).to_string();
        }
        (0..1 + self.below(6)).map(|_| self.pick(&['a', 'b', 'B', 't', '.', '1', '0', '-', ' ', 'é', 'r'])).collect()
    }

    fn meta(&mut self, dir: bool) -> Meta {
        let attributes = [HIDDEN, READONLY, SYSTEM].iter().filter(|_| self.below(5) == 0).sum::<u16>();
        let link = if !dir && self.below(12) == 0 { EXTRA_LINK } else { 0 };
        Meta {
            size: if dir { 0 } else { self.pick(&[0, 1, 2, 3, 5, 8, 8, 100, 5_000_000_000]) },
            mtime: self.pick(&[0, NOW, NOW - 86_400 * 40, NOW - 86_400 * 10 - self.0 as u32 % 50, NOW + 5]),
            ctime: NOW - self.below(6) as u32 * 86_400 * 30,
            attributes: attributes | link | if dir { DIR } else { 0 },
        }
    }
}

struct File {
    parent: Option<usize>,
    name: String,
    meta: Meta,
    live: bool,
}

#[derive(Default)]
struct Model {
    files: Vec<File>,
}

impl Model {
    fn live(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.files.len()).filter(|&at| self.files[at].live)
    }

    fn chain(&self, at: usize) -> Vec<usize> {
        let mut chain = vec![at];
        while let Some(above) = self.files[chain[chain.len() - 1]].parent {
            chain.push(above);
        }
        chain.reverse();
        chain
    }

    fn path(&self, at: usize) -> String {
        let chain = self.chain(at);
        let names: Vec<&str> = chain.iter().map(|&at| self.files[at].name.as_str()).collect();
        let path = names.join("\\");
        if chain.len() == 1 && path.ends_with(':') { path + "\\" } else { path }
    }

    fn is_dir(&self, at: usize) -> bool {
        self.files[at].meta.is_dir()
    }

    fn children(&self, at: usize) -> impl Iterator<Item = usize> + '_ {
        self.live().filter(move |&child| self.files[child].parent == Some(at))
    }

    fn is_below(&self, at: usize, above: usize) -> bool {
        self.chain(at).iter().rev().skip(1).any(|&dir| dir == above)
    }

    fn is_free(&self, parent: usize, name: &str) -> bool {
        !self.children(parent).any(|id| same_name(&self.files[id].name, name))
    }

    fn remove(&mut self, at: usize) {
        let below: Vec<usize> = self.live().filter(|&id| id == at || self.is_below(id, at)).collect();
        below.into_iter().for_each(|id| self.files[id].live = false);
    }

    fn name_order(&self, a: usize, b: usize) -> Ordering {
        let key = |at: usize| (collate(&fold(&self.files[at].name)), !self.is_dir(at), self.files[at].name.as_str());
        key(a).cmp(&key(b))
    }

    fn path_order(&self, a: usize, b: usize) -> Ordering {
        let (x, y) = (self.chain(a), self.chain(b));
        let (dirs_x, dirs_y) = (&x[..x.len() - 1], &y[..y.len() - 1]);
        for (&p, &q) in dirs_x.iter().zip(dirs_y) {
            if p != q {
                return self.name_order(p, q);
            }
        }
        dirs_x.len().cmp(&dirs_y.len()).then_with(|| self.name_order(a, b))
    }
}

struct Facts<'m> {
    model: &'m Model,
    paths: Vec<String>,
    folded: Vec<Vec<u8>>,
    children: Vec<Vec<usize>>,
    weights: Vec<(u64, u64)>,
    names: HashMap<Vec<u8>, usize>,
    stems: HashMap<Vec<u8>, usize>,
    sizes: HashMap<u64, usize>,
    written: HashMap<u32, usize>,
    made: HashMap<u32, usize>,
    by_path: HashMap<String, usize>,
}

fn stem(name: &[u8]) -> &[u8] {
    match name.iter().rposition(|&byte| byte == b'.') {
        Some(dot) if dot > 0 => &name[..dot],
        _ => name,
    }
}

impl Facts<'_> {
    fn new(model: &Model) -> Facts<'_> {
        let count = model.files.len();
        let mut facts = Facts {
            model,
            paths: (0..count).map(|at| model.path(at)).collect(),
            folded: model.files.iter().map(|file| fold(&file.name)).collect(),
            children: vec![Vec::new(); count],
            weights: vec![(0, 0); count],
            names: HashMap::new(),
            stems: HashMap::new(),
            sizes: HashMap::new(),
            written: HashMap::new(),
            made: HashMap::new(),
            by_path: HashMap::new(),
        };
        for at in model.live() {
            let file = &model.files[at];
            facts.by_path.insert(facts.paths[at].clone(), at);
            *facts.names.entry(facts.folded[at].clone()).or_default() += 1;
            *facts.stems.entry(stem(&facts.folded[at]).to_vec()).or_default() += 1;
            *facts.written.entry(file.meta.mtime).or_default() += 1;
            *facts.made.entry(file.meta.ctime).or_default() += 1;
            if let Some(parent) = file.parent {
                facts.children[parent].push(at);
            }
            if model.is_dir(at) {
                continue;
            }
            *facts.sizes.entry(file.meta.size).or_default() += 1;
            facts.weights[at] = (file.meta.size, 1);
            if file.meta.attributes & EXTRA_LINK == 0 {
                for &dir in model.chain(at).iter().rev().skip(1) {
                    facts.weights[dir].0 += file.meta.size;
                    facts.weights[dir].1 += 1;
                }
            }
        }
        facts
    }

    fn holds(&self, node: &Node, at: usize) -> bool {
        let pred = match node {
            Node::All(nodes) => return nodes.iter().all(|node| self.holds(node, at)),
            Node::Any(nodes) => return nodes.iter().any(|node| self.holds(node, at)),
            Node::Not(node) => return !self.holds(node, at),
            Node::Leaf(pred) => pred,
        };
        let model = self.model;
        let file = &model.files[at];
        let is_dir = model.is_dir(at);
        let folded = &self.folded[at];
        match pred {
            Pred::Text { matcher, path: false } => matcher.test(file.name.as_bytes(), folded),
            Pred::Text { matcher, path: true } => matcher.test(self.paths[at].as_bytes(), &fold(&self.paths[at])),
            Pred::Ext(exts) => !is_dir && rank::extension(folded).is_some_and(|ext| exts.iter().any(|e| e == ext)),
            Pred::Size(range) => !is_dir && range.holds(file.meta.size),
            Pred::FolderSize(range) => range.holds(self.weights[at].0),
            Pred::Modified(range) => range.holds(file.meta.mtime as u64),
            Pred::Created(range) => range.holds(file.meta.ctime as u64),
            Pred::Depth(range) => range.holds(model.chain(at).len() as u64 - 1),
            Pred::Length(range) => range.holds(file.name.chars().count() as u64),
            Pred::Dir(wanted) => is_dir == *wanted,
            Pred::Attributes(mask) => file.meta.attributes & mask == *mask,
            Pred::Below { path, direct, .. } => {
                let above: Vec<usize> = model.chain(at).into_iter().rev().skip(1).collect();
                let near = if *direct { 1 } else { above.len() };
                let is_it = |dir: &usize| same_name(self.paths[*dir].trim_end_matches('\\'), path.trim_end_matches('\\'));
                above.iter().take(near).any(is_it)
            }
            Pred::Empty => is_dir && self.children[at].is_empty(),
            Pred::Children(kids, range) => {
                let counts = |&&id: &&usize| match kids {
                    Kids::Any => true,
                    Kids::Files => !model.is_dir(id),
                    Kids::Folders => model.is_dir(id),
                };
                is_dir && range.holds(self.children[at].iter().filter(counts).count() as u64)
            }
            Pred::ChildNamed(matcher) => {
                self.children[at].iter().any(|&id| matcher.test(model.files[id].name.as_bytes(), &self.folded[id]))
            }
            Pred::SameName => self.names[folded] > 1,
            Pred::SameStem => self.stems[stem(folded)] > 1,
            Pred::Same(Key::Size) => !is_dir && self.sizes[&file.meta.size] > 1,
            Pred::Same(Key::Modified) => self.written[&file.meta.mtime] > 1,
            Pred::Same(Key::Created) => self.made[&file.meta.ctime] > 1,
            Pred::Same(Key::Score) => unreachable!(),
        }
    }
}

fn grow(random: &mut Random, count: usize) -> (Model, Raw) {
    let mut model = Model::default();
    let mut raw = Raw::default();
    let roots = [("C:", Mode::Mft), ("D:", Mode::Journal), ("\\\\nas\\share", Mode::Walk), ("E:\\deep\\root", Mode::Walk)];
    let roots = &roots[..1 + random.below(4)];
    let mut dirs: Vec<usize> = Vec::new();
    let mut taken = HashSet::new();
    for at in 0..count.max(roots.len()) {
        let root = roots.get(at);
        let dir = root.is_some() || random.below(3) == 0;
        let parent = root.is_none().then(|| random.pick(&dirs));
        let name = root.map_or_else(|| random.name(), |root| root.0.to_string());
        if !taken.insert((parent, name.to_lowercase())) {
            continue;
        }
        let meta = random.meta(dir);
        let item = Item {
            name_off: 0,
            name_len: 0,
            parent: parent.map_or(NONE, |parent| parent as u32),
            size: meta.size,
            mtime: meta.mtime,
            ctime: meta.ctime,
            record: if root.is_none_or(|root| root.1 != Mode::Walk) { 30 + at as u32 } else { NONE },
            attributes: meta.attributes,
        };
        let id = raw.push(&name, item);
        if let Some(root) = root {
            raw.volumes.push(RawVolume { root: id, mode: root.1, journal_id: 7, next_usn: 9 });
        }
        dirs.extend(dir.then_some(model.files.len()));
        model.files.push(File { parent, name, meta, live: true });
    }
    (model, raw)
}

fn change(random: &mut Random, model: &mut Model, index: &mut Index, steps: usize) {
    for _ in 0..steps {
        let live: Vec<usize> = model.live().collect();
        let dirs: Vec<usize> = live.iter().copied().filter(|&at| model.is_dir(at)).collect();
        let at = random.pick(&live);
        let into = random.pick(&dirs);
        let id = index.resolve(&model.path(at)).expect("known");
        let into_id = index.dir_of(index.resolve(&model.path(into)).expect("known"));
        let is_root = model.files[at].parent.is_none();
        match random.below(10) {
            0..=3 => {
                let name = random.name();
                if model.is_free(into, &name) {
                    let dir = random.below(3) == 0;
                    let meta = random.meta(dir);
                    index.add(into_id, &name, meta, NONE);
                    model.files.push(File { parent: Some(into), name, meta, live: true });
                }
            }
            4 | 5 if !is_root => {
                index.remove(id);
                model.remove(at);
            }
            6 | 7 => {
                let dir = model.is_dir(at);
                let meta = random.meta(dir);
                index.set_meta(id, meta);
                model.files[at].meta = meta;
            }
            8 | 9 if !is_root && into != at && !model.is_below(into, at) => {
                let name = if random.below(2) == 0 { model.files[at].name.clone() } else { random.name() };
                if model.is_free(into, &name) {
                    index.move_to(id, into_id, &name);
                    model.files[at].parent = Some(into);
                    model.files[at].name = name;
                }
            }
            _ => {}
        }
        if random.below(4) == 0 {
            index.settle();
        }
    }
    index.settle();
}

fn query(random: &mut Random, model: &Model) -> String {
    fn term(random: &mut Random, model: &Model) -> String {
        let not = if random.below(6) == 0 { "!" } else { "" };
        let term = match random.below(12) {
            0..=6 => random.pick(&TERMS).to_string(),
            7..=9 => random.pick(&PATHS).to_string(),
            _ => {
                let dirs: Vec<usize> = model.live().filter(|&at| model.is_dir(at)).collect();
                let path = model.path(random.pick(&dirs));
                format!("{}\"{}\"", random.pick(&["in:", "parent:", "", "path:"]), path)
            }
        };
        format!("{not}{term}")
    }
    let count = 1 + random.below(3);
    let mut text = Vec::new();
    for _ in 0..count {
        text.push(match random.below(7) {
            3 => format!("{} {}", random.pick(&["ext:txt;log", "ext:txt", "type:doc", "file:ext:js,txt"]), random.pick(&FILED)),
            0 => format!("{} | {}", term(random, model), term(random, model)),
            1 => format!("<{} {}> | {}", term(random, model), term(random, model), term(random, model)),
            2 => format!("!<{} | {}>", term(random, model), term(random, model)),
            _ => term(random, model),
        });
    }
    text.join(" ")
}

const SORTS: [Sort; 7] =
    [Sort::Relevance, Sort::Name, Sort::Path, Sort::Size, Sort::Extension, Sort::Modified, Sort::Created];

fn check(random: &mut Random, model: &Model, index: &Index, queries: usize) {
    let ids: Vec<u32> = (0..index.base.count).filter(|&id| !index.is_gone(id)).chain(index.added_ids()).collect();
    assert_eq!(ids.len(), index.len());
    let facts = Facts::new(model);
    assert_eq!(facts.by_path.len(), ids.len());
    let mut model_of: HashMap<u32, usize> = HashMap::new();
    for &id in &ids {
        let path = index.path(id);
        let at = *facts.by_path.get(&path).unwrap_or_else(|| panic!("{path} should not exist"));
        model_of.insert(id, at);
        let (size, files) = facts.weights[at];
        assert_eq!(index.size(id), size, "size of {path}");
        assert_eq!(index.meta(id), model.files[at].meta, "meta of {path}");
        assert_eq!(index.depth(id), model.chain(at).len() as u64 - 1, "depth of {path}");
        assert_eq!(index.resolve(&path), Some(id), "{path}");
        if index.is_dir(id) {
            assert_eq!(index.dir_files(index.dir_of(id)), files, "files in {path}");
        }
    }
    assert_eq!(index.dir_total(), ids.iter().filter(|&&id| index.is_dir(id)).count());
    let mut order = ids.clone();
    order.sort_by_key(|&id| index.name_key(id));
    assert!(order.windows(2).all(|pair| model.name_order(model_of[&pair[0]], model_of[&pair[1]]).is_le()), "names");
    order.sort_by(|&a, &b| index.compare_by_path(a, b));
    for pair in order.windows(2) {
        let (a, b) = (model_of[&pair[0]], model_of[&pair[1]]);
        assert!(model.path_order(a, b).is_le(), "{} before {}", model.path(a), model.path(b));
    }

    for _ in 0..queries {
        let text = query(random, model);
        let parsed = Query::parse(&text).unwrap_or_else(|error| panic!("{text}: {error}"));
        let Ok(parsed) = parsed.bind(index) else { continue };
        let mut expected: Vec<u32> = ids.iter().copied().filter(|id| facts.holds(&parsed.node, model_of[id])).collect();
        let search = Search::new(index, &parsed);
        let show = |ids: &[u32]| ids.iter().map(|&id| index.path(id)).collect::<Vec<_>>();
        if search.total() != expected.len() {
            let found = search.page(Sort::Name, false, 0, usize::MAX);
            let extra: Vec<u32> = found.iter().copied().filter(|id| !expected.contains(id)).collect();
            expected.retain(|id| !found.contains(id));
            let (total, extra, missing) = (search.total(), show(&extra), show(&expected));
            panic!("{text:?} counts {total}, lists {}; extra {extra:?}, missing {missing:?}", found.len());
        }
        let sort = random.pick(&SORTS);
        let reverse = random.below(2) == 0;
        let points = |id: u32| {
            let name = fold(index.name(id));
            let sum: i32 = parsed.words.iter().map(|word| rank::quality(&name, &memchr::memmem::Finder::new(word))).sum();
            index.score(id) as i64 + if parsed.words.is_empty() { 0 } else { sum as i64 / parsed.words.len() as i64 }
        };
        let value = |id: u32| match sort {
            Sort::Relevance => points(id),
            Sort::Size => index.size(id) as i64,
            Sort::Modified => index.mtime(id) as i64,
            Sort::Created => index.ctime(id) as i64,
            Sort::Extension => -(index.ext_rank(id) as i64),
            Sort::Name | Sort::Path => 0,
        };
        expected.sort_by(|&a, &b| {
            let turn = |order: Ordering| if reverse { order.reverse() } else { order };
            match sort {
                Sort::Name => turn(index.name_key(a).cmp(&index.name_key(b))),
                Sort::Path => turn(index.compare_by_path(a, b)),
                _ => turn(value(b).cmp(&value(a))).then_with(|| index.name_key(a).cmp(&index.name_key(b))),
            }
        });
        let limit = random.pick(&[1, 3, 10, 1000]);
        let offset = random.pick(&[0, 0, 1, 7]);
        let end = expected.len().min(offset + limit);
        let wanted = expected.get(offset.min(end)..end).unwrap_or_default();
        let fresh = Search::new(index, &parsed).page(sort, reverse, offset, limit);
        assert_eq!(show(&fresh), show(wanted), "{text:?} by {sort:?}, reverse {reverse}, from {offset}, {limit} rows");
        let all = search.page(sort, reverse, 0, usize::MAX);
        assert_eq!(show(&all), show(&expected), "all of {text:?} by {sort:?}, reverse {reverse}");
    }
}

fn build(raw: &Raw) -> Index {
    Index::over(Base::build(raw, Sink::Memory(Vec::new()), NOW).expect("built in memory"))
}

fn rounds() -> u64 {
    std::env::var("ORACLE_ROUNDS").ok().and_then(|text| text.parse().ok()).unwrap_or(60)
}

#[test]
fn searches_agree_with_the_model() {
    for seed in 1..=rounds() {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let count = random.pick(&[1, 5, 40, 200]);
        let (mut model, raw) = grow(&mut random, count);
        let mut index = build(&raw);
        println!("seed {seed}, {count} files");
        check(&mut random, &model, &index, 25);
        for steps in [3, 40] {
            change(&mut random, &mut model, &mut index, steps);
            check(&mut random, &model, &index, 25);
        }
        let mut index = build(&index.to_raw(|_| true));
        check(&mut random, &model, &index, 10);
        change(&mut random, &mut model, &mut index, 10);
        check(&mut random, &model, &index, 10);
    }
}

#[test]
fn big_trees_agree_with_the_model() {
    for seed in 1..=rounds().div_ceil(20) {
        let mut random = Random(seed.wrapping_mul(0xD134_2543_DE82_EF95));
        let count = random.pick(&[3_000, 20_000, 60_000]);
        let (mut model, raw) = grow(&mut random, count);
        println!("seed {seed}, {count} files");
        let mut index = build(&raw);
        check(&mut random, &model, &index, 60);
        change(&mut random, &mut model, &mut index, 300);
        check(&mut random, &model, &index, 60);
    }
}
