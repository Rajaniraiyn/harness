//! What a turn looks like (pure): events in, styled lines out.
//!
//! Lines are the model's and the tools' own: they go to the terminal whole,
//! which wraps them, reflows them when it is resized and copies them as one.
//! The line still being written is [`Transcript::live`].
//!
//! Tools may run side by side; their output is shown one tool after the
//! other, in the order of the calls, and cut to its first lines and its
//! last: the model gets what the tool returns, not what is shown.

use std::collections::VecDeque;
use std::time::Duration;

use agent::{Event, Outcome};
use llm::Usage;
use paint::{Color, Span, Style};

pub(crate) const DIM: Style = Style::PLAIN.dim();
pub(crate) const ERROR: Style = Style::PLAIN.fg(Color::Ansi(1));
const TOOL: Style = Style::PLAIN.fg(Color::Ansi(6));

/// A line longer than this goes out in pieces.
const MAX_LINE: usize = 16 << 10;
/// Bytes shown of one line of a tool's output.
const MAX_OUTPUT_LINE: usize = 2 << 10;
/// Bytes of a tool's title kept for the footer.
const MAX_STATUS: usize = 512;
/// Lines of a tool's output shown at its start.
const HEAD: usize = 10;

/// Prints one line.
pub(crate) type Print<'a> = &'a mut dyn FnMut(&[Span<'_>]);

/// A tool call being shown.
#[derive(Clone, Debug, Default)]
struct Shown {
    nth: usize,
    /// Until it is printed.
    title: Option<String>,
    /// Lines not printed yet; the calls before this one come first.
    lines: Vec<String>,
    /// How many lines there were.
    seen: usize,
    /// The first line past [`HEAD`], in case it is the only one left out:
    /// saying so would take the room it needs.
    spare: String,
    /// The unfinished line; the last one if `seen` is past [`HEAD`].
    tail: String,
    /// `tail` is a finished line, held back in case it is the last.
    held: bool,
    done: bool,
}

impl Shown {
    fn output(&mut self, text: &str) {
        for piece in text.split_inclusive('\n') {
            if std::mem::take(&mut self.held) {
                if self.seen == HEAD + 1 {
                    std::mem::swap(&mut self.spare, &mut self.tail);
                }
                self.tail.clear();
            }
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
        self.seen += 1;
        if self.seen <= HEAD {
            self.lines.push(std::mem::take(&mut self.tail));
        } else {
            self.held = true;
        }
    }

    fn end(&mut self, error: Option<&str>) {
        if !self.held && !self.tail.is_empty() {
            self.end_line();
        }
        if let Some(error) = error
            && self.seen == 0
        {
            self.lines.push(format!("  {error}"));
        }
        if self.held {
            match self.seen - HEAD - 1 {
                0 => {}
                1 => self.lines.push(std::mem::take(&mut self.spare)),
                n => self.lines.push(format!("  \u{2026} {n} more lines")),
            }
            self.lines.push(std::mem::take(&mut self.tail));
            self.held = false;
        }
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
    /// What it is doing, for the footer.
    status: String,
    /// Something was printed: a blank line sets the next thing apart.
    begun: bool,
}

impl Transcript {
    /// The line still being written.
    pub(crate) fn live(&self) -> Span<'_> {
        match self.calls.front() {
            Some(call) if call.title.is_none() && !call.held => Span::new(&call.tail, DIM),
            Some(_) => Span::default(),
            None => Span::new(&self.tail, self.style()),
        }
    }

    /// What the turn is doing.
    pub(crate) fn status(&self) -> &str {
        if self.status.is_empty() {
            "waiting"
        } else {
            &self.status
        }
    }

    /// Show `event`; `title` says what a call to a tool is about.
    pub(crate) fn event(
        &mut self,
        event: Event,
        title: impl FnOnce(&str, &str) -> String,
        print: Print<'_>,
    ) {
        match event {
            Event::Text(text) => self.prose(Kind::Text, &text, print),
            Event::Thinking(text) => self.prose(Kind::Thinking, &text, print),
            Event::Calling(name) => {
                self.end_prose(print);
                self.status = format!("writing a {name} call");
            }
            Event::Started { nth, name, input } => {
                self.end_prose(print);
                self.calls.push_back(Shown {
                    nth,
                    title: Some(title(&name, &input)),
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
            Event::Done(outcome) => {
                self.end_prose(print);
                if let Some((line, style)) = verdict(&outcome) {
                    print(&[Span::new(&line, style)]);
                }
            }
            _ => {}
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
    fn part(&mut self, print: Print<'_>) {
        if std::mem::replace(&mut self.begun, true) {
            print(&[]);
        }
    }

    fn prose(&mut self, kind: Kind, text: &str, print: Print<'_>) {
        let mut text = text;
        if self.kind != kind {
            self.end_prose(print);
            // Models like to start with empty lines.
            text = text.trim_start_matches(['\n', '\r']);
            if text.is_empty() {
                return;
            }
            self.part(print);
            self.kind = kind;
            let status = match kind {
                Kind::Thinking => "thinking",
                _ => "answering",
            };
            status.clone_into(&mut self.status);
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
                // A row at most is shown of it, however long the command.
                let start = &title[..title.floor_char_boundary(MAX_STATUS)];
                self.status = format!("running {start}");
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

/// How a turn ended, if that needs saying.
pub(crate) fn verdict(outcome: &Outcome) -> Option<(String, Style)> {
    let line = match outcome {
        Outcome::Finished => return None,
        Outcome::Length => "stopped: the reply reached its length limit".to_owned(),
        Outcome::Refused(why) if why.is_empty() => "the model declined".to_owned(),
        Outcome::Refused(why) => format!("the model declined: {why}"),
        Outcome::Stopped(why) => format!("stopped: {why}"),
        Outcome::Failed(error) => format!("error: {error}"),
        _ => "stopped".to_owned(),
    };
    Some((line, ERROR))
}

/// `1.5k in (1.2k cached), 300 out`.
pub(crate) fn tokens(u: Usage) -> String {
    let cached = if u.cached > 0 {
        format!(" ({} cached)", count(u.cached))
    } else {
        String::new()
    };
    format!("{} in{cached}, {} out", count(u.input), count(u.output))
}

fn count(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{}.{}k", n / 1_000, n % 1_000 / 100),
        _ => format!("{}.{}M", n / 1_000_000, n % 1_000_000 / 100_000),
    }
}

fn seconds(d: Duration) -> String {
    let ms = d.as_millis();
    if ms.is_multiple_of(1_000) {
        format!("{} s", ms / 1_000)
    } else {
        format!("{}.{} s", ms / 1_000, ms % 1_000 / 100)
    }
}
