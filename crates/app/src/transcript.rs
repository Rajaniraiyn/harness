//! What a turn looks like (pure): events in, styled lines out.
//!
//! Lines are the model's and the tools' own: they go to the terminal whole,
//! which wraps them, reflows them when it is resized and copies them as one.
//! The line still being written is [`Transcript::live`]. Its Markdown is
//! shown as what it means (`md`).
//!
//! A line cannot be changed once it is printed, so a tool call is one of the
//! [`Transcript::notes`] above the input while it runs, and printed when it
//! is over: a row that says how it went, and under it the first and last
//! lines of its output. The model gets what the tool returns, not what is
//! shown. Calls that ran side by side are printed in their order.

use std::collections::VecDeque;
use std::time::Duration;

use md::Markdown;
use paint::{Line, Style};
use proto::Event;
use proto::words::compacted;

use crate::look::{self, ACCENT, BAD, DIM, GOOD, Look, PLAIN, WARN};

/// A line longer than this goes out in pieces.
const MAX_LINE: usize = 16 << 10;
/// Bytes shown of one line of a tool's output,
const MAX_OUTPUT_LINE: usize = 400;
/// and of what a call is about.
const MAX_TITLE: usize = 240;
/// Lines shown of the start of a tool's output, and of its end: that is
/// where what went wrong is.
const ENDS: (usize, usize) = (2, 3);
/// The same of a diff.
const DIFF_ENDS: (usize, usize) = (KEPT, KEPT);
/// Lines kept of either end.
const KEPT: usize = 12;
/// Calls shown while they run; of more, how many.
const CALLS: usize = 4;

/// Prints one line.
pub(crate) type Print<'a> = &'a mut dyn FnMut(&Line);

/// What the output so far is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Diff {
    /// Nothing yet.
    #[default]
    Open,
    No,
    /// A diff, before the lines that change,
    Header,
    /// and among them.
    Lines,
}

/// How a call ended.
#[derive(Clone, Debug)]
struct End {
    well: bool,
    /// What went wrong, in a line.
    why: String,
    /// How long it took, if that is known.
    took: Option<Duration>,
}

/// A tool call being shown.
#[derive(Clone, Debug, Default)]
struct Call {
    nth: u64,
    title: String,
    since: Option<Duration>,
    /// The first lines of its output,
    first: Vec<String>,
    /// the latest of the others (one more than are shown, as saying that a
    /// single one is left out would take the room it needs),
    last: VecDeque<String>,
    /// and how many there were.
    seen: usize,
    /// Blank lines after them, which count when another follows,
    blank: usize,
    /// and a line in brackets, which may be how it ended.
    how: Option<String>,
    /// The unfinished one.
    tail: String,
    diff: Diff,
    added: usize,
    removed: usize,
    end: Option<End>,
}

impl Call {
    fn output(&mut self, text: &str) {
        for piece in text.split_inclusive('\n') {
            let line = piece.trim_end_matches(['\n', '\r']);
            push_cut(&mut self.tail, line, MAX_OUTPUT_LINE);
            if piece.ends_with('\n') {
                self.end_line();
            }
        }
    }

    fn end_line(&mut self) {
        let line = std::mem::take(&mut self.tail);
        if let Some(how) = self.how.take() {
            self.keep(how);
        }
        if line.trim().is_empty() {
            self.blank += usize::from(self.seen > 0);
        } else if line.starts_with('[') && line.ends_with(']') {
            self.how = Some(line);
        } else {
            self.keep(line);
        }
    }

    fn keep(&mut self, line: String) {
        self.count(&line);
        let blank = std::iter::repeat_n(String::new(), std::mem::take(&mut self.blank));
        for line in blank.chain([line]) {
            self.seen += 1;
            if self.seen <= KEPT {
                self.first.push(line);
                continue;
            }
            if self.last.len() > KEPT {
                self.last.pop_front();
            }
            self.last.push_back(line);
        }
    }

    /// Whether it is (still) a diff, and what that changes.
    fn count(&mut self, line: &str) {
        let first = line.bytes().next().unwrap_or(b' ');
        if line.starts_with("@@") {
            self.diff = Diff::Lines;
        } else if line.starts_with("diff ") && self.diff != Diff::No {
            self.diff = Diff::Header;
        } else if self.diff == Diff::Open {
            // (What a command prints may begin like that, and be none.)
            self.diff = match first {
                b'+' | b'-' | b' ' if !self.is_command() => Diff::Lines,
                _ if line.starts_with("--- ") => Diff::Header,
                _ => Diff::No,
            };
        }
        if self.diff == Diff::Lines {
            self.added += usize::from(first == b'+');
            self.removed += usize::from(first == b'-');
        }
    }

    /// How a line of the diff looks. (Only what commands print has headers:
    /// in an edit `--- a` is a comment that went.)
    fn change(&self, line: &str) -> Style {
        let header = line.starts_with("+++ ") || line.starts_with("--- ");
        match line.as_bytes().first() {
            _ if header && self.is_command() => DIM,
            Some(b'+') => GOOD,
            Some(b'-') => BAD,
            _ => DIM,
        }
    }

    fn is_command(&self) -> bool {
        self.title.starts_with("$ ")
    }

    fn is_diff(&self) -> bool {
        self.added + self.removed > 0
    }

    /// The line it is at: the unfinished one, or the latest.
    fn newest(&self) -> &str {
        if !self.tail.is_empty() {
            return &self.tail;
        }
        let last = self.how.as_ref().or(self.last.back());
        let last = last.or(self.first.last());
        last.map_or("", |l| l)
    }

    /// It is over. `error`: the first line of what went wrong.
    fn end(&mut self, error: Option<&str>, now: Option<Duration>) {
        if !self.tail.is_empty() {
            self.end_line();
        }
        let mut end = End {
            well: error.is_none(),
            why: String::new(),
            took: now
                .zip(self.since)
                .map(|(now, since)| now.saturating_sub(since)),
        };
        match (error, self.how.take()) {
            // The last line of a command says how it ended.
            (Some(_), Some(how)) => end.why.push_str(how.trim_matches(['[', ']'])),
            (Some(error), None) if self.seen == 0 => push_cut(&mut end.why, error, MAX_TITLE),
            (None, Some(line)) => self.keep(line),
            _ => {}
        }
        self.end = Some(end);
    }

    /// The row that stands for it.
    fn row(&self, look: Look, line: &mut Line) {
        let (sign, style) = match &self.end {
            None => (look.signs.runs, ACCENT),
            Some(end) if end.well => (look.signs.done, GOOD),
            Some(_) => (look.signs.failed, BAD),
        };
        line.push(sign, style);
        line.push(&self.title, PLAIN);
        let Some(end) = &self.end else {
            return;
        };
        if self.is_diff() {
            line.push(&format!("  +{}", self.added), GOOD);
            line.push(&format!(" -{}", self.removed), BAD);
        }
        if let Some(took) = took(end.took) {
            line.push(&format!("  {took}"), DIM);
        }
        if !end.why.is_empty() {
            line.push("  ", PLAIN);
            line.push(&end.why, BAD);
        }
    }

    /// Print it, now that it is over.
    fn print(&self, look: Look, line: &mut Line, print: Print<'_>) {
        line.clear();
        self.row(look, line);
        print(line);
        let (first, last) = if self.is_diff() { DIFF_ENDS } else { ENDS };
        let kept = self.first.len() + self.last.len();
        let whole = self.seen <= first + last + 1;
        for (nth, text) in self.first.iter().chain(&self.last).enumerate() {
            let is_first = nth < first;
            if !whole && nth == first {
                line.clear();
                let more = self.seen - first - last;
                line.push(&format!("  \u{2026} {more} more lines"), DIM);
                print(line);
            }
            if whole || is_first || nth >= kept - last {
                line.clear();
                line.push("  ", PLAIN);
                line.push(
                    text,
                    if self.is_diff() {
                        self.change(text)
                    } else {
                        DIM
                    },
                );
                print(line);
            }
        }
    }
}

/// Append `text` as far as `to` has room for it; what is missing shows.
fn push_cut(to: &mut String, text: &str, most: usize) {
    let room = most.saturating_sub(to.len());
    if text.len() <= room {
        to.push_str(text);
    } else if !to.ends_with('\u{2026}') {
        to.push_str(&text[..text.floor_char_boundary(room)]);
        to.push('\u{2026}');
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Kind {
    #[default]
    None,
    Text,
    Thinking,
}

/// What was printed last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Last {
    Nothing,
    Prose,
    Call,
    Notice,
}

/// One turn, being shown.
#[derive(Clone, Debug)]
pub(crate) struct Transcript {
    look: Look,
    /// Whose line `tail` is.
    kind: Kind,
    tail: String,
    /// What the lines before it mean for it.
    markdown: Markdown,
    /// A blank line goes ahead of the next that is none.
    gap: bool,
    calls: VecDeque<Call>,
    /// What it is doing, for the status line.
    status: String,
    last: Last,
    /// The line being printed.
    line: Line,
}

impl Transcript {
    pub(crate) fn new(look: Look) -> Self {
        Self {
            look,
            kind: Kind::None,
            tail: String::new(),
            markdown: Markdown::default(),
            gap: false,
            calls: VecDeque::new(),
            status: String::new(),
            last: Last::Nothing,
            line: Line::default(),
        }
    }

    /// The line still being written.
    pub(crate) fn live(&self) -> Line {
        let mut line = Line::default();
        if !self.look.color {
            line.push(&self.tail, PLAIN);
        } else if !self.tail.is_empty() {
            let base = self.base();
            let out = &mut |text: &str, l| line.push(text, look::style(l, base));
            self.markdown.peek(&self.tail, out);
        }
        line
    }

    /// What the turn is doing: a line for each call, else one that says it.
    pub(crate) fn notes(&self) -> Vec<Line> {
        let runs = self.look.signs.runs;
        if self.calls.is_empty() {
            let status = match &*self.status {
                "" => "waiting",
                status => status,
            };
            return vec![Line::new(runs, ACCENT).with(status, DIM)];
        }
        let mut notes = Vec::new();
        for (i, call) in self.calls.iter().take(CALLS).enumerate() {
            let mut line = Line::default();
            call.row(self.look, &mut line);
            notes.push(line);
            if i == 0 && !call.newest().is_empty() {
                notes.push(Line::new("  ", PLAIN).with(call.newest(), DIM));
            }
        }
        if self.calls.len() > CALLS {
            let more = format!("  \u{2026} {} more", self.calls.len() - CALLS);
            notes.push(Line::new(&more, DIM));
        }
        notes
    }

    /// Show `event`. `now`: if it happens only now.
    pub(crate) fn event(&mut self, event: Event, now: Option<Duration>, print: Print<'_>) {
        match event {
            Event::Text { text } => self.prose(Kind::Text, &text, print),
            Event::Thinking { text } => self.prose(Kind::Thinking, &text, print),
            Event::Calling { name } => {
                self.end_prose(print);
                self.status = format!("writing a {name} call");
            }
            Event::Started { nth, title } => {
                self.end_prose(print);
                let mut call = Call {
                    nth,
                    since: now,
                    ..Call::default()
                };
                push_cut(&mut call.title, &title, MAX_TITLE);
                self.calls.push_back(call);
            }
            Event::Output { nth, text } => {
                if let Some(call) = self.calls.iter_mut().find(|c| c.nth == nth) {
                    call.output(&text);
                }
            }
            Event::Finished { nth, error } => {
                if let Some(call) = self.calls.iter_mut().find(|c| c.nth == nth) {
                    call.end(error.as_deref(), now);
                }
                self.print_calls(print);
            }
            Event::Retrying { wait, error } => {
                let wait = Duration::from_millis(wait);
                let line = format!("{error}; trying again in {}", seconds(wait));
                self.notice(("! ", WARN), &line, DIM, print);
                self.status.clear();
            }
            Event::Unsaved { error } => {
                let line = format!("this session is not saved any more: {error}");
                self.notice((self.look.signs.failed, BAD), &line, BAD, print);
            }
            Event::Compacting { idle } => {
                "compacting".clone_into(&mut self.status);
                if idle {
                    let why = "idle, and the prompt cache is about to expire: compacting";
                    self.notice(("", DIM), why, DIM, print);
                }
            }
            Event::Shortening => {
                self.end_prose(print);
                "compacting".clone_into(&mut self.status);
                let why = "the conversation is about as long as the model can read: compacting";
                self.notice(("", DIM), why, DIM, print);
            }
            Event::Compacted { from, to } => {
                self.status.clear();
                self.notice(("", DIM), &compacted(from, to), DIM, print);
            }
            Event::Done { error, .. } => {
                self.end_prose(print);
                if let Some(error) = error {
                    self.notice((self.look.signs.failed, BAD), &error, BAD, print);
                }
            }
            Event::Said { .. }
            | Event::Cancelled { .. }
            | Event::Rewound { .. }
            | Event::Cleared => {}
        }
    }

    /// The turn was cut short: print what there is.
    pub(crate) fn stop(&mut self, now: Option<Duration>, print: Print<'_>) {
        self.end_prose(print);
        for call in &mut self.calls {
            if call.end.is_none() {
                call.end(None, now);
                if let Some(end) = &mut call.end {
                    end.well = false;
                    "stopped".clone_into(&mut end.why);
                }
            }
        }
        self.print_calls(print);
    }

    /// A blank line, if there is something to set apart.
    pub(crate) fn part(&mut self, print: Print<'_>) {
        if self.last != Last::Nothing {
            print(&Line::default());
        }
    }

    /// `next` follows: a blank line goes between two things. Calls keep
    /// together, and so do notices.
    fn begin(&mut self, next: Last, print: Print<'_>) {
        if self.last != next || next == Last::Prose {
            print(&Line::default());
        }
        self.last = next;
    }

    fn notice(&mut self, sign: (&str, Style), text: &str, style: Style, print: Print<'_>) {
        self.begin(Last::Notice, print);
        print(&Line::new(sign.0, sign.1).with(text, style));
    }

    fn base(&self) -> Style {
        if self.kind == Kind::Thinking {
            DIM
        } else {
            PLAIN
        }
    }

    fn prose(&mut self, kind: Kind, text: &str, print: Print<'_>) {
        let mut text = text;
        if self.kind != kind {
            self.end_prose(print);
            // Reasoning may have no text to show, or only at its end.
            if kind == Kind::Thinking {
                "thinking".clone_into(&mut self.status);
            }
            // Models like to start with empty lines.
            text = text.trim_start_matches(['\n', '\r']);
            if text.is_empty() {
                return;
            }
            self.begin(Last::Prose, print);
            self.kind = kind;
            if kind == Kind::Text {
                "answering".clone_into(&mut self.status);
            }
        }
        for piece in text.split_inclusive('\n') {
            self.tail.push_str(piece);
            if self.gap && !piece.trim().is_empty() {
                self.gap = false;
                print(&Line::default());
            }
            if piece.ends_with('\n') {
                let end = self.tail.trim_end_matches(['\n', '\r']).len();
                self.tail.truncate(end);
                self.end_line(print);
            }
            while self.tail.len() > MAX_LINE {
                let room = &self.tail[..self.tail.floor_char_boundary(MAX_LINE)];
                let cut = room.rfind(' ').map_or(room.len(), |i| i + 1);
                let rest = self.tail.split_off(cut);
                self.end_line(print);
                self.tail = rest;
            }
        }
    }

    /// The line is finished: print it. Blank ones only between others, and
    /// one at a time, but for those in code.
    fn end_line(&mut self, print: Print<'_>) {
        let (color, base) = (self.look.color, self.base());
        let line = &mut self.line;
        line.clear();
        self.gap |= self.tail.trim().is_empty() && !self.markdown.is_code();
        self.markdown.line(&self.tail, &mut |text, l| {
            if color {
                line.push(text, look::style(l, base));
            }
        });
        if !color {
            line.push(&self.tail, base);
        }
        if !self.gap {
            print(line);
        }
        self.tail.clear();
    }

    fn end_prose(&mut self, print: Print<'_>) {
        if !self.tail.is_empty() {
            self.end_line(print);
        }
        (self.kind, self.gap) = (Kind::None, false);
        self.markdown = Markdown::default();
    }

    /// Print the calls that are over, up to the first that is not.
    fn print_calls(&mut self, print: Print<'_>) {
        while self.calls.front().is_some_and(|c| c.end.is_some()) {
            self.begin(Last::Call, print);
            if let Some(call) = self.calls.pop_front() {
                call.print(self.look, &mut self.line, print);
            }
            self.status.clear();
        }
    }
}

/// How long something took, if that is worth a word.
pub(crate) fn took(took: Option<Duration>) -> Option<String> {
    took.filter(|t| t.as_secs() > 0).map(seconds)
}

/// `0.5s`, `12s`, `3m 20s`.
fn seconds(d: Duration) -> String {
    match d.as_secs() {
        s @ 0..10 => format!("{s}.{}s", d.subsec_millis() / 100),
        s @ 10..60 => format!("{s}s"),
        s => format!("{}m {}s", s / 60, s % 60),
    }
}
