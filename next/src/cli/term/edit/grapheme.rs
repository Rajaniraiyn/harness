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
//! A cluster is as wide as `unicode-width` says its string is, which is how the editor measured
//! one cluster before. The character widths are derived from the UCD the way that crate's
//! generator derives them; the string rules (emoji presentation sequences, joiner sequences,
//! skin-tone modifiers, flags, tags, text presentation, Kirat Rai) are [`step`], a port of its
//! state machine, run over one cluster backwards. Its rules for scripts whose ligatures join
//! characters of *different* clusters (Arabic lam-alef, Hebrew alef-lamed, Buginese, Tifinagh,
//! Lisu, Old Turkic, Khmer coeng) never see two clusters at once here, as in the old measuring,
//! and are not ported; neither is its East Asian (CJK) mode. Control characters are zero columns
//! (the crate counts them as one); the editor decides on tabs and newlines.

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

/// Table width numbers: the columns a character takes alone.
const WIDTHS: [i8; 4] = [0, 1, 2, 3];

/// Run start in a table entry: past the width and the class, below the flags.
const fn start(run: u32) -> u32 {
    run >> 7 & 0x1F_FFFF
}

/// What the table says about a code point: its UAX #29 class, the columns it takes alone, and the
/// flags the string-width rules read.
#[derive(Clone, Copy, Debug)]
struct Props {
    class: Class,
    width: i8,
    flags: u32,
}

impl Props {
    /// A character with an emoji presentation by default (not a modifier or regional indicator).
    const fn emoji(self) -> bool {
        self.flags & 1 != 0
    }

    /// A character that takes an emoji modifier.
    const fn modifier_base(self) -> bool {
        self.flags & 2 != 0
    }

    /// A character that starts an emoji presentation sequence (with U+FE0F).
    const fn emoji_seq(self) -> bool {
        self.flags & 4 != 0
    }

    /// A character a text presentation selector (U+FE0E) narrows to one column.
    const fn text_seq(self) -> bool {
        self.flags & 8 != 0
    }
}

/// Property lookups, remembering the last table run: text mostly stays in one script, so most
/// lookups are two compares.
#[derive(Clone, Debug)]
struct Lookup {
    /// The run `[lo, hi)` and its properties.
    lo: u32,
    hi: u32,
    props: Props,
}

impl Lookup {
    const fn new() -> Self {
        Self {
            lo: 0,
            hi: 0,
            props: Props {
                class: Class::Other,
                width: 1,
                flags: 0,
            },
        }
    }

    fn get(&mut self, ch: char) -> Props {
        let cp = u32::from(ch);
        if cp < 0x80 {
            let (class, width) = match cp {
                0x0a => (Class::Lf, 0),
                0x0d => (Class::Cr, 0),
                0x20..0x7f => (Class::Other, 1),
                _ => (Class::Control, 0),
            };
            // Digits, `#` and `*` start emoji (keycap) sequences.
            let flags = if matches!(ch, '#' | '*' | '0'..='9') {
                4
            } else {
                0
            };
            return Props {
                class,
                width,
                flags,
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
            self.props = Props {
                class: CLASSES[(run & 31) as usize],
                width: WIDTHS[(run >> 5 & 3) as usize],
                flags: run >> 28,
            };
        }
        match self.props.class {
            Class::Syllable if (cp - 0xAC00) % 28 == 0 => Props {
                class: Class::Lv,
                ..self.props
            },
            Class::Syllable => Props {
                class: Class::Lvt,
                ..self.props
            },
            _ => self.props,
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

/// The context-dependent boundary rules, carried forward from a boundary.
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
    fn new(class: Class) -> Self {
        let mut run = Self {
            flags: 0,
            pictograph: false,
            emoji_zwj: false,
            conjunct: None,
        };
        run.push(class);
        run
    }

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

/// What the width rules remember of the characters after the current one: the state of the
/// `unicode-width` string machine, which reads a string backwards.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Info {
    Default,
    /// An emoji modifier (skin tone).
    Modifier,
    /// A regional indicator, then several.
    Ri,
    ManyRi,
    /// A character with a default emoji presentation, or a finished emoji.
    Emoji,
    /// A joiner before an emoji; with variation selector 16 before it; after a keycap enclosure.
    Zwj,
    Vs16Zwj,
    Keycap,
    Vs16Keycap,
    /// A joiner before regional indicators: one, an even number, an odd number.
    RiZwj,
    EvenRiZwj,
    OddRiZwj,
    /// A tag sequence's cancel tag, then that many tag letters or digits.
    TagEnd,
    TagA(u8),
    TagD(u8),
    /// Variation selector 15, 16, or 2 (the unicode-width rule for quotation marks).
    Vs15,
    Vs16,
    Vs123,
    /// Kirat Rai vowel signs E and AI.
    KiratE,
    KiratAi,
}

impl Info {
    const fn emoji_selected(self) -> bool {
        matches!(self, Self::Vs16 | Self::Vs16Zwj | Self::Vs16Keycap)
    }

    /// The state a character leaves on its own.
    const fn of(ch: char, props: Props) -> Self {
        match ch {
            '\u{FE0F}' => Self::Vs16,
            '\u{FE0E}' => Self::Vs15,
            '\u{FE01}' => Self::Vs123,
            '\u{16D67}' => Self::KiratE,
            '\u{16D68}' => Self::KiratAi,
            '\u{1F3FB}'..='\u{1F3FF}' => Self::Modifier,
            '\u{1F1E6}'..='\u{1F1FF}' => Self::Ri,
            _ if props.emoji() => Self::Emoji,
            _ => Self::Default,
        }
    }
}

/// The columns `ch` adds and the state it leaves, given the state `next` of the characters after
/// it: `width_in_str` of `unicode-width` (non-CJK), restricted to what one cluster can reach.
fn step(ch: char, props: Props, mut next: Info) -> (i8, Info) {
    use Info::{
        Default, Emoji, EvenRiZwj, Keycap, KiratAi, KiratE, ManyRi, Modifier, OddRiZwj, Ri, RiZwj,
        TagA, TagD, TagEnd, Vs15, Vs16, Vs16Keycap, Vs16Zwj, Vs123, Zwj,
    };
    if next.emoji_selected() {
        if props.emoji_seq() {
            let joined = matches!(next, Vs16Zwj | Vs16Keycap);
            return (if joined { 0 } else { 2 }, Emoji);
        }
        next = Default;
    }
    if ch <= '\u{A0}' {
        return (props.width, Default);
    }
    if next == Default {
        return (props.width, Info::of(ch, props));
    }
    match ch {
        '\u{FE0F}' => {
            let state = match next {
                Zwj => Vs16Zwj,
                Keycap => Vs16Keycap,
                _ => Vs16,
            };
            return (0, state);
        }
        '\u{FE01}' => return (0, Vs123),
        '\u{FE0E}' => return (0, Vs15),
        _ => {}
    }
    if next == Vs15 {
        if props.text_seq() {
            return (1, Default);
        }
        next = Default;
    } else if next == Vs123 {
        if matches!(ch, '\u{2018}' | '\u{2019}' | '\u{201C}' | '\u{201D}') {
            return (2, Default);
        }
        next = Default;
    }
    match (next, ch) {
        (KiratE, '\u{16D63}' | '\u{16D69}') | (KiratAi, '\u{16D63}') => (0, Default),
        (KiratE, '\u{16D67}') => (0, KiratAi),
        (KiratE, '\u{16D68}') => (1, KiratE),
        (Modifier, _) if props.modifier_base() => (0, Emoji),
        (Ri | ManyRi, '\u{1F1E6}'..='\u{1F1FF}') => (1, ManyRi),
        (Emoji | ManyRi | EvenRiZwj | OddRiZwj | Modifier, '\u{200D}') => (0, Zwj),
        (Zwj, '\u{20E3}') => (0, Keycap),
        (Zwj, '\u{1F1E6}'..='\u{1F1FF}') => (1, RiZwj),
        (RiZwj | OddRiZwj, '\u{1F1E6}'..='\u{1F1FF}') => (-1, EvenRiZwj),
        (EvenRiZwj, '\u{1F1E6}'..='\u{1F1FF}') => (3, OddRiZwj),
        (Zwj, '\u{1F3FB}'..='\u{1F3FF}') => (0, Modifier),
        (Zwj, '\u{E007F}') => (0, TagEnd),
        (TagEnd, '\u{E0061}'..='\u{E007A}') => (0, TagA(1)),
        (TagA(n @ 1..=5), '\u{E0061}'..='\u{E007A}') => (0, TagA(n + 1)),
        (TagEnd | TagA(1..=4), '\u{E0030}'..='\u{E0039}') => (0, TagD(1)),
        (TagD(n @ 1..=2), '\u{E0030}'..='\u{E0039}') => (0, TagD(n + 1)),
        (TagA(3..=6) | TagD(3), '\u{1F3F4}') => (0, Emoji),
        (Zwj, _) if props.emoji() => (0, Emoji),
        _ => (props.width, Info::of(ch, props)),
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
        let mut before = self.look.get(first).class;
        let mut run = Run::new(before);
        let mut end = first.len_utf8();
        for ch in chars {
            let after = self.look.get(ch).class;
            if !run.joins(before, after) {
                break;
            }
            run.push(after);
            before = after;
            end += ch.len_utf8();
        }
        let (cluster, rest) = self.rest.split_at(end);
        self.rest = rest;
        let mut columns = 0_isize;
        let mut next = Info::Default;
        for ch in cluster.chars().rev() {
            let (add, info) = step(ch, self.look.get(ch), next);
            columns += isize::from(add);
            next = info;
        }
        Some((cluster, columns.max(0).unsigned_abs()))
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
        assert_eq!(width("\u{2764}\u{1F3FB}"), 3);
        assert_eq!(width("#\u{200D}"), 1);
        assert_eq!(width("\u{00A9}\u{200D}"), 1);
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
        every_code_point_sampled(0x400, check);
    }

    /// Every code point; under Miri, the first four of each `miri_stride` block.
    fn every_code_point_sampled(miri_stride: usize, check: impl Fn(char) + Sync) {
        let end = 0x11_0000_u32;
        let run = |lo: u32, hi: u32| (lo..hi).filter_map(char::from_u32).for_each(&check);
        if cfg!(miri) {
            (0..end).step_by(miri_stride).for_each(|lo| run(lo, lo + 4));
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
    fn every_code_point_in_a_sequence_is_as_wide_as_unicode_width() {
        let sequences = [
            "{}\u{FE0F}",
            "{}\u{FE0E}",
            "{}\u{FE01}",
            "{}\u{200D}",
            "{}\u{200D}\u{1F600}",
            "{}\u{1F3FD}",
            "{}\u{FE0F}\u{20E3}",
            "{}\u{20E3}",
            "\u{1F600}\u{200D}{}",
            "\u{1F44D}{}",
            "\u{1F1FA}{}",
            "\u{2764}\u{FE0F}\u{200D}{}",
            "1\u{FE0F}\u{20E3}\u{200D}{}",
            "\u{1F3F4}\u{E0067}{}\u{E007F}",
            "\u{16D63}{}",
            "{}\u{16D67}",
        ];
        // 16 sequences per code point: Miri samples a sixteenth as many code points.
        every_code_point_sampled(0x4000, |ch| {
            for sequence in sequences {
                let s = sequence.replace("{}", ch.encode_utf8(&mut [0; 4]));
                if s.graphemes(true).count() == 1 {
                    assert_eq!(width(&s), reference_width(&s), "{s:?}");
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
