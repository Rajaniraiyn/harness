//! Where one character, as people see it, ends and the next begins: extended
//! grapheme clusters (UAX #29), and how many columns it takes. What each code
//! point is to that was looked up before this was compiled: runs of equal ones, a
//! byte or two each.

#[cfg(test)]
mod reference;
mod table;

use table::{BLOCKS, KINDS, RUNS};

/// What a code point is where clusters break: `Grapheme_Cluster_Break`,
/// `Indic_Conjunct_Break` and `Extended_Pictographic` in one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    Other,
    /// Controls, CR and LF too.
    Control,
    /// `Extend`; behind a linker it changes nothing,
    Extend,
    /// except this one,
    ExtendOnly,
    /// and this is one: a consonant after it goes on with it.
    Linker,
    SpacingMark,
    Prepend,
    /// A linker that is no mark.
    LinkerApart,
    Regional,
    Pictographic,
    /// Of a script with conjuncts.
    Consonant,
    /// Hangul: leading, vowel and trailing parts, and syllables.
    L,
    V,
    T,
    Lv,
    Lvt,
}

use Class::{
    Consonant, Control, Extend, ExtendOnly, L, Linker, LinkerApart, Lv, Lvt, Other, Pictographic,
    Prepend, Regional, SpacingMark, T, V,
};

/// As the table numbers them, in the lower half of a byte.
const CLASSES: [Class; 16] = [
    Other,
    Control,
    Extend,
    ExtendOnly,
    Linker,
    SpacingMark,
    Prepend,
    LinkerApart,
    Regional,
    Pictographic,
    Consonant,
    L,
    V,
    T,
    Lv,
    Lvt,
];

/// Joins pictures; else an [`Extend`].
const ZWJ: char = '\u{200d}';

/// Chooses the picture, where there is a character like it, or the character.
const AS_PICTURE: char = '\u{fe0f}';
const AS_TEXT: char = '\u{fe0e}';

/// Code points there is a place for in the table, where their first run is.
const BLOCK: usize = 256;
/// A run is a byte: which of the [`KINDS`] in the lower bits, how many code
/// points in the upper. That many,
const LONG: usize = 7;
/// means a byte more, to be added; none means the rest of the block.
const REST: usize = 0;
const KIND_BITS: u32 = 5;
/// Hangul syllables: one with no trailing part begins every row of so many.
const HANGUL: core::ops::RangeInclusive<usize> = 0xac00..=0xd7a3;
const TRAILING: usize = 28;
/// The planes that have more than one kind: the first two, and the beginning
/// of the one with tags and variation selectors, which follows in the table.
const PLANES: usize = 0x2_0000;
const TAGS: usize = 0xe_0000;

/// All that is known of a code point: its class, its columns (two bits), and
/// the selector that changes them (two bits).
#[derive(Clone, Copy, PartialEq, Eq)]
struct Kind(u8);

impl Kind {
    const WIDENS: u8 = 1 << 6;
    const NARROWS: u8 = 2 << 6;
    /// What the table does not have: planes of ideographs, and nothing.
    const NARROW: Self = Self(1 << 4);
    const WIDE: Self = Self(2 << 4);

    /// Hangul syllables, two columns wide.
    const LV: Self = Self(14 | 2 << 4);
    const LVT: Self = Self(15 | 2 << 4);

    fn of(c: char) -> Self {
        let at = match c as usize {
            c if HANGUL.contains(&c) => {
                let open = (c - HANGUL.start()).is_multiple_of(TRAILING);
                return if open { Self::LV } else { Self::LVT };
            }
            c @ ..PLANES => c,
            0x2_0000..=0x2_fffd | 0x3_0000..=0x3_fffd => return Self::WIDE,
            c @ TAGS.. => c - TAGS + PLANES,
            _ => return Self::NARROW,
        };
        let from = BLOCKS.get(at / BLOCK).map(|&from| usize::from(from));
        let mut runs = from
            .and_then(|from| RUNS.get(from..))
            .unwrap_or_default()
            .iter();
        let mut left = at % BLOCK;
        while let Some(&run) = runs.next() {
            let len = match usize::from(run >> KIND_BITS) {
                REST => BLOCK,
                LONG => LONG + usize::from(*runs.next().unwrap_or(&0)),
                len => len,
            };
            if left < len {
                return Self(KINDS[usize::from(run & ((1 << KIND_BITS) - 1))]);
            }
            left -= len;
        }
        Self::NARROW
    }

    fn class(self) -> Class {
        CLASSES[usize::from(self.0 & 15)]
    }

    fn cols(self) -> usize {
        usize::from(self.0 >> 4 & 3)
    }

    /// One column, but two as a picture.
    fn widens(self) -> bool {
        self.0 & Self::WIDENS != 0
    }

    /// Two columns, but one as text.
    fn narrows(self) -> bool {
        self.0 & Self::NARROWS != 0
    }
}

pub(crate) fn class(c: char) -> Class {
    Kind::of(c).class()
}

/// Khmer letters, from its first on, that take no column behind a coeng: they
/// go below what is before it.
const BELOW: u64 = 0x9885_39ef_def7;

fn below(c: char) -> bool {
    let at = u32::from(c).checked_sub(0x1780);
    at.is_some_and(|at| BELOW.checked_shr(at).unwrap_or(0) & 1 != 0)
}

/// Columns of one cluster (of its first code point, if that is a control).
pub(crate) fn cluster_cols(cluster: &str) -> usize {
    let mut last = ('\0', Kind::NARROW);
    cluster.chars().fold(0, |cols, c| {
        let (kind, (before, was)) = (Kind::of(c), last);
        last = (c, kind);
        match (before, c) {
            (_, AS_PICTURE) if was.widens() => cols + 1,
            (_, AS_TEXT) if was.narrows() => cols - 1,
            // Quotation marks as wide as ideographs.
            ('\u{2018}' | '\u{2019}' | '\u{201c}' | '\u{201d}', '\u{fe01}') => cols + 1,
            // One picture is made of both.
            (_, '\u{1f3fb}'..='\u{1f3ff}') if was.class() == Pictographic => cols.max(2),
            (ZWJ, _) if kind.class() == Pictographic => cols.max(kind.cols()),
            // Below what it follows, in Khmer.
            ('\u{17d2}', _) if below(c) => cols,
            // One vowel is made of both, in Kirat Rai.
            ('\u{16d63}', '\u{16d67}' | '\u{16d68}') | ('\u{16d67}' | '\u{16d69}', '\u{16d67}') => {
                cols
            }
            _ => cols + kind.cols(),
        }
    })
}

/// Whether no cluster ends between `before`, which is not empty, and `next`.
pub(crate) fn joins(before: &str, next: char) -> bool {
    let mut back = before.chars().rev();
    let Some(last) = back.next() else {
        return false;
    };
    match (class(last), class(next)) {
        (Control, Control) => (last, next) == ('\r', '\n'),
        (Control, _) | (_, Control) => false,
        (_, Extend | ExtendOnly | Linker | SpacingMark)
        | (Prepend, _)
        | (L, L | V | Lv | Lvt)
        | (Lv | V, V | T)
        | (Lvt | T, T) => true,
        (Extend | Linker | LinkerApart, Consonant) => {
            let mut all = before.chars().rev().map(class);
            matches!(all.find(|&c| c != Extend), Some(Linker | LinkerApart))
        }
        (Extend, Pictographic) if last == ZWJ => {
            let extends = |&c: &char| c != ZWJ && matches!(class(c), Extend | ExtendOnly | Linker);
            back.find(|c| !extends(c)).map(class) == Some(Pictographic)
        }
        // Flags are pairs.
        (Regional, Regional) => back.take_while(|&c| class(c) == Regional).count() % 2 == 0,
        _ => false,
    }
}
