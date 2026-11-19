//! Workspace file lookup for `@`-mentions.
//!
//! Files come straight from git's own index (`.git/index`, versions 2–4): no
//! process, no directory walk, no watcher. A workspace without a git index has
//! no candidates. Folders are derived from the file paths, so `src/` is a
//! candidate next to `src/main.rs`.
//!
//! Memory is one string of paths plus 12 bytes per candidate. A search scans
//! candidates once (a character-class prefilter, then a SIMD subsequence check,
//! then a bounded optimal-placement score); a query that only grew rescans just
//! the previous matches, and recent results are reused for a few seconds.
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
/// Largest index read (git's own indexes stay far below this).
const MAX_INDEX: u64 = 256 << 20;
/// Paths boosted at once (the most recently used win).
const BOOST_MAX: usize = 32;
/// Score added to boosted paths.
const BONUS_BOOST: i32 = 48;
/// Screened candidates rescored precisely, per result asked for.
const RESCORE_PER_HIT: usize = 8;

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
    scratch: score::Scratch,
    /// Paths used this session (newest last) and their entry ids (a few, so a
    /// linear scan of the rescored pool is cheapest).
    boosted: Vec<String>,
    boost_ids: Vec<u32>,
}

impl Files {
    /// Candidates for the work tree containing `dir`, relative to `dir`.
    /// `None` outside a git work tree or when its index cannot be read.
    pub fn open(dir: &Path) -> Option<Self> {
        let repo = git::discover(dir)?;
        let mut files = Self::empty(repo.index, repo.prefix, repo.sha_len);
        files.load()?;
        Some(files)
    }

    fn empty(index: PathBuf, prefix: String, sha_len: usize) -> Self {
        Self {
            index,
            stamp: (0, None),
            prefix,
            sha_len,
            paths: String::new(),
            entries: Vec::new(),
            last: String::new(),
            matched: Vec::new(),
            top: Vec::new(),
            recent: Vec::new(),
            scratch: score::Scratch::default(),
            boosted: Vec::new(),
            boost_ids: Vec::new(),
        }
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

    /// Read the index; on failure the previous listing stays.
    fn load(&mut self) -> Option<()> {
        let meta = std::fs::metadata(&self.index).ok();
        if meta.as_ref().is_some_and(|m| m.len() > MAX_INDEX) {
            return None;
        }
        let data = std::fs::read(&self.index).ok()?;
        let mut paths = String::with_capacity(data.len() / 2);
        git::read_index(&data, self.sha_len, &self.prefix, &mut paths)?;
        drop(data);
        self.stamp = meta.map_or((0, None), |m| (m.len(), m.modified().ok()));
        self.paths = paths;
        self.entries.clear();
        self.index_entries();
        self.last.clear();
        self.matched.clear();
        self.recent.clear();
        self.boost_ids = self.boosted.iter().filter_map(|p| self.id_of(p)).collect();
        Some(())
    }

    /// Entry id of `path` (entries are in byte order of their paths).
    fn id_of(&self, path: &str) -> Option<u32> {
        let i = self
            .entries
            .binary_search_by(|e| self.path_of(*e).cmp(path))
            .ok()?;
        Some(i as u32)
    }

    /// Rank `path` higher from now on (e.g. it was just mentioned). Keeps the
    /// latest few; unknown paths are ignored.
    pub fn boost(&mut self, path: &str) {
        if self.id_of(path).is_none() {
            return;
        }
        self.boosted.retain(|p| p != path);
        if self.boosted.len() == BOOST_MAX {
            self.boosted.remove(0);
        }
        self.boosted.push(path.to_owned());
        self.boost_ids = self.boosted.iter().filter_map(|p| self.id_of(p)).collect();
        // Rankings changed: cached results are stale.
        self.recent.clear();
    }

    /// Byte offsets in `path` of the characters `query` matches, for
    /// highlighting a hit. Empty when it does not match.
    pub fn positions(&mut self, query: &str, path: &str, out: &mut Vec<usize>) {
        out.clear();
        let base = path.trim_end_matches('/').rfind('/').map_or(0, |i| i + 1);
        let q = score::Query::new(query);
        let mask = score::mask(path.as_bytes());
        if q.score(path, base, mask, &mut self.scratch, Some(out))
            .is_none()
        {
            out.clear();
        }
    }

    /// Entries for the `\0`-separated sorted paths in `self.paths`: each file,
    /// then every folder the first time a path enters it. Sorted paths that
    /// share a prefix are contiguous, so comparing with the previous path finds
    /// each folder once.
    fn index_entries(&mut self) {
        let mut prev = "";
        let with_starts = self.paths.split('\0').scan(0, |start, path| {
            let at = *start;
            *start += path.len() + 1;
            Some((at, path))
        });
        for (start, path) in with_starts {
            if path.is_empty() || path.len() > usize::from(u16::MAX) {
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
        }
    }

    /// Every candidate in path order; folders end with `/`.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|e| self.path_of(*e))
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
            let shallow = (0..)
                .zip(&self.entries)
                .filter(|&(_, &e)| !self.path_of(e).trim_end_matches('/').contains('/'));
            top.extend(shallow.take(limit).map(|(i, _)| (0, i)));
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
        // Screen every candidate cheaply (narrowing the previous matches when
        // the query only grew), then rescore the best few exactly.
        let screen = score::Query::screen(query);
        let narrow = !self.last.is_empty() && query.starts_with(self.last.as_str());
        let matched = std::mem::take(&mut self.matched);
        let mut next = Vec::with_capacity(if narrow { matched.len() } else { 0 });
        let mut pool = Vec::new();
        let wide = limit.saturating_mul(RESCORE_PER_HIT);
        let mut scratch = std::mem::take(&mut self.scratch);
        let visit = |id: u32| {
            let e = self.entries[id as usize];
            let path = self.path_of(e);
            if let Some(s) = screen.score(path, usize::from(e.base), e.mask, &mut scratch, None) {
                next.push(id);
                keep(&mut pool, &self.entries, s, id, wide);
            }
        };
        if narrow {
            matched.iter().copied().for_each(visit);
        } else {
            (0..self.entries.len() as u32).for_each(visit);
        }
        let q = score::Query::new(query);
        for &(_, id) in &pool {
            let e = self.entries[id as usize];
            let path = self.path_of(e);
            let Some(mut s) = q.score(path, usize::from(e.base), e.mask, &mut scratch, None) else {
                continue;
            };
            if self.boost_ids.contains(&id) {
                s += BONUS_BOOST;
            }
            keep(&mut self.top, &self.entries, s, id, limit);
        }
        self.scratch = scratch;
        self.matched = next;
        self.last.clear();
        self.last.push_str(query);
        if self.recent.len() == RECENT_MAX {
            self.recent.remove(0);
        }
        self.recent
            .push((query.to_owned(), limit, self.top.clone(), now));
    }

    /// Paths of the last [`Files::search`], best first. Folders end with `/`.
    pub fn hits(&self) -> impl Iterator<Item = &str> {
        self.top
            .iter()
            .map(|&(_, id)| self.path_of(self.entries[id as usize]))
    }

    /// [`Files::hits`], each with the byte offsets of the characters `query`
    /// (the query searched) matches, as [`Files::positions`] gives them.
    pub fn marked_hits<'a>(
        &'a mut self,
        query: &str,
    ) -> impl Iterator<Item = (&'a str, Vec<usize>)> {
        let q = score::Query::new(query);
        let Self {
            top,
            entries,
            paths,
            scratch,
            ..
        } = self;
        let (entries, paths) = (&*entries, paths.as_str());
        top.iter().map(move |&(_, id)| {
            let e = entries[id as usize];
            let path = e.path(paths);
            let mut pos = Vec::new();
            if q.score(path, usize::from(e.base), e.mask, scratch, Some(&mut pos))
                .is_none()
            {
                pos.clear();
            }
            (path, pos)
        })
    }

    fn path_of(&self, e: Entry) -> &str {
        e.path(&self.paths)
    }
}

impl Entry {
    fn path(self, paths: &str) -> &str {
        let start = self.start as usize;
        &paths[start..start + usize::from(self.len)]
    }
}

/// Insert into the best-first `top` list of at most `limit`. Ties go to the
/// shorter path, then index order.
fn keep(top: &mut Vec<(i32, u32)>, entries: &[Entry], score: i32, id: u32, limit: usize) {
    let key = |&(s, i): &(i32, u32)| (std::cmp::Reverse(s), entries[i as usize].len, i);
    let new = (score, id);
    let at = top.partition_point(|t| key(t) < key(&new));
    if at < limit {
        if top.len() == limit {
            top.pop();
        }
        top.insert(at, new);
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
        let mut f = Files::empty(PathBuf::new(), String::new(), 20);
        f.paths = paths.join("\0");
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
    fn boost_and_positions() {
        let mut f = files(&["a/notes.md", "b/notes.md", "c/notes.md"]);
        assert_eq!(
            search(&mut f, "notes")[0],
            "a/notes.md",
            "index order on ties"
        );
        f.boost("c/notes.md");
        assert_eq!(search(&mut f, "notes")[0], "c/notes.md", "boosted first");
        f.boost("missing.md");
        assert_eq!(f.boosted, ["c/notes.md"], "unknown paths ignored");
        let mut pos = Vec::new();
        f.positions("nmd", "c/notes.md", &mut pos);
        assert_eq!(pos, [2, 8, 9]);
        f.search("nmd", 1);
        let marked: Vec<_> = f.marked_hits("nmd").collect();
        assert_eq!(marked, [("c/notes.md", pos.clone())], "same as `positions`");
        f.positions("zz", "c/notes.md", &mut pos);
        assert_eq!(pos.len(), 0, "no match, no positions");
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
