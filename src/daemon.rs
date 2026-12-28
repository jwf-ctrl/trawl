use crate::attr::{DIR, HIDDEN};
use crate::index::{Index, Mode};
use crate::indexer::{self, Event, Shared};
use crate::ipc::{self, Server};
use crate::near;
use crate::paths;
use crate::protocol::{Found, Reply, Request, Row, Status, VolumeStatus};
use crate::query::Query;
use crate::search::{self, Search, Sort};
use crate::win;
use rayon::ThreadPoolBuilder;
use std::fs::File;
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SetErrorMode};

const FIRST_DATA_WAIT: Duration = Duration::from_secs(45);
const MAX_ROWS: usize = 100_000;
const MAX_WAIT: Duration = Duration::from_secs(60);
const THREADS: usize = 8;
const MAX_FIRST: usize = 100;
const MAX_COUNTS: usize = 64;

fn row(index: &Index, id: u32) -> Row {
    let attributes = index.attributes(id);
    Row {
        path: index.path(id),
        size: index.size(id),
        mtime: index.mtime(id),
        ctime: index.ctime(id),
        dir: attributes & DIR != 0,
        hidden: attributes & HIDDEN != 0,
        attributes,
    }
}

#[derive(Default)]
struct Session {
    handle: u64,
    generation: u64,
    query: String,
    sort: Sort,
    reverse: bool,
    first: Vec<u32>,
    ids: Vec<u32>,
}

impl Session {
    fn extend(&mut self, search: &Search, want: usize) {
        self.ids = search.page(self.sort, self.reverse, 0, want.saturating_add(self.first.len()));
        if !self.first.is_empty() {
            self.ids.retain(|id| !self.first.contains(id));
            self.ids.splice(..0, self.first.iter().copied());
        }
    }
}

struct View {
    sort: Sort,
    reverse: bool,
    offset: usize,
    limit: usize,
    near: bool,
}

struct Office {
    shared: Arc<Shared>,
    events: Sender<Event>,
    started: Instant,
}

fn milliseconds(since: Instant) -> f64 {
    since.elapsed().as_secs_f64() * 1000.0
}

fn bound(index: &Index, text: &str) -> Result<Query, String> {
    Query::parse(text).and_then(|query| query.bind(index)).map_err(|error| error.to_string())
}

fn nothing_yet(index: &Index, error: &str, note: &str) -> Found {
    Found { changes: index.changes, note: Some(format!("{error}; {note}")), ..Found::default() }
}

fn replacement(index: &Index, query: &Query, text: &str) -> Option<(String, String)> {
    if Search::new(index, query).total() > 0 { None } else { near::instead(index, text) }
}

impl Office {
    fn search(&self, text: &str, view: View) -> Result<Found, String> {
        Query::parse(text).map_err(|error| error.to_string())?;
        let gap = self.shared.missing(FIRST_DATA_WAIT.saturating_sub(self.started.elapsed()));
        let is_reading = gap.as_ref().is_some_and(|gap| gap.is_closing);
        let mut note = gap.map(|gap| gap.note);
        let started = Instant::now();
        let index = self.shared.read();
        let mut query = match (bound(&index, text), &note) {
            (Err(error), Some(note)) if is_reading => return Ok(nothing_yet(&index, &error, note)),
            (query, _) => query?,
        };
        let View { sort, reverse, offset, limit, near } = view;
        let instead = if near && !is_reading { replacement(&index, &query, text) } else { None };
        if let Some((other, reason)) = &instead {
            query = bound(&index, other)?;
            note = Some(reason.clone());
        }
        let search = Search::new(&index, &query);
        let total = search.total();
        if limit > MAX_ROWS && total.saturating_sub(offset) > MAX_ROWS {
            note = Some(format!("one request returns at most {MAX_ROWS} results; continue with offset"));
        }
        let ids = search.page(sort, reverse, offset, limit.min(MAX_ROWS));
        let rows = ids.into_iter().map(|id| row(&index, id)).collect();
        Ok(Found {
            total,
            rows,
            ms: milliseconds(started),
            handle: 0,
            changes: index.changes,
            words: words(&query),
            note,
            instead: instead.map(|instead| instead.0),
        })
    }

    fn open(&self, session: &mut Session, mut text: String, view: View, first: Vec<String>) -> Result<Found, String> {
        Query::parse(&text).map_err(|error| error.to_string())?;
        let gap = self.shared.missing(Duration::ZERO);
        let is_reading = gap.as_ref().is_some_and(|gap| gap.is_closing);
        let mut note = gap.map(|gap| gap.note);
        let started = Instant::now();
        let index = self.shared.read();
        let mut query = match (bound(&index, &text), &note) {
            (Err(error), Some(note)) if is_reading => return Ok(nothing_yet(&index, &error, note)),
            (query, _) => query?,
        };
        let View { sort, reverse, limit, near, .. } = view;
        let instead = if near && !is_reading { replacement(&index, &query, &text) } else { None };
        if let Some((other, reason)) = &instead {
            query = bound(&index, other)?;
            note = Some(reason.clone());
            text.clone_from(other);
        }
        let search = Search::new(&index, &query);
        let total = search.total();
        let mut preferred: Vec<u32> = Vec::new();
        if sort == Sort::Relevance && !reverse && !query.words.is_empty() {
            for id in first.iter().take(MAX_FIRST).filter_map(|path| index.resolve(path)) {
                if search.holds(id) && !preferred.contains(&id) {
                    preferred.push(id);
                }
            }
        }
        let handle = session.handle + 1;
        *session = Session {
            handle,
            generation: index.generation,
            query: text,
            sort,
            reverse,
            first: preferred,
            ids: Vec::new(),
        };
        let limit = limit.min(MAX_ROWS);
        session.extend(&search, limit);
        let rows = session.ids.iter().take(limit).map(|&id| row(&index, id)).collect();
        Ok(Found {
            total,
            rows,
            ms: milliseconds(started),
            handle,
            changes: index.changes,
            words: words(&query),
            note,
            instead: instead.map(|instead| instead.0),
        })
    }

    fn rows(&self, session: &mut Session, handle: u64, offset: usize, limit: usize) -> Result<Found, String> {
        let started = Instant::now();
        let index = self.shared.read();
        if handle != session.handle || session.generation != index.generation {
            return Err("results expired".into());
        }
        let end = offset.saturating_add(limit.min(MAX_ROWS));
        if end > session.ids.len() {
            let query = bound(&index, &session.query)?;
            let search = Search::new(&index, &query);
            if session.ids.len() < search.total() {
                let want = end.max(session.ids.len() * 4).max(1_000);
                session.extend(&search, want);
            }
        }
        let shown = session.ids.get(offset..end.min(session.ids.len())).unwrap_or_default();
        let rows = shown.iter().map(|&id| row(&index, id)).collect();
        let (ms, total) = (milliseconds(started), session.ids.len());
        Ok(Found { total, rows, ms, handle, changes: index.changes, words: Vec::new(), note: None, instead: None })
    }

    fn status(&self) -> Status {
        let index = self.shared.read();
        let volumes = self.shared.volumes();
        Status {
            version: env!("CARGO_PKG_VERSION").into(),
            pid: std::process::id(),
            elevated: win::is_elevated(),
            uptime: self.started.elapsed().as_secs(),
            entries: index.len() as u64,
            changes: index.changes,
            recent: index.overlay() as u64,
            bytes: index.base.bytes() as u64,
            volumes: volumes
                .iter()
                .map(|info| VolumeStatus {
                    root: info.root.clone(),
                    mode: match info.mode {
                        Mode::Mft => "mft".into(),
                        Mode::Journal => "journal".into(),
                        Mode::Walk => "walk".into(),
                    },
                    state: info.state.clone(),
                    entries: match index.volume_of(&info.root) {
                        Some(at) if info.has_data => index.volume_entries(at) as u64,
                        _ => info.seen.load(Ordering::Relaxed),
                    },
                })
                .collect(),
        }
    }

    fn answer(&self, session: &mut Session, request: Request) -> Reply {
        let result = match request {
            Request::Search { query, sort, reverse, offset, limit, near } => {
                indexer::catch_up(&self.shared, &self.events);
                self.search(&query, View { sort, reverse, offset, limit, near }).map(Reply::Found)
            }
            Request::Open { query, sort, reverse, limit, first, near } => {
                self.shared.attend();
                self.open(session, query, View { sort, reverse, offset: 0, limit, near }, first).map(Reply::Found)
            }
            Request::Count { queries } => {
                let index = self.shared.read();
                let count = |text: &String| bound(&index, text).map_or(0, |query| Search::new(&index, &query).total());
                Ok(Reply::Counts { counts: queries.iter().take(MAX_COUNTS).map(count).collect() })
            }
            Request::Rows { handle, offset, limit } => self.rows(session, handle, offset, limit).map(Reply::Found),
            Request::Wait { changes, ms } => {
                let changes = self.shared.next_change(changes, Duration::from_millis(ms).min(MAX_WAIT));
                Ok(Reply::Changed { changes })
            }
            Request::Du { path, limit } => {
                indexer::catch_up(&self.shared, &self.events);
                let note = self.shared.missing(FIRST_DATA_WAIT.saturating_sub(self.started.elapsed())).map(|gap| gap.note);
                let started = Instant::now();
                search::usage(&self.shared.read(), path.as_deref(), limit.min(1000))
                    .map(|usage| Reply::Usage { usage, ms: milliseconds(started), note })
            }
            Request::Status => Ok(Reply::Status(self.status())),
            Request::Drives => paths::drive_choices().map(|drives| Reply::Drives { drives }),
            Request::Drive { root, on } => paths::choose_drive(&root, on)
                .and_then(|()| self.events.send(Event::Drives).map(|()| Reply::Ok).map_err(|e| e.to_string())),
            Request::Reindex => self.events.send(Event::Reindex).map(|()| Reply::Ok).map_err(|e| e.to_string()),
            Request::Stop => Ok(Reply::Ok),
        };
        result.unwrap_or_else(|message| Reply::Error { message })
    }

    fn serve(&self, mut pipe: File) {
        let mut session = Session::default();
        let next = |pipe: &mut File| Request::decode(&ipc::receive(pipe, ipc::MAX_REQUEST)?);
        while let Ok(request) = next(&mut pipe) {
            let stop = matches!(request, Request::Stop);
            let reply = self.answer(&mut session, request);
            if reply.encode().and_then(|bytes| ipc::send(&mut pipe, &bytes)).is_err() {
                break;
            }
            if stop {
                let _ = pipe.sync_all();
                std::process::exit(0);
            }
        }
    }
}

fn words(query: &Query) -> Vec<String> {
    query.words.iter().map(|word| String::from_utf8_lossy(word).into_owned()).collect()
}

fn serve(mut server: Server, shared: Arc<Shared>, events: Sender<Event>) -> ! {
    let office = Arc::new(Office { shared, events, started: Instant::now() });
    loop {
        if let Ok(pipe) = server.accept() {
            let office = office.clone();
            std::thread::spawn(move || office.serve(pipe));
        } else {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn take_threads(cores: usize) {
    let _ = ThreadPoolBuilder::new().num_threads(cores.min(THREADS)).build_global();
}

pub fn run() -> io::Result<()> {
    let server = Server::bind()?;
    // Windows would ask for a card when a card reader is empty.
    unsafe { SetErrorMode(SEM_FAILCRITICALERRORS) };
    take_threads(std::thread::available_parallelism().map_or(4, |count| count.get()));
    let (shared, events) = indexer::start();
    serve(server, shared, events)
}

pub(crate) fn run_still(index: Index, cores: usize) -> io::Result<()> {
    take_threads(cores);
    let (ready, bound) = mpsc::channel();
    std::thread::spawn(move || match Server::bind() {
        Ok(server) => {
            let (events, _) = mpsc::channel();
            let _ = ready.send(Ok(()));
            serve(server, Arc::new(Shared::still(index)), events)
        }
        Err(error) => ready.send(Err(error)),
    });
    bound.recv().map_err(io::Error::other)?
}
