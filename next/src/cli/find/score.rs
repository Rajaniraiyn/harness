//! Fuzzy path scoring.
//!
//! A query matches a path when its characters appear in order. A non-ASCII
//! character matches only as its whole UTF-8 sequence, and only ASCII letters
//! fold case. Among all such placements the best one is chosen by dynamic programming (fzf's v2
//! scheme): every matched character scores, characters at word and segment
//! starts score more, a consecutive run carries its first character's bonus,
//! and gaps cost. A placement inside the last segment (the file name) is
//! preferred to one spread over folders. When the search region is too large
//! for the DP budget, the shortest window ending at the first complete match is
//! scored instead (fzf v1).

use memchr::{memchr, memchr2, memrchr, memrchr2};

const MATCH: i32 = 16;
const GAP_START: i32 = -3;
const GAP_EXTEND: i32 = -1;
/// After `/` or at the start.
const BONUS_SEGMENT: i32 = 10;
/// After `_ - .` or a space.
const BONUS_WORD: i32 = 8;
/// `camelCase` hump or a letter→digit edge.
const BONUS_CAMEL: i32 = 7;
/// Least bonus inside a consecutive run.
const BONUS_CONSECUTIVE: i32 = 4;
/// The whole match is in the last segment.
const BONUS_NAME: i32 = 24;
/// The last segment starts with the query.
const BONUS_PREFIX: i32 = 16;
/// The last segment (or its stem before the first `.`) equals the query.
const BONUS_EXACT: i32 = 64;
/// Most DP cells (query length × region length) before the greedy fallback.
const DP_CELLS: usize = 4096;
/// Bytes a search looks at one by one before it hands over to a vector search.
const NEAR: usize = 16;
const NONE: i32 = i32::MIN / 2;

/// Bit per character class: `a`–`z` (case-folded), digit, `.`, `/`, `_`, `-`,
/// non-ASCII. A path can match only if it has every class the query has.
pub(super) fn mask(s: &[u8]) -> u32 {
    s.iter().fold(0, |m, &b| m | class(b))
}

fn class(b: u8) -> u32 {
    match b.to_ascii_lowercase() {
        c @ b'a'..=b'z' => 1 << (c - b'a'),
        b'0'..=b'9' => 1 << 26,
        b'.' => 1 << 27,
        b'/' => 1 << 28,
        b'_' => 1 << 29,
        b'-' => 1 << 30,
        0x80.. => 1 << 31,
        _ => 0,
    }
}

/// One query character: its first byte, then the rest of its UTF-8 sequence
/// (none for ASCII).
#[derive(Clone, Copy, Debug)]
struct Unit<'a> {
    lead: u8,
    rest: &'a [u8],
}

impl Unit<'_> {
    /// Bytes in a path it spans.
    fn len(self) -> usize {
        1 + self.rest.len()
    }
}

/// DP rows and back-pointers, reused across paths.
#[derive(Debug, Default)]
pub(super) struct Scratch {
    score: Vec<i32>,
    prev: Vec<i32>,
    chunk: Vec<i32>,
    prev_chunk: Vec<i32>,
    /// Per cell, the region index the previous query character matched at.
    from: Vec<u16>,
    /// Per query character, the first and last path position it can take.
    lo: Vec<usize>,
    hi: Vec<usize>,
    /// Sparse DP rows: the current one and the one before it.
    cells: Vec<Cell>,
    last: Vec<Cell>,
}

/// A placement of one query character in the sparse DP: where it starts, the
/// best score of a placement ending there, and the bonus its run carries.
#[derive(Clone, Copy, Debug)]
struct Cell {
    at: usize,
    score: i32,
    chunk: i32,
}

/// Where a match can lie in a path: the first possible start, the end of the
/// first complete match, and the last possible end.
#[derive(Clone, Copy, Debug)]
struct Bounds {
    start: usize,
    end: usize,
    stop: usize,
}

/// A match located in a path but not yet placed exactly: see
/// [`Query::locate`].
#[derive(Clone, Copy, Debug)]
pub(super) struct Found {
    region: Bounds,
    /// Name and exact/prefix bonuses.
    extra: i32,
    upper: i32,
}

impl Found {
    /// An upper bound on the exact score.
    pub(super) fn upper(self) -> i32 {
        self.upper
    }
}

/// A query prepared for scoring many paths.
#[derive(Debug)]
pub(super) struct Query<'a> {
    q: &'a [u8],
    /// The query's characters: what matches one path position (a byte, for
    /// ASCII). Positions are where they start.
    /// Empty for an ASCII query, whose bytes are its characters.
    units: Vec<Unit<'a>>,
    /// Every character is one byte.
    ascii: bool,
    /// For an ASCII query, the bytes each character may match (see `pair`).
    pairs: Vec<(u8, u8)>,
    /// The query holds a `/`, which no file name does.
    slash: bool,
    /// Characters in the query.
    chars: usize,
    /// Smart case: exact when the query has an uppercase ASCII letter.
    exact_case: bool,
    mask: u32,
}

impl<'a> Query<'a> {
    /// Prepares a query for precise scoring.
    pub(super) fn new(q: &'a str) -> Self {
        let exact_case = q.bytes().any(|b| b.is_ascii_uppercase());
        let mut query = Self {
            q: q.as_bytes(),
            units: if q.is_ascii() {
                Vec::new()
            } else {
                q.char_indices()
                    .map(|(i, c)| Unit {
                        lead: q.as_bytes()[i],
                        rest: &q.as_bytes()[i + 1..i + c.len_utf8()],
                    })
                    .collect()
            },
            ascii: q.is_ascii(),
            pairs: Vec::new(),
            slash: q.contains('/'),
            chars: q.chars().count(),
            exact_case,
            mask: mask(q.as_bytes()),
        };
        if query.ascii {
            query.pairs = q.bytes().map(|c| query.pair(c)).collect();
        }
        query
    }

    /// Character-class subset bitmask of the query.
    #[inline]
    pub(super) fn mask(&self) -> u32 {
        self.mask
    }

    #[inline]
    fn eq(&self, hay: u8, q: u8) -> bool {
        if self.exact_case {
            hay == q
        } else {
            hay.eq_ignore_ascii_case(&q)
        }
    }

    /// The two bytes a path byte may have to match query byte `c` (one when
    /// case matters or `c` is no letter).
    #[inline]
    fn pair(&self, c: u8) -> (u8, u8) {
        if self.exact_case || !c.is_ascii_alphabetic() {
            (c, c)
        } else {
            (c.to_ascii_lowercase(), c.to_ascii_uppercase())
        }
    }

    /// Character `j` (for an ASCII query, its byte: no table to load).
    #[inline]
    fn unit<const ASCII: bool>(&self, j: usize) -> Unit<'a> {
        if ASCII {
            Unit {
                lead: self.q[j],
                rest: &[],
            }
        } else {
            self.units[j]
        }
    }

    /// Unit `u` is at `h[i..]`, whose first byte is `c`. A multi-byte unit
    /// starts with a lead byte, which a valid UTF-8 path has only where a
    /// character starts.
    #[inline]
    fn at<const ASCII: bool>(&self, c: u8, h: &[u8], i: usize, u: Unit<'_>) -> bool {
        self.eq(c, u.lead) && (ASCII || u.rest.is_empty() || h[i + 1..].starts_with(u.rest))
    }

    /// First index of unit `u` in `h` (SIMD search for both cases of a letter).
    #[inline]
    fn find<const ASCII: bool>(&self, u: Unit<'_>, h: &[u8]) -> Option<usize> {
        let (c, tail) = (u.lead, u.rest);
        if !ASCII && !tail.is_empty() {
            let mut from = 0;
            loop {
                let i = from + memchr(c, h.get(from..)?)?;
                if h[i + 1..].starts_with(tail) {
                    return Some(i);
                }
                from = i + 1;
            }
        }
        // Names are short and matches usually near: a byte loop over the next
        // few bytes beats the setup of a vector search.
        let (lower, upper) = self.pair(c);
        let near = h.len().min(NEAR);
        if let Some(i) = h[..near].iter().position(|&b| b == lower || b == upper) {
            return Some(i);
        }
        let far = &h[near..];
        let at = if lower == upper {
            memchr(c, far)
        } else {
            memchr2(lower, upper, far)
        };
        at.map(|i| near + i)
    }

    /// Last index of unit `u` in `h`.
    #[inline]
    fn rfind<const ASCII: bool>(&self, u: Unit<'_>, h: &[u8]) -> Option<usize> {
        let (c, tail) = (u.lead, u.rest);
        if !ASCII && !tail.is_empty() {
            let mut end = h.len();
            loop {
                let i = memrchr(c, &h[..end])?;
                if h[i + 1..].starts_with(tail) {
                    return Some(i);
                }
                end = i;
            }
        }
        let (lower, upper) = self.pair(c);
        let near = h.len().saturating_sub(NEAR);
        if let Some(i) = h[near..].iter().rposition(|&b| b == lower || b == upper) {
            return Some(near + i);
        }
        let far = &h[..near];
        if lower == upper {
            memrchr(c, far)
        } else {
            memrchr2(lower, upper, far)
        }
    }

    /// Score of `path` whose last segment starts at `base` (with `mask`), or
    /// `None` when the query is not a subsequence. With `pos`, also the byte
    /// offsets of the matched characters.
    pub(super) fn score(
        &self,
        path: &str,
        base: usize,
        mask: u32,
        s: &mut Scratch,
        pos: Option<&mut Vec<usize>>,
    ) -> Option<i32> {
        let found = self.locate(path, base, mask, s)?;
        Some(self.place(path, found, s, pos))
    }

    /// Finds where the query can match `path` (a name match when the last
    /// segment, from `base`, holds it; else any match), or `None` when it is
    /// not a subsequence. [`Found::upper`] then bounds the score cheaply;
    /// [`place`](Self::place) computes it exactly.
    pub(super) fn locate(
        &self,
        path: &str,
        base: usize,
        mask: u32,
        s: &mut Scratch,
    ) -> Option<Found> {
        if self.q.is_empty() || self.mask & !mask != 0 {
            return None;
        }
        let h = path.as_bytes();
        // No file name holds a `/` (a folder's trailing one aside).
        let in_name = if self.slash && !path.ends_with('/') {
            None
        } else {
            self.bounds_either(h, base, s)
        };
        let (region, name) = match in_name {
            Some(region) => (region, BONUS_NAME),
            None => (self.bounds_either(h, 0, s)?, 0),
        };
        let cap = if self.ascii {
            self.cap::<true>(h, s)
        } else {
            self.cap::<false>(h, s)
        };
        let extra = name + self.name_bonus(path, base);
        Some(Found {
            region,
            extra,
            upper: cap + extra,
        })
    }

    /// An upper bound on the placement score (without the name bonuses),
    /// from the ranges `bounds` left in `s`.
    ///
    /// A placement scores `MATCH` per character and a boundary bonus per
    /// character, minus a penalty per gap. The first character's bonus counts
    /// twice. A later one gets its own boundary bonus, or, inside a run, the
    /// run's carried bonus: the largest earlier one, at least
    /// `BONUS_CONSECUTIVE`. Character `j` can only start between `lo[j]` and
    /// `hi[j]`, where it equals the character, so its own bonus is at most
    /// `best[j]`, the largest `boundary` over those positions; the greedy
    /// window is one such placement too. Hence the first character adds at
    /// most `2 * best[0]` and character `j` at most
    /// `max(BONUS_CONSECUTIVE, best[0..=j].max())`. Two neighbours that cannot
    /// touch (even the latest start of `j` plus its width is short of the
    /// earliest of `j + 1`) are separated by at least that many bytes: a gap
    /// of `d >= 1` bytes costs `GAP_START + (d - 1) * GAP_EXTEND`, and it ends
    /// the run, so `j + 1` gets its own bonus, not the carried one.
    fn cap<const ASCII: bool>(&self, h: &[u8], s: &Scratch) -> i32 {
        let m = self.chars;
        let mut total = m as i32 * MATCH;
        // Bytes `j` must be separated from the character before it.
        let mut apart = 0;
        let mut carried = 0;
        for j in 0..m {
            let unit = self.unit::<ASCII>(j);
            let (lower, upper) = self.pair(unit.lead);
            let mut best = 0;
            for i in s.lo[j]..=s.hi[j] {
                let c = h[i];
                if (c == lower || c == upper) && self.at::<ASCII>(c, h, i, unit) {
                    best = best.max(boundary(h, i));
                    if best == BONUS_SEGMENT {
                        break;
                    }
                }
            }
            total += if j == 0 {
                carried = best;
                2 * best
            } else if apart > 0 {
                // A forced gap ends the run: this character has its own bonus.
                carried = best;
                best + GAP_START + (apart - 1) * GAP_EXTEND
            } else {
                carried = carried.max(best);
                carried.max(BONUS_CONSECUTIVE)
            };
            apart = s.lo.get(j + 1).map_or(0, |&next| {
                (next.saturating_sub(s.hi[j] + unit.len())) as i32
            });
        }
        total
    }

    /// The exact score of a located match; with `pos`, the matched byte offsets.
    pub(super) fn place(
        &self,
        path: &str,
        found: Found,
        s: &mut Scratch,
        pos: Option<&mut Vec<usize>>,
    ) -> i32 {
        let h = path.as_bytes();
        let placed = if self.ascii {
            self.fit::<true>(h, found.region, s, pos)
        } else {
            self.fit::<false>(h, found.region, s, pos)
        };
        placed + found.extra
    }

    /// The exact or prefix bonus of the last segment, as `score` adds it.
    fn name_bonus(&self, path: &str, base: usize) -> i32 {
        let name = path[base..].trim_end_matches('/');
        // A name equal to the query, or whose stem is, starts with it.
        if !self.prefix_of(name) {
            return 0;
        }
        let stem = name.split('.').next().unwrap_or(name);
        if name.len() == self.q.len() || stem.len() == self.q.len() {
            BONUS_EXACT
        } else {
            BONUS_PREFIX
        }
    }

    fn prefix_of(&self, n: &str) -> bool {
        n.len() >= self.q.len() && n.bytes().zip(self.q).all(|(a, &b)| self.eq(a, b))
    }

    /// Subsequence check over `h[from..]`, skipping ahead with memchr.
    /// Positions are where characters start: `end` and `stop` are starts of
    /// the last one. On success `s.lo[j]` is the earliest position character
    /// `j` can take (the greedy match from the left) and `s.hi[j]` the latest
    /// (the greedy match from the right).
    fn bounds<const ASCII: bool>(&self, h: &[u8], from: usize, s: &mut Scratch) -> Option<Bounds> {
        if ASCII {
            return self.bounds_ascii(h, from, s);
        }
        let m = self.chars;
        s.lo.clear();
        let mut end = from + self.find::<ASCII>(self.unit::<ASCII>(0), h.get(from..)?)?;
        s.lo.push(end);
        // Each later character is found after the previous one.
        for j in 1..m {
            let after = end + self.unit::<ASCII>(j - 1).len();
            end = after + self.find::<ASCII>(self.unit::<ASCII>(j), h.get(after..)?)?;
            s.lo.push(end);
        }
        let stop = self
            .rfind::<ASCII>(self.unit::<ASCII>(m - 1), &h[end..])
            .map_or(end, |i| end + i);
        s.hi.clear();
        s.hi.resize(m, stop);
        for j in (0..m - 1).rev() {
            let at = self.rfind::<ASCII>(self.unit::<ASCII>(j), &h[..s.hi[j + 1]]);
            s.hi[j] = at.map_or(s.lo[j], |at| at.max(s.lo[j]));
        }
        Some(Bounds {
            start: s.lo[0],
            end,
            stop,
        })
    }

    /// [`bounds`](Self::bounds) for an ASCII query: one pass from the left
    /// finds each character's earliest position, one from the right its latest.
    fn bounds_ascii(&self, h: &[u8], from: usize, s: &mut Scratch) -> Option<Bounds> {
        let pairs = &self.pairs;
        let m = pairs.len();
        s.lo.clear();
        let mut want = pairs[0];
        for (i, &b) in h.get(from..)?.iter().enumerate() {
            if b == want.0 || b == want.1 {
                s.lo.push(from + i);
                match pairs.get(s.lo.len()) {
                    Some(&next) => want = next,
                    None => break,
                }
            }
        }
        if s.lo.len() < m {
            return None;
        }
        let end = s.lo[m - 1];
        let stop = end
            + self
                .rfind::<true>(self.unit::<true>(m - 1), &h[end..])
                .unwrap_or(0);
        s.hi.clear();
        s.hi.resize(m, stop);
        let mut j = m - 1;
        for i in (s.lo[0]..stop).rev() {
            if j == 0 {
                break;
            }
            let (lower, upper) = pairs[j - 1];
            if h[i] == lower || h[i] == upper {
                j -= 1;
                s.hi[j] = i;
            }
        }
        Some(Bounds {
            start: s.lo[0],
            end,
            stop,
        })
    }

    /// [`bounds`](Self::bounds) monomorphized for an ASCII query, which never
    /// compares more than a byte per character.
    fn bounds_either(&self, h: &[u8], from: usize, s: &mut Scratch) -> Option<Bounds> {
        if self.ascii {
            self.bounds::<true>(h, from, s)
        } else {
            self.bounds::<false>(h, from, s)
        }
    }

    /// Best placement of the query in the region its matches can span: the
    /// DP, or the greedy window when the region is over budget. The matched
    /// offsets need the dense DP's back-pointers; the score alone does not.
    fn fit<const ASCII: bool>(
        &self,
        h: &[u8],
        b: Bounds,
        s: &mut Scratch,
        pos: Option<&mut Vec<usize>>,
    ) -> i32 {
        let n = b.stop - b.start + 1;
        if self.chars > DP_CELLS / n {
            self.window::<ASCII>(h, b, pos)
        } else if pos.is_some() {
            self.dp::<ASCII>(h, b.start, n, s, pos)
        } else {
            self.sparse::<ASCII>(h, b.stop, s)
        }
    }

    /// The score [`dp`](Self::dp) finds, computed over only the positions where
    /// each query character matches (a cell per match, in position order).
    ///
    /// Same recurrence: a character right after the previous one continues its
    /// run (carrying the larger of its own bonus, the run's, and
    /// `BONUS_CONSECUTIVE`); otherwise it follows the best earlier cell through
    /// a gap, which costs `GAP_START` for its first byte and `GAP_EXTEND` for
    /// each further one. The best gap source is a running maximum of
    /// `score - GAP_EXTEND * at`, since the gap cost is linear in the distance.
    /// A run wins ties against a gap. Positions before `lo[j]` cannot hold a
    /// complete prefix, so they have no cells in the dense DP either.
    fn sparse<const ASCII: bool>(&self, h: &[u8], stop: usize, s: &mut Scratch) -> i32 {
        s.cells.clear();
        let first = self.unit::<ASCII>(0);
        for i in s.lo[0]..=stop {
            if self.at::<ASCII>(h[i], h, i, first) {
                let bonus = boundary(h, i);
                s.cells.push(Cell {
                    at: i,
                    score: MATCH + 2 * bonus,
                    chunk: bonus,
                });
            }
        }
        for j in 1..self.chars {
            std::mem::swap(&mut s.cells, &mut s.last);
            s.cells.clear();
            // The previous character's width: a run continues `width` bytes on.
            let width = self.unit::<ASCII>(j - 1).len();
            let unit = self.unit::<ASCII>(j);
            let (mut gap_from, mut run_from, mut gap) = (0, 0, NONE);
            for i in s.lo[j]..=stop {
                if !self.at::<ASCII>(h[i], h, i, unit) {
                    continue;
                }
                // Cells at least one byte short of `i`'s run start feed the gap.
                while let Some(prev) = s.last.get(gap_from).filter(|p| p.at + width < i) {
                    gap = gap.max(prev.score - GAP_EXTEND * prev.at as i32);
                    gap_from += 1;
                }
                while s.last.get(run_from).is_some_and(|p| p.at + width < i) {
                    run_from += 1;
                }
                let bonus = boundary(h, i);
                let mut cell = s.last.get(run_from).filter(|p| p.at + width == i).map(|p| {
                    let carry = bonus.max(p.chunk).max(BONUS_CONSECUTIVE);
                    Cell {
                        at: i,
                        score: p.score + MATCH + carry,
                        chunk: carry,
                    }
                });
                if gap > NONE {
                    let score =
                        gap + GAP_START + GAP_EXTEND * (i - width - 1) as i32 + MATCH + bonus;
                    if cell.is_none_or(|run| score > run.score) {
                        cell = Some(Cell {
                            at: i,
                            score,
                            chunk: bonus,
                        });
                    }
                }
                s.cells.extend(cell);
            }
        }
        s.cells.iter().map(|cell| cell.score).max().unwrap_or(NONE)
    }

    /// fzf v2 over `h[off..off + n]`: rows are query characters, columns region
    /// positions; a cell holds the best score with that character starting
    /// there. A run is consecutive when a character starts right where the
    /// previous one ends.
    #[expect(
        clippy::many_single_char_names,
        reason = "names follow the recurrence: query row j, region column r"
    )]
    fn dp<const ASCII: bool>(
        &self,
        h: &[u8],
        off: usize,
        n: usize,
        s: &mut Scratch,
        pos: Option<&mut Vec<usize>>,
    ) -> i32 {
        let m = self.chars;
        for v in [&mut s.score, &mut s.prev, &mut s.chunk, &mut s.prev_chunk] {
            v.clear();
            v.resize(n, NONE);
        }
        s.from.clear();
        s.from.resize(m * n, 0);
        let head = &h[off..off + n];
        for (r, &c) in head.iter().enumerate() {
            if self.at::<ASCII>(c, h, off + r, self.unit::<ASCII>(0)) {
                let b = boundary(h, off + r);
                s.score[r] = MATCH + 2 * b;
                s.chunk[r] = b;
            }
        }
        for j in 1..m {
            std::mem::swap(&mut s.score, &mut s.prev);
            std::mem::swap(&mut s.chunk, &mut s.prev_chunk);
            // The previous character's length: a run continues from `r - w`.
            let (w, u) = (self.unit::<ASCII>(j - 1).len(), self.unit::<ASCII>(j));
            // Best previous-row cell reachable through a gap, with its index.
            let (mut gap, mut gap_at) = (NONE, 0usize);
            for (r, &c) in head.iter().enumerate() {
                if r > w {
                    let open = s.prev[r - w - 1] + GAP_START;
                    if open >= gap + GAP_EXTEND {
                        (gap, gap_at) = (open, r - w - 1);
                    } else {
                        gap += GAP_EXTEND;
                    }
                }
                s.score[r] = NONE;
                if r < w || !self.at::<ASCII>(c, h, off + r, u) {
                    continue;
                }
                let b = boundary(h, off + r);
                if s.prev[r - w] > NONE {
                    let carry = b.max(s.prev_chunk[r - w]).max(BONUS_CONSECUTIVE);
                    s.score[r] = s.prev[r - w] + MATCH + carry;
                    s.chunk[r] = carry;
                    s.from[j * n + r] = (r - w) as u16;
                }
                if gap > NONE && gap + MATCH + b > s.score[r] {
                    s.score[r] = gap + MATCH + b;
                    s.chunk[r] = b;
                    s.from[j * n + r] = gap_at as u16;
                }
            }
        }
        // Highest score; the earliest end on ties.
        let (best_at, best) = s
            .score
            .iter()
            .copied()
            .enumerate()
            .max_by_key(|&(r, v)| (v, std::cmp::Reverse(r)))
            .unwrap_or((0, NONE));
        if let Some(pos) = pos {
            pos.clear();
            pos.resize(m, 0);
            let mut r = best_at;
            for j in (0..m).rev() {
                pos[j] = off + r;
                r = usize::from(s.from[j * n + r]);
            }
        }
        best
    }

    /// fzf v1: the shortest window ending where the first complete match ends,
    /// scored left to right.
    fn window<const ASCII: bool>(
        &self,
        h: &[u8],
        b: Bounds,
        mut pos: Option<&mut Vec<usize>>,
    ) -> i32 {
        // Back from the end, the query matched backwards: the window starts
        // where its first character is.
        let mut want = (0..self.chars).rev().map(|j| self.unit::<ASCII>(j));
        let mut next = want.next();
        let lo = h[b.start..=b.end]
            .iter()
            .enumerate()
            .rev()
            .find(|&(k, &c)| {
                if next.is_some_and(|u| self.at::<ASCII>(c, h, b.start + k, u)) {
                    next = want.next();
                }
                next.is_none()
            });
        let lo = b.start + lo.map_or(0, |(k, _)| k);
        if let Some(pos) = pos.as_deref_mut() {
            pos.clear();
        }
        let (mut score, mut qi, mut prev_hit, mut in_gap) = (0, 0, false, false);
        // The rest of a matched multi-byte character: neither match nor gap.
        let mut inside = 0;
        for (i, &c) in (lo..).zip(&h[lo..=b.end]) {
            if !ASCII && inside > 0 {
                inside -= 1;
                continue;
            }
            if let Some(u) = (qi < self.chars)
                .then(|| self.unit::<ASCII>(qi))
                .filter(|&u| self.at::<ASCII>(c, h, i, u))
            {
                if !ASCII {
                    inside = u.rest.len();
                }
                let mut bonus = boundary(h, i);
                if prev_hit {
                    bonus = bonus.max(BONUS_CONSECUTIVE);
                }
                score += MATCH + if qi == 0 { 2 * bonus } else { bonus };
                if let Some(pos) = pos.as_deref_mut() {
                    pos.push(i);
                }
                qi += 1;
                (prev_hit, in_gap) = (true, false);
            } else {
                score += if in_gap { GAP_EXTEND } else { GAP_START };
                (prev_hit, in_gap) = (false, true);
            }
        }
        score
    }
}

fn boundary(h: &[u8], i: usize) -> i32 {
    let Some(&p) = i.checked_sub(1).and_then(|j| h.get(j)) else {
        return BONUS_SEGMENT;
    };
    let c = h[i];
    match p {
        b'/' | b'\\' => BONUS_SEGMENT,
        b'_' | b'-' | b'.' | b' ' => BONUS_WORD,
        _ if p.is_ascii_lowercase() && c.is_ascii_uppercase() => BONUS_CAMEL,
        _ if !p.is_ascii_digit() && c.is_ascii_digit() => BONUS_CAMEL,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::{Found, Query, Scratch, mask};

    fn base(path: &str) -> usize {
        path.trim_end_matches('/').rfind('/').map_or(0, |i| i + 1)
    }

    fn s(q: &str, path: &str) -> Option<i32> {
        let m = mask(path.as_bytes());
        Query::new(q).score(path, base(path), m, &mut Scratch::default(), None)
    }

    fn at(q: &str, path: &str) -> Vec<usize> {
        let mut pos = Vec::new();
        let m = mask(path.as_bytes());
        Query::new(q).score(path, base(path), m, &mut Scratch::default(), Some(&mut pos));
        pos
    }

    #[test]
    fn subsequence_and_prefilter() {
        assert!(s("mr", "src/main.rs").is_some());
        assert!(s("rm", "src/xyz").is_none(), "prefilter: no `m`");
        assert!(s("sm", "src/xyz/m").is_some());
        assert!(s("zz", "src/z").is_none(), "one `z` only");
        assert!(s("", "x").is_none(), "empty query");
    }

    #[test]
    fn bonuses_order_candidates() {
        // Boundaries beat mid-word; names beat spread; exact names win.
        assert!(s("fb", "foo_bar") > s("fb", "fooxbar"));
        assert!(s("main", "a/main.rs") > s("main", "m/a/i/n.rs"));
        assert!(s("main", "a/main.rs") > s("main", "a/mainly.rs"));
        assert!(s("fb", "FooBar") > s("fb", "Foobar"), "camel hump");
        assert!(
            s("reg", "src/registry.rs") > s("reg", "src/re_gen.rs"),
            "prefix of the name"
        );
    }

    #[test]
    fn dp_finds_the_best_placement_not_the_first() {
        // Greedy would take the `r` of `sources`; the best placement is the
        // `reg` run that starts the `registry` segment.
        assert_eq!(at("reg", "src/sources/registry/index.rs"), [12, 13, 14]);
        assert_eq!(at("srcidx", "src/index.rs"), [0, 1, 2, 4, 6, 8]);
        // Inside the name when the name holds the query.
        assert_eq!(at("main", "main/src/main.rs"), [9, 10, 11, 12]);
    }

    #[test]
    fn long_region_falls_back_to_the_window() {
        let path = format!("{}/x.rs", "a".repeat(5000));
        assert!(s("ax", &path).is_some(), "over the DP budget still matches");
        assert_eq!(at("ax", &path).len(), 2);
    }

    /// The bound never undercuts the exact score, and is `None` exactly when
    /// the score is.
    #[test]
    fn upper_bounds_the_exact_score() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as usize % n
        };
        let alphabet: Vec<char> = "aabbc_-./AB1\u{e9}x ".chars().collect();
        let word = |next: &mut dyn FnMut(usize) -> usize, max: usize| -> String {
            let len = 1 + next(max);
            (0..len).map(|_| alphabet[next(alphabet.len())]).collect()
        };
        for _ in 0..if cfg!(miri) { 40 } else { 20_000 } {
            let path = word(&mut next, 30);
            // Half the queries are subsequences of the path, so long queries
            // match too.
            let q: String = if next(2) == 0 {
                word(&mut next, 3)
            } else {
                let mut kept: String = path.chars().filter(|_| next(3) == 0).take(8).collect();
                if kept.is_empty() {
                    kept.push('a');
                }
                kept
            };
            let m = mask(path.as_bytes());
            let query = Query::new(&q);
            let at = base(&path);
            let exact = query.score(&path, at, m, &mut Scratch::default(), None);
            let bound = query
                .locate(&path, at, m, &mut Scratch::default())
                .map(Found::upper);
            assert_eq!(exact.is_some(), bound.is_some(), "{q:?} in {path:?}");
            if let (Some(e), Some(b)) = (exact, bound) {
                assert!(e <= b, "{q:?} in {path:?}: score {e} > bound {b}");
            }
        }
    }

    /// When the placement is forced the bound is the score itself, so ties
    /// between such candidates are settled without the DP.
    #[test]
    fn the_bound_is_tight_when_the_placement_is_forced() {
        for (q, path) in [
            ("mn", "src/file_1_main.rs"),
            ("ab", "a_b"),
            ("main", "main"),
        ] {
            let (m, at) = (mask(path.as_bytes()), base(path));
            let query = Query::new(q);
            let bound = query
                .locate(path, at, m, &mut Scratch::default())
                .map(Found::upper);
            let exact = query.score(path, at, m, &mut Scratch::default(), None);
            assert_eq!(bound, exact, "{q} in {path}");
        }
    }

    /// The sparse DP finds exactly the dense DP's score, on random paths and
    /// queries (half of them subsequences of the path, so long queries match).
    #[test]
    fn sparse_equals_dense() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as usize % n
        };
        let alphabet: Vec<char> = "aabbc_-./AB1\u{e9}x ".chars().collect();
        let word = |next: &mut dyn FnMut(usize) -> usize, max: usize| -> String {
            let len = 1 + next(max);
            (0..len).map(|_| alphabet[next(alphabet.len())]).collect()
        };
        let mut compared = 0;
        for _ in 0..if cfg!(miri) { 40 } else { 20_000 } {
            let path = word(&mut next, 30);
            let query = if next(2) == 0 {
                word(&mut next, 3)
            } else {
                let mut kept: String = path.chars().filter(|_| next(3) == 0).take(8).collect();
                if kept.is_empty() {
                    kept.push('a');
                }
                kept
            };
            let (h, mut s) = (path.as_bytes(), Scratch::default());
            for from in [0, base(&path)] {
                let (dense, sparse) = if query.is_ascii() {
                    sparse_and_dense::<true>(&query, h, from, &mut s)
                } else {
                    sparse_and_dense::<false>(&query, h, from, &mut s)
                };
                assert_eq!(sparse, dense, "{query:?} in {path:?} from {from}");
                compared += usize::from(dense.is_some());
            }
        }
        assert!(compared > 1000 || cfg!(miri), "only {compared} compared");
    }

    /// The dense and the sparse score of `text` in `path[from..]`, if it matches.
    fn sparse_and_dense<const ASCII: bool>(
        text: &str,
        path: &[u8],
        from: usize,
        scratch: &mut Scratch,
    ) -> (Option<i32>, Option<i32>) {
        let query = Query::new(text);
        let Some(region) = query.bounds::<ASCII>(path, from, scratch) else {
            return (None, None);
        };
        let n = region.stop - region.start + 1;
        (
            Some(query.dp::<ASCII>(path, region.start, n, scratch, None)),
            Some(query.sparse::<ASCII>(path, region.stop, scratch)),
        )
    }

    /// A non-ASCII query character matches its whole UTF-8 sequence, never
    /// bytes taken from different characters (`é` is `C3 A9`; `Ã©` is
    /// `C3 83 C2 A9`).
    #[test]
    fn non_ascii_matches_whole_characters() {
        assert_eq!(s("é", "docs/Ã©.md"), None, "no byte-level match");
        assert_eq!(at("é", "docs/café.md"), [8]);
        assert_eq!(at("cé", "café"), [0, 3], "marks start characters");
        assert_eq!(at("éa", "éa"), [0, 2], "a run after a 2-byte character");
        let long = format!("{}/é/x", "a".repeat(5000));
        assert_eq!(at("éx", &long).len(), 2, "the greedy window too");
        assert!(s("É", "é").is_none(), "only ASCII folds case");
        assert!(s("日本", "src/日/本.rs").is_some(), "3-byte characters");
        assert!(s("本日", "src/日/本.rs").is_none(), "in order");
    }

    /// On every (query, path) pair the DP placement is valid (in order, each
    /// byte matches) and scores at least the greedy window's placement.
    #[test]
    fn dp_dominates_window_and_positions_are_valid() {
        let paths = [
            "crates/input/src/paint.rs",
            "docs/café/naïve-é.md",
            "日本/語.txt",
            "src/sources/git/source.rs",
            "a/b_c/dE/f-g.h",
            "tests/testsuite/cargo_info/out/Cargo.toml",
            "aaaa/aaaa/aaab",
        ];
        let queries = [
            "s", "src", "ae", "gs", "car", "toml", "pr", "bcd", "aab", "aaaa", "é", "fé", "ïe",
            "本語", "日t",
        ];
        for path in paths {
            for q in queries {
                if q.is_ascii() {
                    check::<true>(q, path);
                } else {
                    check::<false>(q, path);
                }
            }
        }
    }

    /// One (query, path) pair through the instance the query takes.
    fn check<const ASCII: bool>(q: &str, path: &str) {
        let h = path.as_bytes();
        let query = Query::new(q);
        let Some(b) = query.bounds::<ASCII>(h, 0, &mut Scratch::default()) else {
            return;
        };
        let mut pos = Vec::new();
        let n = b.stop - b.start + 1;
        let dp = query.dp::<ASCII>(h, b.start, n, &mut Scratch::default(), Some(&mut pos));
        assert!(
            pos.windows(2).all(|w| w[0] < w[1]),
            "{q} in {path}: {pos:?}"
        );
        assert_eq!(pos.len(), q.chars().count(), "{q} in {path}");
        for (&p, c) in pos.iter().zip(q.chars()) {
            let at = &path[p..];
            assert!(
                at.chars()
                    .next()
                    .is_some_and(|a| a.eq_ignore_ascii_case(&c)),
                "{q} in {path}: {pos:?}"
            );
        }
        let greedy = query.window::<ASCII>(h, b, None);
        assert!(dp >= greedy, "{q} in {path}: dp {dp} < window {greedy}");
    }
}
