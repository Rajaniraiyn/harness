//! Properties of the painter. Each `prop_*` is the single source of truth;
//! the harnesses below only choose inputs. See docs/VERIFICATION.md.

use core::num::NonZeroUsize;

use crate::layout::{Pos, layout};
use crate::{MENU_ROWS, budget, window};

const ROW: &str = "abcdefghijklmnop";

/// A width or height for the painter: it takes no 0.
const fn some(n: usize) -> NonZeroUsize {
    NonZeroUsize::new(n).expect("not 0")
}

/// ASCII layout of one row: the end column is inside the width and columns
/// are conserved.
pub(crate) fn prop_ascii_conserves(prefix: usize, len: usize, width: NonZeroUsize) {
    let end = layout(Pos::at(prefix, width), &ROW[..len], width);
    assert!(
        end.col < width.get(),
        "end col {} at width {width}",
        end.col
    );
    assert_eq!(
        end.row * width.get() + end.col,
        prefix + len,
        "columns are conserved"
    );
}

/// Appending one column moves the end of an ASCII row forward.
pub(crate) fn prop_ascii_advances(prefix: usize, len: usize, width: NonZeroUsize) {
    if len < ROW.len() {
        let start = Pos::at(prefix, width);
        let (end, next) = (
            layout(start, &ROW[..len], width),
            layout(start, &ROW[..=len], width),
        );
        assert!(next > end, "appending advances: {end:?} -> {next:?}");
    }
}

/// Both ASCII layout properties.
pub(crate) fn prop_ascii_layout(prefix: usize, len: usize, width: NonZeroUsize) {
    prop_ascii_conserves(prefix, len, width);
    prop_ascii_advances(prefix, len, width);
}

/// The frame's rows fit: at least one input row, menu ≤ min(6, h−1),
/// input ≤ `max_rows`, total ≤ h.
pub(crate) fn prop_budget(
    h: NonZeroUsize,
    max_rows: usize,
    items: usize,
    notes: usize,
    wants_footer: bool,
) {
    let (input, menu, above, footer) = budget(h, max_rows, items, notes, wants_footer);
    let h = h.get();
    assert!(input >= 1 && input <= max_rows.max(1), "input rows {input}");
    assert!(
        menu <= MENU_ROWS.min(h - 1) && menu <= items,
        "menu rows {menu}"
    );
    assert!(above <= notes && above <= h / 2, "rows above {above}");
    assert!(footer <= usize::from(wants_footer), "footer {footer}");
    assert!(
        input + menu + above + footer <= h,
        "{input}+{menu}+{above}+{footer} > {h}"
    );
}

/// The window shows the cursor row, never more than the budget, and uses
/// the whole budget when the content allows.
pub(crate) fn prop_window(wtop: usize, cur: usize, total: usize, b: usize) {
    let (top, end) = window(wtop, cur, total, b);
    assert!(
        top <= cur && cur < end,
        "cursor row {cur} outside {top}..{end}"
    );
    assert!(
        end <= total && end - top <= b.max(1),
        "window {top}..{end} of {total}"
    );
    assert!(
        end - top == b.max(1).min(total),
        "budget used: {top}..{end}"
    );
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use screen::{LogicalLine, Screen};

    use super::{ROW, prop_ascii_layout, prop_budget, prop_window, some};
    use crate::layout::{Pos, layout, row_start, row_start_of_cells};
    use crate::{Caps, Item, Line, Menu, Painter, Size, Style, Token, Unchanged, View, uni};

    /// What the proofs of [`prop_ascii_layout`]'s halves take for granted.
    #[test]
    fn row_is_plain() {
        for len in 0..=ROW.len() {
            assert!(uni::plain_ascii(&ROW[..len]));
        }
    }

    const STYLED: Caps = Caps {
        osc133: false,
        sync: false,
        color: true,
        reflow: true,
    };

    fn size(w: u16) -> Size {
        Size::new(w, 24)
    }

    fn view(text: &str, cursor: usize) -> View<'_> {
        View {
            prompt: "> ",
            text,
            cursor,
            ..View::default()
        }
    }

    /// The input rows on screen.
    fn window_of(p: &Painter) -> (usize, usize) {
        (p.wtop, p.wtop + p.last.input)
    }

    fn frame(p: &mut Painter, v: &View<'_>, s: Size) -> String {
        let mut out = Vec::new();
        p.frame(v, s, &mut out);
        p.check();
        String::from_utf8(out).expect("utf-8 frame")
    }

    #[test]
    fn ascii_layout() {
        for (prefix, len, width) in [(0, 0, 1), (3, 16, 4), (7, 9, 8), (2, 5, 80), (64, 16, 1)] {
            prop_ascii_layout(prefix, len, some(width));
        }
        bolero::check!()
            .with_type::<(u8, u8, u8)>()
            .for_each(|(p, l, w)| {
                prop_ascii_layout(
                    usize::from(*p),
                    usize::from(l % 17),
                    some(usize::from(*w).max(1)),
                );
            });
    }

    /// The short cut for ASCII finds what walking the cells finds.
    #[test]
    fn ascii_row_start() {
        let step = if cfg!(miri) { 7 } else { 1 };
        let lens = move |w| (0..=ROW.len()).step_by(step).map(move |len| (w, len));
        for (w, len) in (1..=9).step_by(step.min(4)).flat_map(lens) {
            for (row, col, k) in (0..3)
                .flat_map(|row| (0..w).map(move |col| (row, col)))
                .flat_map(|(row, col)| {
                    let rows = (0..=ROW.len() + 4).step_by(step);
                    rows.map(move |k| (row, col, k))
                })
            {
                let (start, body) = (Pos { row, col }, &ROW[..len]);
                assert_eq!(
                    row_start(start, body, some(w), k),
                    row_start_of_cells(start, body, some(w), k),
                    "{start:?} {len} bytes at width {w}, row {k}"
                );
            }
        }
    }

    #[test]
    fn budget_and_window() {
        bolero::check!()
            .with_type::<(u8, u8, u8, u8, bool)>()
            .for_each(|&(h, m, i, n, f)| {
                let h = some(usize::from(h).max(1));
                prop_budget(h, m.into(), i.into(), n.into(), f);
            });
        bolero::check!()
            .with_type::<(u8, u8, u8, u8)>()
            .for_each(|(t, c, n, b)| {
                let total = usize::from(*n).max(1);
                prop_window(
                    usize::from(*t),
                    usize::from(*c) % total,
                    total,
                    usize::from(*b),
                );
            });
    }

    #[test]
    fn layout_wraps_like_a_terminal() {
        assert_eq!(
            layout(Pos::at(2, some(10)), "abcdefghijkl", some(10)),
            Pos { row: 1, col: 4 }
        );
        assert_eq!(
            layout(Pos::at(2, some(10)), "abcdefgh", some(10)),
            Pos { row: 1, col: 0 },
            "exact fill"
        );
        assert_eq!(
            layout(Pos::at(2, some(5)), "ab你", some(5)),
            Pos { row: 1, col: 2 },
            "wide wraps early"
        );
        assert_eq!(
            layout(Pos::ORIGIN, "你", some(1)),
            Pos { row: 1, col: 0 },
            "clamped to the width"
        );
        assert_eq!(
            crate::cells_for_tests("e\u{301}x", some(4)),
            [(0, (0, 0)), (3, (0, 1)), (4, (0, 2))]
        );
        let mut p = Pos { row: 0, col: 3 };
        assert_eq!(
            crate::place_for_tests(&mut p, 2, some(4)),
            Pos { row: 1, col: 0 }
        );
    }

    #[test]
    fn gutter_and_prompt() {
        let mut p = Painter::new(STYLED);
        for (prompt, gutter) in [("> ", 2), (">> ", 3), ("你 ", 3)] {
            p.sync_prompt(prompt);
            assert_eq!(p.gutter, gutter, "{prompt:?}");
        }
        p.sync_prompt("\x1b[1m>\r ");
        assert_eq!(p.prompt_text, "?[1m>? ", "sanitized");
    }

    #[test]
    fn wrapped_line_frames_and_cursor_moves() {
        let mut p = Painter::new(STYLED);
        let t = "abcdefghijkl";
        assert_eq!(
            frame(&mut p, &view(t, 12), size(10)),
            "\x1b[?25l\r\x1b[J\x1b[1;36m> \x1b[0mabcdefghijkl\x1b[5G\x1b[?25h"
        );
        assert_eq!(
            frame(&mut p, &view(t, 2), size(10)),
            "\x1b[1A\x1b[5G",
            "cursor only"
        );
        assert_eq!(
            frame(&mut p, &view(t, 2), size(10)),
            "",
            "nothing moved, nothing written"
        );
        assert_eq!(frame(&mut p, &view(t, 12), size(10)), "\x1b[1B\x1b[5G");
        p.invalidate();
        assert!(frame(&mut p, &view(t, 12), size(10)).starts_with("\x1b[?25l\x1b[1A\r\x1b[J"));
    }

    #[test]
    fn exact_fill_breaks_the_line() {
        let mut p = Painter::new(STYLED);
        let v = view("abcdefgh", 8);
        assert_eq!(
            frame(&mut p, &v, size(10)),
            "\x1b[?25l\r\x1b[J\x1b[1;36m> \x1b[0mabcdefgh\r\n\x1b[1G\x1b[?25h"
        );
        p.invalidate();
        assert!(frame(&mut p, &v, size(10)).starts_with("\x1b[?25l\x1b[1A\r"));
        // The final frame does not leave an empty row before the next line.
        let mut out = Vec::new();
        p.finish(&v, size(10), &mut out);
        assert!(
            String::from_utf8(out)
                .expect("utf-8")
                .ends_with("\x1b[0mabcdefgh\r\n\x1b[?25h")
        );
    }

    #[test]
    fn osc133_and_sync() {
        let mut p = Painter::new(Caps::ALL);
        let v = view("ab\ncd", 5);
        assert_eq!(
            frame(&mut p, &v, size(80)),
            "\x1b[?2026h\x1b[?25l\r\x1b[J\
             \x1b]133;A;cl=w\x07\x1b[1;36m> \x1b[0m\x1b]133;B\x07ab\r\n\
             \x1b]133;A;k=s\x07  \x1b]133;B\x07cd\
             \x1b[5G\x1b[?25h\x1b[?2026l"
        );
        let mut out = Vec::new();
        p.finish(&v, size(80), &mut out);
        assert!(out.ends_with(b"\r\n\x1b[?25h\x1b[?2026l\x1b]133;C\x07"));
        assert!(!p.has_region());
        // While the command runs, frames carry no prompt marks.
        assert!(!frame(&mut p, &view("", 0), size(80)).contains("133;A"));
        p.command_done(Some(130));
        let f = frame(&mut p, &view("", 0), size(80));
        assert!(
            f.starts_with("\x1b[?2026h\x1b[?25l\r\x1b[J\x1b]133;D;130\x07")
                && f.contains("133;A;cl=line"),
            "{f:?}"
        );
        assert_eq!(
            Caps::for_env(Some("linux"), None),
            Caps {
                osc133: false,
                sync: false,
                color: true,
                reflow: false
            }
        );
        assert!(!Caps::for_env(None, Some("1")).color);
        assert!(Caps::for_env(None, Some("")).color);
    }

    #[test]
    fn suggestions_below_the_query() {
        let mut p = Painter::new(STYLED);
        let items = [
            Item {
                label: "src/",
                label_marks: &[0],
                ..Item::default()
            },
            Item {
                label: "main.rs",
                detail: "src/",
                ..Item::default()
            },
        ];
        let mut v = view("@s", 2);
        v.menu = Some(Menu {
            items: &items,
            selected: 0,
            top: 0,
            start: 0,
        });
        assert_eq!(
            frame(&mut p, &v, size(20)),
            "\x1b[?25l\r\x1b[J\x1b[1;36m> \x1b[0m\x1b[4;36m@s\x1b[0m\
             \r\n  \x1b[1;36m›\x1b[0m\x1b[1m \x1b[1;36ms\x1b[0m\x1b[1mrc/\x1b[0m\
             \r\n    main.rs  \x1b[2msrc/\x1b[0m\
             \x1b[2A\x1b[5G\x1b[?25h"
        );
        let mut out = Vec::new();
        p.finish(&v, size(20), &mut out);
        assert!(
            !String::from_utf8_lossy(&out).contains("src/"),
            "no menu in the final frame"
        );
        // Two rows: one suggestion row and a scroll hint.
        let mut p = Painter::new(STYLED);
        let abc = [
            Item {
                label: "a",
                ..Item::default()
            },
            Item {
                label: "b",
                ..Item::default()
            },
            Item {
                label: "c",
                ..Item::default()
            },
        ];
        v.menu = Some(Menu {
            items: &abc,
            selected: 2,
            top: 0,
            start: 0,
        });
        let f = frame(&mut p, &v, Size::new(20, 2));
        assert_eq!(f.matches("\r\n").count(), 1, "{f:?}");
        assert!(
            f.contains("›\x1b[0m\x1b[1m c") && f.contains("\x1b[2m 3/3\x1b[0m"),
            "{f:?}"
        );
        let f = frame(&mut Painter::new(STYLED), &v, Size::new(4, 2));
        assert!(
            !f.contains("3/3"),
            "hint left out when it does not fit: {f:?}"
        );
    }

    #[test]
    fn suggestions_under_a_middle_row() {
        let mut p = Painter::new(STYLED);
        let text = "alpha\nsee @s\nomega";
        let at = text.find('@').expect("@");
        let items = [Item {
            label: "src/",
            label_marks: &[0],
            ..Item::default()
        }];
        let mut v = view(text, at + 2);
        v.menu = Some(Menu {
            items: &items,
            selected: 0,
            top: 0,
            start: at,
        });
        let f = frame(&mut p, &v, size(40));
        assert!(f.contains("see \x1b[4;36m@s\x1b[0m"), "{f:?}");
        assert!(f.contains("\x1b[2m↓\x1b[0m"), "rows below hidden: {f:?}");
        assert!(
            !f.contains("omega") && f.contains("      \x1b[1;36m›\x1b[0m\x1b[1m \x1b[1;36ms"),
            "{f:?}"
        );
        v.menu = None;
        let f = frame(&mut p, &v, size(40));
        assert!(f.contains("omega") && !f.contains('›'), "{f:?}");
    }

    #[test]
    fn tokens_paint_as_labels() {
        let text = "see @src/deep/main.rs ok";
        let tokens = [Token {
            range: 4..21,
            label: "@main.rs",
        }];
        let mut v = view(text, text.len());
        v.tokens = &tokens;
        let mut p = Painter::new(STYLED);
        let f = frame(&mut p, &v, size(80));
        assert!(
            f.contains("see \x1b[1;36m@main.rs\x1b[0m ok\x1b[18G"),
            "{f:?}"
        );
        assert_eq!(
            p.rows[0],
            layout(Pos::at(2, some(80)), "see @main.rs ok", some(80)),
            "laid out as painted"
        );
        // A cursor inside a token shows at its start.
        v.cursor = 10;
        assert_eq!(frame(&mut p, &v, size(80)), "\x1b[7G");
        // Broken tokens are ignored rather than trusted.
        let bad = [
            Token {
                range: 3..99,
                label: "x",
            },
            Token {
                range: Range { start: 2, end: 1 },
                label: "y",
            },
        ];
        v.tokens = &bad;
        assert!(frame(&mut p, &v, size(80)).contains("see @src/deep/main.rs ok"));
    }

    #[test]
    fn the_placeholder_is_cut() {
        let mut p = Painter::new(STYLED);
        let mut v = view("", 0);
        v.placeholder = "message";
        assert_eq!(
            frame(&mut p, &v, Size::new(6, 24)),
            "\x1b[?25l\r\x1b[J\x1b[1;36m> \x1b[0m\x1b[2;3mmes\x1b[0m\x1b[3G\x1b[?25h"
        );
    }

    #[test]
    fn notes_are_above_the_input() {
        let mut p = Painter::new(STYLED);
        let mut v = view("hi", 2);
        let dim = |text| Line::new(text, Style::PLAIN.dim());
        let notes = [dim("working"), dim("> ").with("and then", Style::PLAIN)];
        v.notes = &notes;
        let f = frame(&mut p, &v, Size::new(9, 24));
        let want = "\x1b[2mworking\x1b[0m\r\n\x1b[2m> \x1b[0mand th\r\n\x1b[1;36m> \x1b[0mhi";
        assert!(f.contains(want), "{f:?}");
        assert_eq!((p.shown().notes, p.cursor()), (2, (2, 4)));
        p.check();
        // The first stays longest, the input always.
        for (rows, notes) in [(3, 1), (2, 1), (1, 0)] {
            frame(&mut p, &v, Size::new(20, rows));
            assert_eq!(p.shown().notes, notes);
        }
        p.check();
    }

    /// It is under the menu, and the first thing a short screen does without.
    #[test]
    fn the_footer_is_below_all() {
        let mut p = Painter::new(STYLED);
        let mut v = view("hi", 2);
        let footer = Line::new("a model and more", Style::PLAIN.dim());
        v.footer = Some(&footer);
        assert_eq!(
            frame(&mut p, &v, Size::new(9, 24)),
            "\x1b[?25l\r\x1b[J\x1b[1;36m> \x1b[0mhi\r\n\x1b[2ma model \x1b[0m\x1b[1A\x1b[5G\x1b[?25h"
        );
        v.menu = Some(Menu {
            items: &ITEMS,
            selected: 0,
            top: 0,
            start: 0,
        });
        let f = frame(&mut p, &v, size(40));
        assert!(f.contains("ng/folder/\x1b[0m\r\n\x1b[2ma model"), "{f:?}");
        assert!(f.ends_with("\x1b[4A\x1b[5G\x1b[?25h"), "{f:?}");
        frame(&mut p, &v, Size::new(40, 6));
        assert_eq!((p.shown().footer, p.shown().menu), (0, 3));
        // What is left behind has none.
        let mut out = Vec::new();
        p.finish(&v, size(40), &mut out);
        assert!(!String::from_utf8_lossy(&out).contains("model"));
    }

    #[test]
    fn window_scrolls_by_screen_rows() {
        let mut p = Painter::new(STYLED);
        p.set_max_rows(3);
        let text = "0\n1\n2\n3\n4\n5\n6\n7\n8\n9";
        let at = |c: char| text.find(c).expect("digit");
        let f = frame(&mut p, &view(text, at('7')), size(80));
        assert_eq!(window_of(&p), (5, 8));
        assert!(
            f.contains("\x1b[2m↑\x1b[0m 5") && f.contains("\x1b[2m↓\x1b[0m 7"),
            "{f:?}"
        );
        assert_eq!(
            frame(&mut p, &view(text, at('6')), size(80)),
            "\x1b[1A\x1b[3G"
        );
        frame(&mut p, &view(text, at('4')), size(80));
        assert_eq!(window_of(&p), (4, 7));

        let text = "0\n1234567890\n2";
        let mut p = Painter::new(STYLED);
        p.set_max_rows(3);
        let f = frame(&mut p, &view(text, text.len()), Size::new(4, 24));
        assert_eq!(window_of(&p), (3, 6));
        assert_eq!(
            f,
            "\x1b[?25l\r\x1b[J7890\r\n\r\n\x1b[2m↑\x1b[0m 2\x1b[4G\x1b[?25h"
        );
    }

    #[test]
    fn tall_row_is_clipped() {
        let body = "abcdefghijklmnopqrstuvwxyz0123";
        let mut p = Painter::new(STYLED);
        p.set_max_rows(2);
        let f = frame(&mut p, &view(body, body.len()), size(10));
        assert_eq!(window_of(&p), (2, 4));
        assert_eq!(f, "\x1b[?25l\r\x1b[Jstuvwxyz0123\x1b[3G\x1b[?25h");
        let f = frame(&mut p, &view(body, 0), size(10));
        assert_eq!(window_of(&p), (0, 2));
        assert!(
            f.contains("\x1b[0mabcdefghijklmnopqr\x1b[1A\x1b[3G"),
            "{f:?}"
        );
    }

    #[test]
    fn controls_never_reach_the_terminal() {
        let mut p = Painter::new(STYLED);
        let f = frame(&mut p, &view("a\x1b[2Jb\tc\u{9b}d", 0), size(80));
        assert!(f.contains("\x1b[0ma?[2Jb    c?d"), "{f:?}");
        p.print_above(&Line::new("x\x07y\r\nz", Style::PLAIN));
        let f = frame(&mut p, &view("", 0), size(80));
        assert!(f.contains("x?y?z\r\n"), "CR LF is one cluster: one `?`");
    }

    #[test]
    fn print_above_keeps_the_region_below() {
        let mut p = Painter::new(Caps::PLAIN);
        let v = view("hi", 2);
        frame(&mut p, &v, size(20));
        let red = Style::PLAIN.fg(crate::Color::Ansi(9)).bold();
        p.print_above(&Line::new("o", Style::PLAIN).with("ne", red));
        p.print_above(&Line::new("two", Style::PLAIN));
        assert_eq!(
            frame(&mut p, &v, size(20)),
            "\x1b[?25l\r\x1b[Jone\r\ntwo\r\n> hi\x1b[5G\x1b[?25h",
            "printed once, with the frame"
        );
        assert_eq!(frame(&mut p, &v, size(20)), "", "nothing left");
        let mut p = Painter::new(STYLED);
        p.print_above(&Line::new("two", red));
        assert!(frame(&mut p, &v, size(20)).contains("\x1b[1;91mtwo\x1b[0m\r\n"));
    }

    #[test]
    fn the_live_line_shows_its_last_rows() {
        let mut p = Painter::new(Caps::PLAIN);
        let mut v = view("hi", 2);
        let line = Line::new("abcdefghijkl", Style::PLAIN);
        v.live = Some(&line);
        assert_eq!(
            frame(&mut p, &v, Size::new(5, 9)),
            "\x1b[?25l\r\x1b[Jabcdefghijkl\r\n> hi\x1b[5G\x1b[?25h"
        );
        assert_eq!((p.shown().live, p.cursor()), (3, (3, 4)));
        // A row filled to the margin is one row.
        let line = Line::new("abcdefghij", Style::PLAIN);
        v.live = Some(&line);
        assert_eq!(
            frame(&mut p, &v, Size::new(5, 9)),
            "\x1b[?25l\x1b[3A\r\x1b[Jabcdefghij\r\n> hi\x1b[5G\x1b[?25h"
        );
        assert_eq!(p.shown().live, 2);
        // Half the screen at most, its end.
        assert!(frame(&mut p, &v, Size::new(5, 2)).contains("Jfghij\r\n> hi"));
        frame(&mut p, &v, Size::new(5, 1));
        assert_eq!(p.shown().live, 0);
    }

    #[test]
    fn a_growing_line_is_written_once() {
        let mut p = Painter::new(STYLED);
        let mut v = view("hi", 2);
        let dim = Style::PLAIN.dim();
        let [one, two, cluster] = ["one", "one two", "one two\u{301}"].map(|t| Line::new(t, dim));
        v.live = Some(&one);
        frame(&mut p, &v, size(20));
        assert_eq!(frame(&mut p, &v, size(20)), "", "nothing to do");
        v.live = Some(&two);
        assert_eq!(
            frame(&mut p, &v, size(20)),
            "\x1b[1A\x1b[4G\x1b[2m two\x1b[0m\x1b[1B\x1b[5G"
        );
        v.live = Some(&cluster);
        assert!(frame(&mut p, &v, size(20)).contains("\x1b[J"), "a cluster");
        v.live = Some(&one);
        assert!(frame(&mut p, &v, size(20)).contains("\x1b[J"), "shorter");
        let bold = one.clone().with(" b", dim.bold());
        v.live = Some(&bold);
        let more = "\x1b[1A\x1b[4G\x1b[1;2m b\x1b[0m\x1b[1B\x1b[5G";
        assert_eq!(frame(&mut p, &v, size(20)), more, "in another style");
        let bold = Line::new("one b", dim.bold());
        v.live = Some(&bold);
        assert!(frame(&mut p, &v, size(20)).contains("\x1b[J"), "restyled");
    }

    /// However a line grew, the screen is as if it had been painted at once,
    /// and a resize still finds the region.
    #[test]
    #[expect(clippy::many_single_char_names, reason = "short test bindings")]
    fn a_grown_line_looks_painted_at_once() {
        const MORE: [&str; 8] = [
            "a",
            "word ",
            " ",
            "中",
            "\u{301}",
            "\t",
            "\x1b",
            "👩\u{200d}",
        ];
        bolero::check!()
            .with_type::<(Vec<u8>, u8, u8, u8)>()
            .for_each(|(pieces, w, h, to)| {
                let of = |w: u8| u16::from(w % 24) + 4;
                let (w, h, to) = (of(*w), u16::from(h % 8) + 3, of(*to));
                let rows = |s: &Screen| (0..usize::from(h)).map(|r| s.row(r).cloned()).collect();
                let at_once = |v: &View<'_>, w: u16| -> Vec<_> {
                    let mut s = Screen::new(w.into(), h.into());
                    s.feed(frame(&mut Painter::new(STYLED), v, Size::new(w, h)).as_bytes());
                    rows(&s)
                };
                let mut p = Painter::new(STYLED);
                let mut s = Screen::new(w.into(), h.into());
                s.set_reflow(true);
                let mut line = Line::default();
                for piece in pieces.iter().take(24) {
                    let bold = Style::PLAIN.bold();
                    let style = if piece & 32 == 0 { Style::PLAIN } else { bold };
                    line.push(MORE[usize::from(piece % 8)], style);
                    let mut v = view("hi", 1);
                    v.live = Some(&line);
                    s.feed(frame(&mut p, &v, Size::new(w, h)).as_bytes());
                    let got: Vec<_> = rows(&s);
                    assert_eq!(got, at_once(&v, w), "{line:?} at {w}x{h}");
                    assert_eq!((s.cursor().row, s.cursor().col), p.cursor());
                }
                let mut v = view("hi", 1);
                v.live = Some(&line);
                s.resize(to.into(), h.into());
                s.feed(frame(&mut p, &v, Size::new(to, h)).as_bytes());
                if p.restarts() == 0 && s.scrollback().is_empty() {
                    let got: Vec<_> = rows(&s);
                    assert_eq!(got, at_once(&v, to), "{line:?} from {w} to {to}");
                }
            });
    }

    #[test]
    #[expect(clippy::many_single_char_names, reason = "short test bindings")]
    fn vertical_motion_follows_soft_wrap() {
        let mut p = Painter::new(STYLED);
        let t = "abcdefghijklmnopqrst\nxy";
        let mut v = view(t, 5);
        let s = size(10);
        frame(&mut p, &v, s);
        let go = |p: &mut Painter, v: &mut View<'_>, n: isize| {
            let r = p.vertical(v, s, n.unsigned_abs(), n < 0);
            if let Some(c) = r {
                v.cursor = c;
            }
            r
        };
        assert_eq!(go(&mut p, &mut v, 1), Some(15));
        assert_eq!(go(&mut p, &mut v, 1), Some(20), "short row: its end");
        assert_eq!(
            go(&mut p, &mut v, 1),
            Some(23),
            "next buffer row, goal column kept"
        );
        assert_eq!(go(&mut p, &mut v, 1), None, "last row");
        assert_eq!(go(&mut p, &mut v, -2), Some(15), "goal column restored");
        assert_eq!(go(&mut p, &mut v, -5), Some(5));
        assert_eq!(go(&mut p, &mut v, -1), None);
        // Before a wide char that wrapped early; never inside a token.
        let mut p = Painter::new(STYLED);
        let mut v = view("ab你c", 2);
        frame(&mut p, &v, Size::new(5, 24));
        assert_eq!(p.cursor(), (1, 0));
        assert_eq!(p.vertical(&v, Size::new(5, 24), 1, true), Some(0));
        let text = "abcdefghij\nxy@a/b/c/d.rs";
        let tokens = [Token {
            range: 13..24,
            label: "@d.rs",
        }];
        v = view(text, 9);
        v.tokens = &tokens;
        let c = p.vertical(&v, size(80), 1, false).expect("moves");
        assert!([13, 24].contains(&c), "{c}");
    }

    #[test]
    fn cache_follows_edits() {
        let mut p = Painter::new(STYLED);
        frame(&mut p, &view("abc\nlong row here\nz", 0), size(10));
        assert_eq!(p.rows.len(), 3);
        let text = "abc\nlong\n row here\nz你好你好你好";
        let mut v = view(text, text.len());
        v.unchanged = Some(Unchanged { head: 1, tail: 0 });
        frame(&mut p, &v, size(10));
        let fresh: Vec<Pos> = text
            .split('\n')
            .map(|b| layout(Pos::at(2, some(10)), b, some(10)))
            .collect();
        assert_eq!(p.rows, fresh);
    }

    #[test]
    fn resize_predicts_the_reflowed_cursor() {
        // Painted at width 80, the terminal reflows to 10: the input now takes
        // two rows and the cursor is on the second.
        let mut p = Painter::new(STYLED);
        let v = view("abcdefghijkl", 12);
        frame(&mut p, &v, size(80));
        assert!(frame(&mut p, &v, size(10)).starts_with("\x1b[?25l\x1b[1A\r\x1b[J"));
        // Without reflow the cursor row is unchanged.
        let mut p = Painter::new(Caps {
            reflow: false,
            ..STYLED
        });
        frame(&mut p, &v, size(80));
        assert!(frame(&mut p, &v, size(10)).starts_with("\x1b[?25l\r\x1b[J"));
    }

    // ── the model check: frames replayed into a terminal model ─────────────

    const PIECES: &[&str] = &[
        "a",
        "bc",
        " ",
        "\t",
        "中",
        "e\u{301}",
        "\n",
        "wxyz",
        "klmnopqrstu",
        "x\u{7}",
    ];
    const ITEMS: [Item<'static>; 3] = [
        Item {
            label: "one",
            detail: "first/",
            label_marks: &[0],
            detail_marks: &[],
        },
        Item {
            label: "two",
            detail: "",
            label_marks: &[],
            detail_marks: &[],
        },
        Item {
            label: "three",
            detail: "a/long/folder/",
            label_marks: &[],
            detail_marks: &[3],
        },
    ];

    /// A piece of the live line (it never looks like a transcript line).
    const LIVE: &str = "wo中rd ";

    /// The editor, as far as the painter cares.
    struct Ed {
        text: String,
        cursor: usize,
        tokens: Vec<(Range<usize>, String)>,
        menu: Option<(usize, usize)>,
        notes: usize,
        live: usize,
        footer: bool,
    }

    impl Ed {
        fn new() -> Self {
            Self {
                text: String::new(),
                cursor: 0,
                tokens: Vec::new(),
                menu: None,
                notes: 0,
                live: 0,
                footer: false,
            }
        }

        fn insert(&mut self, s: &str) {
            let c = self.cursor;
            self.text.insert_str(c, s);
            for t in &mut self.tokens {
                if t.0.start >= c {
                    t.0 = t.0.start + s.len()..t.0.end + s.len();
                }
            }
            self.cursor += s.len();
            self.menu = None;
        }

        fn delete_left(&mut self) {
            let c = self.cursor;
            if let Some(i) = self.tokens.iter().position(|t| t.0.end == c) {
                self.tokens.remove(i);
                return;
            }
            let a = text::prev_boundary(&self.text, c);
            self.text.replace_range(a..c, "");
            for t in &mut self.tokens {
                if t.0.start >= c {
                    t.0 = t.0.start - (c - a)..t.0.end - (c - a);
                }
            }
            self.cursor = a;
            self.menu = None;
        }

        fn snap(&mut self, forward: bool) {
            if let Some(t) = self
                .tokens
                .iter()
                .find(|t| t.0.start < self.cursor && self.cursor < t.0.end)
            {
                self.cursor = if forward { t.0.end } else { t.0.start };
            }
        }

        fn add_token(&mut self) {
            let c = self.cursor;
            let word = self.text[..c].len()
                - self.text[..c]
                    .trim_end_matches(|ch: char| ch.is_ascii_lowercase())
                    .len();
            if word >= 2
                && !self
                    .tokens
                    .iter()
                    .any(|t| t.0.end > c - word && t.0.start < c)
            {
                self.tokens.push((c - word..c, "@t".into()));
                self.tokens.sort_by_key(|t| t.0.start);
            }
        }

        /// Each buffer row as the final frame paints it.
        fn painted_rows(&self) -> Vec<String> {
            let mut out = Vec::new();
            let mut at = 0;
            for (i, row) in self.text.split('\n').enumerate() {
                let r = at..at + row.len();
                at = r.end + 1;
                let mut s = String::from(if i == 0 { "> " } else { "  " });
                let mut k = r.start;
                for t in self
                    .tokens
                    .iter()
                    .filter(|t| t.0.start >= r.start && t.0.end <= r.end)
                {
                    text::visible(&self.text[k..t.0.start], &mut s);
                    text::visible(&t.1, &mut s);
                    k = t.0.end;
                }
                text::visible(&self.text[k..r.end], &mut s);
                s.truncate(s.trim_end_matches(' ').len());
                out.push(s);
            }
            out
        }
    }

    /// What happened, as a failure shows it.
    #[expect(dead_code, reason = "read through Debug")]
    #[derive(Debug)]
    enum Event {
        Step {
            op: (u8, u8, u8),
            stale: bool,
            size: (u16, u16),
        },
        Bytes {
            out: String,
            cursor: (usize, usize),
            painter: (usize, usize),
        },
    }

    /// The test's view of the transcript: everything above the region.
    struct World {
        screen: Screen,
        p: Painter,
        ed: Ed,
        expected: Vec<String>,
        /// The region's top went above the screen (rows left in scrollback):
        /// only tagged transcript lines are compared from then on.
        stale: bool,
        /// Recent steps and their bytes, for failure messages.
        /// For a failure's message.
        log: Vec<Event>,
        /// The terminal truncates on resize: line texts no longer compare.
        lossy: bool,
        printed: usize,
        w: u16,
        h: u16,
    }

    impl World {
        fn new(w: u16, h: u16, reflow: bool, max_rows: usize) -> Self {
            let mut screen = Screen::new(usize::from(w), usize::from(h));
            screen.set_reflow(reflow);
            let mut p = Painter::new(Caps {
                reflow,
                ..Caps::ALL
            });
            p.set_max_rows(max_rows);
            Self {
                screen,
                p,
                ed: Ed::new(),
                expected: Vec::new(),
                stale: false,
                log: Vec::new(),
                lossy: false,
                printed: 0,
                w,
                h,
            }
        }

        fn size(&self) -> Size {
            Size::new(self.w, self.h)
        }

        fn with_view<R>(&mut self, f: impl FnOnce(&mut Painter, &View<'_>, Size) -> R) -> R {
            let tokens: Vec<Token<'_>> = self
                .ed
                .tokens
                .iter()
                .map(|t| Token {
                    range: t.0.clone(),
                    label: &t.1,
                })
                .collect();
            let note = Line::new("working", Style::PLAIN).with(" hard", Style::PLAIN.bold());
            let notes = [note.clone(), note.clone(), note.clone(), note];
            let live = Line::new(&LIVE.repeat(self.ed.live), Style::PLAIN.dim());
            let v = View {
                prompt: "> ",
                text: &self.ed.text,
                cursor: self.ed.cursor,
                tokens: &tokens,
                placeholder: "",
                menu: self.ed.menu.map(|(start, sel)| Menu {
                    items: &ITEMS,
                    selected: sel,
                    top: 0,
                    start,
                }),
                notes: &notes[..self.ed.notes],
                footer: self.ed.footer.then_some(&notes[0]),
                live: Some(&live),
                unchanged: None,
            };
            let size = self.size();
            f(&mut self.p, &v, size)
        }

        fn frame(&mut self) {
            self.frame_then(|_| {});
        }

        fn frame_then(&mut self, after: impl FnOnce(&mut Self)) {
            let mut out = Vec::new();
            self.with_view(|p, v, s| p.frame(v, s, &mut out));
            self.feed(&out);
            after(self);
            self.check("frame");
        }

        fn feed(&mut self, out: &[u8]) {
            self.log.push(Event::Bytes {
                out: String::from_utf8_lossy(out).into_owned(),
                cursor: (self.screen.cursor_abs_row(), self.screen.cursor().col),
                painter: self.p.cursor(),
            });
            assert!(
                !out.iter()
                    .any(|&b| b < 0x20 && ![0x07, 0x0a, 0x0d, 0x1b].contains(&b)),
                "only CR, LF, ESC and BEL (OSC end) as controls: {:?}",
                String::from_utf8_lossy(out)
            );
            self.screen.feed(out);
            self.screen.check();
        }

        fn region_top(&self, lines: &[LogicalLine]) -> usize {
            lines
                .get(self.expected.len())
                .map_or(self.screen.cursor_abs_row(), |l| l.first_row)
        }

        fn check(&mut self, what: &str) {
            let ctx = || {
                format!(
                    "{what}: {:?} at {} in {}x{}",
                    self.ed.text, self.ed.cursor, self.w, self.h
                )
            };
            self.p.check();
            let lines = self.screen.lines();
            let tags = |v: &mut dyn Iterator<Item = String>| -> Vec<String> {
                v.filter(|l| l.starts_with('#')).collect()
            };
            if self.stale || self.lossy {
                let got = tags(&mut lines.iter().map(|l| l.text.clone()));
                let want = tags(&mut self.expected.iter().cloned());
                if self.lossy {
                    assert_eq!(
                        got.len(),
                        want.len(),
                        "transcript lines kept: {}\n{got:#?}\n{want:#?}\n{:#?}",
                        ctx(),
                        self.screen.transcript()
                    );
                } else {
                    assert_eq!(
                        got,
                        want,
                        "transcript once, in order: {}\n{:#?}\n{:#?}",
                        ctx(),
                        &self.log[self.log.len().saturating_sub(12)..],
                        self.screen.transcript()
                    );
                }
            } else {
                let k = self.expected.len();
                let got: Vec<&str> = lines.iter().take(k).map(|l| l.text.as_str()).collect();
                assert_eq!(got, self.expected, "transcript above the region: {}", ctx());
                assert_eq!(
                    self.screen.clamped_moves(),
                    0,
                    "a frame climbed past the screen top: {}",
                    ctx()
                );
            }
            let cur = self.screen.cursor();
            if !self.p.has_region() {
                assert_eq!(cur.col, 0, "fresh line after the region: {}", ctx());
                return;
            }
            let (prow, pcol) = self.p.cursor();
            assert_eq!(cur.col, pcol, "cursor column: {}", ctx());
            if !self.stale {
                let top = self.region_top(&lines);
                assert_eq!(
                    self.screen.cursor_abs_row(),
                    top + prow,
                    "cursor row: {}",
                    ctx()
                );
                let shown = self.p.shown();
                let last = lines
                    .iter()
                    .rposition(|l| !l.text.is_empty())
                    .map_or(0, |i| lines[i].first_row + lines[i].rows - 1);
                assert!(
                    last < top + usize::from(self.h),
                    "region taller than the screen: {}",
                    ctx()
                );
                assert!(
                    shown.live + shown.notes + shown.input + shown.menu + shown.footer
                        <= usize::from(self.h),
                    "rows: {}",
                    ctx()
                );
            }
            let after = self.ed.text[self.ed.cursor..].chars().next();
            let on_token = self.ed.tokens.iter().any(|t| t.0.start == self.ed.cursor);
            if let Some(c) = after.filter(|c| c.is_ascii_graphic() || *c == '中')
                && !on_token
            {
                let cell = self.screen.cell(cur.row, cur.col).map(screen::Cell::text);
                assert_eq!(
                    cell.and_then(|t| t.chars().next()),
                    Some(c),
                    "under the cursor: {}",
                    ctx()
                );
            }
        }

        fn print(&mut self, n: usize, len: usize) {
            for i in 0..n {
                self.printed += 1;
                let mut line = format!("#{}:", self.printed);
                line.extend((0..len).map(|k| char::from(b'a' + ((k + i) % 26) as u8)));
                let style = Style::PLAIN.fg(crate::Color::Ansi(2));
                self.p.print_above(&Line::new(&line, style));
                self.expected.push(line);
            }
            let mut out = Vec::new();
            self.with_view(|p, v, s| p.frame(v, s, &mut out));
            self.feed(&out);
            self.check("print_above");
        }

        fn resize(&mut self, w: u16, h: u16) {
            if w != self.w && !self.screen.reflow() {
                self.lossy = true;
            }
            self.w = w;
            self.h = h;
            self.screen.resize(usize::from(w), usize::from(h));
            if self.p.has_region()
                && self.region_top(&self.screen.lines()) < self.screen.scrollback().len()
            {
                self.stale = true;
            }
            let restarts = self.p.restarts();
            self.frame_then(|w| w.stale |= w.p.restarts() != restarts);
        }

        fn finish(&mut self) {
            // Where the painter climbs to (its region top, as it believes).
            let top = self.screen.cursor_abs_row() - self.p.cursor().0;
            let mut out = Vec::new();
            self.with_view(|p, v, s| p.finish(v, s, &mut out));
            self.feed(&out);
            let lines = self.screen.lines();
            let done: Vec<String> = lines
                .iter()
                .filter(|l| l.first_row >= top && l.first_row < self.screen.cursor_abs_row())
                .map(|l| l.text.clone())
                .collect();
            if !self.stale && !self.lossy {
                let got: Vec<&String> = done.iter().filter(|l| !l.is_empty()).collect();
                let mut want = self.ed.painted_rows();
                want.retain(|l| !l.is_empty());
                assert_eq!(
                    got,
                    want.iter().collect::<Vec<_>>(),
                    "final frame shows the whole input"
                );
            }
            self.expected.extend(done);
            self.p.command_done(Some(0));
            self.ed = Ed::new();
            self.check("finish");
        }

        fn step(&mut self, op: u8, a: u8, b: u8) {
            self.log.push(Event::Step {
                op: (op % 16, a, b),
                stale: self.stale,
                size: (self.w, self.h),
            });
            match op % 16 {
                0..=4 => {
                    self.ed.insert(PIECES[usize::from(a) % PIECES.len()]);
                    self.frame();
                }
                5 => {
                    self.ed.delete_left();
                    self.frame();
                }
                6 => {
                    self.ed.cursor = text::prev_boundary(&self.ed.text, self.ed.cursor);
                    self.ed.snap(false);
                    self.frame();
                }
                7 => {
                    self.ed.cursor = text::next_boundary(&self.ed.text, self.ed.cursor);
                    self.ed.snap(true);
                    self.frame();
                }
                8 => {
                    if let Some(c) =
                        self.with_view(|p, v, s| p.vertical(v, s, 1, a.is_multiple_of(2)))
                    {
                        self.ed.cursor = c;
                    }
                    self.frame();
                }
                9 => {
                    self.ed.add_token();
                    self.frame();
                }
                10 => {
                    self.ed.menu = match self.ed.menu {
                        Some(_) => None,
                        None => Some((
                            text::prev_boundary(&self.ed.text, self.ed.cursor),
                            usize::from(a) % 3,
                        )),
                    };
                    self.frame();
                }
                11 => {
                    if a.is_multiple_of(2) {
                        // Mostly none or the status; a queue now and then.
                        self.ed.notes =
                            usize::from((b % 12).saturating_sub(7)).max(usize::from(b % 2));
                        self.ed.footer = b.is_multiple_of(4);
                    } else {
                        self.ed.live = usize::from((b % 12).saturating_sub(6));
                    }
                    self.frame();
                }
                12 | 13 => self.print(usize::from(a % 3) + 1, usize::from(b % 24)),
                14 => self.resize(u16::from(a % 13) + 2, u16::from(b % 9) + 2),
                _ => {
                    if a.is_multiple_of(4) {
                        self.finish();
                    } else {
                        self.ed.cursor = 0;
                        self.frame();
                    }
                }
            }
        }
    }

    /// One random session against the screen model (L1/L2 via bolero, and a
    /// fixed-seed sweep below).
    /// Returns whether the session stayed under the strict oracle.
    fn prop_session(w: u8, h: u8, reflow: bool, max_rows: u8, ops: &[(u8, u8, u8)]) -> bool {
        let mut world = World::new(
            u16::from(w % 13) + 2,
            u16::from(h % 9) + 2,
            reflow,
            usize::from(max_rows % 5) + 1,
        );
        world.frame();
        for &(op, a, b) in ops.iter().take(60) {
            world.step(op, a, b);
        }
        world.finish();
        !world.stale && !world.lossy
    }

    #[test]
    fn frames_match_a_terminal_model() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut rand = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        };
        // `sessions` draws more for Miri.
        let sessions = if cfg!(miri) { 2 } else { 300 };
        let mut strict = 0;
        for _ in 0..sessions {
            let (w, h, reflow, m) = (rand(), rand(), rand() % 4 != 0, rand());
            let ops: Vec<(u8, u8, u8)> = (0..40).map(|_| (rand(), rand(), rand())).collect();
            strict += usize::from(prop_session(w, h, reflow, m, &ops));
        }
        // The exact oracle (transcript, cursor row) must cover most sessions.
        assert!(
            strict * 2 >= sessions,
            "only {strict} of {sessions} sessions checked strictly"
        );
    }

    #[test]
    fn sessions() {
        bolero::check!()
            .with_type::<(u8, u8, bool, u8, Vec<(u8, u8, u8)>)>()
            .for_each(|(w, h, r, m, ops)| {
                prop_session(*w, *h, *r, *m, ops);
            });
    }
}

#[cfg(kani)]
mod proofs {
    use super::{prop_ascii_advances, prop_ascii_conserves, prop_budget, prop_window, some};

    /// Any number up to `max`. Drawn from a byte, so the solver knows the
    /// upper bits are zero instead of having to find out.
    fn upto(max: u8) -> usize {
        let n: u8 = kani::any();
        kani::assume(n <= max);
        n.into()
    }

    /// `ROW` is plain ASCII (`tests::row_is_plain`): no need to look again.
    fn plain_ascii(_: &str) -> bool {
        true
    }

    /// ASCII layout conserves columns for every prefix ≤ 64, length ≤ 16,
    /// width 1..=64.
    #[kani::proof]
    #[kani::stub(crate::uni::plain_ascii, plain_ascii)]
    #[kani::unwind(2)]
    fn ascii_layout() {
        let (prefix, width) = (upto(64), upto(64));
        kani::assume(width >= 1);
        prop_ascii_conserves(prefix, upto(16), some(width));
    }

    /// Appending advances, for every prefix ≤ 32, length < 8, width 1..=32.
    #[kani::proof]
    #[kani::stub(crate::uni::plain_ascii, plain_ascii)]
    #[kani::unwind(2)]
    fn ascii_layout_advances() {
        let (prefix, width) = (upto(32), upto(32));
        kani::assume(width >= 1);
        let len = upto(7);
        prop_ascii_advances(prefix, len, some(width));
    }

    /// The frame fits the screen for every height, row cap, item count.
    #[kani::proof]
    fn budget_fits() {
        prop_budget(
            kani::any(),
            kani::any(),
            kani::any(),
            kani::any(),
            kani::any(),
        );
    }

    /// The window holds the cursor row within the budget, for all inputs.
    #[kani::proof]
    fn window_holds_cursor() {
        let (wtop, cur, total, b): (usize, usize, usize, usize) =
            (kani::any(), kani::any(), kani::any(), kani::any());
        kani::assume(
            cur < total && total < usize::MAX / 2 && b < usize::MAX / 2 && wtop < usize::MAX / 2,
        );
        prop_window(wtop, cur, total, b);
    }
}
