//! Extended grapheme clusters (UAX #29) and terminal column widths, over one compact table.
//!
//! [`table::RUNS`] folds what the rules read (`Grapheme_Cluster_Break`,
//! `Extended_Pictographic`, `Indic_Conjunct_Break`) into one [`Class`] per run of code points,
//! and beside it the columns the character takes alone, 4 bytes a run:
//! `start << 7 | width << 5 | class` (`scripts/gen-grapheme.py` regenerates it from the UCD).
//! The rules are GB3-GB13 and GB999 of UAX #29 for extended clusters, the `GB9c` conjunct rule
//! included. Checked once against `GraphemeBreakTest.txt` 17.0.0 when generated (the file is not
//! kept), and on every test run against `unicode-segmentation` and `unicode-width` of the same
//! Unicode version, on every code point and on random strings.
//!
//! A cluster is as wide as `unicode-width` says its string is: the sum of its characters, except
//! that an emoji sequence (presentation selector, joiner or skin-tone modifier on a pictograph)
//! is two columns, and a text presentation selector on a wide emoji makes it one.
//! Ligatures that span clusters (Arabic lam-alef, Hebrew alef-lamed and the like) are not
//! merged: a terminal lays those out one cell a character anyway.

mod table;

/// What the boundary rules need to know about a code point.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Class {
    Other,
    Cr,
    Lf,
    Control,
    /// `Grapheme_Cluster_Break=Extend`, not in an Indic conjunct.
    Extend,
    /// Extend with `Indic_Conjunct_Break=Extend`.
    ExtendInCb,
    /// Extend with `Indic_Conjunct_Break=Linker` (a virama).
    Linker,
    /// U+200D (also `Indic_Conjunct_Break=Extend`).
    Zwj,
    RegionalIndicator,
    Prepend,
    SpacingMark,
    /// Hangul leading consonant (choseong).
    L,
    /// Hangul vowel (jungseong).
    V,
    /// Hangul trailing consonant (jongseong).
    T,
    /// A Hangul syllable, LV or LVT: only in the table, resolved arithmetically.
    Syllable,
    /// `Extended_Pictographic`.
    Pictographic,
    /// `Indic_Conjunct_Break=Consonant`.
    Consonant,
    /// Hangul syllable without a trailing consonant.
    Lv,
    /// Hangul syllable with one.
    Lvt,
}

/// Table class numbers (`scripts/gen-grapheme.py` uses the same order).
const CLASSES: [Class; 17] = [
    Class::Other,
    Class::Cr,
    Class::Lf,
    Class::Control,
    Class::Extend,
    Class::ExtendInCb,
    Class::Linker,
    Class::Zwj,
    Class::RegionalIndicator,
    Class::Prepend,
    Class::SpacingMark,
    Class::L,
    Class::V,
    Class::T,
    Class::Syllable,
    Class::Pictographic,
    Class::Consonant,
];

/// Run start in a table entry: the entry shifted down past the width and the class.
const fn start(run: u32) -> u32 {
    run >> 7
}

/// Class and width lookups, remembering the last table run: text mostly stays in one script,
/// so most lookups are two compares.
#[derive(Clone, Debug)]
struct Lookup {
    /// The run `[lo, hi)`, its class and its width.
    lo: u32,
    hi: u32,
    class: Class,
    width: usize,
}

impl Lookup {
    const fn new() -> Self {
        Self {
            lo: 0,
            hi: 0,
            class: Class::Other,
            width: 1,
        }
    }

    /// The class of `ch` and the columns it takes alone.
    fn get(&mut self, ch: char) -> (Class, usize) {
        let cp = u32::from(ch);
        if cp < 0x80 {
            return match cp {
                0x0a => (Class::Lf, 0),
                0x0d => (Class::Cr, 0),
                0x20..0x7f => (Class::Other, 1),
                _ => (Class::Control, 0),
            };
        }
        if !(self.lo..self.hi).contains(&cp) {
            // The last run starting at or before `cp`, among those that
            // overlap its block (the first run starts at U+0080).
            let block = (cp >> table::BLOCK_SHIFT) as usize;
            let last = usize::from(table::BLOCKS[table::BLOCKS.len() - 1]);
            let (from, to) = match (table::BLOCKS.get(block), table::BLOCKS.get(block + 1)) {
                (Some(&from), Some(&to)) => (usize::from(from), usize::from(to) + 1),
                (Some(&from), None) => (usize::from(from), table::RUNS.len()),
                (None, _) => (last, table::RUNS.len()),
            };
            let i = from + table::RUNS[from..to].partition_point(|&r| start(r) <= cp) - 1;
            let run = table::RUNS[i];
            self.lo = start(run);
            self.hi = table::RUNS.get(i + 1).map_or(0x11_0000, |&r| start(r));
            self.class = CLASSES[(run & 31) as usize];
            self.width = (run >> 5 & 3) as usize;
        }
        match self.class {
            Class::Syllable if (cp - 0xAC00) % 28 == 0 => (Class::Lv, self.width),
            Class::Syllable => (Class::Lvt, self.width),
            class => (class, self.width),
        }
    }
}

const fn extends(class: Class) -> bool {
    matches!(class, Class::Extend | Class::ExtendInCb | Class::Linker)
}

/// `Indic_Conjunct_Break=Extend` (`GB9c` skips these between consonant and linker).
const fn incb_extend(class: Class) -> bool {
    matches!(class, Class::ExtendInCb | Class::Zwj)
}

/// The decision for the pair `before | after`, or which context decides it.
enum Pair {
    Join,
    Split,
    /// `GB9c`: joined after `Consonant [Extend Linker]* Linker [Extend Linker]*`.
    Conjunct,
    /// GB11: joined after `Pictographic Extend* ZWJ`.
    Emoji,
    /// GB12/13: joined after an odd number of regional indicators.
    Flag,
}

#[expect(
    clippy::match_same_arms,
    reason = "one arm per rule group, in UAX #29 order"
)]
fn pair(before: Class, after: Class) -> Pair {
    use Class::{
        Consonant, Control, Cr, Extend, ExtendInCb, L, Lf, Linker, Lv, Lvt, Pictographic, Prepend,
        RegionalIndicator, SpacingMark, T, V, Zwj,
    };
    match (before, after) {
        (Cr, Lf) => Pair::Join,                                               // GB3
        (Cr | Lf | Control, _) | (_, Cr | Lf | Control) => Pair::Split,       // GB4, GB5
        (L, L | V | Lv | Lvt) | (Lv | V, V | T) | (Lvt | T, T) => Pair::Join, // GB6-8
        (_, Extend | ExtendInCb | Linker | Zwj | SpacingMark) | (Prepend, _) => Pair::Join, // GB9-9b
        (_, Consonant) => Pair::Conjunct,                                                   // GB9c
        (Zwj, Pictographic) => Pair::Emoji,                                                 // GB11
        (RegionalIndicator, RegionalIndicator) => Pair::Flag, // GB12, GB13
        _ => Pair::Split,                                     // GB999
    }
}

/// How the first character of a cluster takes a presentation selector.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Base {
    /// Not an emoji: the columns are the sum of the characters'.
    Plain,
    /// A digit, `#` or `*`: only variation selector 16 makes it an emoji (a keycap).
    Keycap,
    /// A pictograph: a joiner, selector 16 or modifier makes it one wide glyph.
    Emoji,
    /// A pictograph in the enclosed ideographic supplement, which stays wide as text.
    Enclosed,
}

/// What the cluster's selectors and joiners ask of an emoji base.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Presentation {
    /// Nothing: the columns are the sum of the characters'.
    Default,
    /// Variation selector 15: a wide emoji shows as one column of text.
    Text,
    /// A joiner, variation selector 16 or modifier: one wide emoji glyph.
    Glyph,
}

/// The context-dependent rules and the cluster's width, carried forward from a boundary.
struct Run {
    /// Regional indicators in a row, ending at the previous character.
    flags: usize,
    /// The previous characters are `Pictographic Extend*`.
    pictograph: bool,
    /// ... `Pictographic Extend* ZWJ`.
    emoji_zwj: bool,
    /// Linkers since an Indic consonant (over `InCB=Extend`), while in one.
    conjunct: Option<usize>,
    /// Columns of the characters so far, summed.
    columns: usize,
    /// Columns of the first character.
    first: usize,
    base: Base,
    presentation: Presentation,
}

impl Run {
    /// Starts a cluster at `ch`, whose class and width are `class` and `width`.
    fn new(ch: char, class: Class, width: usize) -> Self {
        let base = match ch {
            '\u{1F200}'..='\u{1F2FF}' => Base::Enclosed,
            '#' | '*' | '0'..='9' => Base::Keycap,
            _ if class == Class::Pictographic => Base::Emoji,
            _ => Base::Plain,
        };
        let mut run = Self {
            flags: 0,
            pictograph: false,
            emoji_zwj: false,
            conjunct: None,
            columns: 0,
            first: width,
            base,
            presentation: Presentation::Default,
        };
        run.push(ch, class, width);
        run
    }

    fn push(&mut self, ch: char, class: Class, width: usize) {
        self.flags = if class == Class::RegionalIndicator {
            self.flags + 1
        } else {
            0
        };
        self.emoji_zwj = class == Class::Zwj && self.pictograph;
        self.pictograph = class == Class::Pictographic || (self.pictograph && extends(class));
        self.conjunct = match (class, self.conjunct) {
            (Class::Consonant, _) => Some(0),
            (Class::Linker, Some(n)) => Some(n + 1),
            (class, Some(n)) if incb_extend(class) => Some(n),
            _ => None,
        };
        self.columns += width;
        match ch {
            '\u{FE0F}' if self.base != Base::Plain => self.presentation = Presentation::Glyph,
            '\u{200D}' | '\u{1F3FB}'..='\u{1F3FF}'
                if !matches!(self.base, Base::Plain | Base::Keycap) =>
            {
                self.presentation = Presentation::Glyph;
            }
            '\u{FE0E}' if self.presentation == Presentation::Default => {
                self.presentation = Presentation::Text;
            }
            _ => {}
        }
    }

    fn joins(&self, before: Class, after: Class) -> bool {
        match pair(before, after) {
            Pair::Join => true,
            Pair::Split => false,
            Pair::Conjunct => self.conjunct.is_some_and(|n| n > 0),
            Pair::Emoji => self.emoji_zwj,
            Pair::Flag => self.flags % 2 == 1,
        }
    }

    /// Terminal columns of the cluster.
    fn columns(&self) -> usize {
        match (self.base, self.presentation) {
            (Base::Plain, _) | (_, Presentation::Default) => self.columns,
            (_, Presentation::Glyph) => 2,
            (Base::Emoji, Presentation::Text) if self.first == 2 => 1,
            (_, Presentation::Text) => self.columns,
        }
    }
}

/// Splits a string into grapheme clusters with their columns, in order, covering it exactly.
#[derive(Clone, Debug)]
struct Clusters<'a> {
    rest: &'a str,
    look: Lookup,
}

impl<'a> Iterator for Clusters<'a> {
    type Item = (&'a str, usize);

    fn next(&mut self) -> Option<Self::Item> {
        let mut chars = self.rest.chars();
        let first = chars.next()?;
        let (mut before, width) = self.look.get(first);
        let mut run = Run::new(first, before, width);
        let mut end = first.len_utf8();
        for ch in chars {
            let (after, width) = self.look.get(ch);
            if !run.joins(before, after) {
                break;
            }
            run.push(ch, after, width);
            before = after;
            end += ch.len_utf8();
        }
        let (cluster, rest) = self.rest.split_at(end);
        self.rest = rest;
        Some((cluster, run.columns()))
    }
}

fn clusters(s: &str) -> Clusters<'_> {
    Clusters {
        rest: s,
        look: Lookup::new(),
    }
}

/// Iterates the extended grapheme clusters of `s`; the pieces concatenate back to `s`.
pub(crate) fn graphemes(s: &str) -> impl Iterator<Item = &str> + '_ {
    clusters(s).map(|(g, _)| g)
}

/// The display width of `s` in terminal columns: the sum over its clusters, 0 for control
/// characters and combining sequences, 2 for wide, fullwidth and emoji clusters, otherwise 1
/// per cluster (plus any spacing marks, as `unicode-width` counts them).
#[must_use]
pub(crate) fn width(s: &str) -> usize {
    clusters(s).map(|(_, columns)| columns).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

    fn split(s: &str) -> Vec<&str> {
        graphemes(s).collect()
    }

    #[test]
    fn same_unicode_version_as_the_references() {
        let (major, minor, update) = table::UNICODE_VERSION;
        let want = (u64::from(major), u64::from(minor), u64::from(update));
        assert_eq!(
            unicode_segmentation::UNICODE_VERSION,
            want,
            "regenerate the table"
        );
        let (major, minor, update) = unicode_width::UNICODE_VERSION;
        assert_eq!(
            (u64::from(major), u64::from(minor), u64::from(update)),
            want
        );
    }

    #[test]
    fn table_is_sorted_and_starts_after_ascii() {
        assert_eq!(start(table::RUNS[0]), 0x80, "first run");
        assert!(
            table::RUNS.windows(2).all(|w| start(w[0]) < start(w[1])),
            "sorted"
        );
        assert!(
            table::RUNS
                .iter()
                .all(|&r| ((r & 31) as usize) < CLASSES.len()),
            "classes"
        );
    }

    #[test]
    fn ascii_and_empty() {
        assert_eq!(split("abc"), ["a", "b", "c"]);
        assert_eq!(split(""), [] as [&str; 0]);
        assert_eq!(width(""), 0);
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
        assert_eq!(width("\u{2764}\u{FE0E}"), 1);
        assert_eq!(width("\u{231A}\u{FE0E}"), 1);
        assert_eq!(width("1\u{FE0F}\u{20E3}"), 2);
        assert_eq!(width("\u{1F44D}\u{1F3FD}"), 2);
        assert_eq!(width("🚀"), 2);
        assert_eq!(width("\u{1100}\u{1161}\u{11A8}"), 2);
        assert_eq!(width("\u{17D8}"), 3);
    }

    /// One character of every class plus the conjunct and emoji shapes.
    const POOL: &[char] = &[
        'a',
        ' ',
        '\r',
        '\n',
        '\t',
        '\u{7f}',
        '\u{ad}',
        '\u{300}',
        '\u{94d}',
        '\u{93c}',
        '\u{200d}',
        '\u{1f1e6}',
        '\u{1f1fa}',
        '\u{600}',
        '\u{903}',
        '\u{1100}',
        '\u{1160}',
        '\u{11a8}',
        '\u{ac00}',
        '\u{ac01}',
        '\u{1f600}',
        '\u{2764}',
        '\u{915}',
        '\u{924}',
        '\u{9cd}',
        '\u{995}',
        '\u{e0020}',
        '\u{1f3fb}',
        '\u{fe0f}',
        '\u{fe0e}',
        '\u{d7b0}',
        '\u{d7cb}',
        'é',
        '你',
        '\u{11f42}',
        '\u{1193f}',
        '\u{e000}',
        '\u{10ffff}',
    ];

    /// Deterministic xorshift, so failures reproduce.
    fn strings(n: usize, max_len: u64) -> impl Iterator<Item = String> {
        let mut x = 0x2545_f491_4f6c_dd1d_u64;
        (0..n).map(move |_| {
            let mut step = || {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x
            };
            let len = step() % max_len;
            (0..len)
                .map(|_| POOL[(step() % POOL.len() as u64) as usize])
                .collect()
        })
    }

    /// Random strings per run; Miri interprets a few hundred times slower.
    const STRINGS: usize = if cfg!(miri) { 300 } else { 40_000 };

    /// `unicode-width` of one cluster, with control clusters as zero columns.
    fn reference_width(g: &str) -> usize {
        if g.chars().all(char::is_control) {
            0
        } else {
            UnicodeWidthStr::width(g)
        }
    }

    #[test]
    fn matches_the_references_on_random_strings() {
        for s in strings(STRINGS, 12) {
            assert!(graphemes(&s).eq(s.graphemes(true)), "{s:?}");
            let want: usize = s.graphemes(true).map(reference_width).sum();
            assert_eq!(width(&s), want, "{s:?}");
        }
    }

    /// Runs `check` over every code point, split across the cores (a few of them under Miri).
    fn every_code_point(check: impl Fn(char) + Sync) {
        let end = 0x11_0000_u32;
        let run = |lo: u32, hi: u32| (lo..hi).filter_map(char::from_u32).for_each(&check);
        if cfg!(miri) {
            (0..end).step_by(0x400).for_each(|lo| run(lo, lo + 4));
            return;
        }
        let parts = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
        let step = end.div_ceil(parts);
        std::thread::scope(|scope| {
            for lo in (0..end).step_by(step as usize) {
                let run = &run;
                scope.spawn(move || run(lo, (lo + step).min(end)));
            }
        });
    }

    #[test]
    fn every_code_point_classifies_like_the_reference() {
        // Contexts that segment differently for each pair of classes: GB4/5
        // (controls), GB9b (prepend), GB11 (extend vs spacing mark, emoji),
        // GB9c (InCB extend vs plain extend vs linker, consonant), GB6-8
        // (Hangul), GB12 (flags).
        let contexts: [(&str, &str); 12] = [
            ("a", ""),
            ("", "a"),
            ("", "\u{300}"),
            ("\u{1f600}", "\u{200d}\u{1f600}"),
            ("\u{915}", "\u{94d}\u{924}"),
            ("\u{915}", "\u{924}"),
            ("\u{1100}", ""),
            ("", "\u{11a8}"),
            ("", "\u{1160}"),
            ("", "\u{1f1e6}"),
            ("\u{1f600}\u{200d}", ""),
            ("\u{915}\u{94d}", ""),
        ];
        every_code_point(|ch| {
            let mut s = String::new();
            for (before, after) in contexts {
                s.clear();
                s.push_str(before);
                s.push(ch);
                s.push_str(after);
                assert!(
                    graphemes(&s).eq(s.graphemes(true)),
                    "U+{:04X} in {s:?}",
                    u32::from(ch)
                );
            }
        });
    }

    #[test]
    fn every_code_point_is_as_wide_as_unicode_width() {
        every_code_point(|ch| {
            // Controls are zero columns here (the editor decides on tabs and newlines).
            let want = UnicodeWidthChar::width(ch).unwrap_or(0);
            let got = width(ch.encode_utf8(&mut [0; 4]));
            assert_eq!(got, want, "U+{:04X}", u32::from(ch));
        });
    }

    #[test]
    fn every_code_point_with_a_selector_is_as_wide_as_unicode_width() {
        every_code_point(|ch| {
            for tail in ["\u{FE0F}", "\u{FE0E}", "\u{200D}", "\u{1F3FD}", "\u{20E3}", "x"] {
                let s = format!("{ch}{tail}");
                if s.graphemes(true).count() == 1 {
                    assert_eq!(
                        width(&s),
                        reference_width(&s),
                        "U+{:04X} then {tail:?}",
                        u32::from(ch)
                    );
                }
            }
        });
    }

    #[test]
    fn conformance_samples() {
        // Shapes from GraphemeBreakTest.txt.
        for (s, n) in [
            ("\r\n", 1),
            ("\u{1f1e6}\u{1f1e6}\u{1f1e6}", 2),
            ("\u{1f476}\u{1f3ff}\u{200d}\u{1f6d1}", 1),
            ("\u{915}\u{94d}\u{924}", 1),
            ("\u{915}\u{94d}\u{200d}\u{924}", 1),
            ("\u{915}\u{93c}\u{924}", 2),
            ("a\u{200d}\u{1f6d1}", 2),
            ("\u{1100}\u{ac00}\u{11a8}", 1),
            ("\u{ac01}\u{1160}", 2),
        ] {
            assert_eq!(split(s).len(), n, "{s:?}");
        }
    }
}
