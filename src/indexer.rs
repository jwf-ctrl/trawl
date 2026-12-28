use crate::base::{Base, Raw};
use crate::blob::{Draft, Sink};
use crate::byid::ById;
use crate::index::{Index, Mode, same_name};
use crate::live::{self, Source};
use crate::ntfs::Ntfs;
use crate::paths;
use crate::store::Store;
use crate::usn;
use crate::format::count;
use crate::walk::{self, Audience, Change, Pace};
use crate::win;
use rayon::ThreadPoolBuilder;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

const LOOK_AROUND: Duration = Duration::from_secs(3);
const TICK: Duration = Duration::from_secs(1);
const FIRST_LOOK: Duration = Duration::from_secs(3);
const BATCH: usize = 1_000;
const REPLAY: usize = 500_000;
const REST: Duration = Duration::from_millis(5);
const LONG_REST: Duration = Duration::from_secs(1);
const ATTENTION: Duration = Duration::from_secs(2);
const CATCH_UP: Duration = Duration::from_millis(200);
const WORTH_ASKING: i64 = 8 << 20;
const TRY_AGAIN: Duration = Duration::from_secs(300);

pub struct Gap {
    pub note: String,
    pub is_closing: bool,
}

pub struct VolumeInfo {
    pub root: String,
    pub mode: Mode,
    pub state: String,
    pub has_data: bool,
    pub seen: Arc<AtomicU64>,
}

#[derive(Default)]
struct Interest {
    asked: Option<Instant>,
    waiting: usize,
}

impl Interest {
    fn is_there(&self) -> bool {
        self.waiting > 0 || self.asked.is_some_and(|asked| asked.elapsed() < ATTENTION)
    }
}

pub struct Shared {
    index: RwLock<Index>,
    volumes: Mutex<Vec<VolumeInfo>>,
    arrived: Condvar,
    changes: Mutex<u64>,
    changed: Condvar,
    interest: Mutex<Interest>,
    aroused: Condvar,
    store: Store,
}

impl Shared {
    fn new(index: Index, store: Store) -> Shared {
        Shared {
            index: RwLock::new(index),
            volumes: Mutex::new(Vec::new()),
            arrived: Condvar::new(),
            changes: Mutex::new(0),
            changed: Condvar::new(),
            interest: Mutex::default(),
            aroused: Condvar::new(),
            store,
        }
    }

    pub fn still(index: Index) -> Shared {
        Shared::new(index, Store::new(None))
    }

    pub fn read(&self) -> RwLockReadGuard<'_, Index> {
        self.index.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, Index> {
        self.index.write().unwrap_or_else(|e| e.into_inner())
    }

    pub fn volumes(&self) -> MutexGuard<'_, Vec<VolumeInfo>> {
        self.volumes.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn update(&self, root: &str, state: &str, has_data: bool) {
        let mut volumes = self.volumes();
        if let Some(info) = volumes.iter_mut().find(|info| info.root == root) {
            info.state = state.to_string();
            info.has_data |= has_data;
        }
        self.arrived.notify_all();
    }

    fn take_back(&self, root: &str) -> bool {
        let mut volumes = self.volumes();
        let Some(info) = volumes.iter_mut().find(|info| info.root == root && info.has_data) else { return false };
        info.has_data = false;
        info.state = if info.state == "refreshing" { "scanning" } else { "pending" }.into();
        true
    }

    fn announce(&self, changes: u64) {
        *self.changes.lock().unwrap_or_else(|e| e.into_inner()) = changes;
        self.changed.notify_all();
    }

    pub fn missing(&self, patience: Duration) -> Option<Gap> {
        let is_closing = |volumes: &[VolumeInfo]| {
            volumes.iter().any(|v| !v.has_data && (v.state == "scanning" || v.state == "pending"))
        };
        let waiting = |volumes: &mut Vec<VolumeInfo>| is_closing(volumes);
        let (volumes, _) =
            self.arrived.wait_timeout_while(self.volumes(), patience, waiting).unwrap_or_else(|e| e.into_inner());
        let lacking: Vec<&VolumeInfo> = volumes.iter().filter(|volume| !volume.has_data).collect();
        if lacking.is_empty() {
            let behind: Vec<&str> = volumes.iter().filter(|v| v.state == "refreshing").map(|v| v.root.as_str()).collect();
            let note = format!("{} is being read again, recent changes may be missing", behind.join(", "));
            return (!behind.is_empty()).then_some(Gap { note, is_closing: false });
        }
        let roots = lacking.iter().map(|volume| volume.root.as_str()).collect::<Vec<_>>().join(", ");
        let is_read = |volume: &&&VolumeInfo| volume.state == "scanning";
        let seen: u64 = lacking.iter().filter(is_read).map(|volume| volume.seen.load(Ordering::Relaxed)).sum();
        let note = match seen {
            0 => format!("{roots} not indexed yet, results are incomplete (see: trawl status)"),
            _ => format!("reading {roots} for the first time, {} files so far; results are incomplete", count(seen)),
        };
        Some(Gap { note, is_closing: is_closing(&volumes) })
    }

    pub fn next_change(&self, seen: u64, patience: Duration) -> u64 {
        self.arouse(|interest| interest.waiting += 1);
        let changes = self.changes.lock().unwrap_or_else(|e| e.into_inner());
        let same = |changes: &mut u64| *changes == seen;
        let changes = *self.changed.wait_timeout_while(changes, patience, same).unwrap_or_else(|e| e.into_inner()).0;
        self.arouse(|interest| interest.waiting -= 1);
        changes
    }

    fn arouse(&self, note: impl FnOnce(&mut Interest)) {
        note(&mut self.interest.lock().unwrap_or_else(|e| e.into_inner()));
        self.aroused.notify_all();
    }

    pub fn attend(&self) {
        self.arouse(|interest| interest.asked = Some(Instant::now()));
    }

    fn rest(&self) {
        std::thread::sleep(REST);
        let interest = self.interest.lock().unwrap_or_else(|e| e.into_inner());
        drop(self.aroused.wait_timeout_while(interest, LONG_REST, |interest| !interest.is_there()));
    }
}

pub enum Event {
    Path(Change),
    Journal(String),
    Broken(String),
    Partly(String, Raw, Arc<AtomicBool>),
    Scanned(String, io::Result<Raw>, Arc<AtomicBool>),
    Built(io::Result<Base>),
    Checked(bool),
    Drives,
    Reindex,
    CatchUp(Sender<()>),
}

pub fn catch_up(shared: &Shared, events: &Sender<Event>) {
    shared.attend();
    let (done, is_done) = mpsc::channel();
    if events.send(Event::CatchUp(done)).is_ok() {
        let _ = is_done.recv_timeout(CATCH_UP);
    }
}

struct Tracked {
    source: Option<Arc<Source>>,
    is_watched: bool,
    watcher: Arc<Mutex<Option<win::Watcher>>>,
    is_scanning: bool,
    is_partial: bool,
    is_coming: bool,
    is_remote: bool,
    failed: Option<Instant>,
    is_over: Arc<AtomicBool>,
}

impl Drop for Tracked {
    fn drop(&mut self) {
        self.is_over.store(true, Ordering::Relaxed);
    }
}

impl Tracked {
    fn new(root: &str, drives: &[win::Drive]) -> Tracked {
        let is_ntfs = drives.iter().any(|drive| drive.ntfs && drive.root == root);
        let source = is_ntfs.then(|| open(root)).flatten().map(Arc::new);
        let is_remote = drives.iter().any(|drive| drive.place == win::Place::Network && root.starts_with(&drive.root));
        Tracked {
            source,
            is_watched: false,
            watcher: Arc::default(),
            is_scanning: false,
            is_partial: false,
            is_coming: false,
            is_remote,
            failed: None,
            is_over: Arc::default(),
        }
    }

    fn mode(&self) -> Mode {
        self.source.as_ref().map_or(Mode::Walk, |source| source.mode())
    }
}

fn open(root: &str) -> Option<Source> {
    if win::is_elevated()
        && let Ok(ntfs) = Ntfs::open(root)
    {
        let has_journal =
            usn::query(ntfs.handle()).is_ok() || usn::create(ntfs.handle()).and_then(|()| usn::query(ntfs.handle())).is_ok();
        if has_journal {
            return Some(Source::Table(ntfs));
        }
    }
    let files = ById::open(root).ok()?;
    usn::query(files.volume()).ok()?;
    Some(Source::Ids(files))
}

fn cores() -> usize {
    std::thread::available_parallelism().map_or(4, |count| count.get())
}

fn scan(
    root: &str,
    source: Option<&Source>,
    seen: &AtomicU64,
    audience: Option<Audience>,
    is_over: &AtomicBool,
) -> io::Result<Raw> {
    let Some(source) = source else {
        let gently = audience.is_none();
        return walk::scan(root, Mode::Walk, Pace { threads: 8, gently }, audience, is_over);
    };
    let volume = source.volume();
    let has_head = win::has_disk_head(volume);
    let journal = usn::query(volume)?;
    let mut raw = match source {
        Source::Table(ntfs) => pool(cores().min(16), false)?.install(|| ntfs.scan(root, has_head, seen, is_over))?,
        Source::Ids(_) => {
            let threads = if has_head { 8 } else { (cores() * 2).clamp(4, 16) };
            walk::scan(root, Mode::Journal, Pace { threads, gently: false }, audience, is_over)?
        }
    };
    raw.volumes[0].journal_id = journal.id;
    raw.volumes[0].next_usn = usn::replay_from(volume, source.rights(), &journal);
    Ok(raw)
}

fn pool(threads: usize, gently: bool) -> io::Result<rayon::ThreadPool> {
    let pool = ThreadPoolBuilder::new().num_threads(threads).start_handler(move |_| {
        if gently {
            win::step_back(true);
        }
    });
    pool.build().map_err(io::Error::other)
}

fn follow(root: String, shared: Arc<Shared>, sender: Sender<Event>) -> win::Watcher {
    win::Watcher::start(move |is_over| {
        let news = || -> io::Result<()> {
            let source = open(&root).ok_or(io::ErrorKind::NotFound)?;
            let journal = usn::query(source.volume())?;
            let mut at = journal.next;
            while !is_over.load(Ordering::Relaxed) {
                at = usn::wait(source.volume(), source.rights(), journal.id, at)?;
                if sender.send(Event::Journal(root.clone())).is_err() {
                    return Ok(());
                }
                shared.rest();
            }
            Ok(())
        };
        if news().is_err() && !is_over.load(Ordering::Relaxed) {
            let _ = sender.send(Event::Broken(root.clone()));
        }
    })
}

pub struct Indexer {
    shared: Arc<Shared>,
    volumes: BTreeMap<String, Tracked>,
    events: Receiver<Event>,
    sender: Sender<Event>,
    scanned: Vec<(String, Raw, bool)>,
    is_building: bool,
    draft: Option<Draft>,
    has_leftovers: bool,
    replay: Vec<Change>,
    drives: Vec<String>,
}

pub fn start() -> (Arc<Shared>, Sender<Event>) {
    let shared = Arc::new(Shared::new(Index::default(), Store::new(paths::data_dir())));
    let (sender, events) = mpsc::channel();
    let mut indexer = Indexer {
        shared: shared.clone(),
        volumes: BTreeMap::new(),
        events,
        sender: sender.clone(),
        scanned: Vec::new(),
        is_building: false,
        draft: None,
        has_leftovers: false,
        replay: Vec::new(),
        drives: Vec::new(),
    };
    indexer.load();
    std::thread::spawn(move || indexer.run());
    (shared, sender)
}

impl Indexer {
    fn load(&mut self) {
        if let Some(base) = self.shared.store.load() {
            *self.shared.write() = Index::over(base);
        }
        self.look_around();
        let index = self.shared.read();
        for info in self.shared.volumes().iter_mut() {
            info.has_data = index.volume_of(&info.root).is_some();
        }
    }

    fn look_around(&mut self) -> bool {
        let drives = win::drives();
        self.drives = win::drive_letters();
        let roots = match paths::configured_roots(&drives) {
            Ok(roots) => roots,
            Err(_) if !self.volumes.is_empty() => return false,
            Err(_) => self.roots_of_last_run().unwrap_or_else(|| paths::usual_roots(&drives)),
        };
        if self.volumes.len() == roots.len() && roots.iter().all(|root| self.volumes.contains_key(root)) {
            return false;
        }
        self.volumes.retain(|root, _| roots.contains(root));
        self.scanned.retain(|(root, ..)| roots.contains(root));
        let mut infos = self.shared.volumes();
        let mut old: HashMap<String, VolumeInfo> = infos.drain(..).map(|info| (info.root.clone(), info)).collect();
        for root in roots {
            let volume = self.volumes.entry(root.clone()).or_insert_with(|| Tracked::new(&root, &drives));
            infos.push(old.remove(&root).unwrap_or_else(|| VolumeInfo {
                root,
                mode: volume.mode(),
                state: "pending".into(),
                has_data: false,
                seen: Arc::default(),
            }));
        }
        true
    }

    fn roots_of_last_run(&self) -> Option<Vec<String>> {
        let index = self.shared.read();
        let roots: Vec<String> = (0..index.volumes.len()).map(|at| index.root_name(at).to_string()).collect();
        (!roots.is_empty()).then_some(roots)
    }

    fn roots(&self) -> Vec<String> {
        self.volumes.keys().cloned().collect()
    }

    fn catch_up(&mut self) {
        let index = self.shared.read();
        let mut stale = BTreeSet::new();
        for (root, volume) in &self.volumes {
            let held = index.volume_of(root).map(|held| &index.volumes[held]);
            let journal = volume.source.as_ref().and_then(|source| usn::query(source.volume()).ok());
            let is_current = match (held, journal) {
                (Some(held), Some(journal)) => {
                    held.mode == volume.mode()
                        && held.journal_id == journal.id
                        && (journal.lowest..=journal.next).contains(&held.next_usn)
                }
                (Some(_), None) => volume.source.is_none() && volume.is_watched && !volume.is_scanning,
                _ => false,
            };
            if !is_current {
                stale.insert((held.is_some(), root.clone()));
            }
        }
        self.has_leftovers = self.has_unwanted(&index);
        drop(index);
        for root in self.roots() {
            if !stale.iter().any(|(_, stale)| *stale == root) {
                self.poll(&root);
                self.shared.update(&root, "ready", true);
            }
            self.watch(&root);
        }
        stale.iter().for_each(|(_, root)| self.scan(root));
    }

    fn has_unwanted(&self, index: &Index) -> bool {
        let is_wanted = |name: &str| self.volumes.keys().any(|root| same_name(root, name));
        (0..index.volumes.len()).any(|at| !is_wanted(index.root_name(at)))
    }

    fn watch(&mut self, root: &str) {
        let Some(volume) = self.volumes.get_mut(root) else { return };
        if volume.is_watched || volume.is_remote {
            return;
        }
        let sender = self.sender.clone();
        let watcher = match volume.source {
            Some(_) => Some(follow(root.to_string(), self.shared.clone(), sender)),
            None => report_changes(root, sender),
        };
        volume.is_watched = watcher.is_some();
        *volume.watcher.lock().unwrap_or_else(|e| e.into_inner()) = watcher;
    }

    fn scan(&mut self, root: &str) {
        let has_data = self.has_data(root);
        let Some(volume) = self.volumes.get_mut(root) else { return };
        if std::mem::replace(&mut volume.is_scanning, true) {
            return;
        }
        volume.failed = None;
        let infos = self.shared.volumes();
        let seen = infos.iter().find(|info| info.root == root).map(|info| info.seen.clone()).unwrap_or_default();
        drop(infos);
        seen.store(0, Ordering::Relaxed);
        self.shared.update(root, if has_data { "refreshing" } else { "scanning" }, false);
        self.watch(root);
        let Some(volume) = self.volumes.get_mut(root) else { return };
        let is_to_connect = volume.is_remote && !std::mem::replace(&mut volume.is_watched, true);
        let (watcher, is_over) = (volume.watcher.clone(), volume.is_over.clone());
        let (root, source, sender) = (root.to_string(), volume.source.clone(), self.sender.clone());
        std::thread::spawn(move || {
            if is_to_connect {
                win::connect(&root);
                *watcher.lock().unwrap_or_else(|e| e.into_inner()) = report_changes(&root, sender.clone());
            }
            drop(watcher);
            let show = |raw| {
                let _ = sender.send(Event::Partly(root.clone(), raw, is_over.clone()));
            };
            let audience = (!has_data).then_some(Audience { seen: &seen, show: &show, after: FIRST_LOOK });
            let result = scan(&root, source.as_deref(), &seen, audience, &is_over);
            let _ = sender.send(Event::Scanned(root.clone(), result, is_over));
        });
    }

    fn has_data(&self, root: &str) -> bool {
        self.shared.volumes().iter().any(|info| info.root == root && info.has_data)
    }

    fn is_awaited(&self) -> bool {
        self.volumes.iter().any(|(root, volume)| volume.is_scanning && !self.has_data(root))
    }

    fn poll(&mut self, root: &str) {
        let Some(volume) = self.volumes.get(root) else { return };
        let (Some(source), is_coming) = (volume.source.clone(), volume.is_coming) else { return };
        if !self.has_data(root) {
            return;
        }
        loop {
            let index = self.shared.read();
            let Some(place) = index.volume_of(root).filter(|&place| index.volumes[place].mode == source.mode()) else {
                return;
            };
            let news = live::collect(&index, place, &source);
            drop(index);
            match news {
                Ok(Some((records, next))) => {
                    for numbers in live::in_order(&records).chunks(BATCH) {
                        let mut index = self.shared.write();
                        live::apply_records(&mut index, place, &records, numbers);
                        index.settle();
                    }
                    let mut index = self.shared.write();
                    index.volumes[place].next_usn = next;
                    let changes = index.changes;
                    drop(index);
                    self.shared.announce(changes);
                }
                Ok(None) => return,
                Err(_) if is_coming => return,
                Err(_) => return self.scan(root),
            }
        }
    }

    fn apply(&mut self, changes: &[Change]) {
        let partly: Vec<&String> = self.volumes.keys().filter(|root| !self.has_data(root)).collect();
        let is_wanted = |change: &&Change| !matches!(change, Change::Path { root, .. } if partly.contains(&root));
        let changes: Vec<&Change> = changes.iter().filter(is_wanted).collect();
        for batch in changes.chunks(256) {
            let mut index = self.shared.write();
            batch.iter().for_each(|change| replay(&mut index, change));
            index.settle();
        }
        let changes = self.shared.read().changes;
        self.shared.announce(changes);
    }

    fn build(&mut self) {
        let index = self.shared.read();
        let base = &index.base;
        let is_worn = index.overlay() > (base.count as usize / 50).max(20_000)
            || self.volumes.iter().any(|(root, volume)| is_far_behind(&index, root, volume));
        if self.is_building || !(self.has_leftovers || !self.scanned.is_empty() || is_worn) {
            return;
        }
        let mut raw = index.to_raw(|name| {
            let is_wanted = self.volumes.keys().any(|root| same_name(root, name));
            is_wanted && !self.scanned.iter().any(|(root, ..)| same_name(root, name))
        });
        drop(index);
        let is_urgent = |root: &String| {
            !self.has_data(root) || self.volumes.get(root).is_some_and(|volume| volume.source.is_some())
        };
        let gently = !self.scanned.iter().any(|(root, ..)| is_urgent(root));
        let has_new = self.scanned.iter().any(|(.., is_whole)| *is_whole);
        for (root, scanned, is_whole) in std::mem::take(&mut self.scanned) {
            raw.absorb(scanned);
            if let Some(volume) = self.volumes.get_mut(&root) {
                volume.is_partial = !is_whole;
            }
        }
        let draft = self.volumes.values().any(|volume| volume.is_partial).then(Draft::default);
        self.draft = draft.clone().filter(|_| !has_new);
        self.is_building = true;
        self.has_leftovers = false;
        let (shared, sender) = (self.shared.clone(), self.sender.clone());
        std::thread::spawn(move || {
            let build = || {
                let on_disk = shared.store.sink(draft).and_then(|sink| Base::build(&raw, sink, win::now()));
                on_disk.or_else(|error| match error.kind() {
                    io::ErrorKind::Interrupted => Err(error),
                    _ => Base::build(&raw, Sink::Memory(Vec::new()), win::now()),
                })
            };
            let threads = if gently { (cores() / 2).max(1) } else { cores() };
            let built = pool(threads, gently).and_then(|pool| pool.install(build));
            let _ = sender.send(Event::Built(built));
        });
    }

    fn adopt(&mut self, base: Base) {
        let mut next = Index::over(base);
        for (root, volume) in self.volumes.iter().filter(|(_, volume)| !volume.is_partial) {
            let (Some(source), Some(place)) = (&volume.source, next.volume_of(root)) else { continue };
            if next.volumes[place].mode != source.mode() {
                continue;
            }
            while let Ok(Some((records, usn))) = live::collect(&next, place, source) {
                live::commit(&mut next, place, &records, usn);
            }
        }
        let is_whole = |root: &String| self.volumes.get(root).is_some_and(|volume| !volume.is_partial);
        let missed = self.replay.iter().filter(|change| matches!(change, Change::Path { root, .. } if is_whole(root)));
        missed.for_each(|change| replay(&mut next, change));
        next.settle();
        let present: Vec<String> = (0..next.volumes.len()).map(|at| next.root_name(at).to_string()).collect();
        let file = next.base.file().map(|path| path.to_path_buf());
        let mut index = self.shared.write();
        next.generation = index.generation + 1;
        next.changes = index.changes + 1;
        let changes = next.changes;
        self.has_leftovers |= self.has_unwanted(&next);
        let old = std::mem::replace(&mut *index, next);
        drop(index);
        drop(old);
        let mut lost = Vec::new();
        for (root, volume) in &mut self.volumes {
            volume.is_coming = self.scanned.iter().any(|(scanned, .., is_whole)| *is_whole && scanned == root);
            let is_present = present.iter().any(|name| same_name(name, root));
            if is_present && !volume.is_scanning && !volume.is_partial {
                self.shared.update(root, "ready", true);
            } else if !is_present && self.shared.take_back(root) && !volume.is_coming {
                lost.push(root.clone());
            }
        }
        self.shared.store.sweep(file.as_deref());
        self.shared.announce(changes);
        lost.iter().for_each(|root| self.scan(root));
    }

    fn run(mut self) {
        self.catch_up();
        self.check();
        self.build();
        let (mut looked, mut ticked) = (Instant::now(), Instant::now());
        let mut events: Vec<Event> = Vec::new();
        loop {
            let is_awaited = self.is_awaited();
            if events.is_empty() {
                match self.events.recv_timeout(if is_awaited { TICK } else { LOOK_AROUND }) {
                    Ok(event) => events.push(event),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            events.extend(self.events.try_iter().take(50_000));
            let started = Instant::now();
            self.handle(std::mem::take(&mut events));
            if looked.elapsed() >= LOOK_AROUND {
                looked = Instant::now();
                if win::drive_letters() != self.drives && self.look_around() {
                    self.catch_up();
                }
                let is_due = |volume: &Tracked| volume.failed.is_some_and(|failed| failed.elapsed() > TRY_AGAIN);
                let due: Vec<String> = self.volumes.iter().filter(|due| is_due(due.1)).map(|due| due.0.clone()).collect();
                due.iter().for_each(|root| self.scan(root));
            }
            self.build();
            if is_awaited && ticked.elapsed() >= TICK {
                ticked = Instant::now();
                self.tick();
            }
            if !self.is_building && !self.volumes.values().any(|volume| volume.is_scanning) {
                self.replay.clear();
            }
            events = self.pause((started.elapsed() * 5).min(Duration::from_millis(250)));
        }
    }

    fn pause(&self, time: Duration) -> Vec<Event> {
        let end = Instant::now() + time;
        let mut events = Vec::new();
        while !matches!(events.last(), Some(Event::CatchUp(_)))
            && let Some(left) = end.checked_duration_since(Instant::now())
            && let Ok(event) = self.events.recv_timeout(left)
        {
            events.push(event);
        }
        events
    }

    fn tick(&self) {
        let mut index = self.shared.write();
        index.changes += 1;
        let changes = index.changes;
        drop(index);
        self.shared.announce(changes);
    }

    fn handle(&mut self, events: Vec<Event>) {
        let (mut paths, mut seen, mut waiting) = (Vec::new(), HashSet::new(), Vec::new());
        let (mut journals, mut stale) = (BTreeSet::new(), BTreeSet::new());
        for event in events {
            match event {
                Event::Path(Change::Lost(root)) => {
                    stale.insert(root);
                }
                Event::Path(Change::Ended(root)) | Event::Broken(root) => {
                    if let Some(volume) = self.volumes.get_mut(&root) {
                        volume.is_watched = false;
                        stale.insert(root);
                    }
                }
                Event::Path(change) => {
                    if seen.insert(change.clone()) {
                        paths.push(change);
                    }
                }
                Event::Journal(root) => {
                    journals.insert(root);
                }
                Event::Partly(.., is_over) | Event::Scanned(.., is_over) if is_over.load(Ordering::Relaxed) => {}
                Event::Partly(root, raw, _) => {
                    self.scanned.retain(|(known, ..)| *known != root);
                    self.scanned.push((root, raw, false));
                }
                Event::Scanned(root, result, _) => {
                    let Some(volume) = self.volumes.get_mut(&root) else { continue };
                    volume.is_scanning = false;
                    self.scanned.retain(|(known, ..)| *known != root);
                    match result {
                        Ok(raw) => {
                            volume.is_coming = true;
                            self.scanned.push((root, raw, true));
                        }
                        Err(error) => {
                            if volume.is_remote {
                                volume.is_watched = false;
                                volume.failed = Some(Instant::now());
                            }
                            self.shared.update(&root, &format!("error: {error}"), false);
                        }
                    }
                    if !self.is_awaited()
                        && let Some(draft) = &self.draft
                    {
                        draft.store(true, Ordering::Relaxed);
                    }
                }
                Event::Built(result) => {
                    self.is_building = false;
                    if let Ok(base) = result {
                        self.adopt(base);
                    }
                }
                Event::Checked(true) => {}
                Event::Checked(false) => {
                    *self.shared.write() = Index::default();
                    self.shared.volumes().iter_mut().for_each(|info| info.has_data = false);
                    stale.extend(self.roots());
                }
                Event::CatchUp(done) => {
                    journals.extend(self.roots());
                    waiting.push(done);
                }
                Event::Drives => {
                    if self.look_around() {
                        self.catch_up();
                    }
                }
                Event::Reindex => {
                    self.look_around();
                    stale.extend(self.roots());
                }
            }
        }
        if !paths.is_empty() {
            self.apply(&paths);
            self.replay.extend(paths);
            if self.replay.len() > REPLAY {
                self.replay.clear();
                let without_journal = self.volumes.iter().filter(|(_, volume)| volume.source.is_none());
                stale.extend(without_journal.map(|(root, _)| root.clone()));
            }
        }
        journals.iter().for_each(|root| self.poll(root));
        waiting.iter().for_each(|done| {
            let _ = done.send(());
        });
        stale.iter().for_each(|root| self.scan(root));
    }

    fn check(&self) {
        let (shared, sender) = (self.shared.clone(), self.sender.clone());
        let Some(path) = self.shared.read().base.file().map(|path| path.to_path_buf()) else { return };
        std::thread::spawn(move || {
            win::step_back(true);
            if let Ok(base) = Base::open(&path) {
                let _ = sender.send(Event::Checked(shared.store.check(&base)));
            }
        });
    }
}

fn report_changes(root: &str, sender: Sender<Event>) -> Option<win::Watcher> {
    walk::watch(root.to_string(), move |change| sender.send(Event::Path(change)).is_ok()).ok()
}

fn replay(index: &mut Index, change: &Change) {
    if let Change::Path { root, relative, appeared } = change {
        live::apply_path(index, root, relative, *appeared);
    }
}

fn is_far_behind(index: &Index, root: &str, volume: &Tracked) -> bool {
    let Some(source) = &volume.source else { return false };
    let Some(place) = index.volume_of(root) else { return false };
    let written = index.base.volumes[place].next_usn;
    let current = index.volumes[place].next_usn;
    current - written > WORTH_ASKING
        && usn::query(source.volume()).is_ok_and(|journal| current - written > (journal.next - journal.lowest).max(1) / 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dropped_journal_watcher_ends_and_reports_nothing_more() {
        let root = std::env::var("SystemDrive").unwrap();
        assert!(open(&root).is_some(), "{root} has no change journal to watch");
        for wait in [0, 20, 200] {
            let (sender, events) = mpsc::channel();
            let watcher = follow(root.clone(), Arc::new(Shared::still(Index::default())), sender);
            std::thread::sleep(Duration::from_millis(wait));
            drop(watcher);
            let dropped = Instant::now();
            let end = loop {
                assert!(dropped.elapsed() < Duration::from_secs(10), "told to stop, it goes on");
                match events.recv_timeout(Duration::from_secs(10)) {
                    Ok(Event::Broken(_)) => panic!("told to stop, it called the drive broken"),
                    Ok(_) => {}
                    Err(end) => break end,
                }
            };
            assert_eq!(end, RecvTimeoutError::Disconnected);
        }
    }
}
