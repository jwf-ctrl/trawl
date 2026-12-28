use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use crate::attr::DIR;
use crate::base::{Base, Mode, Raw};
use crate::blob::Sink;
use crate::byid::ById;
use crate::index::Index;
use crate::live;
use crate::ntfs::{FileName, Geometry, Ntfs, apply_fixups, decode_runs, parse_record};
use crate::query::Query;
use crate::search::{Search, Sort};
use crate::store::Store;
use crate::usn::{self, Touched};
use crate::walk::{self, Audience, Change, Pace};

const ARCHIVE: u32 = 0x20;
const PACE: Pace = Pace { threads: 4, gently: false };

fn built(raw: &Raw) -> Index {
    Index::over(Base::build(raw, Sink::Memory(Vec::new()), 1_780_000_000).unwrap())
}

fn scan(root: &str, audience: Option<Audience>) -> Raw {
    walk::scan(root, Mode::Walk, PACE, audience, &AtomicBool::new(false)).unwrap()
}

fn paths(index: &Index, text: &str) -> Vec<String> {
    let query = Query::parse(text).unwrap().bind(index).unwrap();
    Search::new(index, &query).page(Sort::Path, false, 0, usize::MAX).iter().map(|&id| index.path(id)).collect()
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let path = std::env::temp_dir().join(format!("trawl-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }

    fn root(&self) -> String {
        walk::long_path(&self.0.to_string_lossy()).unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn attribute(kind: u32, value: &[u8]) -> Vec<u8> {
    let length = (24 + value.len()).next_multiple_of(8);
    let mut out = vec![0; length];
    out[..4].copy_from_slice(&kind.to_le_bytes());
    out[4..8].copy_from_slice(&(length as u32).to_le_bytes());
    out[16..20].copy_from_slice(&(value.len() as u32).to_le_bytes());
    out[20..22].copy_from_slice(&24u16.to_le_bytes());
    out[24..24 + value.len()].copy_from_slice(value);
    out
}

fn name_value(parent: u64, namespace: u8, name: &str) -> Vec<u8> {
    let units: Vec<u16> = name.encode_utf16().collect();
    let mut out = vec![0; 66];
    out[..8].copy_from_slice(&(parent | 7 << 48).to_le_bytes());
    out[64] = units.len() as u8;
    out[65] = namespace;
    out.extend(units.iter().flat_map(|u| u.to_le_bytes()));
    out
}

fn raw_record(attributes: &[Vec<u8>]) -> Vec<u8> {
    let mut record = vec![0; 1024];
    record[..4].copy_from_slice(b"FILE");
    record[4..6].copy_from_slice(&48u16.to_le_bytes());
    record[6..8].copy_from_slice(&3u16.to_le_bytes());
    record[20..22].copy_from_slice(&56u16.to_le_bytes());
    record[22..24].copy_from_slice(&1u16.to_le_bytes());
    let mut at = 56;
    for attribute in attributes {
        record[at..at + attribute.len()].copy_from_slice(attribute);
        at += attribute.len();
    }
    record[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    record[24..28].copy_from_slice(&((at + 8) as u32).to_le_bytes());
    record[48..50].copy_from_slice(&[0xAB, 0xCD]);
    for sector in 1..3 {
        let end = sector * 512;
        record.copy_within(end - 2..end, 48 + 2 * sector);
        record[end - 2..end].copy_from_slice(&[0xAB, 0xCD]);
    }
    record
}

#[test]
fn file_records_parse_and_torn_writes_are_refused() {
    let mut standard = vec![0; 48];
    standard[..8].copy_from_slice(&111u64.to_le_bytes());
    standard[8..16].copy_from_slice(&222u64.to_le_bytes());
    standard[32..36].copy_from_slice(&ARCHIVE.to_le_bytes());
    let long = "a".repeat(200);
    let mut record = raw_record(&[
        attribute(0x10, &standard),
        attribute(0x30, &name_value(5, 2, "LONGNA~1")),
        attribute(0x30, &name_value(5, 1, &long)),
        attribute(0x80, &[1; 17]),
    ]);
    let mut torn = record.clone();
    torn[510] = 0;
    assert!(!apply_fixups(&mut torn));
    assert!(apply_fixups(&mut record));
    let parsed = parse_record(&record).unwrap();
    assert_eq!((parsed.ctime, parsed.mtime, parsed.size, parsed.dir), (111, 222, Some(17), false));
    assert_eq!(parsed.names, [FileName { parent: 5, namespace: 1, name: long }]);
    for cut in 0..record.len() {
        let _ = parse_record(&record[..cut]);
    }
    for at in 0..record.len() {
        let mut damaged = record.clone();
        damaged[at] = 0xFF;
        let _ = apply_fixups(&mut damaged);
        let _ = parse_record(&damaged);
    }
}

#[test]
fn data_runs_decode_forward_backward_and_sparse() {
    let runs = decode_runs(&[0x21, 0x10, 0x00, 0x01, 0x11, 0x08, 0xF0, 0x01, 0x04, 0x00]).unwrap();
    assert_eq!(runs, [(Some(0x100), 16), (Some(0xF0), 8), (None, 4)]);
    assert!(decode_runs(&[0x11, 0x01, 0x80]).is_none());
    assert!(decode_runs(&[0x99]).is_none());
}

#[test]
fn journal_records_report_the_file_and_the_old_parent() {
    let entry = |number: u64, parent: u64, reason: u32| {
        let mut out = vec![0; 64];
        out[..4].copy_from_slice(&64u32.to_le_bytes());
        out[4..6].copy_from_slice(&2u16.to_le_bytes());
        out[8..16].copy_from_slice(&(number | 3 << 48).to_le_bytes());
        out[16..24].copy_from_slice(&parent.to_le_bytes());
        out[40..44].copy_from_slice(&reason.to_le_bytes());
        out
    };
    let mut touched = Touched::new();
    let records = [entry(40, 30, 0x1), entry(41, 31, 0x2000), entry(42, 32, 0x200)].concat();
    usn::parse(&records, &mut touched);
    usn::parse(&records[..70], &mut touched);
    usn::parse(&[0xFF; 80], &mut touched);
    assert_eq!(touched.keys().copied().collect::<Vec<_>>(), [31, 32, 40, 41, 42]);
    assert_eq!((touched[&40].id, touched[&40].parent), (40 | 3 << 48, Some(30)));
}

#[test]
fn windows_answers_who_we_are() {
    assert!(crate::win::elevation().is_ok(), "a failed query would hide the NTFS path and relax the admin rules");
    assert!(crate::win::user_sid().unwrap().starts_with("S-1-"));
}

#[test]
fn a_folder_that_takes_over_a_name_is_read_again() {
    let scratch = Scratch::new("swap");
    let root = scratch.root();
    std::fs::create_dir_all(scratch.0.join("a")).unwrap();
    std::fs::write(scratch.0.join("a/old.txt"), "1").unwrap();
    std::fs::create_dir_all(scratch.0.join("a.new")).unwrap();
    std::fs::write(scratch.0.join("a.new/new.txt"), "2").unwrap();
    let mut index = built(&scan(&root, None));
    std::fs::rename(scratch.0.join("a"), scratch.0.join("a.bak")).unwrap();
    std::fs::rename(scratch.0.join("a.new"), scratch.0.join("a")).unwrap();
    for (path, appeared) in [("a", true), ("a.bak", true), ("a.new", false)] {
        live::apply_path(&mut index, &root, path, appeared);
    }
    index.settle();
    let found = paths(&index, "ext:txt");
    assert_eq!(found, [format!(r"{root}\a\new.txt"), format!(r"{root}\a.bak\old.txt")]);
}

#[test]
fn a_change_reported_under_a_short_name_drops_the_vanished_entry() {
    let scratch = Scratch::new("short");
    let root = scratch.root();
    std::fs::write(scratch.0.join("a long file name.txt"), "1").unwrap();
    std::fs::write(scratch.0.join("~kept.txt"), "1").unwrap();
    let mut index = built(&scan(&root, None));
    std::fs::remove_file(scratch.0.join("a long file name.txt")).unwrap();
    live::apply_path(&mut index, &root, "ALONGF~1.TXT", false);
    index.settle();
    assert_eq!(paths(&index, "ext:txt"), [format!(r"{root}\~kept.txt")]);
}

#[test]
fn a_table_in_pieces_is_read_whole() {
    const RECORD: usize = 1024;
    const CLUSTER: usize = 4096;
    let count = 9000u64;
    let standard = {
        let mut value = vec![0; 48];
        value[8..16].copy_from_slice(&133_000_000_000_000_000u64.to_le_bytes());
        value[32..36].copy_from_slice(&ARCHIVE.to_le_bytes());
        attribute(0x10, &value)
    };
    let mut table = vec![0u8; count as usize * RECORD];
    let mut put = |number: u64, record: Vec<u8>| {
        table[number as usize * RECORD..(number as usize + 1) * RECORD].copy_from_slice(&record);
    };
    let name = |parent: u64, text: &str| attribute(0x30, &name_value(parent, 1, text));
    let folder = |mut record: Vec<u8>| {
        record[22] = 3;
        record
    };
    put(30, folder(raw_record(&[standard.clone(), name(5, "folder")])));
    for number in 31..count {
        let text = format!("file {number}.txt");
        put(number, raw_record(&[standard.clone(), name(30, &text), attribute(0x80, &vec![1; number as usize % 90])]));
    }
    put(50, raw_record(&[standard.clone(), name(30, "split.bin")]));
    let mut extension = raw_record(&[name(5, "split too.bin"), attribute(0x80, &[1; 77])]);
    extension[32..40].copy_from_slice(&(50u64 | 1 << 48).to_le_bytes());
    put(60, extension);

    let sizes = [500u64, 1500, count.div_ceil(4) - 2000];
    let places = [100u64, 3000, 700];
    let mut runs = Vec::new();
    let mut last = 0i64;
    for (size, place) in sizes.iter().zip(places) {
        runs.push(0x32);
        runs.extend((*size as u16).to_le_bytes());
        runs.extend(&(place as i64 - last).to_le_bytes()[..3]);
        last = place as i64;
    }
    runs.push(0);
    let mut data = vec![0u8; (64 + runs.len()).next_multiple_of(8)];
    let length = data.len() as u32;
    data[..4].copy_from_slice(&0x80u32.to_le_bytes());
    data[4..8].copy_from_slice(&length.to_le_bytes());
    data[8] = 1;
    data[32..34].copy_from_slice(&64u16.to_le_bytes());
    data[48..56].copy_from_slice(&(count * RECORD as u64).to_le_bytes());
    data[64..64 + runs.len()].copy_from_slice(&runs);
    table[..RECORD].copy_from_slice(&raw_record(&[standard, name(5, "$MFT"), data]));

    let mut image = vec![0u8; 5000 * CLUSTER];
    let mut from = 0;
    for (size, place) in sizes.iter().zip(places) {
        let bytes = (*size as usize * CLUSTER).min(table.len() - from);
        image[place as usize * CLUSTER..][..bytes].copy_from_slice(&table[from..from + bytes]);
        from += bytes;
    }
    let scratch = Scratch::new("image");
    let path = scratch.0.join("volume.img");
    std::fs::write(&path, image).unwrap();
    let geometry = Geometry {
        sector: 512,
        cluster: CLUSTER as u64,
        record: RECORD,
        start: places[0],
        valid: count * RECORD as u64,
    };
    for in_turn in [true, false] {
        let volume = Ntfs::over(std::fs::File::open(&path).unwrap(), geometry).unwrap();
        let index = built(&volume.scan("X:", in_turn, &Default::default(), &Default::default()).unwrap());
        assert_eq!(index.len() as u64, 1 + (count - 30) - 1 + 1);
        let last = index.resolve(&format!(r"X:\folder\file {}.txt", count - 1)).unwrap();
        assert_eq!(index.size(last), (count - 1) % 90);
        for path in [r"X:\folder\split.bin", r"X:\split too.bin"] {
            assert_eq!(index.size(index.resolve(path).unwrap()), 77);
        }
        let total: u64 = (31..count).filter(|number| ![50, 60].contains(number)).map(|number| number % 90).sum();
        assert_eq!(index.dir_size(index.volumes[0].root), total + 77);
    }
}

#[test]
fn files_are_read_by_id_without_special_rights() {
    let scratch = Scratch::new("byid");
    let root = scratch.root();
    std::fs::create_dir(scratch.0.join("inner")).unwrap();
    std::fs::write(scratch.0.join("Ünïcode name.txt"), "12345").unwrap();
    std::fs::hard_link(scratch.0.join("Ünïcode name.txt"), scratch.0.join("inner/second.txt")).unwrap();
    let Ok(files) = ById::open(&root[..2]) else { return };
    let listed = walk::list(&root);
    let id = |name: &str| listed.iter().find(|entry| entry.0 == name).unwrap().2;
    let record = files.record(id("Ünïcode name.txt"), None).unwrap().unwrap();
    assert_eq!((record.dir, record.size), (false, Some(5)));
    let mut names: Vec<&str> = record.names.iter().map(|name| name.name.as_str()).collect();
    names.sort();
    assert_eq!(names, ["second.txt", "Ünïcode name.txt"]);
    assert!(record.names.iter().any(|name| name.parent == id("inner")));
    let inner = files.children(id("inner")).unwrap();
    assert_eq!((inner.len(), inner[0].0), (1, id("Ünïcode name.txt")));
    std::fs::remove_dir_all(scratch.0.join("inner")).unwrap();
    std::fs::remove_file(scratch.0.join("Ünïcode name.txt")).unwrap();
    let gone = files.record(id("Ünïcode name.txt"), None).unwrap();
    let left = gone.map_or(Vec::new(), |record| record.names);
    assert!(left.iter().all(|name| name.name != "Ünïcode name.txt"), "{left:?}");
}

#[test]
fn a_scan_shows_what_it_has_so_far() {
    let scratch = Scratch::new("partly");
    for at in 0..400 {
        let folder = scratch.0.join(format!("{}/{}/{at}", at % 7, at % 31));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("leaf.txt"), "x").unwrap();
    }
    let root = scratch.root();
    let whole = paths(&built(&scan(&root, None)), "leaf.txt");
    assert_eq!(whole.len(), 400);
    let (seen, shown) = (AtomicU64::new(0), Mutex::new(Vec::new()));
    for _ in 0..200 {
        let show = |raw| shown.lock().unwrap().push(raw);
        let audience = Audience { seen: &seen, show: &show, after: Duration::from_micros(50) };
        let raw = scan(&root, Some(audience));
        assert_eq!(seen.swap(0, Ordering::Relaxed), raw.items.len() as u64 - 1);
        assert_eq!(paths(&built(&raw), "leaf.txt"), whole);
        let is_enough = shown.lock().unwrap().iter().filter(|raw: &&Raw| raw.items.len() > 1).count() > 20;
        if is_enough {
            break;
        }
    }
    let shown = shown.into_inner().unwrap();
    assert!(!shown.is_empty());
    for raw in shown {
        assert!(raw.items[1..].iter().all(|item| raw.items[item.parent as usize].attributes & DIR != 0));
        assert!(paths(&built(&raw), "leaf.txt").iter().all(|path| whole.contains(path)));
    }
}

#[test]
fn an_index_file_comes_back_and_a_damaged_one_does_not() {
    let scratch = Scratch::new("store");
    let folder = scratch.0.join("tree");
    std::fs::create_dir_all(folder.join("a/b")).unwrap();
    std::fs::write(folder.join("a/b/leaf.txt"), "x").unwrap();
    let raw = scan(&folder.to_string_lossy(), None);
    let store = Store::new(Some(scratch.0.clone()));
    assert!(store.load().is_none());
    let written = Base::build(&raw, store.sink(None).unwrap(), 1).unwrap();
    let file = written.file().unwrap().to_path_buf();
    drop(written);
    let part = Base::build(&raw, store.sink(Some(Arc::default())).unwrap(), 1).unwrap().file().unwrap().to_path_buf();
    assert_ne!(part, file);
    assert!(Base::build(&raw, store.sink(Some(Arc::new(true.into()))).unwrap(), 1).is_err());
    let base = Store::new(Some(scratch.0.clone())).load().unwrap();
    assert!(store.check(&base));
    assert_eq!(base.file(), Some(file.as_path()));
    store.sweep(base.file());
    assert!(!part.exists());
    let found = paths(&Index::over(base), "leaf");
    assert_eq!(found.len(), 1);

    let bytes = std::fs::read(&file).unwrap();
    for cut in [0, 7, 9, bytes.len() / 2, bytes.len() - 1] {
        std::fs::write(&file, &bytes[..cut]).unwrap();
        assert!(Base::open(&file).is_err(), "cut at {cut}");
    }
    for at in (0..bytes.len()).step_by(97) {
        let mut damaged = bytes.clone();
        damaged[at] ^= 0x55;
        std::fs::write(&file, &damaged).unwrap();
        let noticed = Base::open(&file).map_or(true, |base| !base.verify());
        assert!(noticed || bytes[at] == 0, "damage at {at}");
    }
}

#[test]
fn a_scan_nobody_wants_any_more_ends() {
    let scratch = Scratch::new("over");
    std::fs::create_dir_all(scratch.0.join("a/b/c")).unwrap();
    let scan = |is_over: bool| walk::scan(&scratch.root(), Mode::Walk, PACE, None, &is_over.into());
    assert!(scan(false).is_ok());
    assert_eq!(scan(true).err().map(|error| error.kind()), Some(std::io::ErrorKind::Interrupted));
}

#[test]
fn watching_a_folder_keeps_up_with_it() {
    let scratch = Scratch::new("watch");
    let root = scratch.root();
    let mut index = built(&scan(&root, None));
    let (sender, changes) = mpsc::channel();
    let watcher = walk::watch(root.clone(), move |change| sender.send(change).is_ok()).unwrap();
    let mut seed = 0x1234_5678_9ABC_DEFFu64;
    let mut random = move |end: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 20) as usize % end
    };
    let names = ["a", "b", "B c", "deep", "x.txt", "y.txt", "ü.md", "long name with spaces.txt"];
    for round in 0..12 {
        for _ in 0..25 {
            let mut place = |depth: usize| -> PathBuf {
                (0..=random(depth)).fold(scratch.0.clone(), |path, _| path.join(names[random(names.len())]))
            };
            let (one, two) = (place(3), place(3));
            let _ = match random(6) {
                0 | 1 => std::fs::create_dir_all(&one),
                2 => std::fs::write(&one, "x".repeat(random(50))),
                3 => std::fs::rename(&one, &two),
                4 => std::fs::remove_file(&one),
                _ => std::fs::remove_dir_all(&one),
            };
        }
        let last = format!("last of round {round}");
        std::fs::write(scratch.0.join(&last), "").unwrap();
        loop {
            let change = changes.recv_timeout(Duration::from_secs(30)).unwrap();
            let Change::Path { root, relative, appeared } = change else { panic!("too much at once") };
            live::apply_path(&mut index, &root, &relative, appeared);
            if relative == last {
                break;
            }
        }
        index.settle();
        let fresh = built(&scan(&root, None));
        assert_eq!(paths(&index, ""), paths(&fresh, ""));
        assert_eq!(index.dir_size(index.volumes[0].root), fresh.dir_size(fresh.volumes[0].root));
    }
    drop(watcher);
    let end = loop {
        if let Err(end) = changes.recv_timeout(Duration::from_secs(5)) {
            break end;
        }
    };
    assert_eq!(end, RecvTimeoutError::Disconnected);
}
