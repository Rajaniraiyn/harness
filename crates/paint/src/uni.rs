//! The Unicode seam: segmentation, widths and sanitizing come from `text`,
//! except under Kani, where an ASCII model stands in (the Unicode tables are
//! out of scope for the model checker; see docs/VERIFICATION.md).

/// `(byte offset, cluster)` pairs.
#[cfg(not(kani))]
pub(crate) fn grapheme_indices(s: &str) -> impl Iterator<Item = (usize, &str)> {
    text::grapheme_indices(s)
}

/// Display columns of one cluster as painted.
#[cfg(not(kani))]
pub(crate) fn grapheme_cols(g: &str) -> usize {
    text::grapheme_cols(g)
}

/// Display columns of `s` as painted.
#[cfg(not(kani))]
pub(crate) fn cols(s: &str) -> usize {
    text::cols(s)
}

/// Whether a cluster starts at `at`.
#[cfg(not(kani))]
pub(crate) fn is_boundary(s: &str, at: usize) -> bool {
    text::is_boundary(s, at)
}

/// The escape sequence at the start of `s`.
#[cfg(not(kani))]
pub(crate) fn escape(s: &[u8]) -> (usize, text::Escape) {
    text::escape(s)
}

/// All bytes printable ASCII.
#[cfg(not(kani))]
pub(crate) fn plain_ascii(s: &str) -> bool {
    text::plain_ascii(s)
}

/// Append `s` made safe to paint (no controls, tabs as spaces).
#[cfg(not(kani))]
pub(crate) fn visible(s: &str, out: &mut String) {
    text::visible(s, out);
}

/// Remove escape sequences.
#[cfg(not(kani))]
pub(crate) fn strip_escapes(s: &str) -> String {
    text::strip_escapes(s)
}

/// ASCII model: every char is a cluster.
#[cfg(kani)]
pub(crate) fn grapheme_indices(s: &str) -> impl Iterator<Item = (usize, &str)> {
    s.char_indices().map(|(i, c)| (i, &s[i..i + c.len_utf8()]))
}

/// ASCII model: one column per cluster (four for a tab).
#[cfg(kani)]
pub(crate) fn grapheme_cols(g: &str) -> usize {
    if g == "\t" { text::TAB_COLS } else { 1 }
}

/// ASCII model.
#[cfg(kani)]
pub(crate) fn cols(s: &str) -> usize {
    grapheme_indices(s).map(|(_, g)| grapheme_cols(g)).sum()
}

/// ASCII model.
#[cfg(kani)]
pub(crate) fn is_boundary(s: &str, at: usize) -> bool {
    s.is_char_boundary(at)
}

/// ASCII model: an escape is one byte.
#[cfg(kani)]
pub(crate) fn escape(_: &[u8]) -> (usize, text::Escape) {
    (1, text::Escape::Other)
}

/// ASCII model.
#[cfg(kani)]
pub(crate) fn plain_ascii(s: &str) -> bool {
    s.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

/// ASCII model: controls become `?`, tabs spaces.
#[cfg(kani)]
pub(crate) fn visible(s: &str, out: &mut String) {
    for c in s.chars() {
        match c {
            '\t' => out.push_str("    "),
            c if c.is_control() => out.push('?'),
            c => out.push(c),
        }
    }
}

/// ASCII model: escapes are not modelled.
#[cfg(kani)]
pub(crate) fn strip_escapes(s: &str) -> String {
    s.to_owned()
}
