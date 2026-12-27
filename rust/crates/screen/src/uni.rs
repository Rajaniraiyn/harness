//! How a printed char joins the cluster before it, and its width.

use alloc::string::String;

/// Columns of a cluster that starts with `c`.
pub(crate) fn char_cols(c: char) -> usize {
    if c.is_ascii() {
        return usize::from(!c.is_ascii_control());
    }
    let mut b = [0; 4];
    text::grapheme_cols(c.encode_utf8(&mut b))
}

/// Whether `c` continues the grapheme cluster `prev` (no boundary between).
/// `scratch` is reused to avoid an allocation per printed char.
pub(crate) fn joins(prev: &str, c: char, scratch: &mut String) -> bool {
    if prev.is_empty() || (c.is_ascii() && prev.is_ascii()) {
        return false;
    }
    scratch.clear();
    scratch.push_str(prev);
    scratch.push(c);
    !text::is_boundary(scratch, prev.len())
}
