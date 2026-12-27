//! Properties of the screen model. Each `prop_*` is the single source of
//! truth; the harnesses below only choose inputs. See docs/VERIFICATION.md.

use std::fmt::Write as _;

use crate::Screen;

/// Any bytes, fed in any pieces with resizes between them: no panic, every
/// structural invariant holds after each piece (cursor in bounds, wide
/// clusters whole, bounded logs).
/// A piece of input, then maybe a resize to `(cols % 24, rows % 12)`.
pub(crate) type Piece = (Vec<u8>, Option<(u8, u8)>);

pub(crate) fn prop_any_bytes(cols: usize, rows: usize, reflow: bool, pieces: &[Piece]) {
    let mut s = Screen::new(cols, rows);
    s.set_reflow(reflow);
    s.check();
    for (bytes, size) in pieces {
        s.feed(bytes);
        s.check();
        if let Some((c, r)) = *size {
            s.resize(usize::from(c % 24), usize::from(r % 12));
            s.check();
        }
        let c = s.cursor();
        let (w, h) = s.size();
        assert!(c.row < h && c.col < w, "cursor {c:?} outside {w}x{h}");
    }
}

/// Feeding bytes in pieces gives the same screen as feeding them at once.
pub(crate) fn prop_split_invariant(cols: usize, rows: usize, bytes: &[u8], cuts: &[usize]) {
    let mut whole = Screen::new(cols, rows);
    whole.feed(bytes);
    let mut split = Screen::new(cols, rows);
    let mut at = 0;
    for &c in cuts {
        let end = (at + c).min(bytes.len());
        split.feed(&bytes[at..end]);
        at = end;
    }
    split.feed(&bytes[at..]);
    assert_eq!(
        snapshot(&whole),
        snapshot(&split),
        "split feeding changed the result for {bytes:?}"
    );
    assert_eq!(whole.take_replies(), split.take_replies(), "replies differ");
}

/// Printing `n` printable ASCII bytes with autowrap: the text lands row by
/// row, the cursor follows with pending wrap at the margin, and rows that
/// leave the top go to the scrollback in order.
pub(crate) fn prop_ascii_wrap(cols: usize, rows: usize, n: usize) {
    let (cols, rows) = (cols.max(1), rows.max(1));
    let text: Vec<u8> = (0..n).map(|i| b'a' + (i % 26) as u8).collect();
    let mut s = Screen::new(cols, rows);
    s.feed(&text);
    s.check();
    let used = n.div_ceil(cols).max(1);
    let scrolled = used.saturating_sub(rows);
    assert_eq!(s.scrollback().len(), scrolled, "rows scrolled off");
    let c = s.cursor();
    if n == 0 {
        assert_eq!((c.row, c.col), (0, 0));
    } else {
        let last = n - 1;
        assert_eq!(c.row, last / cols - scrolled, "cursor row");
        assert_eq!(c.col, (last % cols + 1).min(cols - 1), "cursor col");
        assert_eq!(
            s.pending_wrap(),
            n.is_multiple_of(cols),
            "pending wrap exactly at the margin"
        );
    }
    let lines = s.lines();
    let joined: String = lines.iter().map(|l| l.text.as_str()).collect();
    assert_eq!(joined.as_bytes(), &text[..], "transcript is the text");
    if n > 0 {
        assert_eq!(lines[0].rows, used, "one logical line over every row");
    }
}

/// Reflow keeps every logical line and the cursor's place in its line.
pub(crate) fn prop_reflow_keeps_lines(cols: usize, rows: usize, text: &[u8], sizes: &[(u8, u8)]) {
    let mut s = Screen::new(cols, rows);
    s.set_reflow(true);
    let bytes: Vec<u8> = text
        .iter()
        .flat_map(|&b| match b % 32 {
            0 => vec![b'\r', b'\n'],
            k => vec![b'a' + (k % 26)],
        })
        .collect();
    s.feed(&bytes);
    let texts = |s: &Screen| -> Vec<String> {
        let mut v: Vec<String> = s.lines().into_iter().map(|l| l.text).collect();
        while v.last().is_some_and(String::is_empty) {
            v.pop();
        }
        v
    };
    let before = texts(&s);
    // (logical line index, cells before the cursor in it).
    let after_cursor = |s: &Screen| -> (usize, usize) {
        let lines = s.lines();
        let abs = s.cursor_abs_row();
        let (i, line) = lines
            .iter()
            .enumerate()
            .find(|(_, l)| (l.first_row..l.first_row + l.rows).contains(&abs))
            .expect("cursor line");
        let rows: Vec<&crate::Row> = s.scrollback().iter().chain(s.grid.iter()).collect();
        let before: usize = rows[line.first_row..abs]
            .iter()
            .map(|r| r.content_len())
            .sum();
        (i, before + s.cursor().col + usize::from(s.pending_wrap()))
    };
    let at = after_cursor(&s);
    for &(c, r) in sizes {
        s.resize(usize::from(c % 20) + 1, usize::from(r % 10) + 1);
        s.check();
        assert_eq!(
            texts(&s),
            before,
            "reflow to {:?} changed the lines",
            s.size()
        );
        assert_eq!(after_cursor(&s), at, "cursor left its line");
    }
}

/// Everything a user could observe, for equality checks.
fn snapshot(s: &Screen) -> String {
    let mut out = format!(
        "{:?} {:?} {} {:?}\n",
        s.cursor(),
        s.size(),
        s.pending_wrap(),
        s.modes()
    );
    for r in s.scrollback().iter().chain(s.grid.iter()) {
        for c in r.cells() {
            let _ = write!(out, "{:?}{}{:?}|", c.text(), c.width(), c.style());
        }
        out.push_str(if r.wrapped() { "+\n" } else { "\n" });
    }
    let _ = write!(
        out,
        "{:?} {} {:?} {}",
        s.marks(),
        s.bells(),
        s.unknown(),
        s.unknown_count()
    );
    out
}

#[cfg(test)]
mod tests {
    use super::{prop_any_bytes, prop_ascii_wrap, prop_reflow_keeps_lines, prop_split_invariant};
    use crate::{Color, Screen};

    fn screen(cols: usize, rows: usize, bytes: &[u8]) -> Screen {
        let mut s = Screen::new(cols, rows);
        s.feed(bytes);
        s.check();
        s
    }

    #[test]
    fn any_bytes() {
        bolero::check!()
            .with_type::<(u8, u8, bool, Vec<(Vec<u8>, Option<(u8, u8)>)>)>()
            .for_each(|(c, r, reflow, pieces)| {
                prop_any_bytes(usize::from(c % 24), usize::from(r % 12), *reflow, pieces);
            });
    }

    #[test]
    fn split_invariant() {
        bolero::check!()
            .with_type::<(u8, u8, Vec<u8>, Vec<u8>)>()
            .for_each(|(c, r, bytes, cuts)| {
                let cuts: Vec<usize> = cuts.iter().map(|&c| usize::from(c % 8)).collect();
                prop_split_invariant(
                    usize::from(c % 16) + 1,
                    usize::from(r % 8) + 1,
                    bytes,
                    &cuts,
                );
            });
    }

    #[test]
    fn ascii_wrap() {
        bolero::check!()
            .with_type::<(u8, u8, u8)>()
            .for_each(|(c, r, n)| {
                prop_ascii_wrap(
                    usize::from(c % 12) + 1,
                    usize::from(r % 6) + 1,
                    usize::from(*n),
                );
            });
    }

    #[test]
    fn reflow_keeps_lines() {
        bolero::check!()
            .with_type::<(u8, u8, Vec<u8>, Vec<(u8, u8)>)>()
            .for_each(|(c, r, text, sizes)| {
                prop_reflow_keeps_lines(
                    usize::from(c % 20) + 1,
                    usize::from(r % 10) + 1,
                    text,
                    sizes,
                );
            });
    }

    /// Every 1- and 2-byte input on a few sizes.
    #[test]
    fn every_short_input() {
        let step = if cfg!(miri) { 37 } else { 1 };
        for (c, r) in [(1, 1), (2, 2), (5, 3)] {
            for a in (0..=255u8).step_by(step) {
                prop_any_bytes(c, r, false, &[(vec![a], None)]);
                for b in (0..=255u8).step_by(step * 3) {
                    prop_any_bytes(c, r, true, &[(vec![a, b], Some((3, 2)))]);
                }
            }
        }
    }

    #[test]
    fn autowrap_and_pending_wrap() {
        let mut s = screen(5, 3, b"abcde");
        assert_eq!(
            (s.cursor().row, s.cursor().col, s.pending_wrap()),
            (0, 4, true)
        );
        s.feed(b"f");
        assert_eq!(s.row_text(0), "abcde");
        assert_eq!(s.row_text(1), "f");
        assert!(s.row(0).expect("row").wrapped(), "soft wrap recorded");
        // CR clears the pending state without wrapping.
        let mut s = screen(5, 3, b"abcde\rX");
        assert_eq!(s.row_text(0), "Xbcde");
        s.feed(b"\r\n");
        assert!(!s.row(0).expect("row").wrapped(), "hard end");
        // Autowrap off: the last column is overwritten.
        let s = screen(3, 2, b"\x1b[?7labcdef");
        assert_eq!(s.row_text(0), "abf");
        assert!(!s.modes().autowrap);
    }

    #[test]
    fn wide_and_combining() {
        // A wide char that does not fit the last column wraps, leaving a gap.
        let s = screen(5, 2, "abcd你".as_bytes());
        assert_eq!(s.row_text(0), "abcd");
        assert_eq!(s.row_text(1), "你");
        assert_eq!(s.cursor().col, 2);
        let lines = s.lines();
        assert_eq!(lines[0].text, "abcd你", "the gap is not text");
        // Combining marks join the previous cluster; no column used.
        let s = screen(10, 1, "e\u{301}x".as_bytes());
        assert_eq!(s.cell(0, 0).expect("cell").text(), "e\u{301}");
        assert_eq!(s.cell(0, 1).expect("cell").text(), "x");
        assert_eq!(s.cursor().col, 2);
        // Overwriting half a wide char blanks the other half.
        let s = screen(10, 1, "你\x1b[2Gx".as_bytes());
        assert!(s.cell(0, 0).expect("cell").is_blank());
        assert_eq!(s.cell(0, 1).expect("cell").text(), "x");
        // A zero-width char with nothing to join is dropped.
        let s = screen(10, 1, "\u{301}a".as_bytes());
        assert_eq!(s.row_text(0), "a");
        // ZWJ emoji sequences are one two-column cluster.
        let s = screen(10, 1, "👩\u{200d}👩\u{200d}👧!".as_bytes());
        assert_eq!(s.cell(0, 2).expect("cell").text(), "!");
    }

    #[test]
    fn controls() {
        let s = screen(20, 2, b"a\tb\x08c\x07\x07");
        assert_eq!(s.row_text(0), "a       c");
        assert_eq!(s.bells(), 2);
        // LF at the bottom scrolls into the scrollback.
        let s = screen(4, 2, b"one\r\ntwo\r\nsix");
        assert_eq!(s.scrollback_lines(), ["one"]);
        assert_eq!(s.transcript(), ["one", "two", "six"]);
        // Invalid UTF-8 shows replacement characters.
        let mut s = screen(4, 1, b"\xffa\xe4\xb8");
        assert_eq!(s.row_text(0), "\u{fffd}a", "an incomplete sequence waits");
        s.feed(b"x");
        assert_eq!(s.row_text(0), "\u{fffd}a\u{fffd}x");
    }

    #[test]
    fn cursor_motion() {
        let mut s = screen(10, 5, b"\x1b[3;4H");
        assert_eq!((s.cursor().row, s.cursor().col), (2, 3));
        s.feed(b"\x1b[2A\x1b[B\x1b[3C\x1b[D");
        assert_eq!((s.cursor().row, s.cursor().col), (1, 5));
        s.feed(b"\x1b[9A");
        assert_eq!(s.cursor().row, 0);
        assert_eq!(s.clamped_moves(), 1);
        s.feed(b"\x1b[2E");
        assert_eq!((s.cursor().row, s.cursor().col), (2, 0));
        s.feed(b"\x1b[7G\x1b[F");
        assert_eq!((s.cursor().row, s.cursor().col), (1, 0));
        s.feed(b"\x1b[5d\x1b[99;99f");
        assert_eq!((s.cursor().row, s.cursor().col), (4, 9));
        s.feed(b"\x1b7\x1b[H\x1b8");
        assert_eq!((s.cursor().row, s.cursor().col), (4, 9));
        s.feed(b"\x1b[s\x1b[1;1H\x1b[u");
        assert_eq!((s.cursor().row, s.cursor().col), (4, 9));
    }

    #[test]
    fn erase() {
        let s = screen(6, 3, b"abcdef\r\nghijkl\r\nmnopqr\x1b[2;3H\x1b[K");
        assert_eq!(s.transcript(), ["abcdef", "gh", "mnopqr"]);
        let s = screen(6, 3, b"abcdef\r\nghijkl\r\nmnopqr\x1b[2;3H\x1b[1K");
        assert_eq!(s.row_text_raw(1), "   jkl");
        let s = screen(6, 3, b"abcdef\r\nghijkl\r\nmnopqr\x1b[2;3H\x1b[J");
        assert_eq!(s.transcript(), ["abcdef", "gh"]);
        let s = screen(6, 3, b"abcdef\r\nghijkl\r\nmnopqr\x1b[2;3H\x1b[1J");
        assert_eq!(s.transcript(), ["", "   jkl", "mnopqr"]);
        let s = screen(6, 3, b"abcdef\r\nghijkl\r\nmnopqr\x1b[2J");
        assert_eq!(s.transcript(), Vec::<String>::new());
        let s = screen(3, 1, b"a\r\nb\r\nc\x1b[3J");
        assert_eq!(s.scrollback().len(), 0);
        assert_eq!(s.row_text(0), "c");
        let s = screen(6, 1, b"abcdef\x1b[3G\x1b[2X");
        assert_eq!(s.row_text_raw(0), "ab  ef");
    }

    #[test]
    fn sgr_per_cell() {
        let s = screen(20, 1, b"\x1b[1;31ma\x1b[0;2;3;4;7mb\x1b[38;5;200;48;2;1;2;3mc\x1b[22;23;24;27;39;49;94;101md\x1b[38:2::9:8:7me\x1b[mf");
        let st = |c| s.cell(0, c).expect("cell").style();
        assert!(st(0).bold && st(0).fg == Some(Color::Ansi(1)));
        let b = st(1);
        assert!(!b.bold && b.dim && b.italic && b.underline && b.inverse && b.fg.is_none());
        assert_eq!(
            (st(2).fg, st(2).bg),
            (Some(Color::Indexed(200)), Some(Color::Rgb(1, 2, 3)))
        );
        let d = st(3);
        assert!(!d.dim && !d.italic && !d.underline && !d.inverse);
        assert_eq!((d.fg, d.bg), (Some(Color::Ansi(12)), Some(Color::Ansi(9))));
        assert_eq!(st(4).fg, Some(Color::Rgb(9, 8, 7)));
        assert_eq!(st(5), crate::Style::default());
    }

    #[test]
    fn modes_marks_and_unknown() {
        let mut s = screen(
            10,
            2,
            b"\x1b[?25l\x1b[?2004h\x1b[?2026h\x1b[?1004h\x1b[?1049h\x1b[>1u\x1b[>5u\x1b[=2;2u\x1b]133;A;cl=w\x07> \x1b]133;B\x1b\\\x1b]0;title\x07\x1bP1$r\x1b\\\x1b[4h\x1bZ",
        );
        let m = s.modes();
        assert!(!m.cursor_visible && m.bracketed_paste && m.sync && m.focus);
        assert_eq!(m.other_mode(1049), Some(true));
        assert_eq!(m.kitty, [1, 7]);
        assert_eq!(s.marks().len(), 2);
        assert_eq!(
            (
                s.marks()[0].kind,
                s.marks()[0].params.as_str(),
                s.marks()[0].col
            ),
            ('A', "cl=w", 0)
        );
        assert_eq!((s.marks()[1].kind, s.marks()[1].col), ('B', 2));
        assert_eq!(s.row_text(0), ">", "OSC, DCS swallowed");
        assert_eq!(s.unknown(), [b"\x1b[4h".to_vec(), b"\x1bZ".to_vec()]);
        s.feed(b"\x1b[<u\x1b[?2026l\x1b[?25h");
        assert_eq!(s.modes().kitty, [1]);
        assert!(s.cursor().visible && !s.modes().sync);
        s.feed(b"\x1b[6n\x1b[?u\x1b[?2004$p\x1b[c");
        assert_eq!(
            s.take_replies(),
            b"\x1b[1;3R\x1b[?1u\x1b[?2004;1$y\x1b[?62;22c"
        );
    }

    #[test]
    fn resize_without_reflow() {
        let mut s = screen(6, 3, b"abcdef\r\nxy");
        s.resize(3, 3);
        assert_eq!(s.transcript(), ["abc", "xy"]);
        assert_eq!(s.cursor().col, 2);
        s.resize(3, 1);
        assert_eq!(s.scrollback_lines(), ["abc"]);
        assert_eq!(s.row_text(0), "xy");
        s.resize(8, 4);
        assert_eq!(s.size(), (8, 4));
        assert_eq!(s.row_text(0), "xy");
    }

    #[test]
    fn resize_with_reflow() {
        let mut s = Screen::new(5, 4);
        s.set_reflow(true);
        s.feed(b"abcdefgh\r\nxy");
        assert_eq!(s.transcript(), ["abcde", "fgh", "xy"]);
        s.resize(10, 4);
        assert_eq!(s.transcript(), ["abcdefgh", "xy"]);
        assert_eq!((s.cursor().row, s.cursor().col), (1, 2));
        s.resize(3, 2);
        s.check();
        assert_eq!(s.transcript(), ["abc", "def", "gh", "xy"]);
        assert_eq!(s.scrollback().len(), 2);
        assert_eq!((s.cursor().row, s.cursor().col), (1, 2));
        // A line that now ends at the margin leaves the cursor pending there.
        let mut s = Screen::new(6, 2);
        s.set_reflow(true);
        s.feed(b"abcd");
        s.resize(4, 2);
        assert_eq!(
            (s.cursor().row, s.cursor().col, s.pending_wrap()),
            (0, 3, true)
        );
        // Wide clusters wrap early when rewrapped.
        let mut s = Screen::new(8, 2);
        s.set_reflow(true);
        s.feed("abc你x".as_bytes());
        s.resize(4, 3);
        assert_eq!(s.transcript(), ["abc", "你x"]);
        assert_eq!(s.lines()[0].text, "abc你x");
    }

    #[test]
    fn regressions() {
        prop_ascii_wrap(1, 1, 3);
        prop_split_invariant(3, 2, b"\x1b[38;5", &[2, 1]);
        prop_reflow_keeps_lines(3, 2, &[1, 2, 3, 4, 0, 5], &[(0, 0), (9, 3)]);
    }
}

#[cfg(kani)]
mod proofs {
    use crate::motion::{Bounds, Cur};

    /// One cursor operation as `Screen` performs it, with any parameter.
    fn op(c: &mut Cur, b: &mut Bounds) {
        let n: usize = kani::any();
        let m: usize = kani::any();
        match kani::any::<u8>() % 12 {
            0 => {
                // Print a cluster of 1..=cols columns (wide clamped to the width).
                let w = n % b.cols + 1;
                if c.print_wraps(w, *b) {
                    let _scrolled = c.index(*b);
                    c.col = 0;
                }
                c.after_print(w, *b);
            }
            1 => {
                let _ = c.index(*b);
                c.pending = false;
            }
            2 => {
                let _ = c.reverse_index();
                c.pending = false;
            }
            3 => {
                let _ = c.up(n);
            }
            4 => c.down(n, *b),
            5 => c.left(n),
            6 => c.right(n, *b),
            7 => c.goto(n, m, *b),
            8 => c.tab(*b),
            9 => {
                c.col = 0;
                c.pending = false;
            }
            10 => {
                // DECRST 7 / DECSET 7.
                b.autowrap = !b.autowrap;
                c.pending = false;
            }
            _ => {
                // Erase: the cursor stays, the pending state ends.
                c.pending = false;
            }
        }
    }

    /// Any 4 cursor operations with any parameters on any screen up to 4x4:
    /// the cursor stays in bounds and pending wrap only sits at the margin.
    #[kani::proof]
    #[kani::unwind(5)]
    fn cursor_in_bounds() {
        let rows: usize = kani::any();
        let cols: usize = kani::any();
        kani::assume((1..=4).contains(&rows) && (1..=4).contains(&cols));
        let mut b = Bounds {
            rows,
            cols,
            autowrap: true,
        };
        let mut c = Cur::default();
        for _ in 0..4 {
            op(&mut c, &mut b);
            c.check(b);
        }
    }

    /// Printing never needs more than one wrap: after a wrap the cluster
    /// always fits (widths are clamped to the screen).
    #[kani::proof]
    fn one_wrap_is_enough() {
        let cols: usize = kani::any();
        let w: usize = kani::any();
        kani::assume((1..=1024).contains(&cols) && (1..=cols).contains(&w));
        let mut c = Cur {
            row: 0,
            col: 0,
            pending: false,
        };
        let b = Bounds {
            rows: 1,
            cols,
            autowrap: true,
        };
        assert!(!c.print_wraps(w, b), "a cluster always fits a fresh row");
    }
}
