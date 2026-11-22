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
//! the previous matches, and the last 32 queries' results are reused for 5
//! seconds (typing back over them).
//!
//! ```no_run
//! let mut files = find::Files::open(std::path::Path::new(".")).expect("a git work tree");
//! for path in files.search("mainrs", 20).paths() {
//!     println!("{path}");
//! }
//! ```
//!
//! Reading the index is blocking file I/O. An interactive caller loads it
//! off its UI thread ([`Index::load`]), checks [`Files::is_stale`] (one
//! `stat`) when a mention starts, and swaps a reloaded listing in with
//! [`Files::update`].

mod git;
mod score;

/// Entry points for the fuzz targets (`fuzz/`, built by cargo-fuzz).
#[cfg(fuzzing)]
#[doc(hidden)]
pub mod fuzz {
    use super::{Files, Index, git};

    /// Parse `data` as a git index (SHA-1 and SHA-256 layouts); a listing
    /// it accepts must index and search without panicking.
    pub fn index(data: &[u8]) {
        for sha_len in [20, 32] {
            let mut paths = String::new();
            if git::read_index(data, sha_len, "", &mut paths).is_none() {
                continue;
            }
            let repo = git::Repo {
                index: std::path::PathBuf::new(),
                prefix: String::new(),
                sha_len,
            };
            let mut files = Files::empty(Index(repo));
            files.paths = paths;
            files.index_entries();
            for query in ["", "a", "src/", "é", "ab/c"] {
                for hit in files.search(query, 8).marked() {
                    std::hint::black_box(hit);
                }
            }
        }
    }
}

use std::path::Path;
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
/// Character-class masks live in the parallel [`Files::masks`] array so full
/// scans stream 4 bytes/entry (and 4-wide NEON on aarch64) instead of 12.
#[derive(Clone, Copy, Debug)]
struct Entry {
    start: u32,
    len: u16,
    /// Offset of the last segment (the folder name for folders).
    base: u16,
}

/// A work tree's git index: where [`Files`] are read from. Cheap to clone
/// and `Send`, to load on another thread.
#[derive(Clone, Debug)]
pub struct Index(git::Repo);

impl Index {
    /// The index of the work tree containing `dir`, listing paths relative
    /// to `dir`. `None` outside a git work tree.
    pub fn discover(dir: &Path) -> Option<Self> {
        git::discover(dir).map(Self)
    }

    /// Read the listing: blocking I/O over the whole index. `None` when it
    /// cannot be read or is malformed.
    pub fn load(&self) -> Option<Files> {
        let mut files = Files::empty(self.clone());
        files.load()?;
        Some(files)
    }
}

/// File and folder candidates of one work tree, plus the last search's results.
#[derive(Debug)]
pub struct Files {
    index: Index,
    /// Index file length and mtime when loaded: stale when either changes.
    stamp: Stamp,
    paths: String,
    entries: Vec<Entry>,
    /// Parallel subset-prefilter masks (`masks.len() == entries.len()`).
    masks: Vec<u32>,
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
        Index::discover(dir)?.load()
    }

    fn empty(index: Index) -> Self {
        Self {
            index,
            stamp: (0, None),
            paths: String::new(),
            entries: Vec::new(),
            masks: Vec::new(),
            last: String::new(),
            matched: Vec::new(),
            top: Vec::new(),
            recent: Vec::new(),
            scratch: score::Scratch::default(),
            boosted: Vec::new(),
            boost_ids: Vec::new(),
        }
    }

    /// The index this listing was read from.
    pub fn index(&self) -> &Index {
        &self.index
    }

    /// Git rewrote its index since this listing was read (one `stat`: call
    /// it when a mention starts, not per keystroke). Load it again with
    /// [`Index::load`] and swap the result in with [`update`](Self::update).
    pub fn is_stale(&self) -> bool {
        std::fs::metadata(&self.index.0.index)
            .ok()
            .as_ref()
            .map(stamp)
            != Some(self.stamp)
    }

    /// Take over `newer`, a later load of the same index, keeping the paths
    /// this session boosted.
    pub fn update(&mut self, newer: Files) {
        let boosted = std::mem::take(&mut self.boosted);
        *self = newer;
        self.boosted = boosted;
        self.boost_ids = self.boosted.iter().filter_map(|p| self.id_of(p)).collect();
    }

    /// Read the index into this (empty) listing.
    fn load(&mut self) -> Option<()> {
        use std::io::Read;
        // Size, stamp and bytes all from one open file: git replaces the
        // index by rename, so a path lookup may see another one.
        let file = std::fs::File::open(&self.index.0.index).ok()?;
        let meta = file.metadata().ok()?;
        if meta.len() > MAX_INDEX {
            return None;
        }
        // Exactly the size checked: git never grows an index in place, and a
        // writer that does cannot make this read more.
        let mut data = vec![0; meta.len() as usize];
        (&file).read_exact(&mut data).ok()?;
        let mut paths = String::with_capacity(data.len() / 2);
        let repo = &self.index.0;
        git::read_index(&data, repo.sha_len, &repo.prefix, &mut paths)?;
        drop(data);
        self.stamp = stamp(&meta);
        self.paths = paths;
        self.entries.clear();
        self.masks.clear();
        self.index_entries();
        // Exact sizes: a listing lives for the session, and the paths were
        // reserved for half the index (2.4 MB of slack on a 93k-file index).
        self.paths.shrink_to_fit();
        self.entries.shrink_to_fit();
        self.masks.shrink_to_fit();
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
                    self.masks.push(score::mask(dir.as_bytes()));
                }
            }
            self.entries.push(entry(start, path));
            self.masks.push(score::mask(path.as_bytes()));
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

    /// The best `limit` candidates for `query`, best first.
    /// Matching is fuzzy (an in-order subsequence), case-insensitive unless the
    /// query has an uppercase letter, and prefers matches in the last segment.
    /// An empty query lists the top-level entries in index order.
    pub fn search<'f, 'q>(&'f mut self, query: &'q str, limit: usize) -> Hits<'f, 'q> {
        self.rank(query, limit);
        Hits { files: self, query }
    }

    fn rank(&mut self, query: &str, limit: usize) {
        self.top.clear();
        if query.is_empty() {
            // Top level: the last segment starts the path.
            let shallow = (0..).zip(&self.entries).filter(|(_, e)| e.base == 0);
            self.top.extend(shallow.take(limit).map(|(i, _)| (0, i)));
            return;
        }
        let now = Instant::now();
        self.recent.retain(|r| now.duration_since(r.3) < RECENT_FOR);
        if let Some(r) = self.recent.iter().find(|r| r.0 == query && r.1 == limit) {
            self.top.extend_from_slice(&r.2);
            return;
        }
        // Screen every candidate cheaply (narrowing the previous matches when
        // the query only grew), then rescore the best few exactly. A query that
        // ends in `/` (Tab into a folder) only considers that folder and its
        // descendants, so the list is a directory browse rather than a fresh
        // fuzzy over the whole tree.
        let under = query.ends_with('/').then_some(query);
        let screen = score::Query::screen(query);
        // Narrow only when the previous matches are a superset: a grown query
        // matches a subset of the fuzzy hits, but leaves the folder the last
        // one browsed (`src/` → `src/m`) unless it still ends in `/`.
        let narrow = !self.last.is_empty()
            && query.starts_with(self.last.as_str())
            && (under.is_some() || !self.last.ends_with('/'));
        let matched = std::mem::take(&mut self.matched);
        let mut next = Vec::with_capacity(if narrow { matched.len() } else { 0 });
        let mut pool = Vec::new();
        let wide = limit.saturating_mul(RESCORE_PER_HIT);
        let mut scratch = std::mem::take(&mut self.scratch);
        let mut visit = |id: u32| {
            let e = self.entries[id as usize];
            let mask = self.masks[id as usize];
            let path = self.path_of(e);
            if let Some(pre) = under
                && path != pre
                && !path.starts_with(pre)
            {
                return;
            }
            if let Some(s) = screen.score(path, usize::from(e.base), mask, &mut scratch, None) {
                next.push(id);
                keep(&mut pool, &self.entries, s, id, wide);
            }
        };
        if narrow {
            matched.iter().copied().for_each(&mut visit);
        } else {
            for_each_mask_match(&self.masks, screen.mask(), &mut visit);
        }
        let q = score::Query::new(query);
        for &(_, id) in &pool {
            let e = self.entries[id as usize];
            let mask = self.masks[id as usize];
            let path = self.path_of(e);
            let Some(mut s) = q.score(path, usize::from(e.base), mask, &mut scratch, None) else {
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

    fn path_of(&self, e: Entry) -> &str {
        e.path(&self.paths)
    }
}

/// The results of one [`Files::search`], best first; folders end with `/`.
#[derive(Debug)]
pub struct Hits<'f, 'q> {
    files: &'f mut Files,
    query: &'q str,
}

impl<'f> Hits<'f, '_> {
    /// The paths.
    pub fn paths(self) -> impl Iterator<Item = &'f str> {
        let files: &'f Files = self.files;
        files
            .top
            .iter()
            .map(|&(_, id)| files.path_of(files.entries[id as usize]))
    }

    /// The paths, each with the byte offsets of the characters the query
    /// matched, for highlighting.
    pub fn marked(self) -> impl Iterator<Item = (&'f str, Vec<usize>)> {
        let q = score::Query::new(self.query);
        let Files {
            top,
            entries,
            masks,
            paths,
            scratch,
            ..
        } = self.files;
        let (entries, masks, paths) = (&*entries, &*masks, paths.as_str());
        top.iter().map(move |&(_, id)| {
            let e = entries[id as usize];
            let mask = masks[id as usize];
            let path = e.path(paths);
            let mut pos = Vec::new();
            if q.score(path, usize::from(e.base), mask, scratch, Some(&mut pos))
                .is_none()
            {
                pos.clear();
            }
            (path, pos)
        })
    }
}

impl Entry {
    fn path(self, paths: &str) -> &str {
        let start = self.start as usize;
        &paths[start..start + usize::from(self.len)]
    }
}

/// What a reload is keyed on: the index file's size and mtime.
type Stamp = (u64, Option<SystemTime>);

fn stamp(meta: &std::fs::Metadata) -> Stamp {
    (meta.len(), meta.modified().ok())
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
    }
}

/// Invoke `visit(id)` for every index where `qmask & !masks[id] == 0`.
/// On aarch64 NEON, tests 4 masks at once (`vbicq_u32` + `vminvq_u32`) so
/// non-matching quads never touch `entries` or `paths`. (SSE2 the same way
/// on `x86_64` measured 4% slower on a broad first keystroke over 117k
/// entries, where nearly every quad has a match.)
///
/// Intrinsics, not a portable chunked loop: this crate builds at opt-level
/// `"s"`, where LLVM's loop and SLP vectorizers are off, so an
/// `as_chunks::<4 | 8>()` any-match stays scalar on both arches (checked in
/// the aarch64 asm) and measured 10–50% slower than the plain loop on `x86_64`
/// (100k masks: 22–236 µs plain, 30–262 µs chunked).
#[inline]
fn for_each_mask_match(masks: &[u32], qmask: u32, visit: &mut impl FnMut(u32)) {
    #[cfg(all(not(any(kani, miri)), target_arch = "aarch64", target_feature = "neon"))]
    {
        use std::arch::aarch64::{vbicq_u32, vdupq_n_u32, vld1q_u32, vminvq_u32};
        // SAFETY: `neon` target feature is enabled by cfg above.
        let q = unsafe { vdupq_n_u32(qmask) };
        let (chunks, tail) = masks.as_chunks::<4>();
        for (chunk_idx, chunk) in chunks.iter().enumerate() {
            // SAFETY: `chunk` is `&[u32; 4]` (4 readable elements) and `neon` is enabled.
            let m = unsafe { vld1q_u32(chunk.as_ptr()) };
            // SAFETY: `neon` target feature is enabled.
            let miss = unsafe { vbicq_u32(q, m) };
            // SAFETY: `neon` target feature is enabled; min == 0 iff at least one lane matched.
            if unsafe { vminvq_u32(miss) } == 0 {
                let base = chunk_idx * 4;
                for (lane, &mask) in chunk.iter().enumerate() {
                    if qmask & !mask == 0 {
                        visit((base + lane) as u32);
                    }
                }
            }
        }
        let tail_start = chunks.len() * 4;
        for (off, &mask) in tail.iter().enumerate() {
            if qmask & !mask == 0 {
                visit((tail_start + off) as u32);
            }
        }
    }

    #[cfg(not(all(not(any(kani, miri)), target_arch = "aarch64", target_feature = "neon")))]
    for (i, &m) in masks.iter().enumerate() {
        if qmask & !m == 0 {
            visit(i as u32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn index(path: PathBuf) -> Index {
        Index(git::Repo {
            index: path,
            prefix: String::new(),
            sha_len: 20,
        })
    }

    fn files(paths: &[&str]) -> Files {
        let mut f = Files::empty(index(PathBuf::new()));
        f.paths = paths.join("\0");
        f.index_entries();
        f
    }

    fn search(f: &mut Files, q: &str) -> Vec<String> {
        f.search(q, 5).paths().map(str::to_owned).collect()
    }

    /// The scan (4-wide on NEON) visits exactly the ids the scalar test accepts, in
    /// order, for every length (full quads and a tail).
    #[test]
    fn mask_scan_matches_the_scalar_test() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u32
        };
        for len in 0..40 {
            let masks: Vec<u32> = (0..len).map(|_| next() | next()).collect();
            for _ in 0..8 {
                let q = next() & next() & next();
                let mut visited = Vec::new();
                for_each_mask_match(&masks, q, &mut |id| visited.push(id));
                let want: Vec<u32> = (0..)
                    .zip(&masks)
                    .filter(|&(_, &m)| q & !m == 0)
                    .map(|(i, _)| i)
                    .collect();
                assert_eq!(visited, want, "len {len}, query {q:#x}");
            }
        }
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
        // Leaving a browsed folder searches the whole tree again; descending
        // further narrows.
        let tree = ["src/lib.rs", "crates/input/src/main_view.rs", "src/x/y.rs"];
        let mut typed = files(&tree);
        for q in ["s", "src", "src/", "src/m", "src/", "src/x/", "src/x/y"] {
            assert_eq!(
                search(&mut typed, q),
                search(&mut files(&tree), q),
                "typing {q}"
            );
        }
        // Typing back to an earlier query reuses its results.
        assert_eq!(search(&mut f, "be"), grown[1]);
        assert!(f.recent.iter().any(|r| r.0 == "be"), "cached");
    }

    #[test]
    fn stale_listings_reload_and_keep_boosts() {
        let dir = std::env::temp_dir().join(format!("find-refresh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("index");
        std::fs::write(&path, git::test_index(&["a.rs", "z.rs"])).expect("write");
        let mut f = index(path.clone()).load().expect("valid");
        assert!(!f.is_stale(), "just read");
        assert_eq!(f.iter().collect::<Vec<_>>(), ["a.rs", "z.rs"]);
        f.boost("z.rs");
        // Malformed (no checksum): stale, but nothing to swap in.
        std::fs::write(&path, b"DIRC\0\0\0\x02\0\0\0\0").expect("write");
        assert!(f.is_stale(), "rewritten");
        assert!(f.index().load().is_none(), "malformed");
        std::fs::write(&path, git::test_index(&["a.rs", "b/c.rs", "z.rs"])).expect("write");
        let newer = f.index().load().expect("valid");
        f.update(newer);
        assert!(!f.is_stale(), "up to date");
        assert_eq!(
            f.iter().collect::<Vec<_>>(),
            ["a.rs", "b/", "b/c.rs", "z.rs"],
            "reloaded"
        );
        assert_eq!(search(&mut f, "rs")[0], "z.rs", "the boost carried over");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn boost_and_marks() {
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
        let marked: Vec<_> = f.search("nmd", 1).marked().collect();
        assert_eq!(marked, [("c/notes.md", vec![2, 8, 9])], "byte offsets");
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

    #[test]
    fn trailing_slash_browses_that_folder() {
        let mut f = files(&[
            "src/lib.rs",
            "src/main.rs",
            "crates/input/src/paint.rs",
            "docs/src.md",
        ]);
        let hits = search(&mut f, "src/");
        assert!(
            hits.iter().all(|p| p == "src/" || p.starts_with("src/")),
            "only the folder and its descendants: {hits:?}"
        );
        assert!(
            !hits
                .iter()
                .any(|p| p.starts_with("crates/") || p == "docs/src.md"),
            "no fuzzy hits outside the folder: {hits:?}"
        );
        assert_eq!(hits[0], "src/", "folder itself ranks first: {hits:?}");
    }
}
