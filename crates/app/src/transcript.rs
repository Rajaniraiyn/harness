//! What a turn looks like (pure): events in, styled lines out.
//!
//! Lines are the model's and the tools' own: they go to the terminal whole,
//! which wraps them, reflows them when it is resized and copies them as one.
//! The line still being written is [`Transcript::live`].
//!
//! Tools may run side by side; their output is shown one tool after the
//! other, in the order of the calls, and cut to its first lines and its
//! last ones: the model gets what the tool returns, not what is shown.

use std::borrow::Cow;
use std::collections::VecDeque;

use paint::{Color, Span, Style};
use proto::Event;
use proto::words::compacted;

pub(crate) const DIM: Style = Style::PLAIN.dim();
pub(crate) const ERROR: Style = Style::PLAIN.fg(Color::Ansi(1));
const TOOL: Style = Style::PLAIN.fg(Color::Ansi(6));

/// A line longer than this goes out in pieces.
const MAX_LINE: usize = 16 << 10;
/// Bytes shown of one line of a tool's output.
const MAX_OUTPUT_LINE: usize = 2 << 10;
/// Lines of a tool's output shown of its start, and of its end: that is
/// where what went wrong is.
const HEAD: usize = 3;
const TAIL: usize = 3;

/// Prints one line.
pub(crate) type Print<'a> = &'a mut dyn FnMut(&[Span<'_>]);

/// A tool call being shown.
#[derive(Clone, Debug, Default)]
struct Shown {
    nth: u64,
    /// Until it is printed.
    title: Option<String>,
    /// Lines not printed yet; the calls before this one come first.
    lines: Vec<String>,
    /// How many there were.
    seen: usize,
    /// The latest lines past [`HEAD`]: one more than [`TAIL`], as saying that
    /// a single one is left out would take the room it needs.
    last: VecDeque<String>,
    /// The unfinished line.
    tail: String,
    done: bool,
}

impl Shown {
    fn output(&mut self, text: &str) {
        for piece in text.split_inclusive('\n') {
            let line = piece.trim_end_matches(['\n', '\r']);
            if self.tail.is_empty() && !line.is_empty() {
                self.tail.push_str("  ");
            }
            let room = MAX_OUTPUT_LINE.saturating_sub(self.tail.len());
            self.tail.push_str(&line[..line.floor_char_boundary(room)]);
            if piece.ends_with('\n') {
                self.end_line();
            }
        }
    }

    fn end_line(&mut self) {
        let line = std::mem::take(&mut self.tail);
        self.seen += 1;
        if self.seen <= HEAD {
            self.lines.push(line);
            return;
        }
        if self.last.len() > TAIL {
            self.last.pop_front();
        }
        self.last.push_back(line);
    }

    /// The line it is at: the unfinished one, or the latest not printed.
    fn live(&self) -> &str {
        if self.tail.is_empty() {
            self.last.back().map_or("", |l| l)
        } else {
            &self.tail
        }
    }

    fn end(&mut self, error: Option<&str>) {
        if !self.tail.is_empty() {
            self.end_line();
        }
        if let Some(error) = error
            && self.seen == 0
        {
            self.lines.push(format!("  {error}"));
        }
        if self.seen > HEAD + TAIL + 1 {
            self.last.pop_front();
            let n = self.seen - HEAD - TAIL;
            self.lines.push(format!("  \u{2026} {n} more lines"));
        }
        self.lines.extend(self.last.drain(..));
        self.done = true;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Kind {
    #[default]
    None,
    Text,
    Thinking,
}

/// One turn, being shown.
#[derive(Clone, Debug, Default)]
pub(crate) struct Transcript {
    /// Whose line `tail` is.
    kind: Kind,
    tail: String,
    calls: VecDeque<Shown>,
    /// What it is doing, for the status line.
    status: String,
    /// Something was printed: a blank line sets the next thing apart.
    begun: bool,
}

impl Transcript {
    /// The line still being written.
    pub(crate) fn live(&self) -> Span<'_> {
        match self.calls.front() {
            Some(call) => Span::new(call.live(), DIM),
            None => Span::new(&self.tail, self.style()),
        }
    }

    /// What the turn is doing. (Not which command it runs: that is right
    /// above.)
    pub(crate) fn status(&self) -> Cow<'_, str> {
        match self.calls.len() {
            0 if self.status.is_empty() => "waiting".into(),
            0 => (&*self.status).into(),
            1 => "running".into(),
            n => format!("running {n} commands").into(),
        }
    }

    /// Show `event`.
    pub(crate) fn event(&mut self, event: Event, print: Print<'_>) {
        match event {
            Event::Text { text } => self.prose(Kind::Text, &text, print),
            Event::Thinking { text } => self.prose(Kind::Thinking, &text, print),
            Event::Calling { name } => {
                self.end_prose(print);
                self.status = format!("writing a {name} call");
            }
            Event::Started { nth, title } => {
                self.end_prose(print);
                self.calls.push_back(Shown {
                    nth,
                    title: Some(title),
                    ..Shown::default()
                });
                self.show_calls(print);
            }
            Event::Output { nth, text } => {
                if let Some(call) = self.calls.iter_mut().find(|c| c.nth == nth) {
                    call.output(&text);
                }
                self.show_calls(print);
            }
            Event::Finished { nth, error } => {
                if let Some(call) = self.calls.iter_mut().find(|c| c.nth == nth) {
                    call.end(error.as_deref());
                }
                self.show_calls(print);
            }
            Event::Retrying { wait, error } => {
                let line = format!("{error}; trying again in {}", seconds(wait));
                print(&[Span::new(&line, DIM)]);
                self.status.clear();
            }
            Event::Unsaved { error } => {
                let line = format!("this session is not saved any more: {error}");
                print(&[Span::new(&line, ERROR)]);
            }
            Event::Compacting { idle } => {
                "compacting".clone_into(&mut self.status);
                if idle {
                    let why = "idle, and the prompt cache is about to expire: compacting";
                    print(&[Span::new(why, DIM)]);
                }
            }
            Event::Shortening => {
                self.end_prose(print);
                self.part(print);
                "compacting".clone_into(&mut self.status);
                let why = "the conversation is about as long as the model can read: compacting";
                print(&[Span::new(why, DIM)]);
            }
            Event::Shortened { from, to } => {
                self.status.clear();
                print(&[Span::new(&compacted(from, to), DIM)]);
            }
            Event::Compacted { from, to, .. } => print(&[Span::new(&compacted(from, to), DIM)]),
            Event::Done { error, .. } => {
                self.end_prose(print);
                if let Some(error) = error {
                    print(&[Span::new(&error, ERROR)]);
                }
            }
            Event::Said { .. }
            | Event::Cancelled { .. }
            | Event::Rewound { .. }
            | Event::Cleared => {}
        }
    }

    /// The turn was cut short: print what there is.
    pub(crate) fn stop(&mut self, print: Print<'_>) {
        self.end_prose(print);
        for call in &mut self.calls {
            if !call.done {
                call.end(None);
            }
        }
        self.show_calls(print);
    }

    fn style(&self) -> Style {
        if self.kind == Kind::Thinking {
            DIM
        } else {
            Style::PLAIN
        }
    }

    /// A blank line between two things.
    pub(crate) fn part(&mut self, print: Print<'_>) {
        if std::mem::replace(&mut self.begun, true) {
            print(&[]);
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
            self.part(print);
            self.kind = kind;
            if kind == Kind::Text {
                "answering".clone_into(&mut self.status);
            }
        }
        let style = self.style();
        for piece in text.split_inclusive('\n') {
            self.tail.push_str(piece);
            if piece.ends_with('\n') {
                let line = self.tail.trim_end_matches(['\n', '\r']);
                print(&[Span::new(line, style)]);
                self.tail.clear();
            }
            while self.tail.len() > MAX_LINE {
                let room = &self.tail[..self.tail.floor_char_boundary(MAX_LINE)];
                let cut = room.rfind(' ').map_or(room.len(), |i| i + 1);
                let rest = self.tail.split_off(cut);
                print(&[Span::new(&self.tail, style)]);
                self.tail = rest;
            }
        }
    }

    fn end_prose(&mut self, print: Print<'_>) {
        if !self.tail.is_empty() {
            print(&[Span::new(&self.tail, self.style())]);
            self.tail.clear();
        }
        self.kind = Kind::None;
    }

    /// Print what the first call has to show, and the next ones' once it is
    /// done.
    fn show_calls(&mut self, print: Print<'_>) {
        while let Some(call) = self.calls.front_mut() {
            let mut lines = std::mem::take(&mut call.lines);
            let done = call.done;
            if let Some(title) = call.title.take() {
                self.part(print);
                print(&[Span::new(&title, TOOL)]);
            }
            for line in lines.drain(..) {
                print(&[Span::new(&line, DIM)]);
            }
            if !done {
                break;
            }
            self.calls.pop_front();
            self.status.clear();
        }
    }
}

fn seconds(ms: u64) -> String {
    if ms.is_multiple_of(1_000) {
        format!("{} s", ms / 1_000)
    } else {
        format!("{}.{} s", ms / 1_000, ms % 1_000 / 100)
    }
}
