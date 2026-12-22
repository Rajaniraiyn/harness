//! Properties of segmentation and width. See docs/VERIFICATION.md.

use crate::{
    cols, grapheme_cols, grapheme_end, grapheme_start, graphemes, is_boundary, next_boundary,
    prev_boundary, visible,
};

/// Boundary functions agree with full segmentation, and stepping is reversible.
pub(crate) fn prop_boundaries(s: &str) {
    let mut expected: Vec<usize> = crate::grapheme_indices(s).map(|(i, _)| i).collect();
    expected.push(s.len());
    for at in 0..=s.len() {
        assert_eq!(
            is_boundary(s, at),
            expected.contains(&at),
            "is_boundary({s:?}, {at})"
        );
    }
    for w in expected.windows(2) {
        assert_eq!(
            next_boundary(s, w[0]),
            w[1],
            "next_boundary({s:?}, {})",
            w[0]
        );
        assert_eq!(
            prev_boundary(s, w[1]),
            w[0],
            "prev_boundary({s:?}, {})",
            w[1]
        );
    }
    for at in 0..=s.len() {
        let end = grapheme_end(s, at);
        let start = grapheme_start(s, at);
        assert!(
            is_boundary(s, end) && is_boundary(s, start),
            "rounding lands on boundaries"
        );
        assert!(
            start <= at.min(s.len()) && at.min(s.len()) <= end,
            "rounding brackets at"
        );
        assert_eq!(grapheme_end(s, end), end, "grapheme_end idempotent");
    }
    assert_eq!(
        next_boundary(s, s.len() + 7),
        s.len(),
        "past the end clamps"
    );
    assert_eq!(prev_boundary(s, 0), 0, "before the start clamps");
}

/// `visible` never emits a control and keeps the column count.
pub(crate) fn prop_visible(s: &str) {
    let mut out = String::new();
    visible(s, &mut out);
    assert!(
        !out.chars().any(char::is_control),
        "visible({s:?}) = {out:?} has a control"
    );
    assert_eq!(cols(&out), cols(s), "visible keeps columns for {s:?}");
    // Cluster by cluster, as painted: a control char replaces its cluster.
    let by_cluster: String = graphemes(s)
        .map(|g| match g.chars().next() {
            Some('\t') => "    ".to_owned(),
            Some(c) if c.is_control() => "?".to_owned(),
            _ => g.to_owned(),
        })
        .collect();
    assert_eq!(out, by_cluster);
    let sum: usize = graphemes(s).map(grapheme_cols).sum();
    assert_eq!(cols(s), sum, "cols fast path equals the sum");
}

#[cfg(test)]
mod tests {
    use super::{prop_boundaries, prop_visible};
    use crate::{TAB_COLS, col_to_offset, cols, strip_escapes};

    #[test]
    fn boundaries() {
        bolero::check!()
            .with_type::<String>()
            .for_each(|s| prop_boundaries(s));
    }

    #[test]
    fn visible_is_safe() {
        bolero::check!()
            .with_type::<String>()
            .for_each(|s| prop_visible(s));
    }

    #[test]
    fn known_clusters() {
        for s in [
            "a\r\nb",
            "e\u{301}x",
            "🇫🇷🇩🇪",
            "👩‍👩‍👧",
            "한국어",
            "a\u{200d}b",
            "\u{1f44d}\u{1f3fd}",
        ] {
            prop_boundaries(s);
            prop_visible(s);
        }
        assert_eq!(cols("\t"), TAB_COLS);
        assert_eq!(cols("ab"), 2);
        assert_eq!(cols("한"), 2);
        assert_eq!(cols("e\u{301}"), 1);
        assert_eq!(cols("\x1b"), 1);
    }

    #[test]
    fn escapes_stripped() {
        assert_eq!(strip_escapes("\x1b[1;32m> \x1b[0m"), "> ");
        assert_eq!(strip_escapes("\x1b]133;A\x07$ "), "$ ");
        assert_eq!(strip_escapes("\x1b]0;t\x1b\\x"), "x");
        assert_eq!(strip_escapes("\x1b(Bok"), "ok");
        assert_eq!(strip_escapes("\x1b"), "");
    }

    #[test]
    fn col_offsets() {
        assert_eq!(col_to_offset("abc", 1), 1);
        assert_eq!(col_to_offset("한국", 1), 0);
        assert_eq!(col_to_offset("한국", 2), 3);
        assert_eq!(col_to_offset("ab", 9), 2);
    }
}

// Kani: the ASCII fast paths only. The Unicode tables are out of Kani's scope
// (they trip a codegen bug, and the property tests cover them against full
// segmentation), see VERIFICATION.md.
#[cfg(kani)]
mod proofs {
    use crate::{ascii_pair_boundary, plain_ascii, plain_word};

    /// Between two ASCII bytes the fast path says "boundary" exactly when the
    /// pair is not CR LF, and it never answers for a non-ASCII neighbour.
    #[kani::proof]
    fn ascii_pair_rule() {
        let bytes: [u8; 3] = kani::any();
        let at: usize = kani::any();
        kani::assume(at <= 3);
        match ascii_pair_boundary(&bytes, at) {
            Some(b) => {
                let (x, y) = (bytes[at - 1], bytes[at]);
                assert!(x.is_ascii() && y.is_ascii());
                assert_eq!(b, !(x == b'\r' && y == b'\n'));
            }
            None => {
                assert!(at == 0 || at == 3 || !bytes[at - 1].is_ascii() || !bytes[at].is_ascii())
            }
        }
    }

    /// Eight bytes at once are what each of them is: for all of them.
    #[kani::proof]
    #[kani::unwind(9)]
    fn plain_word_is_eight_bytes() {
        let bytes: [u8; 8] = kani::any();
        assert_eq!(
            plain_word(bytes),
            bytes.iter().all(|b| (0x20..=0x7e).contains(b))
        );
    }

    /// `plain_ascii` holds exactly for printable ASCII (one column per byte).
    #[kani::proof]
    #[kani::unwind(5)]
    fn plain_ascii_is_printable() {
        let bytes: [u8; 4] = kani::any();
        kani::assume(bytes.is_ascii());
        let s = core::str::from_utf8(&bytes).unwrap();
        assert_eq!(
            plain_ascii(s),
            bytes.iter().all(|b| (0x20..=0x7e).contains(b))
        );
    }
}
