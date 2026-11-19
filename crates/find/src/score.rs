//! Fuzzy path scoring: an in-order subsequence, scored fzf-style (match,
//! boundary and consecutive bonuses, gap penalties) over the shortest window
//! that ends at the first complete match.

const MATCH: i32 = 16;
const GAP_START: i32 = -3;
const GAP_EXTEND: i32 = -1;
/// After `/` or at the start.
const BONUS_SEGMENT: i32 = 10;
/// After `_ - .` or a space.
const BONUS_WORD: i32 = 8;
/// `camelCase` hump or a letter→digit edge.
const BONUS_CAMEL: i32 = 7;
const BONUS_CONSECUTIVE: i32 = 4;
/// The whole match is in the last segment.
const BONUS_NAME: i32 = 24;
/// The last segment (or its stem before the first `.`) equals the query.
const BONUS_EXACT: i32 = 64;

/// Bit per character class: `a`–`z` (case-folded), digit, `.`, `/`, `_`, `-`,
/// non-ASCII. A path can match only if it has every class the query has.
pub(crate) fn mask(s: &[u8]) -> u32 {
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

/// A query prepared for scoring many paths.
pub(crate) struct Query<'a> {
    q: &'a [u8],
    /// Smart case: exact when the query has an uppercase ASCII letter.
    exact_case: bool,
    mask: u32,
}

impl<'a> Query<'a> {
    pub(crate) fn new(q: &'a str) -> Self {
        Self {
            q: q.as_bytes(),
            exact_case: q.bytes().any(|b| b.is_ascii_uppercase()),
            mask: mask(q.as_bytes()),
        }
    }

    #[inline]
    fn eq(&self, hay: u8, q: u8) -> bool {
        if self.exact_case {
            hay == q
        } else {
            hay.eq_ignore_ascii_case(&q)
        }
    }

    /// Score of `path` whose last segment starts at `base` (with `mask`), or
    /// `None` when the query is not a subsequence. A match inside the last
    /// segment beats one spread over the path.
    pub(crate) fn score(&self, path: &str, base: usize, mask: u32) -> Option<i32> {
        if self.mask & !mask != 0 {
            return None;
        }
        let h = path.as_bytes();
        let s = match self.window(h, base) {
            Some(s) => s + BONUS_NAME,
            None => self.window(h, 0)?,
        };
        let name = path[base..].trim_end_matches('/');
        let stem = name.split('.').next().unwrap_or(name);
        let exact = [name, stem]
            .iter()
            .any(|n| n.len() == self.q.len() && n.bytes().zip(self.q).all(|(a, &b)| self.eq(a, b)));
        Some(if exact { s + BONUS_EXACT } else { s })
    }

    /// Score of the shortest window of `h[from..]` holding the query: the
    /// first complete forward match fixes its end, a backward pass its start.
    fn window(&self, h: &[u8], from: usize) -> Option<i32> {
        let q = self.q;
        if q.is_empty() {
            return None;
        }
        let mut qi = 0;
        let mut end = None;
        for (i, &b) in h.iter().enumerate().skip(from) {
            if self.eq(b, q[qi]) {
                qi += 1;
                if qi == q.len() {
                    end = Some(i);
                    break;
                }
            }
        }
        let end = end?;
        let mut qi = q.len();
        let mut start = end;
        for i in (from..=end).rev() {
            if self.eq(h[i], q[qi - 1]) {
                qi -= 1;
                if qi == 0 {
                    start = i;
                    break;
                }
            }
        }
        let mut score = 0;
        let mut qi = 0;
        let mut prev_hit = false;
        let mut in_gap = false;
        for i in start..=end {
            if qi < q.len() && self.eq(h[i], q[qi]) {
                let mut bonus = boundary(h, i);
                if prev_hit {
                    bonus = bonus.max(BONUS_CONSECUTIVE);
                }
                // The first character's boundary counts double.
                score += MATCH + if qi == 0 { 2 * bonus } else { bonus };
                qi += 1;
                prev_hit = true;
                in_gap = false;
            } else {
                score += if in_gap { GAP_EXTEND } else { GAP_START };
                prev_hit = false;
                in_gap = true;
            }
        }
        Some(score)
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
    use super::*;

    fn s(q: &str, path: &str) -> Option<i32> {
        let base = path.trim_end_matches('/').rfind('/').map_or(0, |i| i + 1);
        Query::new(q).score(path, base, mask(path.as_bytes()))
    }

    #[test]
    fn subsequence_and_prefilter() {
        assert!(s("mr", "src/main.rs").is_some());
        assert!(s("rm", "src/xyz").is_none(), "prefilter: no `m`");
        assert!(s("sm", "src/xyz/m").is_some());
        assert!(s("zz", "src/z").is_none(), "one `z` only");
    }

    #[test]
    fn bonuses_order_candidates() {
        // Boundaries beat mid-word; names beat spread; exact names win.
        assert!(s("fb", "foo_bar") > s("fb", "fooxbar"));
        assert!(s("main", "a/main.rs") > s("main", "m/a/i/n.rs"));
        assert!(s("main", "a/main.rs") > s("main", "a/mainly.rs"));
        assert!(s("fb", "FooBar") > s("fb", "Foobar"), "camel hump");
    }
}
