//! The one seam between the editor and Unicode tables.
//!
//! Normal builds use `text` (UAX #29 clusters, East Asian Width). Under Kani
//! the same functions are an ASCII model (every char boundary is a cluster
//! boundary except inside `\r\n`, one column per byte): the tables are out of
//! scope for bounded proofs and crash the model checker, while the editor
//! logic built on top of them is exactly what the proofs cover.

#[cfg(not(kani))]
pub(crate) use text::{
    col_to_offset, cols, grapheme_end, grapheme_start, is_boundary, next_boundary, prev_boundary,
};

/// Word characters for word motions: alphanumeric or `_`.
#[cfg(not(kani))]
pub(crate) fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

#[cfg(kani)]
pub(crate) use model::{
    col_to_offset, cols, grapheme_end, grapheme_start, is_boundary, is_word, next_boundary,
    prev_boundary,
};

#[cfg(kani)]
mod model {
    fn floor(s: &str, at: usize) -> usize {
        let mut at = at.min(s.len());
        while !s.is_char_boundary(at) {
            at -= 1;
        }
        at
    }

    pub(crate) fn is_boundary(s: &str, at: usize) -> bool {
        let b = s.as_bytes();
        at <= s.len()
            && s.is_char_boundary(at)
            && !(at > 0 && at < b.len() && b[at - 1] == b'\r' && b[at] == b'\n')
    }

    pub(crate) fn next_boundary(s: &str, at: usize) -> usize {
        let mut at = floor(s, at);
        if at >= s.len() {
            return s.len();
        }
        at += 1;
        while !is_boundary(s, at) {
            at += 1;
        }
        at
    }

    pub(crate) fn prev_boundary(s: &str, at: usize) -> usize {
        let mut at = floor(s, at);
        if at == 0 {
            return 0;
        }
        at -= 1;
        while !is_boundary(s, at) {
            at -= 1;
        }
        at
    }

    pub(crate) fn grapheme_end(s: &str, at: usize) -> usize {
        if is_boundary(s, at) {
            at.min(s.len())
        } else {
            next_boundary(s, at)
        }
    }

    pub(crate) fn grapheme_start(s: &str, at: usize) -> usize {
        if is_boundary(s, at) {
            at.min(s.len())
        } else {
            prev_boundary(s, at)
        }
    }

    pub(crate) fn cols(s: &str) -> usize {
        s.len()
    }

    pub(crate) fn col_to_offset(line: &str, col: usize) -> usize {
        floor(line, col)
    }

    pub(crate) fn is_word(c: char) -> bool {
        c.is_ascii_alphanumeric() || c == '_'
    }
}
