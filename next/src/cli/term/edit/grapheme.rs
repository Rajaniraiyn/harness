//! Grapheme and display-width services.
//!
//! Phase 0 approximation: a cluster is a base character followed by combining marks,
//! variation selectors, tag characters, emoji modifiers, and anything joined by a zero-width
//! joiner; two regional indicators pair into one flag; CR LF is one cluster. Widths are
//! 0 / 1 / 2 by a handful of ranges.
//!
// U10: replaced by the generated runs table (`start << 7 | width << 5 | class`), which also
// retires the `unicode-width` crate; the signatures stay.

const ZWJ: char = '\u{200D}';
const VS16: char = '\u{FE0F}';

/// Whether `c` extends the cluster it follows (combining mark, joiner, selector, modifier, tag).
fn is_extend(c: char) -> bool {
    matches!(c,
        '\u{0300}'..='\u{036F}'
        | '\u{1AB0}'..='\u{1AFF}'
        | '\u{1DC0}'..='\u{1DFF}'
        | '\u{200C}'..='\u{200D}'
        | '\u{20D0}'..='\u{20FF}'
        | '\u{FE00}'..='\u{FE0F}'
        | '\u{FE20}'..='\u{FE2F}'
        | '\u{1F3FB}'..='\u{1F3FF}'
        | '\u{E0020}'..='\u{E007F}'
        | '\u{E0100}'..='\u{E01EF}')
}

fn is_regional_indicator(c: char) -> bool {
    matches!(c, '\u{1F1E6}'..='\u{1F1FF}')
}

fn is_control(c: char) -> bool {
    matches!(c, '\0'..='\u{1F}' | '\u{7F}'..='\u{9F}')
}

/// Display columns of one character taken alone.
fn char_width(c: char) -> usize {
    if is_control(c) || is_extend(c) {
        0
    } else if matches!(c,
        '\u{1100}'..='\u{115F}'
        | '\u{2E80}'..='\u{303E}'
        | '\u{3041}'..='\u{33FF}'
        | '\u{3400}'..='\u{4DBF}'
        | '\u{4E00}'..='\u{9FFF}'
        | '\u{A000}'..='\u{A4CF}'
        | '\u{AC00}'..='\u{D7A3}'
        | '\u{F900}'..='\u{FAFF}'
        | '\u{FE30}'..='\u{FE6F}'
        | '\u{FF00}'..='\u{FF60}'
        | '\u{FFE0}'..='\u{FFE6}'
        | '\u{1F300}'..='\u{1F64F}'
        | '\u{1F680}'..='\u{1F6FF}'
        | '\u{1F900}'..='\u{1FAFF}'
        | '\u{20000}'..='\u{3FFFD}')
    {
        2
    } else {
        1
    }
}

/// Display columns of one cluster: its widest character, or 2 when it asks for emoji
/// presentation.
fn cluster_width(g: &str) -> usize {
    if g.contains(VS16) {
        return 2;
    }
    g.chars().map(char_width).max().unwrap_or(0)
}

/// Splits a string into grapheme clusters, in order, covering it exactly.
#[derive(Clone, Debug)]
struct Graphemes<'a> {
    rest: &'a str,
}

impl<'a> Iterator for Graphemes<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        let mut chars = self.rest.char_indices();
        let (_, first) = chars.next()?;
        let mut end = first.len_utf8();
        let mut prev = first;
        let mut indicators = usize::from(is_regional_indicator(first));
        for (i, c) in chars {
            let joins = is_extend(c)
                || prev == ZWJ
                || (first == '\r' && c == '\n' && end == 1)
                || (indicators == 1 && is_regional_indicator(c));
            if !joins {
                break;
            }
            indicators += usize::from(is_regional_indicator(c));
            prev = c;
            end = i + c.len_utf8();
        }
        let (cluster, rest) = self.rest.split_at(end);
        self.rest = rest;
        Some(cluster)
    }
}

/// Iterates the extended grapheme clusters of `s`; the pieces concatenate back to `s`.
///
/// Phase 0 uses an approximation of UAX #29 (see the module docs).
pub(crate) fn graphemes(s: &str) -> impl Iterator<Item = &str> + '_ {
    Graphemes { rest: s }
}

/// The display width of `s` in terminal columns: 0 for control characters and combining
/// sequences, 2 for wide, fullwidth and emoji clusters, otherwise 1 per cluster.
#[must_use]
pub(crate) fn width(s: &str) -> usize {
    graphemes(s).map(cluster_width).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(s: &str) -> Vec<&str> {
        graphemes(s).collect()
    }

    #[test]
    fn ascii_and_empty() {
        assert_eq!(split("abc"), ["a", "b", "c"]);
        assert_eq!(split(""), [] as [&str; 0]);
    }

    #[test]
    fn combining_marks_join() {
        assert_eq!(split("e\u{301}x"), ["e\u{301}", "x"]);
    }

    #[test]
    fn zwj_sequence_is_one_cluster() {
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        assert_eq!(split(family), [family]);
        assert_eq!(width(family), 2);
    }

    #[test]
    fn flags_pair_up() {
        assert_eq!(split("\u{1F1FA}\u{1F1F8}\u{1F1EB}\u{1F1F7}").len(), 2);
    }

    #[test]
    fn crlf_is_one() {
        assert_eq!(split("a\r\nb"), ["a", "\r\n", "b"]);
    }

    #[test]
    fn widths() {
        assert_eq!(width("abc"), 3);
        assert_eq!(width("日本"), 4);
        assert_eq!(width("e\u{301}"), 1);
        assert_eq!(width("a\tb"), 2);
        assert_eq!(width("\u{2764}\u{FE0F}"), 2);
        assert_eq!(width("🚀"), 2);
    }

    #[test]
    fn matches_unicode_width_on_ascii_and_cjk() {
        use unicode_width::UnicodeWidthStr;
        let ascii: String = (0x20u8..0x7F).map(char::from).collect();
        for s in [
            ascii.as_str(),
            "日本語のテキスト",
            "한국어",
            "中文字符",
            "ＡＢＣ",
            "mixed 日本 text",
        ] {
            assert_eq!(width(s), UnicodeWidthStr::width(s), "{s}");
        }
    }

    #[test]
    fn clusters_match_unicode_segmentation_on_simple_text() {
        use unicode_segmentation::UnicodeSegmentation;
        let s = "héllo e\u{301} wörld 日本";
        assert_eq!(split(s), s.graphemes(true).collect::<Vec<_>>());
    }
}
