//! Extended grapheme cluster boundaries (UAX #29), over one compact table.
//!
//! [`table::RUNS`] folds the three properties the rules read
//! (`Grapheme_Cluster_Break`, `Extended_Pictographic`, `Indic_Conjunct_Break`)
//! into one [`Class`] per run of code points, 4 bytes a run
//! (`scripts/gen-grapheme.py` regenerates it from the UCD). The rules are
//! GB3–GB13 and GB999 of UAX #29 for extended clusters, the `GB9c` conjunct
//! rule included. Checked once against `GraphemeBreakTest.txt` 17.0.0 when
//! generated (the file is not kept), and on every test run against
//! `unicode-segmentation` of the same Unicode version, on every code point
//! and on random strings.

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

/// Class lookups, remembering the last table run: text mostly stays in one
/// script, so most lookups are two compares.
#[derive(Clone, Debug)]
struct Lookup {
    /// The run `[lo, hi)` and its class.
    lo: u32,
    hi: u32,
    class: Class,
}

impl Lookup {
    const fn new() -> Self {
        Self {
            lo: 0,
            hi: 0,
            class: Class::Other,
        }
    }

    fn class(&mut self, ch: char) -> Class {
        let cp = u32::from(ch);
        if cp < 0x80 {
            return match cp {
                0x0a => Class::Lf,
                0x0d => Class::Cr,
                0x20..0x7f => Class::Other,
                _ => Class::Control,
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
            let i = from + table::RUNS[from..to].partition_point(|&r| r >> 5 <= cp) - 1;
            self.lo = table::RUNS[i] >> 5;
            self.hi = table::RUNS.get(i + 1).map_or(0x11_0000, |&r| r >> 5);
            self.class = CLASSES[(table::RUNS[i] & 31) as usize];
        }
        match self.class {
            Class::Syllable if (cp - 0xAC00) % 28 == 0 => Class::Lv,
            Class::Syllable => Class::Lvt,
            class => class,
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

/// The context-dependent rules, carried forward from a boundary.
#[derive(Default)]
struct Run {
    /// Regional indicators in a row, ending at the previous character.
    flags: usize,
    /// The previous characters are `Pictographic Extend*`.
    pictograph: bool,
    /// ... `Pictographic Extend* ZWJ`.
    emoji_zwj: bool,
    /// Linkers since an Indic consonant (over `InCB=Extend`), while in one.
    conjunct: Option<usize>,
}

impl Run {
    fn push(&mut self, class: Class) {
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
}

/// The boundary after the cluster that starts at boundary `at` (`s.len()` at the end).
pub(crate) fn next_boundary(s: &str, at: usize) -> usize {
    next_with(s, at, &mut Lookup::new())
}

fn next_with(s: &str, at: usize, look: &mut Lookup) -> usize {
    let mut chars = s[at..].char_indices();
    let Some((_, first)) = chars.next() else {
        return s.len();
    };
    let mut run = Run::default();
    let mut before = look.class(first);
    run.push(before);
    for (i, ch) in chars {
        let after = look.class(ch);
        if !run.joins(before, after) {
            return at + i;
        }
        run.push(after);
        before = after;
    }
    s.len()
}

/// Whether byte offset `at` (a char boundary) is a grapheme boundary of `s`.
pub(crate) fn is_boundary(s: &str, at: usize) -> bool {
    let (Some(before), Some(after)) = (s[..at].chars().next_back(), s[at..].chars().next()) else {
        return true;
    };
    let mut look = Lookup::new();
    let (before, after) = (look.class(before), look.class(after));
    splits(s, at, before, after, &mut look)
}

/// Whether `s` splits at `at`, between characters of classes `before` and `after`.
fn splits(s: &str, at: usize, before: Class, after: Class, look: &mut Lookup) -> bool {
    let back = s[..at].chars().rev().map(|ch| look.class(ch));
    match pair(before, after) {
        Pair::Join => false,
        Pair::Split => true,
        Pair::Conjunct => {
            let mut linkers = 0;
            for class in back {
                match class {
                    Class::Linker => linkers += 1,
                    class if incb_extend(class) => {}
                    class => return !(linkers > 0 && class == Class::Consonant),
                }
            }
            true
        }
        // `before` is the ZWJ.
        Pair::Emoji => back.skip(1).find(|&k| !extends(k)) != Some(Class::Pictographic),
        Pair::Flag => back.take_while(|&k| k == Class::RegionalIndicator).count() % 2 == 0,
    }
}

/// The boundary before byte offset `at` (0 at the start).
pub(crate) fn prev_boundary(s: &str, at: usize) -> usize {
    let mut look = Lookup::new();
    let mut chars = s[..at].char_indices().rev();
    let Some((mut p, last)) = chars.next() else {
        return 0;
    };
    let mut after = look.class(last);
    for (i, ch) in chars {
        let before = look.class(ch);
        if splits(s, p, before, after, &mut look) {
            return p;
        }
        (p, after) = (i, before);
    }
    0
}

/// `(offset, cluster)` for each extended grapheme cluster of `s`.
pub(crate) fn indices(s: &str) -> Indices<'_> {
    Indices {
        s,
        at: 0,
        look: Lookup::new(),
    }
}

/// Each extended grapheme cluster of `s`.
pub(crate) fn graphemes(s: &str) -> impl Iterator<Item = &str> {
    indices(s).map(|(_, g)| g)
}

/// Iterator of [`indices`].
#[derive(Clone, Debug)]
pub(crate) struct Indices<'a> {
    s: &'a str,
    at: usize,
    look: Lookup,
}

impl<'a> Iterator for Indices<'a> {
    type Item = (usize, &'a str);

    fn next(&mut self) -> Option<Self::Item> {
        let at = self.at;
        if at >= self.s.len() {
            return None;
        }
        self.at = next_with(self.s, at, &mut self.look);
        Some((at, &self.s[at..self.at]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};

    fn ours(s: &str) -> Vec<&str> {
        graphemes(s).collect()
    }

    #[test]
    fn same_unicode_version_as_the_reference() {
        let (major, minor, update) = table::UNICODE_VERSION;
        assert_eq!(
            unicode_segmentation::UNICODE_VERSION,
            (u64::from(major), u64::from(minor), u64::from(update)),
            "regenerate the table"
        );
    }

    #[test]
    fn table_is_sorted_and_starts_after_ascii() {
        assert_eq!(table::RUNS[0] >> 5, 0x80, "first run");
        assert!(
            table::RUNS.windows(2).all(|w| w[0] >> 5 < w[1] >> 5),
            "sorted"
        );
        assert!(
            table::RUNS
                .iter()
                .all(|&r| ((r & 31) as usize) < CLASSES.len()),
            "classes"
        );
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

    #[test]
    fn matches_unicode_segmentation_on_random_strings() {
        for s in strings(40_000, 12) {
            let want: Vec<&str> = s.graphemes(true).collect();
            assert_eq!(ours(&s), want, "{s:?}");
            for (at, _) in s.char_indices().chain([(s.len(), ' ')]) {
                let mut gc = GraphemeCursor::new(at, s.len(), true);
                assert_eq!(
                    is_boundary(&s, at),
                    gc.is_boundary(&s, 0).expect("whole"),
                    "{s:?} @{at}"
                );
                let back = s[..at]
                    .grapheme_indices(true)
                    .next_back()
                    .map_or(0, |(i, _)| i);
                assert_eq!(prev_boundary(&s[..at], at), back, "{s:?} @{at}");
            }
        }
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
        // Every code point, split across the cores: ~13M segmentations.
        let check = |range: std::ops::Range<u32>| {
            let mut s = String::new();
            for ch in range.filter_map(char::from_u32) {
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
            }
        };
        let end = 0x11_0000_u32;
        let parts = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
        let step = end.div_ceil(parts);
        std::thread::scope(|scope| {
            for lo in (0..end).step_by(step as usize) {
                scope.spawn(move || check(lo..(lo + step).min(end)));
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
            assert_eq!(ours(s).len(), n, "{s:?}");
        }
    }
}
