use crate::listing::{Edition, Listing};
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::thread::Thread;
use std::time::{Duration, Instant};
use trawl::client::{self, Client, Hit, Options};
use trawl::protocol::{Found, Reply, Request, Sort};

pub const PAGE: usize = 256;
const CONTENT_LIMIT: usize = 10_000;
const PAUSE: Duration = Duration::from_millis(90);
const BETWEEN_COUNTS: Duration = Duration::from_secs(1);
const BETWEEN_PARTS: Duration = Duration::from_millis(200);
const BETWEEN_CHANGES: Duration = Duration::from_millis(120);
const LOST: &str = "connection lost";

#[derive(Clone, Default)]
pub struct Ask {
    pub seq: u64,
    pub query: String,
    pub filter: String,
    pub filters: Vec<String>,
    pub sort: Sort,
    pub reverse: bool,
    pub first: Vec<String>,
}

impl Ask {
    pub fn text(&self) -> String {
        format!("{} {}", self.query, self.filter).trim().to_string()
    }
}

pub enum Job {
    Search(Ask),
    Refresh { top: usize },
    Page { edition: Edition, page: usize },
    Rows { edition: Edition, items: Vec<usize>, reply: Sender<Option<Vec<Hit>>> },
}

pub struct Results {
    pub seq: u64,
    pub listing: Listing,
    pub ms: f64,
    pub words: Vec<String>,
    pub note: Option<String>,
    pub refresh: bool,
    pub partial: bool,
}

pub enum Answer {
    Results(Results),
    Page { edition: Edition, page: usize, hits: Vec<Hit> },
    Counts { seq: u64, counts: Vec<usize> },
    Failed { seq: u64, message: String },
    Changed,
}

struct Current {
    ask: Ask,
    edition: Edition,
    handle: u64,
    hits: Option<Vec<Hit>>,
    is_instead: bool,
}

struct Worker<P> {
    client: Option<Client>,
    current: Option<Current>,
    newest: Edition,
    latest: Arc<AtomicU64>,
    counted: Option<Instant>,
    post: P,
}

fn plain(found: Found) -> Vec<Hit> {
    found.rows.into_iter().map(|row| Hit { row, lines: Vec::new() }).collect()
}

impl<P: Fn(Answer)> Worker<P> {
    fn call<T>(&mut self, work: impl Fn(&mut Client) -> Result<T, String>) -> Result<T, String> {
        if let Some(client) = &mut self.client {
            match work(client) {
                Err(error) if error.contains(LOST) => self.client = None,
                other => return other,
            }
        }
        let mut client = Client::connect()?;
        let result = work(&mut client);
        self.client = Some(client);
        result
    }

    fn found(&mut self, request: Request) -> Result<Found, String> {
        self.call(|client| client.found(&request))
    }

    fn inside_files(&mut self, ask: &Ask) -> Result<Results, String> {
        let options = Options { sort: ask.sort, reverse: ask.reverse, offset: 0, limit: CONTENT_LIMIT, near: true };
        let mut client = match self.client.take() {
            Some(client) => client,
            None => Client::connect()?,
        };
        let started = Instant::now();
        let mut shown = (Instant::now(), 0);
        let edition = self.newest.next();
        let part = |hits: &[Hit], ms, note, partial| Results {
            seq: ask.seq,
            listing: Listing::whole(edition, ask.seq, hits),
            ms,
            words: Vec::new(),
            note,
            refresh: false,
            partial,
        };
        let results = client::look(&mut client, &ask.text(), options, |hits, wanted, read, candidates| {
            if self.latest.load(Ordering::Relaxed) != ask.seq {
                return Err("stopped".into());
            }
            if hits.len() >= wanted {
                return Err(format!("the first {CONTENT_LIMIT} files"));
            }
            if shown.0.elapsed() > BETWEEN_PARTS || (shown.1 == 0 && !hits.is_empty()) {
                shown = (Instant::now(), hits.len());
                let note = format!("looked into {read} of {candidates} files…");
                let ms = started.elapsed().as_secs_f64() * 1000.0;
                (self.post)(Answer::Results(part(hits, ms, Some(note), true)));
            }
            Ok(())
        })?;
        self.client = Some(client);
        let whole = part(&results.hits, results.ms, results.note, false);
        self.current = Some(Current { ask: ask.clone(), edition, handle: 0, hits: Some(results.hits), is_instead: false });
        Ok(whole)
    }

    fn list(&mut self, ask: &Ask, top: Option<usize>) -> Result<Results, String> {
        let request = Request::Open {
            query: ask.text(),
            sort: ask.sort,
            reverse: ask.reverse,
            limit: PAGE,
            first: ask.first.clone(),
            near: true,
        };
        let mut found = self.found(request)?;
        let is_instead = found.instead.is_some();
        if is_instead {
            (self.post)(Answer::Counts { seq: ask.seq, counts: Vec::new() });
        }
        let edition = self.newest.next();
        self.current = Some(Current { ask: ask.clone(), edition, handle: found.handle, hits: None, is_instead });
        let (total, ms, words, note) = (found.total, found.ms, std::mem::take(&mut found.words), found.note.take());
        let mut pages = vec![(0, plain(found))];
        for page in top.into_iter().flat_map(|top| [top / PAGE, top / PAGE + 1]).filter(|&page| page > 0) {
            if page * PAGE < total && let Some(hits) = self.page(page) {
                pages.push((page, hits));
            }
        }
        let listing = Listing::new(edition, ask.seq, total, pages);
        Ok(Results { seq: ask.seq, listing, ms, words, note, refresh: top.is_some(), partial: false })
    }

    fn search(&mut self, ask: Ask) {
        let outcome = if client::looks_into_files(&ask.text()) == Some(true) {
            (self.post)(Answer::Counts { seq: ask.seq, counts: Vec::new() });
            self.inside_files(&ask)
        } else {
            self.list(&ask, None)
        };
        (self.post)(match outcome {
            Ok(results) => Answer::Results(results),
            Err(message) => {
                self.current = None;
                Answer::Failed { seq: ask.seq, message }
            }
        });
        self.counted = None;
    }

    fn refresh(&mut self, top: usize) {
        let Some(current) = self.current.as_ref().filter(|current| current.hits.is_none()) else { return };
        let ask = current.ask.clone();
        if let Ok(results) = self.list(&ask, Some(top)) {
            (self.post)(Answer::Results(results));
        }
    }

    fn page(&mut self, page: usize) -> Option<Vec<Hit>> {
        self.stretch(page * PAGE, PAGE)
    }

    fn stretch(&mut self, offset: usize, limit: usize) -> Option<Vec<Hit>> {
        let current = self.current.as_ref()?;
        if let Some(hits) = &current.hits {
            return Some(hits.iter().skip(offset).take(limit).cloned().collect());
        }
        let handle = current.handle;
        self.found(Request::Rows { handle, offset, limit }).ok().map(plain)
    }

    fn rows(&mut self, items: &[usize]) -> Option<Vec<Hit>> {
        const STRETCH: usize = 10_000;
        let mut out = Vec::with_capacity(items.len());
        let mut at = 0;
        while at < items.len() {
            let first = items[at];
            let end = at + items[at..].partition_point(|&item| item < first + STRETCH);
            let hits = self.stretch(first, items[end - 1] - first + 1)?;
            out.extend(items[at..end].iter().filter_map(|item| hits.get(item - first).cloned()));
            at = end;
        }
        Some(out)
    }

    fn count_after(&self, is_stale: bool) -> Option<Duration> {
        let is_list = self.current.as_ref().is_some_and(|current| current.hits.is_none() && !current.is_instead);
        match self.counted {
            None if is_list => Some(PAUSE),
            Some(counted) if is_list && is_stale => Some(PAUSE.max(BETWEEN_COUNTS.saturating_sub(counted.elapsed()))),
            _ => None,
        }
    }

    fn count(&mut self) {
        self.counted = Some(Instant::now());
        let Some(ask) = self.current.as_ref().map(|current| current.ask.clone()) else { return };
        let queries: Vec<String> =
            ask.filters.iter().map(|filter| format!("{} {filter}", ask.query).trim().to_string()).collect();
        let reply = self.call(|client| client.call(&Request::Count { queries: queries.clone() }));
        if let Ok(Reply::Counts { counts }) = reply {
            (self.post)(Answer::Counts { seq: ask.seq, counts });
        }
    }

    fn is_current(&self, edition: Edition) -> bool {
        self.current.as_ref().is_some_and(|current| current.edition == edition)
    }

    fn work(&mut self, job: Job) {
        match job {
            Job::Search(ask) => self.search(ask),
            Job::Refresh { top } => self.refresh(top),
            Job::Page { edition, page } => {
                if self.is_current(edition) && let Some(hits) = self.page(page) {
                    (self.post)(Answer::Page { edition, page, hits });
                }
            }
            Job::Rows { edition, items, reply } => {
                let _ = reply.send(if self.is_current(edition) { self.rows(&items) } else { None });
            }
        }
    }
}

pub fn run(jobs: Receiver<Job>, latest: Arc<AtomicU64>, post: impl Fn(Answer)) {
    let mut worker = Worker { client: None, current: None, newest: Edition::default(), latest, counted: Some(Instant::now()), post };
    let mut stale = false;
    loop {
        let first = match worker.count_after(stale) {
            Some(pause) => jobs.recv_timeout(pause),
            None => jobs.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let first = match first {
            Ok(job) => job,
            Err(RecvTimeoutError::Timeout) => {
                worker.count();
                stale = false;
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let mut batch = vec![first];
        batch.extend(jobs.try_iter());
        if let Some(last) = batch.iter().rposition(|job| matches!(job, Job::Search { .. })) {
            batch.drain(..last);
        }
        let last_look = batch.iter().rposition(|job| matches!(job, Job::Refresh { .. }));
        for (at, job) in batch.into_iter().enumerate() {
            if matches!(job, Job::Refresh { .. }) {
                stale = true;
                if Some(at) != last_look {
                    continue;
                }
            }
            worker.work(job);
        }
    }
}

static WATCHER: OnceLock<Thread> = OnceLock::new();

pub fn wake_watcher() {
    if let Some(watcher) = WATCHER.get() {
        watcher.unpark();
    }
}

pub fn watch(is_seen: impl Fn() -> bool, post: impl Fn(Answer)) {
    let _ = WATCHER.set(std::thread::current());
    let mut seen = u64::MAX;
    loop {
        while !is_seen() {
            std::thread::park();
        }
        if let Some(mut client) = Client::running() {
            while is_seen()
                && let Ok(Reply::Changed { changes }) = client.call(&Request::Wait { changes: seen, ms: 30_000 })
            {
                if changes != seen {
                    seen = changes;
                    post(Answer::Changed);
                }
                std::thread::sleep(BETWEEN_CHANGES);
            }
        }
        if is_seen() {
            seen = u64::MAX;
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use trawl::protocol::Row;

    #[test]
    fn rows_come_only_from_the_list_they_were_asked_of() {
        let (answers, answered) = mpsc::channel();
        let post = move |answer| answers.send(answer).unwrap();
        let mut worker =
            Worker { client: None, current: None, newest: Edition::default(), latest: Arc::default(), counted: None, post };
        let show = |worker: &mut Worker<_>, name: &str| {
            let hit = Hit { row: Row { path: name.into(), ..Row::default() }, lines: Vec::new() };
            let (edition, hits) = (worker.newest.next(), vec![hit; PAGE + 1]);
            let listing = Listing::new(edition, 1, hits.len(), Vec::new());
            worker.current = Some(Current { ask: Ask::default(), edition, handle: 0, hits: Some(hits), is_instead: false });
            listing
        };
        let (jobs, asked) = mpsc::channel();
        let mut old = show(&mut worker, "old");
        let mut new = show(&mut worker, "new");

        let (from_old, from_new) = (old.ask(vec![0], &jobs), new.ask(vec![0, PAGE], &jobs));
        asked.try_iter().for_each(|job| worker.work(job));
        assert!(from_old.recv().unwrap().is_none());
        assert!(from_new.recv().unwrap().is_some_and(|hits| hits.len() == 2 && hits[0].row.path == "new"));

        assert!(old.known_or_ask(0, &jobs).is_none() && new.known_or_ask(0, &jobs).is_none());
        asked.try_iter().for_each(|job| worker.work(job));
        let pages: Vec<Answer> = answered.try_iter().collect();
        let [Answer::Page { edition, page, hits }] = &pages[..] else { panic!("{} pages came", pages.len()) };
        old.add_page(*edition, *page, hits.clone());
        new.add_page(*edition, *page, hits.clone());
        assert!(old.known(0).is_none() && new.known(0).is_some());
    }
}
