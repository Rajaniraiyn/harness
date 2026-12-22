//! The Unicode seam: segmentation, widths and sanitizing come from `text`.
//! Under Kani an ASCII model stands in for what the proofs reach (the Unicode
//! tables are out of scope for the model checker; see docs/VERIFICATION.md).

pub(crate) use text::{
    col_to_offset, cols, escape, is_boundary, plain_ascii, strip_escapes, visible,
};

#[cfg(not(kani))]
pub(crate) use text::{grapheme_cols, grapheme_indices};

#[cfg(kani)]
pub(crate) use model::{grapheme_cols, grapheme_indices};

#[cfg(kani)]
mod model {
    /// Every char is a cluster.
    pub(crate) fn grapheme_indices(s: &str) -> impl Iterator<Item = (usize, &str)> {
        s.char_indices().map(|(i, c)| (i, &s[i..i + c.len_utf8()]))
    }

    /// One column per cluster (four for a tab).
    pub(crate) fn grapheme_cols(g: &str) -> usize {
        if g == "\t" { text::TAB_COLS } else { 1 }
    }
}
