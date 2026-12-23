//! Candidates (files and synthesized folders) and their ranking.

use alloc::borrow::ToOwned as _;
use alloc::string::String;
use alloc::vec::Vec;
use core::cmp::Reverse;
use core::iter::zip;

use crate::Hash;
use crate::index::{self, IndexError};
use crate::score::{self, Query, Scratch};

/// Finished queries kept for reuse (typing back over them).
const RECENT_MAX: usize = 32;
/// Paths boosted at once (the most recently used win).
const BOOST_MAX: usize = 32;
/// Score added to boosted paths.
pub const BONUS_BOOST: i32 = 48;
/// Screened candidates rescored precisely, per result asked for.
const RESCORE_PER_HIT: usize = 8;

/// Identifies a candidate of one listing: its position in path order.
pub type Id = u32;

/// One candidate: a byte range of [`Files::paths`]. Character-class masks
/// live in the parallel `masks` array, so full scans stream 4 bytes per
/// entry instead of 12.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    start: u32,
    len: u16,
    /// Offset of the last segment (the folder name for folders).
    base: u16,
}

// What `Entry` holds a path in; the listing as a whole is kept to `u32` when it
// is read (`index::read_index`).
const _: () = assert!(crate::MAX_PATH <= u16::MAX as usize, "a length fits");

impl Entry {
    fn new(start: usize, path: &str) -> Self {
        let trimmed = path.strip_suffix('/').unwrap_or(path);
        let base = trimmed.rfind('/').map_or(0, |i| i + 1);
        Self {
            start: start as u32,
            len: path.len() as u16,
            base: base as u16,
        }
    }

    fn path(self, paths: &str) -> &str {
        let start = self.start as usize;
        &paths[start..start + usize::from(self.len)]
    }
}

/// One search result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
    /// Candidate id (see [`Files::path`]).
    pub id: Id,
    /// The path; folders end with `/`.
    pub path: String,
    /// A folder (synthesized from the file paths under it).
    pub folder: bool,
    /// Ranking score (higher first; `0` for listings of an empty query).
    pub score: i32,
    /// Byte offsets in `path` where each matched query character starts,
    /// strictly increasing (empty for an empty query).
    pub positions: Vec<usize>,
}

/// A finished query's results.
#[derive(Clone, Debug)]
struct Recent {
    scope: String,
    query: String,
    limit: usize,
    top: Vec<(i32, Id)>,
}

/// File and folder candidates of one work tree, plus the state that makes
/// typing fast (the previous query's matches, recent results, boosts).
///
/// Memory: one string of `\0`-terminated paths plus 12 bytes per candidate.
/// Folder entries reuse the bytes of the first file path in them.
#[derive(Debug, Default)]
pub struct Files {
    paths: String,
    entries: Vec<Entry>,
    /// Subset-prefilter masks, parallel to `entries`.
    masks: Vec<u32>,
    /// The last `(scope, query)` and every entry it matched, so a longer
    /// query only rescans those.
    last_scope: String,
    last: String,
    matched: Vec<Id>,
    recent: Vec<Recent>,
    scratch: Scratch,
    /// Paths used this session (newest last) and their entry ids.
    boosted: Vec<String>,
    boost_ids: Vec<Id>,
}

impl Files {
    /// Candidates from the bytes of a `.git/index` (versions 2–4). Paths
    /// are listed relative to `prefix` (where the listing begins in the work tree);
    /// those outside it are left out.
    ///
    /// # Errors
    /// The index is malformed, too large, a split index, or uses an unknown
    /// required extension (see [`IndexError`]).
    pub fn parse(index: &[u8], hash: Hash, prefix: &str) -> Result<Self, IndexError> {
        let mut paths = String::with_capacity(index.len() / 2);
        index::read_index(index, hash, prefix, &mut paths)?;
        Ok(Self::from_listing(paths))
    }

    /// Candidates from file paths in any order (duplicates, empty paths and
    /// paths containing NUL are dropped). For tests and synthetic listings.
    pub fn from_paths<'a>(paths: impl IntoIterator<Item = &'a str>) -> Self {
        let mut v: Vec<&str> = paths
            .into_iter()
            .filter(|p| !p.is_empty() && !p.contains('\0'))
            .collect();
        v.sort_unstable();
        v.dedup();
        let mut listing = String::new();
        for p in v {
            if listing.len() + p.len() + 1 > u32::MAX as usize {
                break;
            }
            listing.push_str(p);
            listing.push('\0');
        }
        Self::from_listing(listing)
    }

    /// `paths`: sorted, `\0`-terminated (offsets fit `u32`).
    fn from_listing(paths: String) -> Self {
        let mut f = Self {
            paths,
            ..Self::default()
        };
        f.index_entries();
        f.paths.shrink_to_fit();
        f.entries.shrink_to_fit();
        f.masks.shrink_to_fit();
        f
    }

    /// Every folder the first time a path enters it, then the file. Paths
    /// that share a folder are contiguous (they are sorted), so each path
    /// goes on from the deepest folder it shares with the one before: only
    /// the rest of it is looked at, once.
    fn index_entries(&mut self) {
        // The folders the previous path is in: length and mask.
        let mut folders: Vec<(u16, u32)> = Vec::new();
        let mut prev = "";
        let mut next = 0;
        for path in self.paths.split_terminator('\0') {
            let start = next as u32;
            next += path.len() + 1;
            // A file path never ends in `/` (that name is its folder's).
            if path.is_empty() || path.len() > usize::from(u16::MAX) || path.ends_with('/') {
                continue;
            }
            let shared = zip(prev.bytes(), path.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            let kept = folders.partition_point(|&(len, _)| usize::from(len) <= shared);
            folders.truncate(kept);
            let (mut base, mut mask) = folders.last().copied().unwrap_or_default();
            for (i, b) in path.bytes().enumerate().skip(usize::from(base)) {
                mask |= score::class(b);
                if b == b'/' {
                    let len = i as u16 + 1;
                    self.entries.push(Entry { start, len, base });
                    self.masks.push(mask);
                    folders.push((len, mask));
                    base = len;
                }
            }
            let len = path.len() as u16;
            self.entries.push(Entry { start, len, base });
            self.masks.push(mask);
            prev = path;
        }
    }

    /// Take over `newer`, a later load of the same index, keeping the paths
    /// this session boosted.
    pub fn update(&mut self, newer: Files) {
        let boosted = core::mem::take(&mut self.boosted);
        *self = newer;
        self.boosted = boosted;
        self.boost_ids = self.boosted.iter().filter_map(|p| self.id_of(p)).collect();
    }

    /// Entry id of `path` (folders end with `/`).
    pub fn id_of(&self, path: &str) -> Option<Id> {
        let i = self
            .entries
            .binary_search_by(|e| e.path(&self.paths).cmp(path))
            .ok()?;
        Some(i as Id)
    }

    /// The path of candidate `id`, if it exists.
    pub fn path(&self, id: Id) -> Option<&str> {
        self.entries.get(id as usize).map(|e| e.path(&self.paths))
    }

    /// Rank `path` higher from now on (it was just mentioned). Keeps the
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

    /// Boosted paths, oldest first.
    pub fn boosted(&self) -> &[String] {
        &self.boosted
    }

    /// Every candidate in path order; folders end with `/`.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|e| e.path(&self.paths))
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
    ///
    /// Matching is fuzzy (an in-order subsequence), case-insensitive unless
    /// the query has an uppercase ASCII letter, and prefers matches in the
    /// last segment. An empty query lists the top-level entries in path
    /// order. A query ending in `/` browses: only that folder and what is
    /// under it are considered.
    pub fn search(&mut self, query: &str, limit: usize) -> Vec<Match> {
        self.search_in("", query, limit)
    }

    /// [`search`](Self::search) among the candidates strictly under the
    /// folder `scope` (ending in `/`; `""` is the whole tree), with `query`
    /// matched against the path relative to `scope`. An empty query lists the
    /// folder's direct children in path order. Paths and positions in the
    /// results are full paths. What a Tab-descend into a folder shows.
    pub fn search_in(&mut self, scope: &str, query: &str, limit: usize) -> Vec<Match> {
        let top = self.rank(scope, query, limit);
        self.matches(scope.len(), query, &top)
    }

    /// Candidate ids under `scope` (a contiguous run in path order).
    fn scope_range(&self, scope: &str) -> (usize, usize) {
        if scope.is_empty() {
            return (0, self.entries.len());
        }
        let p = |e: &Entry| e.path(&self.paths);
        let lo = self.entries.partition_point(|e| p(e) < scope);
        let hi = lo + self.entries[lo..].partition_point(|e| p(e).starts_with(scope));
        (lo, hi)
    }

    fn rank(&mut self, scope: &str, query: &str, limit: usize) -> Vec<(i32, Id)> {
        let (lo, hi) = self.scope_range(scope);
        let mut top = Vec::new();
        if query.is_empty() {
            // Top level (of the scope): the last segment starts there.
            for (id, e) in (lo..hi).zip(&self.entries[lo..hi]) {
                if top.len() == limit {
                    break;
                }
                if usize::from(e.base) == scope.len() && usize::from(e.len) > scope.len() {
                    top.push((0, id as Id));
                }
            }
            return top;
        }
        if let Some(r) = self
            .recent
            .iter()
            .find(|r| r.scope == scope && r.query == query && r.limit == limit)
        {
            return r.top.clone();
        }
        // Screen every candidate cheaply (narrowing the previous matches when
        // the query only grew), then rescore the best few exactly. A query
        // that ends in `/` only considers that folder and its descendants.
        let under = query.ends_with('/').then_some(query);
        let screen = Query::screen(query);
        // Narrow only when the previous matches are a superset: a grown query
        // matches a subset of the fuzzy hits, but leaves the folder the last
        // one browsed (`src/` → `src/m`) unless it still ends in `/`.
        let narrow = !self.last.is_empty()
            && self.last_scope == scope
            && query.starts_with(self.last.as_str())
            && (under.is_some() || !self.last.ends_with('/'));
        let matched = core::mem::take(&mut self.matched);
        let mut next = Vec::with_capacity(if narrow { matched.len() } else { 0 });
        let mut pool = Vec::new();
        let wide = limit.saturating_mul(RESCORE_PER_HIT);
        let mut scratch = core::mem::take(&mut self.scratch);
        let skip = scope.len();
        let (entries, masks, paths) = (&self.entries, &self.masks, self.paths.as_str());
        let mut visit = |id: Id| {
            let e = entries[id as usize];
            let rel = &e.path(paths)[skip..];
            if rel.is_empty() {
                return;
            }
            if let Some(pre) = under
                && !rel.starts_with(pre)
            {
                return;
            }
            let base = usize::from(e.base).saturating_sub(skip);
            if let Some(s) = screen.score(rel, base, masks[id as usize], &mut scratch, None) {
                next.push(id);
                keep(&mut pool, entries, s, id, wide);
            }
        };
        if narrow {
            matched.iter().copied().for_each(&mut visit);
        } else {
            for_each_mask_match(&masks[lo..hi], screen.mask(), &mut |i| visit(i + lo as Id));
        }
        let q = Query::new(query);
        for &(_, id) in &pool {
            let e = entries[id as usize];
            let rel = &e.path(paths)[skip..];
            let base = usize::from(e.base).saturating_sub(skip);
            let Some(mut s) = q.score(rel, base, masks[id as usize], &mut scratch, None) else {
                continue;
            };
            if self.boost_ids.contains(&id) {
                s += BONUS_BOOST;
            }
            keep(&mut top, entries, s, id, limit);
        }
        self.scratch = scratch;
        self.matched = next;
        self.last.clear();
        self.last.push_str(query);
        self.last_scope.clear();
        self.last_scope.push_str(scope);
        if self.recent.len() == RECENT_MAX {
            self.recent.remove(0);
        }
        self.recent.push(Recent {
            scope: scope.to_owned(),
            query: query.to_owned(),
            limit,
            top: top.clone(),
        });
        top
    }

    /// Results with match positions (rescored with capture).
    fn matches(&mut self, skip: usize, query: &str, top: &[(i32, Id)]) -> Vec<Match> {
        let q = Query::new(query);
        let mut out = Vec::with_capacity(top.len());
        for &(score, id) in top {
            let e = self.entries[id as usize];
            let path = e.path(&self.paths);
            let mut positions = Vec::new();
            if !query.is_empty() {
                let base = usize::from(e.base).saturating_sub(skip);
                let mask = self.masks[id as usize];
                if q.score(
                    &path[skip..],
                    base,
                    mask,
                    &mut self.scratch,
                    Some(&mut positions),
                )
                .is_some()
                {
                    for p in &mut positions {
                        *p += skip;
                    }
                } else {
                    positions.clear();
                }
            }
            out.push(Match {
                id,
                path: path.to_owned(),
                folder: path.ends_with('/'),
                score,
                positions,
            });
        }
        out
    }

    /// Assert every structural invariant (for tests and the simulator):
    /// parallel arrays, entries in strictly ascending path order, folders
    /// end in `/` and precede what is under them, bases and masks correct.
    ///
    /// # Panics
    /// When an invariant does not hold.
    pub fn check(&self) {
        assert_eq!(
            self.entries.len(),
            self.masks.len(),
            "masks parallel to entries"
        );
        assert!(u32::try_from(self.entries.len()).is_ok(), "ids fit u32");
        let mut prev: Option<&str> = None;
        for (i, &e) in self.entries.iter().enumerate() {
            let start = e.start as usize;
            let end = start + usize::from(e.len);
            assert!(end <= self.paths.len(), "entry {i} inside the paths");
            assert!(self.paths.is_char_boundary(start) && self.paths.is_char_boundary(end));
            let p = e.path(&self.paths);
            assert!(!p.is_empty() && !p.contains('\0'), "entry {i} is a path");
            assert_eq!(Entry::new(start, p), e, "entry {i} base");
            assert_eq!(self.masks[i], score::mask(p.as_bytes()), "entry {i} mask");
            if let Some(q) = prev {
                assert!(q < p, "entries ascending: {q:?} then {p:?}");
            }
            if let Some(parent) = p.trim_end_matches('/').rfind('/') {
                let dir = &p[..=parent];
                assert!(
                    self.id_of(dir).is_some_and(|d| (d as usize) < i),
                    "{dir:?} before {p:?}"
                );
            }
            prev = Some(p);
        }
        for &id in &self.boost_ids {
            assert!((id as usize) < self.entries.len(), "boost id in range");
        }
    }
}

/// Insert into the best-first `top` list of at most `limit`. Ties go to the
/// shorter path, then path order.
fn keep(top: &mut Vec<(i32, Id)>, entries: &[Entry], score: i32, id: Id, limit: usize) {
    let key = |&(s, i): &(i32, Id)| (Reverse(s), entries[i as usize].len, i);
    let new = (score, id);
    let at = top.partition_point(|t| key(t) < key(&new));
    if at < limit {
        if top.len() == limit {
            top.pop();
        }
        top.insert(at, new);
    }
}

/// Invoke `visit(i)` for every index where `qmask & !masks[i] == 0`.
///
/// A plain scalar loop: the reference's NEON variant needs `unsafe`, which a
/// pure crate forbids (it measured a few percent on aarch64; SSE2 and
/// portable chunked loops were slower than this on `x86_64` at opt-level `s`).
#[inline]
pub(crate) fn for_each_mask_match(masks: &[u32], qmask: u32, visit: &mut impl FnMut(Id)) {
    for (i, &m) in masks.iter().enumerate() {
        if qmask & !m == 0 {
            visit(i as Id);
        }
    }
}
