//! Markdown as it streams: lines in, pieces of text and how each looks out
//! (pure).
//!
//! A terminal prints a line once, when it is finished, so the line is the
//! unit: [`Markdown`] is what the lines before mean for the next one (inside
//! a code block, how wide the columns of a table are), 20 bytes and no
//! memory of its own. [`Markdown::line`] takes a finished line,
//! [`Markdown::peek`] shows one that is still being written. How the text was
//! cut on its way here cannot matter.
//!
//! What marks a piece is left out and what is no mark stays: `**` that is
//! never closed, `src/**/*.rs`, `snake_case`, `__init__`. In a line that is
//! not finished a `**` or `` ` `` counts as closed by what is still to come.
//!
//! No line is wrapped, framed or indented: a terminal wraps better, and what
//! is copied from there is what was written.
#![forbid(unsafe_code)]
#![cfg_attr(not(test), no_std)]

mod code;
mod inline;
#[cfg(test)]
mod verify;

/// What a piece of text is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[expect(clippy::exhaustive_enums, reason = "who shows it shows all of it")]
pub enum Tone {
    /// Just text.
    #[default]
    Plain,
    /// Of less interest: a comment, a rule, an address.
    Quiet,
    /// Code within prose.
    Code,
    /// The text of a link.
    Link,
    /// A string literal.
    String,
    /// A number in code.
    Number,
    /// A line that a diff adds,
    Added,
    /// and one it takes away.
    Removed,
}

/// How a piece of text looks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[expect(clippy::exhaustive_structs, reason = "who shows it shows all of it")]
pub struct Look {
    /// What it is.
    pub tone: Tone,
    /// Bold.
    pub strong: bool,
    /// Italic.
    pub emph: bool,
}

impl Look {
    const fn of(tone: Tone) -> Self {
        Self {
            tone,
            strong: false,
            emph: false,
        }
    }
}

const PLAIN: Look = Look::of(Tone::Plain);
const QUIET: Look = Look::of(Tone::Quiet);

/// Takes the pieces of a line, first to last.
pub type Out<'a> = &'a mut dyn FnMut(&str, Look);

/// Columns of a table that are kept in line.
const COLUMNS: usize = 12;
/// A column is this wide from the start, as most cells are short,
const NARROWEST: u8 = 8;
/// and is not made wider than this for one long one.
const WIDEST: usize = 40;
const LINE: &str = "────────────────────────────────────────";

/// So many columns of a line.
fn rule(cols: usize) -> &'static str {
    &LINE[..cols.min(WIDEST) * '─'.len_utf8()]
}

/// What the lines so far mean for the next.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Markdown {
    block: Block,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Block {
    #[default]
    Text,
    /// Inside of a fence of so many of these.
    Code {
        mark: u8,
        marks: usize,
        kind: code::Kind,
    },
    /// Below a row of a table: how wide its columns were so far, and whether
    /// there was but one.
    Table { widths: [u8; COLUMNS], first: bool },
}

impl Markdown {
    /// Whether the next line is code: blank ones count there.
    pub fn is_code(&self) -> bool {
        matches!(self.block, Block::Code { .. })
    }

    /// Show a finished line (without its end).
    pub fn line(&mut self, line: &str, out: Out<'_>) {
        self.show(line, false, out);
    }

    /// Show what there is of the line being written. Marks at its very end
    /// are left out until it is known what they are.
    pub fn peek(&self, line: &str, out: Out<'_>) {
        // (What it changes is not true yet.)
        let mut copy = *self;
        copy.show(line, true, out);
    }

    fn show(&mut self, line: &str, open: bool, out: Out<'_>) {
        let body = line.trim_start();
        let (mark, marks, info) = fence(body);
        if let Block::Code {
            mark: opened,
            marks: least,
            kind,
        } = self.block
        {
            if mark == opened && info.is_empty() && (open || marks >= least) {
                if marks >= least {
                    self.block = Block::Text;
                    out(rule(2), QUIET);
                }
            } else {
                code::show(line, kind, open, out);
            }
            return;
        }
        if marks >= 3 && !(mark == b'`' && info.contains('`')) {
            self.block = Block::Code {
                mark,
                marks,
                kind: code::Kind::of(info),
            };
            out(rule(2), QUIET);
            if !info.is_empty() {
                out(" ", QUIET);
                out(info, QUIET);
            }
            return;
        }
        if body.starts_with('|') {
            self.row(body, open, out);
            return;
        }
        self.block = Block::Text;
        // It may become a rule, a list, a heading or a fence.
        if open && body.bytes().all(|b| b"-+*_#`~> ".contains(&b)) {
            return;
        }
        out(&line[..line.len() - body.len()], PLAIN);
        prose(body.trim_end(), open, out);
    }

    /// A row of a table. Those below are not known, so each column is as
    /// wide as its widest cell until now.
    fn row(&mut self, body: &str, open: bool, out: Out<'_>) {
        let (mut widths, below) = match self.block {
            Block::Table { widths, first } => (widths, first),
            _ => ([NARROWEST; COLUMNS], false),
        };
        let first = !matches!(self.block, Block::Table { .. });
        let line = body.bytes().all(|b| b"|-: ".contains(&b)) && body.contains('-');
        if open && line {
            return;
        }
        let mut rest = body[1..].trim_end();
        let mut nth = 0;
        while !rest.is_empty() {
            let end = cell(rest);
            let text = rest[..end].trim();
            rest = rest.get(end + 1..).unwrap_or_default();
            let wide = widths.get(nth).map_or(0, |&w| usize::from(w));
            let mut cols = 0;
            if line && below {
                if nth > 0 {
                    out("─┼─", QUIET);
                }
                out(rule(wide), QUIET);
            } else {
                if nth > 0 {
                    out(" │ ", QUIET);
                }
                let look = Look {
                    strong: first,
                    ..PLAIN
                };
                inline::show(text, look, open && rest.is_empty(), &mut |text, look| {
                    // (Within a cell that is a `|`, also in code.)
                    for (i, text) in text.split("\\|").enumerate() {
                        for text in [if i > 0 { "|" } else { "" }, text] {
                            cols += text::cols(text);
                            out(text, look);
                        }
                    }
                });
                if let Some(w) = widths.get_mut(nth) {
                    *w = wide.max(cols.min(WIDEST)) as u8;
                }
                if !rest.is_empty() {
                    const SPACES: &str = "                                        ";
                    out(&SPACES[..wide.saturating_sub(cols)], PLAIN);
                }
            }
            nth += 1;
        }
        self.block = Block::Table { widths, first };
    }
}

/// The marks a fence is made of that `body` begins with, how many there are,
/// and what follows them.
fn fence(body: &str) -> (u8, usize, &str) {
    let mark = match body.as_bytes().first() {
        Some(&b @ (b'`' | b'~')) => b,
        _ => return (0, 0, body),
    };
    let marks = body.bytes().take_while(|&b| b == mark).count();
    (mark, marks, body[marks..].trim())
}

/// Where the first cell of `row` ends.
fn cell(row: &str) -> usize {
    let mut escaped = false;
    let end = row.bytes().position(|b| {
        let ends = b == b'|' && !escaped;
        escaped = b == b'\\' && !escaped;
        ends
    });
    end.unwrap_or(row.len())
}

/// A line that is neither code nor part of a table.
fn prose(mut body: &str, open: bool, out: Out<'_>) {
    while let Some(quoted) = body.strip_prefix('>') {
        out("│ ", QUIET);
        body = quoted.trim_start();
    }
    let bare = body.bytes().filter(|&b| b != b' ');
    if let Some(&mark @ (b'-' | b'*' | b'_')) = body.as_bytes().first()
        && bare.clone().all(|b| b == mark)
        && bare.count() >= 3
    {
        return out(rule(8), QUIET);
    }
    let hashes = body.bytes().take_while(|&b| b == b'#').count();
    if let (1..=6, Some(title)) = (hashes, body[hashes..].strip_prefix(' ')) {
        let look = Look {
            strong: true,
            ..PLAIN
        };
        return inline::show(title.trim(), look, open, out);
    }
    if let Some(item) = body.strip_prefix(['-', '*', '+'])
        && let Some(item) = item.strip_prefix(' ')
    {
        out("• ", QUIET);
        body = item;
    }
    inline::show(body, PLAIN, open, out);
}
