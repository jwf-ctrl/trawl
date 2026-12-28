use crate::worker::{Job, PAGE};
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver, Sender};
use trawl::client::Hit;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub struct Edition(u64);

impl Edition {
    pub fn next(&mut self) -> Edition {
        self.0 += 1;
        *self
    }
}

#[derive(Default)]
pub struct Listing {
    edition: Edition,
    search: u64,
    total: usize,
    pages: HashMap<usize, Vec<Hit>>,
    requested: HashSet<usize>,
}

impl Listing {
    pub fn new(edition: Edition, search: u64, total: usize, pages: Vec<(usize, Vec<Hit>)>) -> Listing {
        Listing { edition, search, total, pages: pages.into_iter().collect(), requested: HashSet::new() }
    }

    pub fn whole(edition: Edition, search: u64, hits: &[Hit]) -> Listing {
        Listing::new(edition, search, hits.len(), hits.chunks(PAGE).map(<[Hit]>::to_vec).enumerate().collect())
    }

    pub fn answers(&self, search: u64) -> bool {
        self.search == search
    }

    pub fn total(&self) -> usize {
        self.total
    }

    pub fn known(&self, item: usize) -> Option<&Hit> {
        self.pages.get(&(item / PAGE))?.get(item % PAGE)
    }

    pub fn on_hand(&self, items: &[usize]) -> Option<Vec<Hit>> {
        let is_on_hand = |item: &usize| self.pages.contains_key(&(item / PAGE));
        items.iter().all(is_on_hand).then(|| items.iter().filter_map(|&item| self.known(item).cloned()).collect())
    }

    pub fn known_or_ask(&mut self, item: usize, jobs: &Sender<Job>) -> Option<Hit> {
        let page = item / PAGE;
        if !self.pages.contains_key(&page) && self.requested.insert(page) {
            let _ = jobs.send(Job::Page { edition: self.edition, page });
        }
        self.known(item).cloned()
    }

    pub fn ask(&self, items: Vec<usize>, jobs: &Sender<Job>) -> Receiver<Option<Vec<Hit>>> {
        let (reply, hits) = mpsc::channel();
        let _ = jobs.send(Job::Rows { edition: self.edition, items, reply });
        hits
    }

    pub fn add_page(&mut self, edition: Edition, page: usize, hits: Vec<Hit>) {
        if edition == self.edition {
            self.pages.insert(page, hits);
        }
    }

    pub fn hits(&self) -> impl Iterator<Item = (usize, &Hit)> {
        self.pages.iter().flat_map(|(page, hits)| hits.iter().enumerate().map(move |(at, hit)| (page * PAGE + at, hit)))
    }

    pub fn rename(&mut self, item: usize, old: &str, new: String) {
        let hit = self.pages.get_mut(&(item / PAGE)).and_then(|hits| hits.get_mut(item % PAGE));
        if let Some(hit) = hit.filter(|hit| hit.row.path == old) {
            hit.row.path = new;
        }
    }
}
