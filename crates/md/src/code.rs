//! Code, a line at a time: what is a comment, a string or a number in most
//! languages. Nothing is known of any but where that would be wrong.

use crate::{Look, Out, PLAIN, Tone};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Any,
    /// `//` divides.
    Python,
    Diff,
}

impl Kind {
    pub(crate) fn of(info: &str) -> Self {
        match info.as_bytes() {
            [b'p', b'y', ..] => Self::Python,
            b"diff" | b"patch" => Self::Diff,
            _ => Self::Any,
        }
    }
}

/// What a line of a diff is.
pub(crate) fn change(line: &str) -> Tone {
    match line.as_bytes().first() {
        Some(b'+') => Tone::Added,
        Some(b'-') => Tone::Removed,
        Some(b'@') => Tone::Quiet,
        _ => Tone::Plain,
    }
}

/// Of a name or a number.
fn word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || !b.is_ascii()
}

pub(crate) fn show(line: &str, kind: Kind, open: bool, out: Out<'_>) {
    if kind == Kind::Diff {
        return out(line, Look::of(change(line)));
    }
    let b = line.as_bytes();
    let (mut from, mut at) = (0, 0);
    while let Some(&c) = b.get(at) {
        // (Most of it is neither.)
        if !matches!(c, b'"' | b'\'' | b'/' | b'#' | b'0'..=b'9') {
            at += 1;
            continue;
        }
        let before = at.checked_sub(1).map_or(b' ', |i| b[i]);
        let after = b.get(at + 1).copied().unwrap_or(b' ');
        let found = match c {
            b'0'..=b'9' if !word(before) => {
                let more = |&(i, &c): &(usize, &u8)| {
                    word(c) || c == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit)
                };
                let digits = b.iter().enumerate().skip(at).take_while(more).count();
                Some((at + digits, Tone::Number))
            }
            b'"' => string(b, at)
                .or(open.then_some(b.len()))
                .map(|end| (end, Tone::String)),
            // (Not the one in "don't", nor a lifetime.)
            b'\'' if !word(before) => string(b, at)
                .filter(|&end| b.get(end).is_none_or(|&c| !word(c)))
                .map(|end| (end, Tone::String)),
            b'/' if after == b'/' && before != b':' && kind != Kind::Python => {
                Some((b.len(), Tone::Quiet))
            }
            b'#' if before.is_ascii_whitespace() && matches!(after, b' ' | b'!') => {
                Some((b.len(), Tone::Quiet))
            }
            _ => None,
        };
        let Some((end, tone)) = found else {
            at += 1;
            continue;
        };
        out(&line[from..at], PLAIN);
        out(&line[at..end], Look::of(tone));
        (from, at) = (end, end);
    }
    out(&line[from..], PLAIN);
}

/// Where the string that begins at `at` ends, if it does.
fn string(b: &[u8], at: usize) -> Option<usize> {
    let mut i = at + 1;
    while let Some(&c) = b.get(i) {
        i += 1;
        if c == b[at] {
            return Some(i);
        }
        i += usize::from(c == b'\\');
    }
    None
}
