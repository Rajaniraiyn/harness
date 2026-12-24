//! Within a line: `**bold**`, `*italic*`, `` `code` `` and links.
//!
//! One function says what is at a place ([`Scan::mark`]). Whoever looks for
//! the end of something asks it too, so what counts as an end there is one
//! when it is come to.

use crate::{Look, Out, QUIET, Tone};

/// What begins at a place, and how long it is.
enum Mark<'a> {
    /// Nothing.
    None,
    /// This character, whatever it means else.
    Escaped,
    /// Code, and the marks around it.
    Code(&'a str, usize),
    /// A link: its text and address, and all it takes.
    Link(&'a str, &'a str, usize),
    /// `**`,
    Strong,
    /// `*` or `_`.
    Emph,
}

struct Scan<'a> {
    s: &'a str,
    /// More is to come.
    open: bool,
    /// Runs of so many `` ` `` that have no other to close them. (To look
    /// for one again and again would take forever.)
    lone: u32,
}

/// Show `s`, which looks like `look` where nothing is marked.
pub(crate) fn show(s: &str, look: Look, open: bool, out: Out<'_>) {
    // What these are, only the next character says.
    let s = if open {
        s.trim_end_matches(['*', '_', '`', '\\'])
    } else {
        s
    };
    let mut scan = Scan { s, open, lone: 0 };
    // Of `**`, `*` and `_`: what was opened, and what nothing closes from
    // here on.
    let (mut on, mut never) = ([false; 3], [false; 3]);
    let mut now = look;
    let (mut from, mut at) = (0, 0);
    while let Some(i) = scan.next(at) {
        at = i;
        let mark = scan.mark(at);
        let len = match mark {
            Mark::None => {
                at += 1;
                continue;
            }
            Mark::Escaped => 1,
            Mark::Code(_, len) | Mark::Link(_, _, len) => len,
            Mark::Strong | Mark::Emph => {
                let (which, len) = match (&mark, s.as_bytes()[at]) {
                    (Mark::Strong, _) => (0, 2),
                    (_, b'*') => (1, 1),
                    _ => (2, 1),
                };
                let counts = if on[which] {
                    scan.closes(at, len)
                } else {
                    let opens = scan.opens(at, len);
                    if opens && !never[which] {
                        never[which] = !scan.is_closed(at, len);
                    }
                    opens && (!never[which] || which == 0 && open)
                };
                if !counts {
                    at += len;
                    continue;
                }
                on[which] = !on[which];
                len
            }
        };
        out(&s[from..at], now);
        match mark {
            Mark::Code(code, _) => {
                let tone = Tone::Code;
                out(code, Look { tone, ..now });
            }
            Mark::Link(text, to, _) => {
                let tone = Tone::Link;
                show(text, Look { tone, ..now }, false, out);
                if text != to {
                    out(" (", QUIET);
                    out(to, QUIET);
                    out(")", QUIET);
                }
            }
            _ => {
                now.strong = look.strong || on[0];
                now.emph = look.emph || on[1] || on[2];
            }
        }
        at += len;
        from = at;
        if matches!(mark, Mark::Escaped) {
            // (It is ASCII.)
            at += 1;
        }
    }
    out(&s[from..], now);
}

impl<'a> Scan<'a> {
    /// The next place from `at` on where something may be marked.
    fn next(&self, at: usize) -> Option<usize> {
        let special = |&b: &u8| matches!(b, b'*' | b'_' | b'`' | b'[' | b'\\');
        let rest = &self.s.as_bytes()[at..];
        rest.iter().position(special).map(|i| at + i)
    }

    fn mark(&mut self, at: usize) -> Mark<'a> {
        let b = self.s.as_bytes();
        match b[at] {
            b'\\' => match b.get(at + 1) {
                Some(b'*' | b'_' | b'`' | b'|') => Mark::Escaped,
                _ => Mark::None,
            },
            b'*' if b.get(at + 1) == Some(&b'*') => Mark::Strong,
            b'*' => Mark::Emph,
            // (`__init__` is a name.)
            b'_' if b.get(at + 1) != Some(&b'_') && (at == 0 || b[at - 1] != b'_') => Mark::Emph,
            b'`' => self.code(at),
            b'[' => self.link(at),
            _ => Mark::None,
        }
    }

    fn code(&mut self, at: usize) -> Mark<'a> {
        let rest = &self.s[at..];
        let marks = rest.bytes().take_while(|&b| b == b'`').count();
        // (Only the first of a run is one, and nobody writes 32.)
        if at > 0 && self.s.as_bytes()[at - 1] == b'`' || marks >= 32 {
            return Mark::None;
        }
        let rest = &rest[marks..];
        let mut end = 0;
        while self.lone & 1 << marks == 0 {
            let Some(i) = rest[end..].find('`') else {
                self.lone |= 1 << marks;
                break;
            };
            end += i;
            let run = rest[end..].bytes().take_while(|&b| b == b'`').count();
            if run == marks {
                return Mark::Code(trim(&rest[..end]), end + 2 * marks);
            }
            end += run;
        }
        if self.open && !rest.is_empty() {
            Mark::Code(rest, marks + rest.len())
        } else {
            Mark::None
        }
    }

    fn link(&self, at: usize) -> Mark<'a> {
        let rest = &self.s[at + 1..];
        let Some(end) = rest.find(['[', ']']) else {
            return Mark::None;
        };
        let (text, behind) = rest.split_at(end);
        let Some(to) = behind.strip_prefix("](").filter(|_| end > 0) else {
            return Mark::None;
        };
        let mut depth = 1;
        let close = to.bytes().position(|b| {
            depth += i32::from(b == b'(') - i32::from(b == b')');
            depth == 0
        });
        let (to, over) = match close {
            Some(i) => (&to[..i], 1),
            None if self.open => (to, 0),
            None => return Mark::None,
        };
        // (Else it may as well be a call: `list[i](x)`.)
        if close.is_some() && !to.contains(['/', '.', '#', ':']) {
            return Mark::None;
        }
        Mark::Link(text, to, end + 3 + to.len() + over)
    }

    /// Whether the mark of `len` at `at` may begin something. (Not in
    /// `src/**/*.rs`, `*.rs` or `a * b`.)
    fn opens(&self, at: usize, len: usize) -> bool {
        let b = self.s.as_bytes();
        let before = at.checked_sub(1).map_or(b' ', |i| b[i]);
        let free = !before.is_ascii()
            || before.is_ascii_whitespace()
            || b"([{<\"'*_>:,;|-".contains(&before);
        let after = b.get(at + len).copied().unwrap_or(b' ');
        free && !after.is_ascii_whitespace() && !b"/.,;:)".contains(&after)
    }

    /// Whether it may end something.
    fn closes(&self, at: usize, len: usize) -> bool {
        let b = self.s.as_bytes();
        let spaced = at.checked_sub(1).is_none_or(|i| b[i].is_ascii_whitespace());
        let after = b.get(at + len).copied().unwrap_or(b' ');
        // (A single one within a word is none.)
        !spaced && (len == 2 || !after.is_ascii_alphanumeric() && after != b'/')
    }

    /// Whether what the mark of `len` at `at` begins has an end.
    fn is_closed(&mut self, at: usize, len: usize) -> bool {
        let mark = self.s.as_bytes()[at];
        let begins = at + len;
        let mut at = begins;
        while let Some(i) = self.next(at) {
            at = i;
            at += match self.mark(at) {
                Mark::None => 1,
                Mark::Escaped => 2,
                Mark::Code(_, len) | Mark::Link(_, _, len) => len,
                found @ (Mark::Strong | Mark::Emph) => {
                    let n = 1 + usize::from(matches!(found, Mark::Strong));
                    let same = n == len && self.s.as_bytes()[at] == mark;
                    if same && at > begins && self.closes(at, len) {
                        return true;
                    }
                    n
                }
            };
        }
        false
    }
}

/// `` ` a ` `` is an `a`: the spaces are for code that has marks at its ends.
fn trim(code: &str) -> &str {
    let inner = code.strip_prefix(' ').and_then(|c| c.strip_suffix(' '));
    inner.filter(|c| !c.trim().is_empty()).unwrap_or(code)
}
