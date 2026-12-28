use crate::attr::DIR;
use crate::base::{Base, Item, Mode, NONE, Raw, RawVolume};
use crate::blob::Sink;
use crate::client::{Client, Options, look};
use crate::content;
use crate::daemon;
use crate::everything::{BY_MODIFIED_DESC, BY_NAME, BY_PATH, BY_SIZE_DESC, Everything, FULL_PATH, MODIFIED, SIZE};
use crate::format;
use crate::index::Index;
use crate::memory;
use crate::protocol::{Reply, Request};
use crate::search::Sort;
use crate::win;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, SetProcessAffinityMask,
};

const QUERIES: [(&str, Sort); 32] = [
    ("", Sort::Name),
    ("a", Sort::Name),
    ("re", Sort::Name),
    ("rep", Sort::Name),
    ("report", Sort::Name),
    ("zzqqxx", Sort::Name),
    ("ü", Sort::Name),
    ("!a", Sort::Name),
    ("foo|bar", Sort::Name),
    ("config json", Sort::Name),
    ("a", Sort::Modified),
    ("report", Sort::Modified),
    ("report", Sort::Size),
    ("report", Sort::Path),
    ("case:README", Sort::Name),
    ("ww:test", Sort::Name),
    ("*.log", Sort::Name),
    ("ext:pdf", Sort::Name),
    ("ext:png size:>1mb", Sort::Size),
    ("ext:jpg;png;gif dm:thisyear", Sort::Modified),
    ("size:>100mb", Sort::Name),
    ("dm:today", Sort::Name),
    ("folder:src", Sort::Name),
    ("empty:", Sort::Name),
    ("dupe:", Sort::Name),
    ("path:windows\\system32", Sort::Name),
    ("path:node_modules index", Sort::Name),
    ("C:\\Windows\\ .dll", Sort::Name),
    ("parent:C:\\Windows", Sort::Name),
    ("regex:^v\\d+\\.\\d+", Sort::Name),
    ("regex:(foo|bar)\\d+\\.txt$", Sort::Name),
    ("regex:[0-9a-f]{32}", Sort::Name),
];
const INSIDE: [(&str, &str, &str); 4] = [
    (r"C:\Windows\INF\ ext:inf", "content:netservice", "content:net"),
    (r"C:\Windows\System32\ ext:ps1;psm1;psd1", "content:cmdlet", "content:cmd"),
    (r"C:\Windows\System32\ ext:xml", "content:microsoft", "content:mic"),
    (r"C:\Windows\ ext:jpg", "width:>=1920", "width:>=19"),
];
const ROWS: usize = 100;
const READ_AT_ONCE: usize = 200_000;
const OUR_RUNS: usize = 21;
const THEIR_RUNS: usize = 5;
const INSIDE_RUNS: usize = 3;
/// Has to be more than there are. Everything stops searching at the last row it was asked for.
const INSIDE_ROWS: usize = 1_000;
const FRESH_ROUNDS: usize = 12;
const AFTER_LAST_WORD: Duration = Duration::from_secs(4);
const OUT_OF_STEP: Duration = Duration::from_millis(37);
const QUIET_TIME: Duration = Duration::from_secs(20);

fn milliseconds(time: Duration) -> f64 {
    time.as_secs_f64() * 1000.0
}

fn median(mut times: Vec<f64>) -> f64 {
    times.sort_by(f64::total_cmp);
    times[times.len() / 2]
}

fn short(value: f64) -> String {
    match value {
        0.0..10.0 => format!("{value:.2}"),
        10.0..100.0 => format!("{value:.1}"),
        _ => format::count(value.round() as u64),
    }
}

fn file_list(everything: &Everything) -> Result<Raw, String> {
    // Everything may have to open every file for other fields.
    let fields = FULL_PATH | SIZE | MODIFIED;
    let known = |value: u64| if value == u64::MAX { 0 } else { value };
    let mut raw = Raw::default();
    let mut folders: HashMap<String, u32> = HashMap::new();
    let mut inside: Vec<String> = Vec::new();
    loop {
        let answer = everything.query("", BY_PATH, fields, inside.len(), READ_AT_ONCE).map_err(|e| e.to_string())?;
        if answer.items.is_empty() {
            break;
        }
        for item in answer.items {
            let (folder, name) = item.path.rsplit_once('\\').unwrap_or(("", &item.path));
            let entry = Item {
                name_off: 0,
                name_len: 0,
                parent: NONE,
                size: if item.folder { 0 } else { known(item.size) },
                mtime: win::filetime_to_unix(known(item.modified)),
                ctime: 0,
                record: inside.len() as u32 + 24,
                attributes: if item.folder { DIR } else { 0 },
            };
            let id = raw.push(name, entry);
            if folder.is_empty() {
                raw.volumes.push(RawVolume { root: id, mode: Mode::Walk, journal_id: 0, next_usn: 0 });
            }
            inside.push(folder.to_string());
            if item.folder {
                folders.insert(item.path, id);
            }
        }
    }
    for (item, folder) in raw.items.iter_mut().zip(&inside) {
        item.parent = folders.get(folder).copied().unwrap_or(NONE);
    }
    Ok(raw)
}

struct Workshop(PathBuf);

impl Workshop {
    fn new() -> Result<Workshop, String> {
        let folder = std::env::temp_dir().join(format!("trawl-bench-{}", std::process::id()));
        std::fs::create_dir_all(&folder).map_err(|e| format!("cannot create {}: {e}", folder.display()))?;
        Ok(Workshop(folder))
    }
}

impl Drop for Workshop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn costs(pid: u32) -> Option<(u64, f64)> {
    let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let mut times: [FILETIME; 4] = unsafe { std::mem::zeroed() };
    let [created, ended, kernel, user] = &mut times;
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let ok = K32GetProcessMemoryInfo(process, &mut counters, counters.cb) != 0
            && GetProcessTimes(process, created, ended, kernel, user) != 0;
        CloseHandle(process);
        if !ok {
            return None;
        }
    }
    let ticks = |time: &FILETIME| (time.dwHighDateTime as u64) << 32 | time.dwLowDateTime as u64;
    Some((counters.WorkingSetSize as u64, (ticks(kernel) + ticks(user)) as f64 / 10_000.0))
}

fn quiet(ours: u32, theirs: u32) -> Option<()> {
    std::thread::sleep(AFTER_LAST_WORD);
    let before = (costs(ours)?.1, costs(theirs)?.1);
    std::thread::sleep(QUIET_TIME);
    let ((memory, busy), (their_memory, their_busy)) = (costs(ours)?, costs(theirs)?);
    println!("\nwhile nobody searches:       Everything      Trawl");
    println!("  memory              {:>13} {:>10}", format::size(their_memory), format::size(memory));
    let per_minute = |busy: f64| busy * 60.0 / QUIET_TIME.as_secs_f64();
    let (busy, their_busy) = (per_minute(busy - before.0), per_minute(their_busy - before.1));
    println!("  processor per minute {:>9} ms {:>7} ms", short(their_busy), short(busy));
    Some(())
}

fn freshness(folder: &Path, count: &mut dyn FnMut(&str) -> Option<usize>) -> Option<[f64; 3]> {
    const PATIENCE: Duration = Duration::from_secs(10);
    let mut times: [Vec<f64>; 3] = Default::default();
    for round in 0..FRESH_ROUNDS {
        let name = format!("trawlbench{}x{round}x{}", std::process::id(), times[0].len());
        let (path, moved) = (folder.join(format!("{name}.txt")), folder.join(format!("{name}moved.txt")));
        for (step, list) in times.iter_mut().enumerate() {
            let (wanted, expected) = match step {
                0 => (name.clone(), 1),
                1 => (format!("{name}moved"), 1),
                _ => (name.clone(), 0),
            };
            let started = Instant::now();
            match step {
                0 => std::fs::write(&path, b"x"),
                1 => std::fs::rename(&path, &moved),
                _ => std::fs::remove_file(&moved),
            }
            .ok()?;
            while count(&wanted)? != expected {
                if started.elapsed() > PATIENCE {
                    return None;
                }
            }
            list.push(milliseconds(started.elapsed()));
            std::thread::sleep(OUT_OF_STEP);
        }
    }
    Some(times.map(median))
}

fn search(text: &str, sort: Sort, limit: usize) -> Request {
    Request::Search { query: text.into(), sort, reverse: false, offset: 0, limit, near: false }
}

fn live(everything: &Everything, workshop: &Workshop) {
    let Some(mut client) = Client::running() else {
        println!("\nTrawl's own indexer is not running. Any search starts it, and then freshness and memory are compared too.");
        return;
    };
    let Ok(Reply::Status(status)) = client.call(&Request::Status) else { return };
    quiet(status.pid, everything.pid);
    let mut ours = |text: &str| client.found(&search(text, Sort::Name, 1)).ok().map(|found| found.total);
    let mut theirs = |text: &str| everything.query(text, BY_NAME, FULL_PATH, 0, 1).ok().map(|answer| answer.total);
    let (Some(ours), Some(theirs)) = (freshness(&workshop.0, &mut ours), freshness(&workshop.0, &mut theirs)) else {
        println!("freshness could not be compared: {} is not indexed by both", workshop.0.display());
        return;
    };
    println!("time until a change on disk can be found:");
    for (what, (ours, theirs)) in ["new file", "renamed", "deleted"].into_iter().zip(ours.into_iter().zip(theirs)) {
        println!("  {what:<13} {:>9} ms {:>9} ms {:>8}x", short(theirs), short(ours), short(theirs / ours));
    }
}

fn limit_to(cores: usize) -> usize {
    let all = std::thread::available_parallelism().map_or(1, |count| count.get());
    if cores > 0 && cores < all.min(64) {
        unsafe { SetProcessAffinityMask(GetCurrentProcess(), (1usize << cores) - 1) };
        return cores;
    }
    all
}

fn inside(everything: &Everything, client: &mut Client) -> Result<(), String> {
    println!("\n{:<56} {:>7} {:>12} {:>10} {:>10} {:>9}", "what is in files", "matches", "Everything", "Trawl", "typed on", "faster");
    let mut find = |text: &str| -> Result<(usize, f64), String> {
        let options = Options { limit: INSIDE_ROWS, near: false, ..Options::default() };
        let started = Instant::now();
        let results = look(client, text, options, |_, _, _, _| Ok(()))?;
        Ok((results.total, milliseconds(started.elapsed())))
    };
    for (files, sought, before) in INSIDE {
        let text = format!("{files} {sought}");
        let (mut ours, mut typed, mut theirs, mut total, mut their_total) = (vec![], vec![], vec![], 0, 0);
        for run in 0..=INSIDE_RUNS {
            memory::turn_on(false);
            let found = find(&text)?;
            memory::turn_on(true);
            content::forget();
            find(&format!("{files} {before}"))?;
            let again = find(&text)?;
            let answer = everything.query(&text, BY_NAME, FULL_PATH, 0, INSIDE_ROWS).map_err(|e| e.to_string())?;
            if found.0 != again.0 {
                return Err(format!("{text}: {} files at first, {} the second time", found.0, again.0));
            }
            (total, their_total) = (found.0, answer.total);
            if run > 0 {
                ours.push(found.1);
                typed.push(again.1);
                theirs.push(milliseconds(answer.elapsed));
            }
            let _ = everything.query(&format!("qzj{run}"), BY_NAME, FULL_PATH, 0, 1);
        }
        let (ours, typed, theirs) = (median(ours), median(typed), median(theirs));
        print!("{text:<56} {:>7} {:>9} ms {:>7} ms", format::count(total as u64), short(theirs), short(ours));
        print!(" {:>7} ms {:>8}x", short(typed), short(theirs / ours));
        println!("{}", if total == their_total { String::new() } else { format!("  Everything: {}", format::count(their_total as u64)) });
    }
    Ok(())
}

pub fn run(cores: usize) -> Result<(), String> {
    let everything = Everything::connect("").ok_or("Everything is not running; start it to compare it with Trawl")?;
    if !everything.is_loaded() {
        return Err("Everything is still loading its file list".into());
    }
    let workshop = Workshop::new()?;
    println!("reading the file list of Everything {}...", everything.version);
    let raw = file_list(&everything)?;
    let started = Instant::now();
    let built = Sink::disk(&workshop.0.join("index.bin"), None).and_then(|sink| Base::build(&raw, sink, win::now()));
    let index = Index::over(built.map_err(|e| format!("cannot build an index: {e}"))?);
    println!(
        "{} files and folders, indexed in {} s, {} on disk",
        format::count(index.len() as u64),
        short(started.elapsed().as_secs_f64()),
        format::size(index.base.bytes() as u64)
    );
    drop(raw);
    live(&everything, &workshop);

    unsafe { std::env::set_var("TRAWL_PIPE", format!("trawl-bench-{}", std::process::id())) };
    let cores = limit_to(cores);
    daemon::run_still(index, cores).map_err(|e| format!("cannot start: {e}"))?;
    let mut client = Client::running().ok_or("cannot reach the indexer")?;
    println!("\nTrawl on {cores} cores, Everything on all. Both answer another process, with the first {ROWS} rows.\n");
    println!("{:<28} {:<9} {:>10} {:>12} {:>10} {:>9}", "query", "sorted by", "matches", "Everything", "Trawl", "faster");
    let (mut gains, mut different) = (Vec::new(), 0);
    for (text, sort) in QUERIES {
        let mut total = 0;
        let mut ours = Vec::new();
        for _ in 0..OUR_RUNS {
            let started = Instant::now();
            total = client.found(&search(text, sort, ROWS))?.total;
            ours.push(milliseconds(started.elapsed()));
        }
        let order = match sort {
            Sort::Size => BY_SIZE_DESC,
            Sort::Modified => BY_MODIFIED_DESC,
            Sort::Path => BY_PATH,
            _ => BY_NAME,
        };
        let mut theirs = Vec::new();
        let mut their_total = 0;
        for run in 0..THEIR_RUNS {
            // Everything remembers its last result. A different query in between makes it search again.
            let _ = everything.query(&format!("qzj{run}"), BY_NAME, FULL_PATH, 0, 1);
            let answer = everything.query(text, order, FULL_PATH | SIZE | MODIFIED, 0, ROWS).map_err(|e| e.to_string())?;
            their_total = answer.total;
            theirs.push(milliseconds(answer.elapsed));
        }
        let (ours, theirs) = (median(ours), median(theirs));
        gains.push(theirs / ours);
        let is_same = total == their_total;
        different += !is_same as usize;
        let matches = format::count(total as u64);
        print!("{text:<28} {:<9} {matches:>10}", format!("{sort:?}").to_lowercase());
        print!(" {:>9} ms {:>7} ms {:>8}x", short(theirs), short(ours), short(theirs / ours));
        println!("{}", if is_same { String::new() } else { format!("  Everything: {}", format::count(their_total as u64)) });
    }
    inside(&everything, &mut client)?;
    let (count, overall) = (gains.len(), gains.iter().map(|gain| gain.ln()).sum::<f64>() / gains.len() as f64);
    let hundred = gains.iter().filter(|&&gain| gain >= 100.0).count();
    let least = gains.iter().copied().fold(f64::MAX, f64::min);
    println!("\nfaster: {}x on average (geometric), {}x in the middle, {}x at least; 100x or more in {hundred} of {count}",
        short(overall.exp()), short(median(gains)), short(least));
    if different > 0 {
        println!("{different} counts differ. Files change while this runs; a large difference would be an error.");
    }
    Ok(())
}
