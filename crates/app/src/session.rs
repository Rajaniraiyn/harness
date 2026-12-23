//! The interactive session: raw terminal, line editor, painter and what the
//! hub says, in one task.
//!
//! The loop decodes what arrived, applies it, paints once, writes once,
//! then waits for the next of: terminal events, the decoder's deadline
//! (lone `Esc`, split sequences), or the hub. Typing stays live while a reply
//! streams above the prompt.
//!
//! Keys go to the input line or, while there is one, to the [`Picker`] that
//! is shown in its place.
//!
//! What a line means and what fits where the cursor is, the hub knows. It is
//! next door and answers at once, so whatever its answer matters for waits
//! for it ([`Session::blocked`]): typing ahead does the same as typing
//! slowly. Everything else goes on.

use std::collections::VecDeque;
use std::future::Future as _;
use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use edit::{Action, Editor, History, Outcome, Rows, SuggestKey, Suggestion};
use os::{Modes, Size, TermEvent, Terminal};
use paint::{Painter, Span, Style};
use proto::{Ask, Event, Tell, Usage, words};

use crate::Caps;
use crate::core::Core;
use crate::picker::{Picked, Picker, suggestion};
use crate::transcript::{DIM, ERROR, Transcript};

// The editor scrolls the menu that the painter shows.
const _: () = assert!(edit::MENU_MAX_ROWS == paint::MENU_ROWS, "as many rows");

/// Between two turns.
const RULE: &str = "\u{2500}\u{2500}\u{2500}\u{2500}";
/// Waiting messages shown above the input; of more, how many.
const QUEUED: usize = 3;
/// Bytes of such a message looked at: no row is as wide.
const QUEUED_BYTES: usize = 1 << 10;
/// A line above the input: a dim piece of text, and a styled one.
type Note = (String, String, Style);

/// What `/help` says about keys.
const KEYS: &str =
    "  @path attaches a file \u{b7} Esc / Ctrl+C cancels a reply \u{b7} Ctrl+R searches history";
/// The prompt.
pub const PROMPT: &str = "> ";
/// Shown dim while the input is empty.
pub const PLACEHOLDER: &str = "message";
/// How much of the input before the cursor the hub sees, to say what fits
/// there.
const TYPED: usize = 4 << 10;
/// How long a frame waits for that, so that a list does not come and go with
/// every key.
const PATIENCE: Duration = Duration::from_millis(20);
/// How long to wait for the hub once the terminal is gone.
const GOODBYE: Duration = Duration::from_secs(2);
/// Terminal events taken per wake-up before painting (keeps a paste flood
/// from starving the frame), and messages from the hub.
const BURST: usize = 256;

/// Bytes of output buffer kept from one write to the next.
const KEEP: usize = 16 << 10;

/// Exit status of a cancelled turn (as a shell reports SIGINT).
const CANCELLED: i32 = 130;

const USER: Style = Style::PLAIN.bold();

/// Run the interactive session on a raw terminal.
pub(crate) async fn run(caps: Caps, first: Option<&str>) -> io::Result<()> {
    // Not raw yet: whatever is wrong is said on an ordinary terminal.
    let mut s = Session::new(caps).await?;
    s.term.enter_raw(Modes {
        enable: vt::modes::enable(vt::modes::Style::NATIVE),
        restore: vt::modes::restore(vt::modes::Style::NATIVE),
    })?;
    let r = s.main(first).await;
    let left = s.term.leave_raw();
    if r.is_ok() && s.quit == Some(Exit::Stop) {
        // The terminal is free while a session ends.
        s.core.gone().await;
    }
    r.and(left)
}

/// What woke the loop.
enum Wake {
    Term(Vec<TermEvent>),
    Deadline,
    Hub(Vec<Tell>),
    /// The frame has waited long enough.
    Late,
    /// The hub does not answer, and nobody is left to wait for it.
    Alone,
}

/// How it is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Exit {
    /// The session ends with it.
    Stop,
    /// It goes on without us.
    Background,
    /// The hub did not say.
    Alone,
}

/// What we asked the hub for: what fits where the cursor is.
#[derive(Clone, Copy, Debug)]
struct Asked {
    nth: u64,
    key: SuggestKey,
    answered: bool,
}

/// What a frame is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// The region as it stands.
    Frame,
    /// The region about to be left behind: without the unfinished line.
    Leave,
    /// The final frame of a submitted line.
    Final,
}

#[expect(clippy::struct_excessive_bools, reason = "they are independent")]
struct Session {
    term: Box<dyn Terminal>,
    core: Core,
    editor: Editor,
    /// Shown in place of the input line, and gets the keys.
    picker: Option<Picker>,
    /// Another editor than last time is to be painted.
    swapped: bool,
    painter: Painter,
    decoder: vt::Decoder,
    deadline: Option<rt::Sleep>,
    /// Keys and pastes to act on, once nothing [blocks](Self::blocked) them.
    held: VecDeque<vt::Input>,
    /// Ctrl+C was pressed while something did.
    impatient: bool,
    /// The hub was asked what was entered before, and did not say yet.
    recalling: bool,
    asked: Option<Asked>,
    /// Until when the frame waits for the answer.
    late: Option<rt::Sleep>,
    /// The terminal is gone: how long there still is.
    closed: Option<rt::Sleep>,
    out: Vec<u8>,
    dirty: bool,
    size: Size,
    transcript: Transcript,
    /// The last question there was,
    answered: u64,
    /// and how often we asked what fits.
    queries: u64,
    /// We said that we are gone.
    leaving: bool,
    /// It is over, and this is how.
    quit: Option<Exit>,
}

/// Vertical motion through the painter's layout (soft wrap aware).
struct PaintRows<'a> {
    painter: &'a mut Painter,
    prompt: &'a str,
    size: Size,
}

/// The first line of `text`, marked if there are more.
fn first_line(text: &str) -> String {
    let text = &text[..text.floor_char_boundary(QUEUED_BYTES)];
    match text.split_once('\n') {
        Some((first, _)) => format!("{first} \u{2026}"),
        None => text.to_owned(),
    }
}

fn labels(tokens: &[edit::Token]) -> Vec<paint::Token<'_>> {
    let label = |t| paint::Token {
        range: edit::Token::range(t),
        label: edit::Token::label(t),
    };
    tokens.iter().map(label).collect()
}

impl Rows for PaintRows<'_> {
    fn move_rows(
        &mut self,
        text: &str,
        tokens: &[edit::Token],
        cursor: usize,
        rows: usize,
        up: bool,
    ) -> Option<usize> {
        let view = paint::View {
            prompt: self.prompt,
            text,
            cursor,
            tokens: &labels(tokens),
            ..paint::View::default()
        };
        self.painter.vertical(&view, self.size, rows, up)
    }

    fn page_rows(&self) -> usize {
        self.painter.page_rows(self.size)
    }
}

impl Session {
    async fn new(caps: Caps) -> io::Result<Self> {
        let Caps {
            term,
            env,
            hub,
            open,
        } = caps;
        let core = Core::open(hub, open).await?;
        let caps = paint::Caps::for_env(env.term.as_deref(), env.no_color.as_deref());
        let size = term.size();
        Ok(Self {
            term,
            core,
            editor: Editor::new(),
            picker: None,
            swapped: false,
            painter: Painter::new(caps),
            decoder: vt::Decoder::new(),
            deadline: None,
            held: VecDeque::new(),
            impatient: false,
            recalling: true,
            asked: None,
            late: None,
            closed: None,
            out: Vec::new(),
            dirty: true,
            size,
            transcript: Transcript::default(),
            answered: 0,
            queries: 0,
            leaving: false,
            quit: None,
        })
    }

    async fn main(&mut self, first: Option<&str>) -> io::Result<()> {
        self.banner();
        if let Some(msg) = first {
            self.core.enter(msg.to_owned(), false);
        }
        // The prompt shows before the disk answers; keys wait meanwhile.
        self.frame();
        self.flush()?;
        self.core.ask(&Ask::History);
        loop {
            self.decode();
            self.act()?;
            if self.quit.is_some() {
                break;
            }
            if self.dirty && !self.waits_for_suggestions() {
                self.frame();
            }
            self.flush()?;
            self.check();
            let wake = self.wait().await?;
            self.wake(wake);
        }
        self.close_picker();
        if self.core.is_busy() {
            self.end_transcript();
        }
        if self.quit == Some(Exit::Background) {
            self.say(
                "still running in the background: /resume gets back to it",
                DIM,
            );
        }
        self.paint(Mode::Final);
        self.flush()
    }

    fn banner(&mut self) {
        self.say(&format!("harness \u{b7} {}", self.core.model), DIM);
        let left = match self.core.left {
            0 => return,
            1 => "another session is still here: /resume".to_owned(),
            n => format!("{n} other sessions are still here: /resume"),
        };
        self.say(&left, DIM);
    }

    /// Assert the editor's and painter's invariants (debug builds, tests, sim).
    fn check(&self) {
        if cfg!(debug_assertions) {
            self.editor.check();
            self.painter.check();
            if let Some(picker) = &self.picker {
                picker.editor.check();
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.out.is_empty() {
            self.term.write(&self.out)?;
            self.out.clear();
            self.out.shrink_to(KEEP);
        }
        Ok(())
    }

    // ── waiting ──────────────────────────────────────────────────────────

    async fn wait(&mut self) -> io::Result<Wake> {
        poll_fn(|cx| self.poll_wake(cx)).await
    }

    fn poll_wake(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Wake>> {
        // The user goes first: a reply or a flood of output can be stopped.
        let mut events = Vec::new();
        while events.len() < BURST && self.closed.is_none() {
            match self.term.poll_event(cx) {
                Poll::Ready(Ok(ev)) => {
                    let closed = ev == TermEvent::Closed;
                    events.push(ev);
                    if closed {
                        break;
                    }
                }
                Poll::Ready(Err(e)) if events.is_empty() => return Poll::Ready(Err(e)),
                Poll::Ready(Err(_)) | Poll::Pending => break,
            }
        }
        if !events.is_empty() {
            return Poll::Ready(Ok(Wake::Term(events)));
        }
        let mut tells = Vec::new();
        while tells.len() < BURST {
            match self.core.poll(cx) {
                Poll::Ready(Ok(tell)) => tells.push(tell),
                Poll::Ready(Err(e)) if tells.is_empty() => return Poll::Ready(Err(e)),
                Poll::Ready(Err(_)) | Poll::Pending => break,
            }
        }
        if !tells.is_empty() {
            return Poll::Ready(Ok(Wake::Hub(tells)));
        }
        for (sleep, wake) in [
            (&mut self.deadline, Wake::Deadline),
            (&mut self.late, Wake::Late),
            (&mut self.closed, Wake::Alone),
        ] {
            if let Some(at) = sleep
                && Pin::new(at).poll(cx).is_ready()
            {
                *sleep = None;
                return Poll::Ready(Ok(wake));
            }
        }
        Poll::Pending
    }

    fn wake(&mut self, wake: Wake) {
        match wake {
            Wake::Term(events) => {
                for ev in events {
                    self.event(ev);
                    if self.quit.is_some() {
                        break;
                    }
                }
            }
            Wake::Deadline => {
                self.decoder.expire(rt::now().since_origin());
                self.decode();
            }
            Wake::Hub(tells) => {
                for tell in tells {
                    if let Some(tell) = self.core.heard(tell) {
                        self.told(tell);
                    }
                }
            }
            Wake::Late => {
                // What there was fits no more. (The answer still counts.)
                if let Some(Asked { key, .. }) = self.asked {
                    self.editor.set_suggestions(key, 0, Vec::new());
                }
                self.frame();
            }
            Wake::Alone => self.quit = Some(Exit::Alone),
        }
    }

    fn event(&mut self, ev: TermEvent) {
        match ev {
            TermEvent::Bytes(b) => {
                self.decoder.extend(&b);
                self.decode();
            }
            TermEvent::Inputs(inputs) => {
                for i in inputs {
                    self.input(i);
                }
            }
            // Never paint for the old geometry once a resize is known: the
            // terminal has already reflowed what was painted, and the
            // painter's reflow model works from the bytes it last wrote.
            TermEvent::Resize(size) => self.resized(size),
            TermEvent::Resumed => {
                self.painter.invalidate();
                self.dirty = true;
            }
            TermEvent::Closed => self.closed = Some(rt::sleep(GOODBYE)),
            _ => {}
        }
    }

    fn decode(&mut self) {
        let now = rt::now().since_origin();
        while self.quit.is_none() {
            match self.decoder.next(now) {
                vt::Step::Input(i) => self.input(i),
                vt::Step::NeedMore { deadline } => {
                    match (deadline, &mut self.deadline) {
                        (None, d) => *d = None,
                        (Some(at), Some(sleep)) => sleep.reset(rt::Instant::from_origin(at)),
                        (Some(at), d) => *d = Some(rt::sleep_until(rt::Instant::from_origin(at))),
                    }
                    break;
                }
                _ => break,
            }
        }
    }

    // ── input ────────────────────────────────────────────────────────────

    fn input(&mut self, input: vt::Input) {
        if self.core.owes()
            && let vt::Input::Key(k) = input
            && edit::default_action(k) == Action::Interrupt
        {
            // Should the hub hang, there is a way out.
            self.held.clear();
            if std::mem::replace(&mut self.impatient, true) {
                self.quit = Some(Exit::Alone);
            }
        }
        self.held.push_back(input);
    }

    /// Act on what was typed, as far as that is possible now.
    fn act(&mut self) -> io::Result<()> {
        while self.quit.is_none()
            && let Some(input) = self.held.pop_front()
        {
            if self.blocked(&input) {
                self.held.push_front(input);
                return Ok(());
            }
            self.impatient = false;
            self.do_input(input)?;
        }
        if self.closed.is_some() && self.quit.is_none() && !self.leaving && !self.core.owes() {
            // Nobody is left to ask.
            self.leaving = true;
            self.core.ask(&Ask::Leave);
        }
        Ok(())
    }

    /// Whether what `input` does depends on something the hub has yet to say.
    fn blocked(&mut self, input: &vt::Input) -> bool {
        if self.recalling || self.core.owes() {
            return true;
        }
        let uses_menu = |k| edit::default_action(k).uses_menu();
        if self.picker.is_none() && matches!(*input, vt::Input::Key(k) if uses_menu(k)) {
            self.suggest();
            return self.asked.is_some_and(|a| !a.answered);
        }
        false
    }

    fn do_input(&mut self, input: vt::Input) -> io::Result<()> {
        let r = match input {
            vt::Input::Key(k) => {
                let action = edit::default_action(k);
                let cancel = self.core.is_running()
                    && self.picker.is_none()
                    && (action == Action::Interrupt
                        || (action == Action::Dismiss
                            && self.editor.menu().is_none()
                            && self.editor.search().is_none()));
                if cancel {
                    self.core.cancel();
                    Ok(())
                } else if action == Action::MoveUp && self.unsay() {
                    Ok(())
                } else {
                    self.action(action)
                }
            }
            vt::Input::Paste(t) => self.action(Action::InsertText(t)),
            _ => Ok(()),
        };
        self.check();
        r
    }

    fn action(&mut self, action: Action) -> io::Result<()> {
        if self.picker.is_some() {
            return self.pick(action);
        }
        if matches!(action, Action::Insert(_) | Action::InsertText(_)) {
            self.core.warm_up();
        }
        let mut rows = PaintRows {
            size: self.size,
            prompt: PROMPT,
            painter: &mut self.painter,
        };
        let outcome = self.editor.apply_with(action, &mut rows);
        match outcome {
            Outcome::Nothing => {}
            Outcome::Bell => {
                self.out.push(0x07);
                // (What was refused may still have ended a search or a menu.)
                self.dirty = true;
            }
            Outcome::Completed(s) => {
                self.core.ask(&Ask::Took { value: s.insert });
                self.dirty = true;
            }
            Outcome::Submit(text) => self.submit(text),
            Outcome::Interrupt => {
                self.leave();
                self.editor.new_line();
                self.dirty = true;
            }
            Outcome::Eof => self.exit(),
            Outcome::Suspend => self.suspend()?,
            Outcome::ClearScreen => self.clear_screen(),
            _ => self.dirty = true,
        }
        Ok(())
    }

    /// Leave; the hub asks how, when that makes a difference.
    fn exit(&mut self) {
        self.core.enter("/exit".to_owned(), true);
    }

    // ── choosing ─────────────────────────────────────────────────────────

    fn close_picker(&mut self) {
        if self.picker.take().is_some() {
            self.swapped = true;
            self.dirty = true;
        }
    }

    /// A key for the picker.
    fn pick(&mut self, action: Action) -> io::Result<()> {
        match action {
            Action::Suspend => return self.suspend(),
            Action::ClearScreen => {
                self.clear_screen();
                return Ok(());
            }
            _ => {}
        }
        let size = self.size;
        let Some(picker) = &mut self.picker else {
            return Ok(());
        };
        let prompt = picker.question.prompt.clone();
        let mut rows = PaintRows {
            size,
            prompt: &prompt,
            painter: &mut self.painter,
        };
        match picker.apply(action, &mut rows) {
            Picked::No => {}
            Picked::Bell => self.out.push(0x07),
            Picked::Changed => self.dirty = true,
            Picked::Closed => self.answer(None),
            Picked::Chosen(answer) => self.answer(Some(answer)),
        }
        Ok(())
    }

    /// The question is decided.
    fn answer(&mut self, value: Option<String>) {
        if let Some(picker) = &self.picker {
            self.core.answer(picker.nth, value);
        }
        self.close_picker();
    }

    fn suspend(&mut self) -> io::Result<()> {
        if !self.term.has_job_control() {
            // Ctrl+Z on an empty line ends input, as on a console.
            if self.picker.is_none() && self.editor.text().is_empty() {
                self.exit();
            }
            return Ok(());
        }
        self.leave();
        self.flush()?;
        self.term.suspend()?;
        self.painter.invalidate();
        self.dirty = true;
        Ok(())
    }

    fn clear_screen(&mut self) {
        self.paint(Mode::Leave);
        self.painter.clear_screen(&mut self.out);
        self.dirty = true;
    }

    fn submit(&mut self, text: String) {
        let empty = text.trim().is_empty();
        let shown = empty || (!self.core.is_busy() && self.core.queued().is_empty());
        if shown {
            self.paint(Mode::Final);
        }
        // Else nothing may land between the lines of the reply streaming
        // above: the input leaves the region (no final frame), the prompt
        // says that it waits, and it is echoed once something is done about
        // it.
        self.editor.new_line();
        self.dirty = true;
        if empty {
            self.painter.command_done(None);
        } else {
            self.core.enter(text, shown);
        }
    }

    /// What came of a command.
    fn done(&mut self, text: &str) {
        self.say(text, DIM);
        self.painter.command_done(Some(0));
    }

    fn echo_user(&mut self, msg: &str) {
        for (i, line) in msg.split('\n').enumerate() {
            let lead = if i == 0 { PROMPT } else { "  " };
            self.painter
                .print_above(&[Span::new(lead, DIM), Span::new(line, USER)]);
        }
        self.dirty = true;
    }

    // ── turns ────────────────────────────────────────────────────────────

    /// The hub said this.
    fn told(&mut self, tell: Tell) {
        self.dirty = true;
        match tell {
            Tell::Event { event } => self.event_told(event),
            Tell::Model { .. } | Tell::State { .. } => {}
            Tell::Ran { text } => {
                if !self.core.is_shown() {
                    self.echo_user(&text);
                }
            }
            Tell::Note {
                text,
                failed: false,
            } => self.done(&text),
            Tell::Note { text, .. } => {
                self.say(&text, ERROR);
                self.painter.command_done(Some(1));
            }
            Tell::Help { commands } => {
                for c in commands {
                    let name = format!("  {:<18}", c.label);
                    self.painter.print_above(&[
                        Span::new(&name, Style::PLAIN.bold()),
                        Span::new(&c.detail, DIM),
                    ]);
                }
                self.done(KEYS);
            }
            Tell::Usage { context, usage } => self.done(&words::usage(context, usage)),
            Tell::Question { nth, question } => match &mut self.picker {
                // (One that was left does not come back.)
                Some(picker) if picker.nth == nth => picker.ask(question),
                _ if nth <= self.answered => {}
                _ => {
                    self.answered = nth;
                    self.picker = Some(Picker::new(nth, question));
                    self.swapped = true;
                    self.painter.command_done(Some(0));
                }
            },
            Tell::Suggestions {
                nth,
                start,
                choices,
            } => {
                if let Some(asked) = self.asked.as_mut().filter(|a| a.nth == nth) {
                    asked.answered = true;
                    let items: Vec<Suggestion> = choices.into_iter().map(suggestion).collect();
                    let start = usize::try_from(start).unwrap_or(usize::MAX);
                    self.editor.set_suggestions(asked.key, start, items);
                }
            }
            Tell::History { lines } => {
                self.recalling = false;
                let mut history = History::new();
                for line in &lines {
                    history.push(line);
                }
                self.editor.set_history(history);
            }
            Tell::Unsaid { texts } => self.edit(texts),
            Tell::Bye { background } => {
                self.quit = Some(if background {
                    Exit::Background
                } else {
                    Exit::Stop
                });
            }
            // Another session: its model follows, then all that was said.
            Tell::Opened { from, .. } => {
                self.transcript = Transcript::default();
                if let Some(from) = from {
                    self.say(&format!("forked; /resume {from} gets back"), DIM);
                }
                self.painter.command_done(Some(0));
            }
        }
    }

    fn event_told(&mut self, event: Event) {
        match event {
            Event::Said { by, text } => {
                self.end_transcript();
                // In the middle of a turn, like all that comes after
                // something else.
                self.transcript
                    .part(&mut |line| self.painter.print_above(line));
                self.transcript = Transcript::default();
                if by == proto::NOBODY {
                    let line = text.lines().next().unwrap_or_default();
                    self.say(line, DIM);
                } else if !(self.core.is_me(by) && self.core.is_shown()) {
                    self.echo_user(&text);
                }
            }
            Event::Cancelled { usage } => {
                self.end_transcript();
                self.say("cancelled", DIM);
                self.end_turn(CANCELLED, usage);
            }
            Event::Rewound { by, text } => {
                self.transcript = Transcript::default();
                self.done(&words::rewound(&text));
                // To say it in other words.
                if self.core.is_me(by) && self.editor.text().is_empty() {
                    self.edit(vec![text]);
                }
            }
            Event::Cleared => {
                self.transcript = Transcript::default();
                self.clear_screen();
                self.painter.command_done(Some(0));
            }
            event => {
                if matches!(event, Event::Compacting { .. }) {
                    self.transcript = Transcript::default();
                }
                let ended = match &event {
                    Event::Compacted { usage, .. } => Some((0, *usage)),
                    Event::Done { error, usage } => Some((i32::from(error.is_some()), *usage)),
                    _ => None,
                };
                self.transcript
                    .event(event, &mut |line| self.painter.print_above(line));
                if let Some((status, usage)) = ended {
                    self.end_turn(status, usage);
                }
            }
        }
    }

    /// Nothing more is shown of the reply; what there is of it is printed.
    fn end_transcript(&mut self) {
        self.transcript
            .stop(&mut |line| self.painter.print_above(line));
        self.dirty = true;
    }

    /// The turn ended with this exit status.
    fn end_turn(&mut self, status: i32, usage: Usage) {
        self.transcript = Transcript::default();
        self.painter.command_done(Some(status));
        // What is said next is set apart. (Short, so that a narrower window
        // does not fold it.)
        if usage == Usage::default() {
            self.say(RULE, DIM);
        } else {
            self.say(&format!("{RULE} {}", words::tokens(usage)), DIM);
        }
    }

    /// On the first row: what waits goes back into the input. Whether
    /// anything does.
    fn unsay(&mut self) -> bool {
        let ed = &self.editor;
        if self.picker.is_some() || ed.menu().is_some() || ed.search().is_some() {
            return false;
        }
        let mut rows = PaintRows {
            size: self.size,
            prompt: PROMPT,
            painter: &mut self.painter,
        };
        let above = rows.move_rows(ed.text(), ed.tokens(), ed.cursor(), 1, true);
        if above.is_some() || self.core.queued().is_empty() {
            return false;
        }
        // (The model may hear it just now: the hub knows.)
        self.core.ask(&Ask::Unsay);
        true
    }

    /// `lines` go in front of what is being typed.
    fn edit(&mut self, mut lines: Vec<String>) {
        if lines.is_empty() {
            return;
        }
        if !self.editor.text().is_empty() {
            // What is being typed follows on a line of its own.
            lines.push(String::new());
        }
        let text = lines.join("\n");
        for action in [
            Action::MoveBufStart,
            Action::InsertText(text),
            Action::MoveBufEnd,
        ] {
            self.editor.apply(action);
        }
        self.dirty = true;
    }

    // ── painting ─────────────────────────────────────────────────────────

    /// Put the cursor below the region, after laying it out for the
    /// current size (leaving climbs through the painted rows).
    fn leave(&mut self) {
        self.paint(Mode::Leave);
        self.painter.leave(&mut self.out);
    }

    /// Adopt a new terminal size (from an event or a query).
    fn resized(&mut self, size: Size) {
        if size != self.size {
            self.size = size;
            self.painter.invalidate();
        }
        self.dirty = true;
    }

    /// Re-read the size just before output: a resize whose notification
    /// is still on its way would otherwise get a frame laid out for the old
    /// geometry (it narrows the race; see docs/notes/app.md).
    fn sync_size(&mut self) {
        let size = self.term.size();
        if size != self.size {
            self.resized(size);
        }
    }

    /// Print a line above the prompt.
    fn say(&mut self, text: &str, style: Style) {
        self.painter.print_above(&[Span::new(text, style)]);
        self.dirty = true;
    }

    /// Ask what fits where the cursor is, if that changed since last time.
    fn suggest(&mut self) {
        let Some(key) = self.editor.wants_suggestions() else {
            return;
        };
        let before = &self.editor.text()[..self.editor.cursor()];
        let at = before.floor_char_boundary(before.len().saturating_sub(TYPED));
        let typed = &before[at..];
        if !typed.contains(proto::TRIGGERS) {
            self.asked = None;
            self.editor.set_suggestions(key, 0, Vec::new());
            return;
        }
        self.queries += 1;
        let nth = self.queries;
        self.core.ask(&Ask::Suggest {
            nth,
            text: typed.to_owned(),
            at: at as u64,
        });
        self.asked = Some(Asked {
            nth,
            key,
            answered: false,
        });
    }

    /// Whether the next frame is better painted when the hub has said what
    /// fits where the cursor is.
    fn waits_for_suggestions(&mut self) -> bool {
        if self.picker.is_none() {
            self.suggest();
        }
        let waits = self.asked.is_some_and(|a| !a.answered) && self.picker.is_none();
        if waits && self.late.is_none() {
            self.late = Some(rt::sleep(PATIENCE));
        }
        waits
    }

    /// What is above the input: what is being searched, or what the turn is
    /// doing and which messages wait for it.
    fn notes(&self) -> Vec<Note> {
        let note = |text: String| (text, String::new(), DIM);
        if self.picker.is_some() {
            return vec![note("Enter picks \u{b7} Esc goes back".to_owned())];
        }
        if let Some(s) = self.editor.search() {
            let hit = s.hit().and_then(|(i, _)| self.editor.history().get(i));
            let label = if s.failed() {
                "failed search"
            } else {
                "search"
            };
            let label = format!("({label}) '{}': ", s.query());
            return vec![(label, first_line(hit.unwrap_or_default()), Style::PLAIN)];
        }
        let mut notes = Vec::new();
        let queued = self.core.queued().len();
        if self.core.is_busy() {
            let esc = match queued {
                0 => "Esc to cancel",
                _ => "Esc to stop here and send this",
            };
            let status = self.transcript.status();
            notes.push(note(format!("\u{2026} {status} ({esc})")));
        }
        // (Never "1 more": the message takes no more room.)
        let shown = if queued <= QUEUED + 1 { queued } else { QUEUED };
        let lines = self.core.queued().iter().take(shown);
        notes.extend(lines.map(|line| (PROMPT.to_owned(), first_line(line), DIM)));
        if shown < queued {
            let more = format!("  \u{2026} {} more", queued - shown);
            notes.push(note(more));
        }
        notes
    }

    fn frame(&mut self) {
        self.paint(Mode::Frame);
        self.dirty = false;
        self.late = None;
    }

    fn paint(&mut self, mode: Mode) {
        let finish = mode == Mode::Final;
        self.sync_size();
        let size = self.size;
        let rows = usize::from(self.size.rows.get());
        let editor = match &mut self.picker {
            Some(picker) => &mut picker.editor,
            None => &mut self.editor,
        };
        editor.set_menu_rows(rows - 1);
        let unchanged = editor.take_unchanged();
        // What is known of one text says nothing about another.
        let same = !std::mem::take(&mut self.swapped);
        let live = match mode {
            Mode::Frame => self.transcript.live(),
            _ => Span::default(),
        };
        // A region that is left behind keeps none.
        let notes = match mode {
            Mode::Frame => self.notes(),
            _ => Vec::new(),
        };
        let notes: Vec<[Span<'_>; 2]> = notes
            .iter()
            .map(|(label, text, style)| [Span::new(label, DIM), Span::new(text, *style)])
            .collect();
        let placeholder = match self.core.queued().first() {
            None => PLACEHOLDER,
            Some(_) => "\u{2191} to edit what waits",
        };
        let (ed, prompt, placeholder) = match &self.picker {
            Some(p) => (&p.editor, &*p.question.prompt, &*p.question.hint),
            None => (&self.editor, PROMPT, placeholder),
        };
        let tokens = labels(ed.tokens());
        let items: Vec<paint::Item<'_>> = ed.menu().map_or_else(Vec::new, |m| {
            m.items()
                .iter()
                .map(|s| paint::Item {
                    label: &s.label,
                    detail: &s.detail,
                    label_marks: &s.label_marks,
                    detail_marks: &s.detail_marks,
                })
                .collect()
        });
        let menu = ed.menu().filter(|_| !finish).map(|m| paint::Menu {
            items: &items,
            selected: m.selected(),
            top: m.top(),
            start: m.start(),
        });
        let view = paint::View {
            prompt,
            text: ed.text(),
            cursor: ed.cursor(),
            tokens: &tokens,
            placeholder,
            menu,
            notes: &notes,
            live,
            unchanged: same.then_some(paint::Unchanged {
                head: unchanged.head,
                tail: unchanged.tail,
            }),
        };
        if finish {
            self.painter.finish(&view, size, &mut self.out);
        } else {
            self.painter.frame(&view, size, &mut self.out);
        }
    }
}
