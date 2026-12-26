mod score;

use crate::tui::text::Clean;
use score::Scorer;
use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    ops::Range,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::sync::watch;

const MAX_FILES: usize = 200_000;
const SHOWN: usize = 20;

pub(super) struct Found {
    pub(super) path: String,
    pub(super) matched: Vec<usize>,
    pub(super) display: Clean,
}

struct File {
    path: Range<usize>,
    display: Range<usize>,
    letters: u64,
}

pub(super) struct Index {
    names: String,
    files: Vec<File>,
    shortest: Vec<usize>,
    candidates: Vec<usize>,
    pub(super) query: String,
    pub(super) found: Vec<Found>,
    pub(super) truncated: bool,
}

struct Batch<'a> {
    local: Vec<String>,
    all: &'a Mutex<Vec<String>>,
}

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        self.all
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .append(&mut self.local);
    }
}

pub(super) fn index(root: &Path) -> Box<Index> {
    let paths = Mutex::new(Vec::new());
    let count = AtomicUsize::new(0);
    ignore::WalkBuilder::new(root)
        .hidden(false)
        .follow_links(false)
        .require_git(true)
        .filter_entry(|entry| {
            !matches!(
                entry.file_name().to_str(),
                Some(".git" | ".jj" | ".sl" | ".hg" | ".svn")
            )
        })
        .threads(4)
        .build_parallel()
        .run(|| {
            let count = &count;
            let mut batch = Batch {
                local: Vec::new(),
                all: &paths,
            };
            Box::new(move |entry| {
                if let Ok(entry) = entry
                    && entry.file_type().is_some_and(|kind| kind.is_file())
                    && let Some(path) = entry.path().strip_prefix(root).ok().and_then(Path::to_str)
                {
                    let n = count.fetch_add(1, Ordering::Relaxed);
                    if n < MAX_FILES {
                        batch.local.push(path.to_owned());
                    }
                    if n + 1 >= MAX_FILES {
                        return ignore::WalkState::Quit;
                    }
                }
                ignore::WalkState::Continue
            })
        });
    Index::new(
        paths
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
}

fn letters(text: &str) -> u64 {
    text.bytes()
        .fold(0, |set, byte| set | (1 << (byte.to_ascii_lowercase() & 63)))
}

type Rank = (Reverse<i64>, usize, usize);

fn consider(best: &mut BinaryHeap<Rank>, entry: Rank) {
    if best.len() < SHOWN {
        best.push(entry);
    } else if let Some(mut worst) = best.peek_mut()
        && entry < *worst
    {
        *worst = entry;
    }
}

impl Index {
    fn new(mut paths: Vec<String>) -> Box<Self> {
        let truncated = paths.len() >= MAX_FILES;
        paths.sort_unstable();
        let mut names = String::with_capacity(paths.iter().map(String::len).sum());
        let mut files = Vec::with_capacity(paths.len());
        let mut shortest = BinaryHeap::with_capacity(SHOWN);
        for path in paths {
            consider(&mut shortest, (Reverse(0), path.len(), files.len()));
            let start = names.len();
            names.push_str(&path);
            let raw = start..names.len();
            let display = if crate::terminal_text::plain_lines(&path) {
                raw.clone()
            } else {
                let start = names.len();
                names.push_str(&Clean::new(&path));
                start..names.len()
            };
            files.push(File {
                path: raw,
                letters: letters(&names[display.clone()]),
                display,
            });
        }
        let shortest: Vec<_> = shortest
            .into_sorted_vec()
            .into_iter()
            .map(|(_, _, id)| id)
            .collect();
        let mut index = Box::new(Self {
            names,
            files,
            shortest,
            candidates: Vec::new(),
            query: String::new(),
            found: Vec::new(),
            truncated,
        });
        index.show_shortest();
        index
    }

    fn found(&self, id: usize, matched: Vec<usize>) -> Found {
        let path = self.names[self.files[id].path.clone()].to_owned();
        let display = Clean::new(&path);
        Found {
            path,
            matched,
            display,
        }
    }

    fn show_shortest(&mut self) {
        self.found = self
            .shortest
            .iter()
            .map(|&id| self.found(id, Vec::new()))
            .collect();
    }

    pub(super) fn search(&mut self, mut latest: watch::Receiver<String>) {
        while latest.has_changed().is_ok() {
            let query = latest.borrow_and_update().clone();
            if self.rank(query, || !matches!(latest.has_changed(), Ok(false))) {
                return;
            }
        }
    }

    fn rank(&mut self, query: String, cancelled: impl Fn() -> bool) -> bool {
        if query.is_empty() {
            self.query.clear();
            self.show_shortest();
            return true;
        }
        let mut scorer = Scorer::new(&query);
        let mut best = BinaryHeap::with_capacity(SHOWN);
        let letters = letters(&query);
        if self.query.is_empty() || !query.starts_with(&self.query) {
            self.candidates.clear();
            self.candidates.extend(0..self.files.len());
        }
        let mut keep = 0;
        for i in 0..self.candidates.len() {
            if i % 256 == 0 && cancelled() {
                self.query.clear();
                return false;
            }
            let id = self.candidates[i];
            let file = &self.files[id];
            if file.letters & letters != letters || file.display.len() < query.len() {
                continue;
            }
            if let Some(score) = scorer.score(&self.names[file.display.clone()]) {
                self.candidates[keep] = id;
                keep += 1;
                consider(&mut best, (Reverse(score), file.path.len(), id));
            }
        }
        self.candidates.truncate(keep);
        self.found = best
            .into_sorted_vec()
            .into_iter()
            .map(|(_, _, id)| {
                let display = &self.names[self.files[id].display.clone()];
                let matched = scorer.indices(display);
                self.found(id, matched)
            })
            .collect();
        self.query = query;
        true
    }
}
