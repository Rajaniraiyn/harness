//! Workspace file lookup for `@`-mentions.
//!
//! Files come straight from git's own index (`.git/index`, versions 2–4): no
//! process, no directory walk, no watcher. A workspace without a git index has
//! no candidates. Folders are derived from the file paths, so `src/` is a
//! candidate next to `src/main.rs`.
//!
//! ```no_run
//! let mut files = find::Files::open(std::path::Path::new(".")).expect("a git work tree");
//! files.search("mainrs", 20);
//! for path in files.hits() {
//!     println!("{path}");
//! }
//! ```

mod git;
mod score;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// How long a finished query's results are reused (typing back over it).
const RECENT_FOR: Duration = Duration::from_secs(5);
/// Finished queries kept for reuse.
const RECENT_MAX: usize = 32;

/// A finished query's results: `(query, limit, results, when)`.
type Recent = (String, usize, Vec<(i32, u32)>, Instant);

/// One candidate: a byte range of [`Files::paths`].
#[derive(Clone, Copy, Debug)]
struct Entry {
    start: u32,
    len: u16,
    /// Offset of the last segment (the folder name for folders).
    base: u16,
    /// Characters present, for the subset prefilter.
    mask: u32,
}

/// File and folder candidates of one work tree, plus the last search's results.
#[derive(Debug)]
pub struct Files {
    index: PathBuf,
    /// Index file length and mtime when loaded: reload when either changes.
    stamp: (u64, Option<SystemTime>),
    /// Work-tree-relative path of the directory the paths are relative to (`a/b/`).
    prefix: String,
    sha_len: usize,
    paths: String,
    entries: Vec<Entry>,
    /// The last query and every entry it matched, so a longer query only
    /// rescans those.
    last: String,
    matched: Vec<u32>,
    top: Vec<(i32, u32)>,
    /// Recent finished queries, newest last.
    recent: Vec<Recent>,
}

impl Files {
    /// Candidates for the work tree containing `dir`, relative to `dir`.
    /// `None` outside a git work tree or when its index cannot be read.
    pub fn open(dir: &Path) -> Option<Self> {
        let repo = git::discover(dir)?;
        let mut files = Self {
            index: repo.index,
            stamp: (0, None),
            prefix: repo.prefix,
            sha_len: repo.sha_len,
            paths: String::new(),
            entries: Vec::new(),
            last: String::new(),
            matched: Vec::new(),
            top: Vec::new(),
            recent: Vec::new(),
        };
        files.load()?;
        Some(files)
    }

    /// Reload if git rewrote its index since the last load. Cheap (one `stat`):
    /// call it when a new mention starts, not per keystroke.
    pub fn refresh(&mut self) {
        let meta = std::fs::metadata(&self.index).ok();
        let stamp = meta.map_or((0, None), |m| (m.len(), m.modified().ok()));
        if stamp != self.stamp {
            // A failed reload keeps the previous listing.
            let _ = self.load();
        }
    }

    fn load(&mut self) -> Option<()> {
        let data = std::fs::read(&self.index).ok()?;
        let meta = std::fs::metadata(&self.index).ok();
        self.stamp = meta.map_or((0, None), |m| (m.len(), m.modified().ok()));
        self.paths.clear();
        self.entries.clear();
        git::read_index(&data, self.sha_len, &self.prefix, &mut self.paths)?;
        self.index_entries();
        self.last.clear();
        self.matched.clear();
        self.recent.clear();
        Some(())
    }

    /// Entries for the `\0`-separated sorted paths in `self.paths`: each file,
    /// then every folder the first time a path enters it. Sorted paths that
    /// share a prefix are contiguous, so comparing with the previous path finds
    /// each folder once.
    fn index_entries(&mut self) {
        let mut prev = "";
        let mut start = 0usize;
        for path in self.paths.split('\0') {
            if path.is_empty() || path.len() > usize::from(u16::MAX) {
                start += path.len() + 1;
                continue;
            }
            for (i, _) in path.match_indices('/') {
                let dir = &path[..=i];
                if !prev.starts_with(dir) {
                    self.entries.push(entry(start, dir));
                }
            }
            self.entries.push(entry(start, path));
            prev = path;
            start += path.len() + 1;
        }
    }

    /// Number of candidates (files and folders).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// No candidates.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Rank candidates for `query` and keep the best `limit` for [`Files::hits`].
    /// Matching is fuzzy (an in-order subsequence), case-insensitive unless the
    /// query has an uppercase letter, and prefers matches in the last segment.
    /// An empty query lists the top-level entries in index order.
    pub fn search(&mut self, query: &str, limit: usize) {
        let mut top = std::mem::take(&mut self.top);
        top.clear();
        if query.is_empty() {
            let shallow = (0..self.entries.len() as u32).filter(|&i| {
                let p = self.path_of(self.entries[i as usize]);
                !p.trim_end_matches('/').contains('/')
            });
            top.extend(shallow.take(limit).map(|i| (0, i)));
            self.top = top;
            return;
        }
        self.top = top;
        let now = Instant::now();
        self.recent.retain(|r| now.duration_since(r.3) < RECENT_FOR);
        if let Some(r) = self.recent.iter().find(|r| r.0 == query && r.1 == limit) {
            self.top.extend_from_slice(&r.2);
            return;
        }
        let q = score::Query::new(query);
        // Narrow the previous matches when the query only grew.
        let narrow = !self.last.is_empty() && query.starts_with(self.last.as_str());
        let mut matched = std::mem::take(&mut self.matched);
        let mut next = Vec::with_capacity(if narrow { matched.len() } else { 0 });
        let mut consider = |id: u32, e: Entry, files: &mut Self| {
            let Some(s) = q.score(files.path_of(e), usize::from(e.base), e.mask) else {
                return;
            };
            next.push(id);
            files.keep(s, id, limit);
        };
        if narrow {
            for &id in &matched {
                consider(id, self.entries[id as usize], self);
            }
        } else {
            for id in 0..self.entries.len() as u32 {
                consider(id, self.entries[id as usize], self);
            }
        }
        matched.clear();
        self.matched = next;
        self.last.clear();
        self.last.push_str(query);
        if self.recent.len() == RECENT_MAX {
            self.recent.remove(0);
        }
        self.recent
            .push((query.to_owned(), limit, self.top.clone(), now));
    }

    /// Insert into the best-first `top` list of at most `limit`. Ties go to the
    /// shorter path, then index order.
    fn keep(&mut self, score: i32, id: u32, limit: usize) {
        let key = |&(s, i): &(i32, u32)| (std::cmp::Reverse(s), self.entries[i as usize].len, i);
        let new = (score, id);
        let at = self.top.partition_point(|t| key(t) < key(&new));
        if at < limit {
            if self.top.len() == limit {
                self.top.pop();
            }
            self.top.insert(at, new);
        }
    }

    /// Paths of the last [`Files::search`], best first. Folders end with `/`.
    pub fn hits(&self) -> impl Iterator<Item = &str> {
        self.top
            .iter()
            .map(|&(_, id)| self.path_of(self.entries[id as usize]))
    }

    fn path_of(&self, e: Entry) -> &str {
        let start = e.start as usize;
        &self.paths[start..start + usize::from(e.len)]
    }
}

fn entry(start: usize, path: &str) -> Entry {
    let trimmed = path.strip_suffix('/').unwrap_or(path);
    let base = trimmed.rfind('/').map_or(0, |i| i + 1);
    Entry {
        start: start as u32,
        len: path.len() as u16,
        base: base as u16,
        mask: score::mask(path.as_bytes()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(paths: &[&str]) -> Files {
        let mut f = Files {
            index: PathBuf::new(),
            stamp: (0, None),
            prefix: String::new(),
            sha_len: 20,
            paths: paths.join("\0"),
            entries: Vec::new(),
            last: String::new(),
            matched: Vec::new(),
            top: Vec::new(),
            recent: Vec::new(),
        };
        f.index_entries();
        f
    }

    fn search(f: &mut Files, q: &str) -> Vec<String> {
        f.search(q, 5);
        f.hits().map(str::to_owned).collect()
    }

    #[test]
    fn folders_are_derived_once() {
        let f = files(&["a-b/x", "a/b/c.rs", "a/b/d.rs", "a/e.rs", "z.rs"]);
        let all: Vec<&str> = f.entries.iter().map(|e| f.path_of(*e)).collect();
        assert_eq!(
            all,
            [
                "a-b/", "a-b/x", "a/", "a/b/", "a/b/c.rs", "a/b/d.rs", "a/e.rs", "z.rs"
            ],
            "each folder once, before its first file"
        );
    }

    #[test]
    fn ranking_prefers_names_and_boundaries() {
        let mut f = files(&[
            "crates/input/src/main_view.rs",
            "src/main.rs",
            "src/mainframe/x.rs",
            "docs/domain.md",
        ]);
        let hits = search(&mut f, "main");
        assert_eq!(hits[0], "src/main.rs", "{hits:?}");
        assert_eq!(
            hits[1], "src/mainframe/",
            "segment-start match next: {hits:?}"
        );
        let hits = search(&mut f, "srcmain");
        assert_eq!(hits[0], "src/main.rs", "{hits:?}");
        // Folders take part: `src/` for a folder-ish query.
        let hits = search(&mut f, "src/");
        assert_eq!(hits[0], "src/", "{hits:?}");
    }

    #[test]
    fn narrowing_matches_a_fresh_search() {
        let mut f = files(&["alpha/beta.rs", "alpha/gamma.rs", "beta.rs", "b/e/t/a"]);
        let grown: Vec<_> = ["b", "be", "bet", "beta"]
            .iter()
            .map(|q| search(&mut f, q))
            .collect();
        let mut fresh = files(&["alpha/beta.rs", "alpha/gamma.rs", "beta.rs", "b/e/t/a"]);
        assert_eq!(
            grown[3],
            search(&mut fresh, "beta"),
            "same result either way"
        );
        // Shrinking the query rescans everything.
        assert_eq!(search(&mut f, "g"), search(&mut fresh, "g"));
        // Typing back to an earlier query reuses its results.
        assert_eq!(search(&mut f, "be"), grown[1]);
        assert!(f.recent.iter().any(|r| r.0 == "be"), "cached");
    }

    #[test]
    fn smart_case_and_empty_query() {
        let mut f = files(&["README.md", "src/readme.rs"]);
        assert_eq!(
            search(&mut f, "README"),
            ["README.md"],
            "uppercase is exact"
        );
        assert_eq!(search(&mut f, "readme").len(), 2, "lowercase folds");
        assert_eq!(search(&mut f, ""), ["README.md", "src/"], "top level only");
    }
}
