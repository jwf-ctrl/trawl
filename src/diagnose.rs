use crate::attr::{DIR, REPARSE};
use crate::base::{Base, Raw};
use crate::blob::Sink;
use crate::index::Index;
use crate::live::{self, Source};
use crate::ntfs::Ntfs;
use crate::query::Query;
use crate::search::{Search, Sort};
use crate::usn;
use crate::walk::{self, Pace};
use crate::win;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::time::{Duration, Instant};

type Listing = BTreeMap<String, (bool, u64)>;

fn walked(folder: &str) -> Listing {
    let pace = Pace { threads: 8, gently: false };
    let raw: Raw = walk::tree(folder, "", walk::meta(DIR.into(), 0, 0, 0), 0, false, pace);
    let mut found = Listing::new();
    for item in raw.items.iter().skip(1) {
        let mut names = vec![raw.name(item)];
        let mut at = item.parent;
        while at != 0 {
            let above = &raw.items[at as usize];
            names.push(raw.name(above));
            at = above.parent;
        }
        names.reverse();
        let path = String::from_utf8_lossy(&names.join(&b'\\')).to_lowercase();
        found.insert(path, (item.attributes & DIR != 0, item.size));
    }
    found
}

fn indexed(index: &Index, dir: u32, prefix: &str, out: &mut Listing) {
    for id in index.inside(dir) {
        let path = format!("{prefix}{}", index.name(id));
        let is_dir = index.is_dir(id);
        out.insert(path.to_lowercase(), (is_dir, if is_dir { 0 } else { index.size(id) }));
        if is_dir && index.attributes(id) & REPARSE == 0 {
            indexed(index, index.dir_of(id), &format!("{path}\\"), out);
        }
    }
}

fn compare(index: &Index, folder: &str, out: &mut impl Write) -> io::Result<()> {
    let walked = walked(folder);
    let Some(id) = index.resolve(folder).filter(|&id| index.is_dir(id)) else {
        return writeln!(out, "verify {folder}: FAIL not in the index");
    };
    let mut held = Listing::new();
    indexed(index, index.dir_of(id), "", &mut held);
    let missing: Vec<&String> = walked.keys().filter(|path| !held.contains_key(*path)).collect();
    let extra: Vec<&String> = held.keys().filter(|path| !walked.contains_key(*path)).collect();
    let differs: Vec<String> = walked
        .iter()
        .filter_map(|(path, seen)| {
            let held = held.get(path)?;
            (held != seen).then(|| format!("{path} disk={} index={}", seen.1, held.1))
        })
        .collect();
    writeln!(
        out,
        "verify {folder}: walk {} items, index {} items, missing {}, extra {}, size or type differs {}",
        walked.len(),
        held.len(),
        missing.len(),
        extra.len(),
        differs.len()
    )?;
    missing.iter().take(8).try_for_each(|path| writeln!(out, "  missing {path}"))?;
    extra.iter().take(8).try_for_each(|path| writeln!(out, "  extra {path}"))?;
    differs.iter().take(8).try_for_each(|line| writeln!(out, "  differs {line}"))
}

fn top_level(index: &Index, drive: &str, out: &mut impl Write) -> io::Result<()> {
    let root = index.volumes[0].root;
    let held: BTreeSet<String> = index.inside(root).map(|id| index.name(id).to_lowercase()).collect();
    let seen: BTreeSet<String> = walk::list(drive).into_iter().map(|(name, ..)| name.to_lowercase()).collect();
    let missing: Vec<&String> = seen.difference(&held).collect();
    let extra: Vec<&String> = held.difference(&seen).collect();
    writeln!(out, "top level of {drive}: disk {}, index {}, missing {missing:?}, extra {extra:?}", seen.len(), held.len())
}

fn catch_up(index: &mut Index, source: &Source) -> io::Result<()> {
    std::thread::sleep(Duration::from_millis(1200));
    while let Some((records, next)) = live::collect(index, 0, source)? {
        live::commit(index, 0, &records, next);
        if records.is_empty() {
            break;
        }
    }
    Ok(())
}

fn exercise(index: &mut Index, source: &Source, drive: &str, out: &mut impl Write) -> io::Result<()> {
    let base = std::env::temp_dir().join(format!("trawl-check-{}", std::process::id()));
    let folder = base.to_string_lossy().trim_end_matches('\\').to_string();
    if !folder.to_uppercase().starts_with(&drive.to_uppercase()) {
        return writeln!(out, "live: skipped, the temporary folder is not on {drive}");
    }
    let nested = format!(r"{folder}\inner");
    let first = format!(r"{nested}\first.bin");
    let renamed = format!(r"{folder}\renamed.bin");
    let mut report = |step: &str, passed: bool| writeln!(out, "live {step}: {}", if passed { "ok" } else { "FAIL" });
    std::fs::create_dir_all(&nested)?;
    std::fs::write(&first, vec![7u8; 4321])?;
    catch_up(index, source)?;
    let size = |index: &Index| index.resolve(&first).map(|id| index.size(id));
    report("create", size(index) == Some(4321))?;
    std::fs::write(&first, vec![7u8; 9000])?;
    catch_up(index, source)?;
    report("grow", size(index) == Some(9000))?;
    std::fs::rename(&first, &renamed)?;
    catch_up(index, source)?;
    report("move", index.resolve(&first).is_none() && index.resolve(&renamed).is_some())?;
    std::fs::rename(&nested, format!(r"{folder}\outer"))?;
    catch_up(index, source)?;
    report("rename folder", index.resolve(&nested).is_none() && index.resolve(&format!(r"{folder}\outer")).is_some())?;
    std::fs::hard_link(&renamed, format!(r"{folder}\link.bin"))?;
    catch_up(index, source)?;
    report("hard link", index.resolve(&renamed).is_some() && index.resolve(&format!(r"{folder}\link.bin")).is_some())?;
    std::fs::remove_dir_all(&base)?;
    catch_up(index, source)?;
    report("delete", index.resolve(&folder).is_none() && index.resolve(&renamed).is_none())
}

pub fn check(drive: &str, folders: &[String], out: &mut impl Write) -> io::Result<()> {
    let ntfs = Ntfs::open(drive)?;
    let has_head = win::has_disk_head(ntfs.handle());
    let journal = usn::query(ntfs.handle());
    let started = Instant::now();
    let mut raw = ntfs.scan(drive, has_head, &Default::default(), &Default::default())?;
    let source = Source::Table(ntfs);
    writeln!(out, "scan {drive}: {} entries, {:.2}s", raw.items.len(), started.elapsed().as_secs_f64())?;
    if let Ok(journal) = &journal {
        raw.volumes[0].journal_id = journal.id;
        raw.volumes[0].next_usn = usn::replay_from(source.volume(), source.rights(), journal);
    }
    let started = Instant::now();
    let mut index = Index::over(Base::build(&raw, Sink::Memory(Vec::new()), win::now())?);
    drop(raw);
    writeln!(
        out,
        "build: {} entries, {} folders, {:.2}s, {} MB",
        index.len(),
        index.dir_total(),
        started.elapsed().as_secs_f64(),
        index.base.bytes() >> 20
    )?;
    for text in ["a", "report", "ext:dll", "*.log size:>1mb", "dm:last7d"] {
        let query = Query::parse(text).map_err(|e| io::Error::other(e.to_string()))?;
        let started = Instant::now();
        let search = Search::new(&index, &query);
        search.page(Sort::Relevance, false, 0, 20);
        writeln!(out, "query '{text}': {} matches, {:.2} ms", search.total(), started.elapsed().as_secs_f64() * 1000.0)?;
    }
    top_level(&index, drive, out)?;
    folders.iter().try_for_each(|folder| compare(&index, folder, out))?;
    match journal {
        Ok(journal) => {
            writeln!(out, "journal replay starts {} KB back", (journal.next - index.volumes[0].next_usn) >> 10)?;
            let started = Instant::now();
            catch_up(&mut index, &source)?;
            writeln!(out, "journal catch-up since scan start: {:.2}s", started.elapsed().as_secs_f64())?;
            exercise(&mut index, &source, drive, out)
        }
        Err(error) => writeln!(out, "no change journal on {drive}: {error}"),
    }
}
