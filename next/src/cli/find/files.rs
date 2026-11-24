//! Immutable Git index listings and per-caller search state.

use std::{
    cmp::Reverse,
    num::NonZeroUsize,
    ops::Range,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use super::{Error, Stamp, git, score};

const RECENT_FOR: Duration = Duration::from_secs(5);
const RECENT_MAX: usize = 32;
const BOOST_MAX: usize = 32;
const BONUS_BOOST: i32 = 48;
// At most 4096 raw bytes, each expanding up to three display bytes.
// Each display byte can cost at most three points.
const SCORE_OFFSET: i32 = 3 * 3 * git::MAX_PATH as i32;

/// Immutable snapshot of one index's candidates (files and their folders).
#[derive(Debug)]
pub(crate) struct Files {
    paths: String,
    entries: Vec<Candidate>,
    masks: Vec<u32>,
    raw: Vec<u8>,
    // Raw bytes are kept separately only for paths requiring lossy conversion.
    exceptions: Vec<(u32, Range<u32>)>,
    stamp: Option<Stamp>,
    generation: Arc<()>,
}

#[derive(Clone, Copy, Debug)]
struct Candidate {
    start: u32,
    len: u16,
    base: u16,
}

impl Candidate {
    fn path(self, paths: &str) -> &str {
        let start = self.start as usize;
        &paths[start..start + usize::from(self.len)]
    }
}

/// One candidate in a [Files] listing.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Entry<'a> {
    /// Exact index path bytes (a prefix for a folder), which may be non-UTF-8.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the CLI shows no raw bytes; the finder's tests read it"
        )
    )]
    pub(crate) raw: &'a [u8],
    /// Display form of the path, with invalid UTF-8 replaced by U+FFFD.
    pub(crate) path: &'a str,
    /// Whether the candidate is a folder derived from file paths.
    pub(crate) is_dir: bool,
}

/// A ranked [`Entry`] returned by [`Files::search`].
#[derive(Clone, Debug)]
pub(crate) struct Hit<'a> {
    /// The matched candidate.
    pub(crate) entry: Entry<'a>,
    /// Higher is better; empty-query hits have score zero.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the CLI shows no scores; the finder's tests read it"
        )
    )]
    pub(crate) score: u32,
    /// Matched character indices in the display path, in ascending order.
    pub(crate) marks: &'a [u32],
}

#[derive(Debug)]
struct Recent {
    query: String,
    limit: usize,
    top: Vec<Rank>,
    when: Instant,
}

type Rank = (i32, u32);

/// Per-caller query cache (32 queries for 5 seconds), scoring buffers and boosts.
#[derive(Debug, Default)]
pub(crate) struct Scratch {
    generation: Weak<()>,
    last: String,
    matched: Vec<u32>,
    top: Vec<Rank>,
    recent: Vec<Recent>,
    scorer: score::Scratch,
    bytes: Vec<usize>,
    marks: Vec<u32>,
    mark_ends: Vec<usize>,
    boosted: Vec<String>,
    boosts: Option<Vec<(u32, i32)>>,
}

impl Files {
    /// The loaded index stamp, or `None` for bytes passed to [`Self::parse`].
    pub(crate) fn stamp(&self) -> Option<Stamp> {
        self.stamp
    }

    /// Parses a Git v2–v4 index into an immutable listing.
    ///
    /// Tries SHA-1 framing first and SHA-256 framing second. Repository loads
    /// use the configured width directly. Validation covers structure and
    /// trailer length. The checksum itself is unchecked.
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] for malformed bytes or excessive path expansion.
    /// [`Error::Unsupported`] for an unsupported version or required extension.
    #[cfg(any(test, fuzzing))]
    pub(crate) fn parse(index: &[u8]) -> Result<Files, Error> {
        let paths = match git::decode(index, 20) {
            Ok(paths) => paths,
            Err(first) => git::decode(index, 32).or(Err(first))?,
        };
        Self::from_paths(paths, None)
    }

    /// Builds a listing using the repository's configured hash width.
    pub(super) fn from_index(index: &[u8], hash_len: usize, stamp: Stamp) -> Result<Self, Error> {
        Self::from_paths(git::decode(index, hash_len)?, Some(stamp))
    }

    fn from_paths(paths: Vec<u8>, stamp: Option<Stamp>) -> Result<Self, Error> {
        let mut files = Self {
            paths: String::new(),
            entries: Vec::new(),
            masks: Vec::new(),
            raw: Vec::new(),
            exceptions: Vec::new(),
            stamp,
            generation: Arc::new(()),
        };
        match String::from_utf8(paths) {
            Ok(paths) => {
                let mut start = 0;
                let mut previous = &[][..];
                for path in paths.split_terminator('\0') {
                    files.index_path(start, path, path.as_bytes(), previous, None);
                    start += path.len() + 1;
                    previous = path.as_bytes();
                }
                files.paths = paths;
            }
            Err(error) => {
                let bytes = error.into_bytes();
                let mut previous = &[][..];
                for raw in bytes.split(|&b| b == 0).filter(|raw| !raw.is_empty()) {
                    let path = String::from_utf8_lossy(raw);
                    let start = files.paths.len();
                    if u32::try_from(start + path.len() + 1).is_err() {
                        return Err(Error::Corrupt("index display path expansion"));
                    }
                    let raw_start = (path.as_bytes() != raw).then(|| {
                        let start = files.raw.len() as u32;
                        files.raw.extend_from_slice(raw);
                        start
                    });
                    files.index_path(start, &path, raw, previous, raw_start);
                    files.paths.push_str(&path);
                    files.paths.push('\0');
                    previous = raw;
                }
            }
        }
        files.paths.shrink_to_fit();
        files.entries.shrink_to_fit();
        files.masks.shrink_to_fit();
        files.raw.shrink_to_fit();
        files.exceptions.shrink_to_fit();
        Ok(files)
    }

    fn index_path(
        &mut self,
        start: usize,
        path: &str,
        raw: &[u8],
        previous: &[u8],
        raw_start: Option<u32>,
    ) {
        let shared = raw.iter().zip(previous).take_while(|(a, b)| a == b).count();
        let mut base = 0;
        let mut mask = 0;
        for (end, raw_end) in
            memchr::memchr_iter(b'/', path.as_bytes()).zip(memchr::memchr_iter(b'/', raw))
        {
            mask |= score::mask(&path.as_bytes()[base..=end]);
            if raw_end >= shared {
                let raw = raw_start.map(|start| start..start + raw_end as u32 + 1);
                self.push(start, end + 1, base, mask, raw);
            }
            base = end + 1;
        }
        mask |= score::mask(&path.as_bytes()[base..]);
        let raw = raw_start.map(|start| start..start + raw.len() as u32);
        self.push(start, path.len(), base, mask, raw);
    }

    fn push(&mut self, start: usize, len: usize, base: usize, mask: u32, raw: Option<Range<u32>>) {
        if let Some(raw) = raw {
            self.exceptions.push((self.entries.len() as u32, raw));
        }
        self.entries.push(Candidate {
            start: start as u32,
            len: len as u16,
            base: base as u16,
        });
        self.masks.push(mask);
    }

    /// The number of candidates, files and folders together.
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the listing has no candidates.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Iterates all candidates in raw path order.
    pub(crate) fn iter(&self) -> impl ExactSizeIterator<Item = Entry<'_>> + '_ {
        (0..self.len()).map(|id| self.entry(id as u32))
    }

    fn entry(&self, id: u32) -> Entry<'_> {
        let path = self.entries[id as usize].path(&self.paths);
        let raw = self
            .exceptions
            .binary_search_by_key(&id, |(id, _)| *id)
            .map_or(path.as_bytes(), |i| {
                let range = &self.exceptions[i].1;
                &self.raw[range.start as usize..range.end as usize]
            });
        Entry {
            raw,
            path,
            is_dir: path.ends_with('/'),
        }
    }

    /// Fuzzy-searches display paths, returning at most the limit, best first.
    ///
    /// Uses smart-case fzf-v2 scoring and reuses matches when a query grows.
    /// An empty query lists top-level entries. A trailing slash browses that folder.
    pub(crate) fn search<'a>(
        &'a self,
        query: &str,
        limit: NonZeroUsize,
        scratch: &'a mut Scratch,
    ) -> impl Iterator<Item = Hit<'a>> + use<'a> {
        if !std::ptr::eq(scratch.generation.as_ptr(), Arc::as_ptr(&self.generation)) {
            scratch.generation = Arc::downgrade(&self.generation);
            scratch.recent.clear();
            scratch.last.clear();
            scratch.matched.clear();
            scratch.boosts = None;
        }
        let precise = score::Query::new(query);
        scratch.rank(self, query, &precise, limit.get(), Instant::now());
        scratch.marks.clear();
        scratch.mark_ends.clear();
        scratch.mark_ends.push(0);
        for &(_, id) in &scratch.top {
            let candidate = self.entries[id as usize];
            let path = candidate.path(&self.paths);
            scratch.bytes.clear();
            precise.score(
                path,
                usize::from(candidate.base),
                self.masks[id as usize],
                &mut scratch.scorer,
                Some(&mut scratch.bytes),
            );
            let mut chars = path.char_indices().enumerate();
            for &byte in &scratch.bytes {
                if let Some((index, _)) = chars.find(|(_, (offset, _))| *offset == byte) {
                    scratch.marks.push(index as u32);
                }
            }
            scratch.mark_ends.push(scratch.marks.len());
        }
        scratch
            .top
            .iter()
            .zip(scratch.mark_ends.windows(2))
            .map(|(&(score, id), marks)| Hit {
                entry: self.entry(id),
                score: score as u32,
                marks: &scratch.marks[marks[0]..marks[1]],
            })
    }
}

impl Scratch {
    /// Promotes entries with this display path, favoring the most recent boosts.
    pub(crate) fn boost(&mut self, path: &str) {
        self.boosted.retain(|p| p != path);
        if self.boosted.len() == BOOST_MAX {
            self.boosted.remove(0);
        }
        self.boosted.push(path.to_owned());
        self.boosts = None;
        self.recent.clear();
    }

    fn rank(
        &mut self,
        files: &Files,
        query: &str,
        precise: &score::Query<'_>,
        limit: usize,
        now: Instant,
    ) {
        self.top.clear();
        if query.is_empty() {
            self.top.extend(
                files
                    .entries
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| e.base == 0)
                    .take(limit)
                    .map(|(id, _)| (0, id as u32)),
            );
            return;
        }
        self.recent
            .retain(|r| now.duration_since(r.when) < RECENT_FOR);
        if let Some(r) = self
            .recent
            .iter()
            .find(|r| r.query == query && r.limit == limit)
        {
            self.top.extend_from_slice(&r.top);
            return;
        }

        self.rank_uncached(files, query, precise, limit);
        if self.recent.len() == RECENT_MAX {
            self.recent.remove(0);
        }
        self.recent.push(Recent {
            query: query.to_owned(),
            limit,
            top: self.top.clone(),
            when: now,
        });
    }

    fn rank_uncached(
        &mut self,
        files: &Files,
        query: &str,
        precise: &score::Query<'_>,
        limit: usize,
    ) {
        let boosts = self
            .boosts
            .get_or_insert_with(|| files.resolve_boosts(&self.boosted));
        let bonus = |id| {
            boosts
                .binary_search_by_key(&id, |&(id, _)| id)
                .map_or(0, |i| boosts[i].1)
        };

        let under = query.ends_with('/').then_some(query);
        let narrow = !self.last.is_empty()
            && query.starts_with(&self.last)
            && (under.is_some() || !self.last.ends_with('/'));
        // Every match is ranked by its exact score. A cheap admissible upper
        // bound (`Found::upper`) only decides whether the exact scoring can be
        // skipped, so it never changes the result.
        let mut visit = |id: u32| {
            let entry = files.entries[id as usize];
            let path = entry.path(&files.paths);
            if under.is_some_and(|prefix| !path.starts_with(prefix)) {
                return false;
            }
            let (base, mask) = (usize::from(entry.base), files.masks[id as usize]);
            let Some(found) = precise.locate(path, base, mask, &mut self.scorer) else {
                return false;
            };
            let shift = bonus(id) + SCORE_OFFSET;
            // A candidate whose best possible score would not be kept cannot
            // be kept by its exact score either: skip the DP.
            if slot(
                &self.top,
                &files.entries,
                (found.upper() + shift, id),
                limit,
            )
            .is_some()
            {
                let value = precise.place(path, found, &mut self.scorer, None);
                keep(&mut self.top, &files.entries, (value + shift, id), limit);
            }
            true
        };
        if narrow {
            self.matched.retain(|&id| visit(id));
        } else {
            self.matched.clear();
            for_each_mask_match(&files.masks, precise.mask(), &mut |id| {
                if visit(id) {
                    self.matched.push(id);
                }
            });
        }
        self.last.clear();
        self.last.push_str(query);
    }
}

impl Files {
    fn resolve_boosts(&self, paths: &[String]) -> Vec<(u32, i32)> {
        let mut boosts = Vec::new();
        // Kept sorted as it grows: a few recent paths, and a sort here would instantiate the
        // whole of `sort_unstable` for this one tuple type.
        let mut boost = |id: u32, bonus: i32| {
            let at = boosts.partition_point(|&b| b < (id, bonus));
            boosts.insert(at, (id, bonus));
        };
        for (age, path) in paths.iter().enumerate() {
            let bonus = BONUS_BOOST + age as i32;
            if self.raw.is_empty() {
                if let Ok(id) = self
                    .entries
                    .binary_search_by(|entry| entry.path(&self.paths).cmp(path))
                {
                    boost(id as u32, bonus);
                }
            } else {
                for (id, _) in self
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| entry.path == path)
                {
                    boost(id as u32, bonus);
                }
            }
        }
        boosts
    }
}

/// Where `new` would be inserted into the ranking, or `None` when it would
/// not be kept. Monotone in the score: if a score is refused, so is every
/// lower one.
fn slot(top: &[Rank], entries: &[Candidate], new: Rank, limit: usize) -> Option<usize> {
    let key = |(score, id): Rank| (Reverse(score), entries[id as usize].len, id);
    // Most candidates lose to the last one kept: one comparison says so.
    if top.len() == limit && top.last().is_some_and(|&last| key(last) < key(new)) {
        return None;
    }
    let at = top.partition_point(|&rank| key(rank) < key(new));
    (at < limit).then_some(at)
}

fn keep(top: &mut Vec<Rank>, entries: &[Candidate], new: Rank, limit: usize) {
    if let Some(at) = slot(top, entries, new, limit) {
        if top.len() == limit {
            top.pop();
        }
        top.insert(at, new);
    }
}

fn for_each_mask_match(masks: &[u32], query: u32, visit: &mut impl FnMut(u32)) {
    for (id, &mask) in masks.iter().enumerate() {
        if query & !mask == 0 {
            visit(id as u32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::git::tests::test_index;
    use super::{Files, RECENT_FOR, RECENT_MAX, Scratch, for_each_mask_match, score};
    use std::{cmp::Reverse, num::NonZeroUsize, time::Instant};

    const ALPHABET: &[u8] = b"aabbc_-./AB1";

    fn files(paths: &[&str]) -> Files {
        let mut paths = paths.to_vec();
        paths.sort_unstable();
        Files::parse(&test_index(&paths)).unwrap()
    }

    fn search(files: &Files, scratch: &mut Scratch, query: &str) -> Vec<String> {
        files
            .search(query, NonZeroUsize::new(5).unwrap(), scratch)
            .map(|hit| hit.entry.path.to_owned())
            .collect()
    }

    /// The mask scan visits exactly the ids the scalar test accepts, in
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
        let all: Vec<&str> = f.iter().map(|e| e.path).collect();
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
        let mut scratch = Scratch::default();
        let f = files(&[
            "crates/input/src/main_view.rs",
            "src/main.rs",
            "src/mainframe/x.rs",
            "docs/domain.md",
        ]);
        let hits = search(&f, &mut scratch, "main");
        assert_eq!(hits[0], "src/main.rs", "{hits:?}");
        assert_eq!(
            hits[1], "src/mainframe/",
            "segment-start match next: {hits:?}"
        );
        let hits = search(&f, &mut scratch, "srcmain");
        assert_eq!(hits[0], "src/main.rs", "{hits:?}");
        // Folders take part: `src/` for a folder-ish query.
        let hits = search(&f, &mut scratch, "src/");
        assert_eq!(hits[0], "src/", "{hits:?}");
    }

    #[test]
    fn narrowing_matches_a_fresh_search() {
        let mut scratch = Scratch::default();
        let f = files(&["alpha/beta.rs", "alpha/gamma.rs", "beta.rs", "b/e/t/a"]);
        let grown: Vec<_> = ["b", "be", "bet", "beta"]
            .iter()
            .map(|q| search(&f, &mut scratch, q))
            .collect();
        let fresh = files(&["alpha/beta.rs", "alpha/gamma.rs", "beta.rs", "b/e/t/a"]);
        assert_eq!(
            grown[3],
            search(&fresh, &mut Scratch::default(), "beta"),
            "same result either way"
        );
        // Shrinking the query rescans everything.
        assert_eq!(
            search(&f, &mut scratch, "g"),
            search(&fresh, &mut Scratch::default(), "g")
        );
        // Leaving a browsed folder searches the whole tree again; descending
        // further narrows.
        let tree = ["src/lib.rs", "crates/input/src/main_view.rs", "src/x/y.rs"];
        let typed = files(&tree);
        for q in ["s", "src", "src/", "src/m", "src/", "src/x/", "src/x/y"] {
            assert_eq!(
                search(&typed, &mut scratch, q),
                search(&files(&tree), &mut Scratch::default(), q),
                "typing {q}"
            );
        }
        // Typing back to an earlier query reuses its results.
        assert_eq!(search(&f, &mut scratch, "be"), grown[1]);
        assert!(scratch.recent.iter().any(|r| r.query == "be"), "cached");
    }

    #[test]
    fn smart_case_and_empty_query() {
        let mut scratch = Scratch::default();
        let f = files(&["README.md", "src/readme.rs"]);
        assert_eq!(
            search(&f, &mut scratch, "README"),
            ["README.md"],
            "uppercase is exact"
        );
        assert_eq!(
            search(&f, &mut scratch, "readme").len(),
            2,
            "lowercase folds"
        );
        assert_eq!(
            search(&f, &mut scratch, ""),
            ["README.md", "src/"],
            "top level only"
        );
    }

    #[test]
    fn trailing_slash_browses_that_folder() {
        let mut scratch = Scratch::default();
        let f = files(&[
            "src/lib.rs",
            "src/main.rs",
            "crates/input/src/paint.rs",
            "docs/src.md",
        ]);
        let hits = search(&f, &mut scratch, "src/");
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
    /// The best `limit` candidates by exact score alone, each scored from
    /// scratch: ties by shorter path, then raw order, as the ranking does.
    fn brute_force(files: &Files, query: &str, limit: usize) -> Vec<String> {
        let precise = score::Query::new(query);
        let mut scorer = score::Scratch::default();
        let mut all: Vec<_> = (0..files.entries.len())
            .filter_map(|id| {
                let entry = files.entries[id];
                let path = entry.path(&files.paths);
                if query.ends_with('/') && !path.starts_with(query) {
                    return None;
                }
                let value = precise.score(
                    path,
                    usize::from(entry.base),
                    files.masks[id],
                    &mut scorer,
                    None,
                )?;
                Some((Reverse(value), entry.len, id, path))
            })
            .collect();
        all.sort_unstable();
        all.into_iter()
            .take(limit)
            .map(|(.., path)| path.to_owned())
            .collect()
    }

    fn top(files: &Files, query: &str, limit: usize) -> Vec<String> {
        let limit = NonZeroUsize::new(limit).unwrap();
        files
            .search(query, limit, &mut Scratch::default())
            .map(|hit| hit.entry.path.to_owned())
            .collect()
    }

    /// The greedy first match of `za________b_ab.txt` has a gap; its later
    /// `_ab` placement beats every `zabN.txt`, so a screen that ranks by the
    /// greedy window alone never rescored it.
    #[test]
    fn the_best_exact_match_survives_truncation() {
        let mut names: Vec<String> = (0..8).map(|n| format!("zab{n}.txt")).collect();
        names.push("za________b_ab.txt".to_owned());
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let f = files(&names);
        assert_eq!(top(&f, "ab", 1), brute_force(&f, "ab", 1));
        assert_eq!(top(&f, "ab", 1), ["za________b_ab.txt"]);
    }

    /// Whatever the names and query, the ranking is the exact one: top-K of
    /// every candidate scored exactly, including after typing the query out
    /// (narrowing) and with a limit that truncates.
    #[test]
    fn ranking_equals_the_exact_top_k_on_random_names() {
        let mut seed = 0x1234_5678_9abc_def1_u64;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as usize % n
        };
        let rounds = if cfg!(miri) { 2 } else { 60 };
        for _ in 0..rounds {
            let names: Vec<String> = (0..if cfg!(miri) { 20 } else { 300 })
                .map(|_| {
                    let len = 1 + next(24);
                    (0..len)
                        .map(|_| char::from(ALPHABET[next(ALPHABET.len())]))
                        .collect::<String>()
                        .trim_matches('/')
                        .replace("//", "/")
                })
                .filter(|n| n.split('/').all(|c| !matches!(c, "" | "." | "..")))
                .collect();
            let mut names: Vec<&str> = names.iter().map(String::as_str).collect();
            names.sort_unstable();
            names.dedup();
            let f = files(&names);
            let mut scratch = Scratch::default();
            for _ in 0..4 {
                let query: String = (0..=next(2))
                    .map(|_| char::from(ALPHABET[next(ALPHABET.len())]))
                    .collect();
                let limit = 1 + next(6);
                for end in query.char_indices().map(|(i, c)| i + c.len_utf8()) {
                    let q = &query[..end];
                    let got: Vec<String> = f
                        .search(q, NonZeroUsize::new(limit).unwrap(), &mut scratch)
                        .map(|hit| hit.entry.path.to_owned())
                        .collect();
                    assert_eq!(got, brute_force(&f, q, limit), "{q:?} limit {limit}");
                }
            }
        }
    }

    /// CPU time of this thread, which, unlike wall time, a busy machine does not
    /// stretch (and which other tests running alongside do not add to).
    #[cfg(unix)]
    fn cpu_time() -> std::time::Duration {
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `now` is a valid, writable `timespec`.
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut now) };
        std::time::Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
    }

    /// A synthetic index of 120k paths for the timing tests.
    #[cfg(unix)]
    fn large_index() -> Files {
        const DIRS: [&str; 8] = [
            "src", "crates", "tests", "docs", "lib", "app", "util", "core",
        ];
        let mut names: Vec<String> = (0..120_000)
            .map(|i| {
                format!(
                    "{}/{}{}/{}/file_{i}_{}.rs",
                    DIRS[i % 8],
                    DIRS[i / 8 % 8],
                    i % 50,
                    DIRS[i / 64 % 8],
                    ["main", "mod", "lib", "view", "paint"][i % 5],
                )
            })
            .collect();
        names.sort_unstable();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        files(&names)
    }

    /// Prints the best CPU time of 15 uncached searches for `query`.
    #[cfg(unix)]
    fn time_search(f: &Files, query: &str) {
        let times: Vec<_> = (0..15)
            .map(|_| {
                let mut scratch = Scratch::default();
                let at = cpu_time();
                let n = f
                    .search(query, NonZeroUsize::new(20).unwrap(), &mut scratch)
                    .count();
                assert_eq!(n, 20);
                cpu_time().saturating_sub(at)
            })
            .collect();
        eprintln!("{query:>12}: best {:?}", times.iter().min().unwrap());
    }

    /// Search time over a large synthetic index, one test per query so that a
    /// profiler can run each alone. Run with
    /// `cargo test --release -- --ignored --nocapture search_time`.
    #[cfg(unix)]
    macro_rules! search_times {
        ($($name:ident: $query:expr,)*) => {
            $(
                #[test]
                #[ignore = "timing measurement"]
                fn $name() {
                    time_search(&large_index(), $query);
                }
            )*
        };
    }

    #[cfg(unix)]
    search_times! {
        search_time_ab: "ab",
        search_time_mn: "mn",
        search_time_file: "file",
        search_time_srcmain: "srcmain",
        search_time_cratesview: "cratesview",
        search_time_slash: "l/m",
    }

    #[test]
    fn boosts_update_cached_rankings_and_promote_most_recent() {
        let files = files(&["a/notes.md", "b/notes.md", "c/notes.md"]);
        let mut scratch = Scratch::default();
        assert_eq!(search(&files, &mut scratch, "notes")[0], "a/notes.md");
        scratch.boost("c/notes.md");
        assert_eq!(search(&files, &mut scratch, "notes")[0], "c/notes.md");
        scratch.boost("b/notes.md");
        assert_eq!(search(&files, &mut scratch, "notes")[0], "b/notes.md");
        scratch.boost("missing.md");
        assert_eq!(search(&files, &mut scratch, "notes")[0], "b/notes.md");
        let first = files
            .search("nmd", NonZeroUsize::MIN, &mut scratch)
            .next()
            .unwrap();
        assert_eq!(first.entry.path, "b/notes.md");
        assert_eq!(first.marks, [2, 8, 9]);
        assert!(first.score > 0);
    }

    #[test]
    fn raw_identity_and_character_indices_survive_lossy_display() {
        let mut index = test_index(&["x doc/résumé notes.txt", "y doc/résumé notes.txt"]);
        let second = index.iter().position(|&b| b == b'y').unwrap();
        index[12 + 62] = 0xfe;
        index[second] = 0xff;
        let files = Files::parse(&index).unwrap();
        assert_eq!(files.stamp(), None);
        assert_eq!(files.iter().len(), 4);
        let all = files.iter().collect::<Vec<_>>();
        assert!(all[0].is_dir && all[2].is_dir);
        assert_eq!(all[0].raw, b"\xfe doc/");
        assert_eq!(all[2].raw, b"\xff doc/");
        assert_eq!(all[1].path, all[3].path);
        assert_ne!(all[1].raw, all[3].raw);
        let mut scratch = Scratch::default();
        let hits = files
            .search("é n", NonZeroUsize::new(2).unwrap(), &mut scratch)
            .collect::<Vec<_>>();
        assert_eq!(hits[0].entry.raw, all[1].raw);
        assert_eq!(hits[1].entry.raw, all[3].raw);
        for hit in hits {
            let selected = hit
                .entry
                .path
                .chars()
                .enumerate()
                .filter_map(|(i, c)| hit.marks.contains(&(i as u32)).then_some(c))
                .collect::<String>();
            assert_eq!(selected, "é n");
        }
    }

    #[test]
    fn cache_is_bounded_expires_and_is_scoped_to_each_snapshot() {
        let first = files(&["a/file", "b/file"]);
        let second = files(&["z/file"]);
        let mut scratch = Scratch::default();
        let limit = NonZeroUsize::MIN;
        // One fixed clock: the cache is bounded by count here, not by how long
        // the (possibly slow, e.g. under Miri) searches take.
        let now = Instant::now();
        for size in 0..=RECENT_MAX {
            let text = format!("file{size}");
            let typed = super::score::Query::new(&text);
            scratch.rank(&first, &text, &typed, limit.get(), now);
        }
        assert_eq!(scratch.recent.len(), RECENT_MAX);
        assert_eq!(scratch.recent[0].query, "file1");

        let query = super::score::Query::new("file");
        scratch.rank(&first, "file", &query, 1, now);
        scratch.rank(&first, "file", &query, 1, now + RECENT_FOR / 2);
        assert_eq!(scratch.recent.last().unwrap().when, now);
        scratch.rank(&first, "file", &query, 1, now + RECENT_FOR);
        assert_eq!(scratch.recent.len(), 1);
        assert_eq!(scratch.recent[0].when, now + RECENT_FOR);

        assert_eq!(
            second
                .search("file", limit, &mut scratch)
                .next()
                .unwrap()
                .entry
                .path,
            "z/file"
        );
        assert_eq!(
            first
                .search("file", limit, &mut scratch)
                .next()
                .unwrap()
                .entry
                .path,
            "a/file"
        );
    }
}
