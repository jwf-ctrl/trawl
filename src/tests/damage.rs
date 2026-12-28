use std::sync::mpsc;
use std::time::Duration;
use crate::base::{Base, Raw};
use crate::blob::Sink;
use crate::index::Index;
use crate::live;
use crate::ntfs::{self, FileName, Part, Record};
use crate::query::Query;
use crate::search::{self, Search, Sort};
use crate::usn::{Touch, Touched};

const NOW: u32 = 1_780_000_000;
const ROOT: u32 = 5;
const FIRST: u32 = 16;
const LAST: u32 = 60;
const PATIENCE: Duration = Duration::from_secs(60);
const NAMES: [&str; 12] =
    ["a", "b.txt", "report.pdf", "Report.PDF", "node_modules", "", ".", r"x\y", "\0", "日本", "e\u{301}", "trailing. "];
const QUERIES: [&str; 13] = [
    "", "a", "folder:", "file:", "size:>1", "empty:", "child:a", "parents:>3", "ext:txt", r"path:a\b", "dupe:", "in:C:\\",
    "rep",
];

struct Random(u64);

impl Random {
    fn of(seed: u64, round: u64, number: u32) -> Random {
        let mut random = Random(seed << 40 ^ round << 32 ^ u64::from(number));
        (0..4).for_each(|_| _ = random.below(2));
        random
    }

    fn below(&mut self, end: u32) -> u32 {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % u64::from(end)) as u32
    }

    fn number(&mut self) -> u32 {
        match self.below(8) {
            0 => ROOT,
            1 => self.below(FIRST),
            2 => LAST + self.below(1_000),
            _ => FIRST + self.below(LAST - FIRST),
        }
    }

    fn record(&mut self) -> Record {
        let is_extension = self.below(6) == 0;
        let name = |random: &mut Random| {
            let name = NAMES[random.below(NAMES.len() as u32) as usize].to_string();
            FileName { parent: random.number().into(), namespace: 1, name }
        };
        Record {
            base: if is_extension { self.number().into() } else { 0 },
            dir: self.below(2) == 0,
            attributes: 0,
            mtime: 0,
            ctime: 0,
            size: (self.below(5) > 0).then(|| self.below(9).into()),
            names: (0..self.below(4)).map(|_| name(self)).collect(),
        }
    }
}

fn built(raw: &Raw) -> Index {
    Index::over(Base::build(raw, Sink::Memory(Vec::new()), NOW).unwrap())
}

fn listed(index: &Index, text: &str) -> Vec<String> {
    let query = Query::parse(text).unwrap().bind(index).unwrap();
    let search = Search::new(index, &query);
    let mut paths: Vec<String> = search.page(Sort::Path, false, 0, usize::MAX).iter().map(|&id| index.path(id)).collect();
    assert_eq!(paths.len(), search.total(), "{text}");
    paths.sort_unstable();
    paths
}

fn read_a_damaged_volume(seed: u64) {
    let random = &mut Random(seed);
    let mut parts: Vec<Part> = (0..1 + random.below(3)).map(|_| Part::default()).collect();
    for number in FIRST..LAST {
        let at = random.below(parts.len() as u32) as usize;
        parts[at].push(number, random.record());
    }
    let mut index = built(&ntfs::join(parts, "C:"));
    for round in 0..4 {
        let touched: Touched = (0..random.below(12))
            .map(|_| random.number())
            .map(|number| (number, Touch { id: number.into(), parent: None }))
            .collect();
        let known: Vec<bool> = (0..LAST + 1_000).map(|number| index.knows_record(0, number)).collect();
        let records = live::gather(
            &touched,
            |number| known[number as usize],
            |number, _| {
                let mut random = Random::of(seed, round, number);
                match random.below(6) {
                    0 => None,
                    1 => Some(None),
                    _ => Some(Some(random.record())),
                }
            },
            |folder| {
                let mut random = Random::of(seed, round + 4, folder as u32);
                (0..random.below(3)).map(|_| (random.number().into(), random.record())).collect()
            },
        );
        live::commit(&mut index, 0, &records, 0);
        let rebuilt = built(&index.to_raw(|_| true));
        for query in QUERIES {
            assert_eq!(listed(&index, query), listed(&rebuilt, query), "seed {seed}, query {query:?}");
        }
        assert!(listed(&index, "").iter().all(|path| path.starts_with("C:")), "seed {seed}");
        search::usage(&index, None, 5).unwrap();
    }
}

#[test]
fn records_that_contradict_each_other_are_survived() {
    let (done, is_done) = mpsc::channel();
    std::thread::spawn(move || {
        (1..=400).for_each(read_a_damaged_volume);
        let _ = done.send(());
    });
    is_done.recv_timeout(PATIENCE).expect("a damaged volume panicked the engine or kept it busy forever");
}
