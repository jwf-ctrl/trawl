use crate::base::{Base, Raw};
use crate::blob::Sink;
use crate::index::Index;
use crate::live::{self, Records};
use crate::near;
use crate::ntfs::{self, FileName, Part, Record};
use crate::query::{Query, Sought};
use crate::search::{self, Search, Sort};
use crate::usn::{Touch, Touched};

const ARCHIVE: u32 = 0x20;
const HIDDEN: u32 = 0x2;
const EPOCH: u64 = 116_444_736_000_000_000;

fn file(parent: u64, name: &str, size: u64, mtime: u64) -> Record {
    Record {
        attributes: ARCHIVE,
        size: Some(size),
        mtime: EPOCH + mtime * 10_000_000,
        names: vec![FileName { parent, namespace: 1, name: name.into() }],
        ..Record::default()
    }
}

fn folder(parent: u64, name: &str) -> Record {
    Record { dir: true, size: None, ..file(parent, name, 0, 0) }
}

fn index_of(records: Vec<(u32, Record)>) -> Index {
    let mut part = Part::default();
    records.into_iter().for_each(|(number, record)| part.push(number, record));
    built(&ntfs::join(vec![part], "C:"))
}

fn built(raw: &Raw) -> Index {
    Index::over(Base::build(raw, Sink::Memory(Vec::new()), 1_780_000_000).unwrap())
}

fn sample() -> Index {
    index_of(vec![
        (100, folder(5, "Users")),
        (101, folder(100, "me")),
        (102, file(101, "Report Final.pdf", 3 << 20, 1_700_000_000)),
        (103, file(101, "report-draft.docx", 900, 1_600_000_000)),
        (104, folder(101, "node_modules")),
        (105, file(104, "report.js", 10, 1_500_000_000)),
        (106, Record { attributes: ARCHIVE | HIDDEN, ..file(101, ".env", 40, 1_650_000_000) }),
        (107, file(101, "Übersicht.txt", 12, 1_550_000_000)),
        (3, file(5, "$Volume", 0, 0)),
    ])
}

fn paths(index: &Index, text: &str, sort: Sort) -> Vec<String> {
    let query = Query::parse(text).unwrap().bind(index).unwrap();
    let ids = Search::new(index, &query).page(sort, false, 0, usize::MAX);
    ids.iter().map(|&id| index.path(id)).collect()
}

fn names(index: &Index, text: &str) -> Vec<String> {
    let mut found: Vec<String> =
        paths(index, text, Sort::Name).iter().map(|p| p.rsplit('\\').next().unwrap().to_string()).collect();
    found.sort();
    found
}

#[test]
fn metadata_files_stay_out_and_paths_are_complete() {
    let index = sample();
    assert!(paths(&index, "$Volume", Sort::Name).is_empty());
    assert_eq!(paths(&index, "draft", Sort::Name), [r"C:\Users\me\report-draft.docx"]);
    assert_eq!(index.path(index.resolve("c:/users/ME").unwrap()), r"C:\Users\me");
}

#[test]
fn terms_and_filters() {
    let index = sample();
    let all = ["Report Final.pdf", "report-draft.docx", "report.js"];
    assert_eq!(names(&index, "REPORT"), all);
    assert_eq!(names(&index, "report final"), ["Report Final.pdf"]);
    assert_eq!(names(&index, "\"report final\""), ["Report Final.pdf"]);
    assert_eq!(names(&index, "final|draft"), ["Report Final.pdf", "report-draft.docx"]);
    assert_eq!(names(&index, "report !draft !path:node_modules"), ["Report Final.pdf"]);
    assert_eq!(names(&index, "<final|draft> ext:docx"), ["report-draft.docx"]);
    assert_eq!(names(&index, "rep*.??f"), ["Report Final.pdf"]);
    assert_eq!(names(&index, r"me\report-"), ["report-draft.docx"]);
    assert_eq!(names(&index, "ext:PDF;js"), ["Report Final.pdf", "report.js"]);
    assert_eq!(names(&index, "size:>1mb"), ["Report Final.pdf"]);
    assert_eq!(names(&index, "size:10..40 file:"), [".env", "report.js", "Übersicht.txt"]);
    assert_eq!(names(&index, "übersicht"), ["Übersicht.txt"]);
    assert_eq!(names(&index, "case:Report"), ["Report Final.pdf"]);
    assert_eq!(names(&index, "attrib:h"), [".env"]);
    assert_eq!(names(&index, "folder:users"), ["Users"]);
    assert_eq!(names(&index, r"parent:C:\Users\me folder:"), ["node_modules"]);
    assert_eq!(names(&index, r"in:C:\Users report").len(), 3);
    assert_eq!(names(&index, r"regex:^report\.js$"), ["report.js"]);
    assert_eq!(names(&index, "dm:2023"), ["Report Final.pdf"]);
    assert_eq!(names(&index, "dm:<2018 file:"), ["report.js"]);
    assert_eq!(names(&index, "type:doc report"), ["Report Final.pdf", "report-draft.docx"]);
    assert_eq!(names(&index, "depth:4"), ["report.js"]);
    assert_eq!(names(&index, "child:REPORT.js"), ["node_modules"]);
    assert!(names(&index, "case:child:REPORT.js").is_empty());
    assert_eq!(names(&index, r"regex:child:^report\.js$"), ["node_modules"]);
    assert_eq!(names(&index, "!root: folder: size:>1mb"), ["Users", "me"]);
    assert_eq!(names(&index, "!root: type:folder size:>1mb"), ["Users", "me"]);
    assert_eq!(names(&index, "case:folder:me size:>1mb"), ["me"]);
}

#[test]
fn small_files_with_the_extension_of_a_film_are_code() {
    let index = index_of(vec![
        (100, file(5, "clip.mp4", 10, 0)),
        (101, file(5, "recording.ts", 900 << 20, 0)),
        (102, file(5, "server.ts", 4_000, 0)),
        (103, file(5, "module.mts", 4_000, 0)),
    ]);
    assert_eq!(names(&index, "type:video"), ["clip.mp4", "recording.ts"]);
    assert_eq!(names(&index, "!type:video file:"), ["module.mts", "server.ts"]);
    assert!(names(&index, "type:code").contains(&"server.ts".to_string()));
}

#[test]
fn errors_name_the_column_and_the_fix() {
    let error = |text: &str| Query::parse(text).err().unwrap().to_string();
    assert_eq!(error("a sizee:>1"), "unknown function 'sizee:'; did you mean 'size:'? (column 3)");
    assert!(error("size:vast").starts_with("bad size 'vast'"));
    assert!(error("\"open").starts_with("unterminated quote"));
    assert!(error("<a b").starts_with("'<' is missing"));
    assert!(error("a|").starts_with("expected a search term"));
    assert!(error("shell:nowhere").contains("unknown folder"));
    assert!(error("width:wide").contains("width:1920"));
    assert!(error("orientation:up").contains("portrait"));
    assert!(error("a|artist:x").contains("cannot be combined with |"));
    assert!(error("a|content:x").contains("cannot be combined with |"));
    let missing = Query::parse(r"in:C:\nowhere").unwrap().bind(&sample()).err().unwrap();
    assert!(missing.message.starts_with("folder not found"));
}

#[test]
fn hostile_queries_do_not_crash() {
    let deep = "<".repeat(5000);
    let endless = "duration:>99999999999999999999min";
    for text in [
        deep.as_str(), &"!".repeat(5000), "size:>99999999999tb", "dm:last99999999999d", "regex:(", ":", "a:", endless,
        "duration:307445734561825860:59", "duration:307445734561825860:99",
    ] {
        let _ = Query::parse(text);
    }
    let Sought::Number(_, span) = Query::parse(endless).unwrap().content[0].sought else { panic!("not a number") };
    assert!(!span.holds(60));
}

#[test]
fn a_pasted_wall_of_text_is_answered_at_once() {
    let index = index_of((100..400).map(|number| (number, file(5, &format!("{}{number}", "a".repeat(200)), 1, 1))).collect());
    let started = std::time::Instant::now();
    for wall in ["a".repeat(30_000), "case:".repeat(6_000), format!("regex:{}", "(".repeat(30_000))] {
        assert!(near::instead(&index, &wall).is_none());
    }
    assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
}

#[test]
fn what_lies_in_a_file_is_dropped() {
    let index = index_of(vec![
        (100, folder(101, "early")),
        (101, file(5, "host.txt", 1, 1)),
        (102, folder(101, "late")),
        (103, file(100, "deep.txt", 1, 1)),
    ]);
    assert_eq!(names(&index, "!root:"), ["host.txt"]);
}

#[test]
fn ranking_prefers_name_quality_over_noise() {
    let index = sample();
    let ranked = paths(&index, "report", Sort::Relevance);
    assert_eq!(ranked.last().unwrap(), r"C:\Users\me\node_modules\report.js");
    let biggest = paths(&index, "file:", Sort::Size);
    assert_eq!(biggest[0], r"C:\Users\me\Report Final.pdf");
}

#[test]
fn disk_usage_rolls_up() {
    let index = sample();
    let usage = search::usage(&index, Some(r"C:\Users"), 2).unwrap();
    assert_eq!(usage.files, 5);
    assert_eq!(usage.size, (3 << 20) + 900 + 10 + 40 + 12);
    assert_eq!(usage.folders.len(), 1);
    assert_eq!(usage.largest[0].path, r"C:\Users\me\Report Final.pdf");
}

fn apply(index: &mut Index, changes: Vec<(u32, Option<Record>)>) {
    let records: Records = changes.into_iter().collect();
    live::apply_records(index, 0, &records, &live::in_order(&records));
    index.settle();
}

#[test]
fn journal_changes_rename_move_link_and_delete() {
    let mut index = sample();
    apply(&mut index, vec![(103, Some(file(100, "moved.docx", 901, 1_600_000_001)))]);
    assert_eq!(paths(&index, "moved", Sort::Name), [r"C:\Users\moved.docx"]);
    assert!(paths(&index, "draft", Sort::Name).is_empty());

    apply(&mut index, vec![(201, Some(file(200, "inside.txt", 1, 1))), (200, Some(folder(101, "fresh")))]);
    assert_eq!(paths(&index, "inside", Sort::Name), [r"C:\Users\me\fresh\inside.txt"]);

    apply(&mut index, vec![(101, Some(folder(100, "you")))]);
    assert_eq!(paths(&index, "inside", Sort::Name), [r"C:\Users\you\fresh\inside.txt"]);

    let mut linked = file(100, "a.bin", 7, 1);
    linked.names.push(FileName { parent: 101, namespace: 1, name: "b.bin".into() });
    apply(&mut index, vec![(300, Some(linked))]);
    assert_eq!(names(&index, "ext:bin"), ["a.bin", "b.bin"]);
    assert_eq!(search::usage(&index, None, 1).unwrap().size, (3 << 20) + 901 + 10 + 40 + 12 + 1 + 7);

    apply(&mut index, vec![(300, Some(file(101, "b.bin", 7, 1)))]);
    assert_eq!(names(&index, "ext:bin"), ["b.bin"]);
    apply(&mut index, vec![(300, None), (102, None)]);
    assert!(paths(&index, "ext:bin|final", Sort::Name).is_empty());
    let sorted = paths(&index, "", Sort::Name);
    assert_eq!(sorted.len(), index.len());
}

#[test]
fn a_folder_may_trade_places_with_the_one_it_holds() {
    let mut index = index_of(vec![(100, folder(5, "outer")), (101, folder(100, "inner"))]);
    apply(&mut index, vec![(100, Some(folder(101, "outer"))), (101, Some(folder(5, "inner")))]);
    assert_eq!(paths(&index, "!root:", Sort::Path), [r"C:\inner", r"C:\inner\outer"]);
}

#[test]
fn a_number_that_passes_from_a_file_to_a_folder_starts_anew() {
    let mut index = sample();
    apply(&mut index, vec![(105, None), (104, None)]);
    apply(&mut index, vec![(104, Some(file(101, "reused.txt", 1, 1))), (102, Some(folder(101, "Report Final.pdf")))]);
    assert_eq!(names(&index, "reused|final file:"), ["reused.txt"]);
    let next = built(&index.to_raw(|_| true));
    assert_eq!(names(&next, "reused|final"), ["Report Final.pdf", "reused.txt"]);
    assert_eq!(next.records_of(0, 104), [next.resolve(r"C:\Users\me\reused.txt").unwrap()]);
}

#[test]
fn gathering_follows_unknown_parents_and_extension_records() {
    let touch = |id: u64| Touch { id, parent: None };
    let touched: Touched = [2, 402, 500, 600].map(|number| (number, touch(number as u64))).into_iter().collect();
    let records = live::gather(
        &touched,
        |number| number == 101,
        |number, _| {
            Some(match number {
                402 => Some(file(401, "leaf", 1, 1)),
                401 => Some(folder(101, "new")),
                500 => Some(Record { base: 402, ..Record::default() }),
                600 => Some(folder(101, "moved in")),
                _ => None,
            })
        },
        |id| if id == 600 { vec![(601, folder(600, "sub"))] } else if id == 601 { vec![(602, file(601, "x", 1, 1))] } else { vec![] },
    );
    let mut numbers: Vec<u32> = records.keys().copied().collect();
    numbers.sort();
    assert_eq!(numbers, [401, 402, 600, 601, 602]);

    let in_a_circle = |number: u32, _| Some(Some(Record { base: 1201 - number as u64, ..Record::default() }));
    let touched: Touched = [(600, touch(600))].into_iter().collect();
    assert!(live::gather(&touched, |_| false, in_a_circle, |_| vec![]).is_empty());
}

#[test]
fn entries_without_a_visible_parent_are_dropped_not_moved_to_the_root() {
    let mut index = index_of(vec![
        (11, folder(5, "$Extend")),
        (30, folder(11, "$Deleted")),
        (40, folder(30, "0009000000131172")),
        (41, file(40, "ghost.bin", 5, 1)),
        (42, file(5, "real.bin", 5, 1)),
    ]);
    assert_eq!(paths(&index, "file:|folder:", Sort::Path), [r"C:\", r"C:\real.bin"]);
    apply(&mut index, vec![(42, Some(file(30, "real.bin", 5, 1)))]);
    assert!(paths(&index, "real", Sort::Name).is_empty());
}

#[test]
fn losing_one_of_two_names_keeps_the_file_counted() {
    let mut linked = file(5, "first.bin", 1000, 1);
    linked.names.push(FileName { parent: 5, namespace: 1, name: "second.bin".into() });
    let mut index = index_of(vec![(40, linked)]);
    apply(&mut index, vec![(40, Some(file(5, "second.bin", 1000, 1)))]);
    let usage = search::usage(&index, None, 1).unwrap();
    assert_eq!((usage.size, usage.files), (1000, 1));
}

#[test]
fn a_query_that_finds_nothing_gets_a_better_one() {
    let index = sample();
    let instead = |text: &str| {
        let (query, _) = near::instead(&index, text)?;
        Some(names(&index, &query))
    };
    assert_eq!(instead("reprot final"), Some(vec!["Report Final.pdf".into()]));
    assert_eq!(instead("overview|ubresicht"), Some(vec!["Übersicht.txt".into()]));
    assert_eq!(instead("node_modules report"), Some(vec!["report.js".into()]));
    assert_eq!(instead("node_modules reprot !draft"), Some(vec!["report.js".into()]));
    assert_eq!(instead("!reprot ext:zip"), None);
    assert_eq!(instead("nowhere"), None);
    assert_eq!(names(&index, "similar:reprot ext:js"), ["report.js"]);
    assert_eq!(names(&index, r"path:similar:node_modulse report"), ["report.js"]);
}
