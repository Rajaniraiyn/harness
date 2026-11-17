//! Byte search via [`memchr`] — runtime AVX2/NEON/SSE2 when available, else SWAR.
//!
//! Prefer this over hand-rolled arch intrinsics: same (or better) throughput,
//! smaller binary, Kani/Miri-safe without cfg mazes.

use memchr::{memchr, memchr_iter, memrchr};

/// First `needle` in `hay`, or `None`.
#[inline]
pub(crate) fn find_byte(hay: &[u8], needle: u8) -> Option<usize> {
    memchr(needle, hay)
}

/// Count occurrences of `needle`.
#[inline]
pub(crate) fn count_byte(hay: &[u8], needle: u8) -> usize {
    memchr_iter(needle, hay).count()
}

/// Last `needle` in `hay`, or `None`.
#[inline]
pub(crate) fn rfind_byte(hay: &[u8], needle: u8) -> Option<usize> {
    memrchr(needle, hay)
}

/// `true` if `hay` contains `needle`.
#[inline]
pub(crate) fn contains_byte(hay: &[u8], needle: u8) -> bool {
    memchr(needle, hay).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_first() {
        assert_eq!(find_byte(b"", b'a'), None);
        assert_eq!(find_byte(b"abc", b'b'), Some(1));
        assert_eq!(find_byte(b"abc", b'z'), None);
    }

    #[test]
    fn finds_across_vector_lanes() {
        let mut buf = vec![b'x'; 64];
        buf[17] = b'\n';
        assert_eq!(find_byte(&buf, b'\n'), Some(17));
        assert_eq!(count_byte(&buf, b'\n'), 1);
        buf[40] = b'\n';
        assert_eq!(count_byte(&buf, b'\n'), 2);
        assert_eq!(rfind_byte(&buf, b'\n'), Some(40));
    }

    #[test]
    fn contains_and_empty() {
        assert!(!contains_byte(b"abc", b'\n'));
        assert!(contains_byte(b"a\nb", b'\n'));
        assert_eq!(count_byte(b"", b'\n'), 0);
    }

    #[test]
    fn memchr2_cr_or_lf() {
        assert_eq!(memchr::memchr2(b'\r', b'\n', b"ab\rcd"), Some(2));
        assert_eq!(memchr::memchr2(b'\r', b'\n', b"ab\ncd"), Some(2));
        assert_eq!(memchr::memchr2(b'\r', b'\n', b"abcd"), None);
    }
}
