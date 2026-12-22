//! The Unicode seam: cluster joining and widths come from `text`, except under
//! Kani, where an ASCII model stands in (the Unicode tables are out of scope
//! for the model checker; see docs/VERIFICATION.md).

/// Columns of a cluster that starts with `c`.
#[cfg(not(kani))]
pub(crate) fn char_cols(c: char) -> usize {
    if c.is_ascii() {
        return usize::from(!c.is_ascii_control());
    }
    let mut b = [0; 4];
    text::grapheme_cols(c.encode_utf8(&mut b))
}

/// Columns of a whole cluster.
#[cfg(not(kani))]
pub(crate) fn cluster_cols(s: &str) -> usize {
    text::grapheme_cols(s)
}

/// Whether `c` continues the grapheme cluster `prev` (no boundary between).
/// `scratch` is reused to avoid an allocation per printed char.
#[cfg(not(kani))]
pub(crate) fn joins(prev: &str, c: char, scratch: &mut String) -> bool {
    if prev.is_empty() || (c.is_ascii() && prev.is_ascii()) {
        return false;
    }
    scratch.clear();
    scratch.push_str(prev);
    scratch.push(c);
    !text::is_boundary(scratch, prev.len())
}

/// ASCII model: every char is one column and starts its own cluster.
#[cfg(kani)]
pub(crate) fn char_cols(c: char) -> usize {
    usize::from(!c.is_control())
}

/// ASCII model: one column.
#[cfg(kani)]
pub(crate) fn cluster_cols(_: &str) -> usize {
    1
}

/// ASCII model: nothing joins.
#[cfg(kani)]
pub(crate) fn joins(_: &str, _: char, _: &mut String) -> bool {
    false
}
