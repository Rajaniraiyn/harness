//! The table, made from what `unicode-segmentation` and `unicode-width` do
//! (they tell nobody what they know of a code point), and compared with them.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::{
    AS_PICTURE, AS_TEXT, BLOCK, CLASSES, Class, Kind, LEAF, PLANES, TAGS, class, cluster_cols,
    table,
};
use crate::graphemes;

const TABLE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/seg/table.rs");

/// Whether the reference has `c` in one cluster with what is before it, or
/// `b` with `c` where that is behind.
fn joined(before: &str, after: &str) -> bool {
    let text = format!("{before}{after}");
    text.grapheme_indices(true).all(|(i, _)| i != before.len())
}

/// What `c` is, told by what it does.
fn probe(c: char) -> Class {
    let s = &*c.to_string();
    match () {
        // Nothing else ends before a mark.
        () if !joined(s, "\u{301}") => Class::Control,
        () if joined("a", s) => {
            if c != '\u{200d}' && !zwj(s) {
                Class::SpacingMark
            } else if joined(s, "\u{924}") {
                Class::Linker
            } else if joined(&format!("\u{94d}{s}"), "\u{924}") {
                Class::Extend
            } else {
                Class::ExtendOnly
            }
        }
        () if joined(s, "a") => Class::Prepend,
        () if joined(s, "\u{924}") => Class::LinkerApart,
        () if joined(s, "\u{1f1e6}") => Class::Regional,
        () if joined(&format!("{s}\u{200d}"), "\u{1f590}") => Class::Pictographic,
        () if joined("\u{94d}", s) && !joined("a", s) => Class::Consonant,
        () if joined(s, "\u{1100}") => Class::L,
        () if joined(s, "\u{1161}") && joined("\u{1161}", s) => Class::V,
        () if joined(s, "\u{1161}") => Class::Lv,
        () if joined(s, "\u{11a8}") && joined("\u{11a8}", s) => Class::T,
        () if joined(s, "\u{11a8}") => Class::Lvt,
        () => Class::Other,
    }
}

/// Whether a picture goes on behind `s` and a joiner: `s` only extends.
fn zwj(s: &str) -> bool {
    joined(&format!("\u{1f590}{s}\u{200d}"), "\u{1f590}")
}

/// All of it, as the table has it.
fn kind(c: char) -> u8 {
    let class = probe(c);
    let class = CLASSES.iter().position(|&k| k == class).expect("listed") as u8;
    // (Controls are not painted.)
    let cols = if c.is_control() {
        1
    } else {
        c.to_string().width()
    };
    let selected = |by| format!("{c}{by}").width();
    let changes = match () {
        () if c.is_control() => 0,
        () if selected(AS_PICTURE) > cols => Kind::WIDENS,
        () if selected(AS_TEXT) < cols => Kind::NARROWS,
        () => 0,
    };
    class | (cols as u8) << 4 | changes
}

/// `item`'s place in `all`, made if need be.
fn place<T: Ord + Clone>(all: &mut Vec<T>, known: &mut BTreeMap<T, u16>, item: T) -> u16 {
    *known.entry(item).or_insert_with_key(|item| {
        all.push(item.clone());
        u16::try_from(all.len() - 1).expect("few")
    })
}

fn rows<T: std::fmt::Debug>(rows: &[Vec<T>]) -> String {
    rows.iter().fold(String::new(), |mut out, row| {
        let _ = writeln!(out, "    {row:?},");
        out
    })
}

fn source() -> String {
    let end = PLANES + 0x1000;
    let kinds: Vec<u8> = (0..end)
        .map(|at| {
            let c = if at < PLANES { at } else { at - PLANES + TAGS };
            char::from_u32(c as u32).map_or(Kind::NARROW.0, kind)
        })
        .collect();
    let (mut leaves, mut blocks) = (Vec::new(), Vec::new());
    let (mut known, mut known_blocks) = (BTreeMap::new(), BTreeMap::new());
    let ids: Vec<u16> = kinds
        .chunks(LEAF)
        .map(|leaf| place(&mut leaves, &mut known, leaf.to_vec()))
        .collect();
    let top: Vec<u16> = ids
        .chunks(BLOCK)
        .map(|block| place(&mut blocks, &mut known_blocks, block.to_vec()))
        .collect();
    let mut out = String::from(
        "//! Written by `mise run graphemes` from what `unicode-segmentation` and `unicode-width` do.\n\n",
    );
    let _ = write!(
        out,
        "/// Which of [`BLOCKS`] each {} code points are.\n#[rustfmt::skip]\npub(super) static TOP: [u8; {}] = {top:?};\n\n\
         /// Which of [`LEAVES`] each {LEAF} are.\n#[rustfmt::skip]\npub(super) static BLOCKS: [[u16; {BLOCK}]; {}] = [\n{}];\n\n\
         /// A `Kind` each.\n#[rustfmt::skip]\npub(super) static LEAVES: [[u8; {LEAF}]; {}] = [\n{}];\n",
        LEAF * BLOCK,
        top.len(),
        blocks.len(),
        rows(&blocks),
        leaves.len(),
        rows(&leaves),
    );
    out
}

#[test]
#[ignore = "writes the table: `mise run graphemes`"]
#[expect(clippy::disallowed_methods, reason = "that is what it is for")]
fn write_table() {
    std::fs::write(TABLE, source()).unwrap();
}

#[test]
#[cfg_attr(miri, ignore = "a million strings")]
fn the_table_is_up_to_date() {
    let same = source() == include_str!("table.rs");
    assert!(same, "run `mise run graphemes`");
}

fn same(s: &str) {
    assert!(
        graphemes(s).eq(s.graphemes(true)),
        "{s:?}: {:?}, not {:?}",
        graphemes(s).collect::<Vec<_>>(),
        s.graphemes(true).collect::<Vec<_>>()
    );
}

/// Every code point there is, between others of every kind.
#[test]
#[cfg_attr(miri, ignore = "millions of strings")]
fn every_code_point_breaks_as_the_reference_says() {
    let around = [
        ("a", "a"),
        ("\u{1f590}", "\u{200d}\u{1f590}"),
        ("\u{1f590}\u{200d}", "\u{301}"),
        ("\u{94d}", "\u{924}"),
        ("a", "\u{301}\u{924}"),
        ("\u{915}", "\u{94d}\u{924}"),
        ("\u{1f1e6}", "\u{1f1e6}"),
        ("\u{1100}", "\u{1161}"),
        ("\u{ac00}", "\u{11a8}"),
    ];
    std::thread::scope(|on| {
        for (before, after) in around {
            on.spawn(move || {
                let mut s = String::new();
                for c in '\0'..=char::MAX {
                    s.clear();
                    s.extend([before, after]);
                    s.insert(before.len(), c);
                    if !graphemes(&s).eq(s.graphemes(true)) {
                        same(&s);
                    }
                }
            });
        }
    });
}

/// Every four in a row of all the classes: no rule looks at more than what
/// that shows, but for how often something is repeated.
#[test]
#[cfg_attr(miri, ignore = "a hundred thousand strings")]
fn every_order_of_classes_breaks_as_the_reference_says() {
    let mut one: Vec<char> = CLASSES
        .iter()
        .map(|&k| ('\0'..=char::MAX).find(|&c| class(c) == k).expect("one"))
        .collect();
    one.extend(['\r', '\n', '\u{fe0f}', '\u{1f3fd}']);
    let n = one.len();
    for i in 0..n.pow(4) {
        let s: String = (0..4).map(|d| one[i / n.pow(d) % n]).collect();
        same(&s);
        same_cols(&s);
    }
}

/// And rows of any length.
#[test]
fn any_text_breaks_as_the_reference_says() {
    let sample = [
        'a',
        '\r',
        '\n',
        '\u{301}',
        '\u{200c}',
        '\u{200d}',
        '\u{903}',
        '\u{600}',
        '\u{1f1e6}',
        '\u{1f590}',
        '\u{915}',
        '\u{94d}',
        '\u{1100}',
        '\u{1161}',
        '\u{11a8}',
        '\u{ac00}',
    ];
    bolero::check!()
        .with_type::<(String, Vec<u8>)>()
        .for_each(|(s, picks)| {
            let picked = picks.iter().map(|&p| sample[usize::from(p % 16)]);
            for s in [&**s, &picked.collect::<String>()] {
                same(s);
                same_cols(s);
            }
        });
}

/// Where one picture is made of two, it is as wide as one here; the reference
/// adds up what it does not know to go together.
fn same_cols(s: &str) {
    let one = |(a, b): (char, char)| {
        class(b) == Class::Pictographic && a == '\u{200d}'
            || class(a) == Class::Pictographic && ('\u{1f3fb}'..='\u{1f3ff}').contains(&b)
    };
    for g in s.graphemes(true).filter(|g| !g.contains(char::is_control)) {
        let (ours, theirs) = (cluster_cols(g), g.width());
        let joined = g.chars().zip(g.chars().skip(1)).any(one);
        assert!(
            ours == theirs || joined && ours < theirs,
            "{g:?}: {ours} columns, not {theirs}"
        );
    }
}

/// Every code point there is, alone and with all that may change its width.
#[test]
#[cfg_attr(miri, ignore = "millions of strings")]
fn every_code_point_is_as_wide_as_the_reference_says() {
    let after = [
        "",
        "\u{fe0f}",
        "\u{fe0e}",
        "\u{fe01}",
        "\u{1f3fd}",
        "\u{301}",
        "\u{903}",
        "\u{200d}\u{1f590}",
        "\u{200d}\u{1f525}",
        "\u{fe0f}\u{20e3}",
        "\u{17d2}\u{1780}",
        "\u{94d}\u{924}",
        "\u{1161}\u{11a8}",
    ];
    let before = [
        "\u{600}",
        "\u{17d2}",
        "\u{1780}\u{17d2}",
        "\u{16d67}",
        "\u{1f590}\u{200d}",
    ];
    let around = after
        .map(|s| ("", s))
        .into_iter()
        .chain(before.map(|s| (s, "")));
    std::thread::scope(|on| {
        for (before, after) in around {
            on.spawn(move || {
                for c in '\0'..=char::MAX {
                    same_cols(&format!("{before}{c}{after}"));
                }
            });
        }
    });
}

/// What people type, as terminals draw it.
#[test]
fn pictures_take_two_columns() {
    for s in [
        "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}",
        "\u{2764}\u{fe0f}\u{200d}\u{1f525}",
        "\u{2764}\u{200d}\u{1f525}",
        "\u{261d}\u{1f3fd}",
        "1\u{fe0f}\u{20e3}",
        "\u{1f1eb}\u{1f1f7}",
        "\u{1f3f4}\u{e0067}\u{e0062}\u{e007f}",
    ] {
        assert_eq!(cluster_cols(s), 2, "{s}");
    }
}

#[test]
fn the_table_is_all_there() {
    assert!(
        table::TOP
            .iter()
            .all(|&b| usize::from(b) < table::BLOCKS.len())
    );
    let mut leaves = table::BLOCKS.as_flattened().iter();
    assert!(leaves.all(|&l| usize::from(l) < table::LEAVES.len()));
}
