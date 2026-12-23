//! The interactive session: raw terminal, line editor, painter, mentions,
//! commands and what the hub says, in one task.
//!
//! The loop decodes what arrived, applies it, paints once, writes once,
//! then waits for the next of: terminal events, the decoder's deadline
//! (lone `Esc`, split sequences), the hub, the mention load, or the history
//! save. Typing stays live while a reply streams above the prompt.
//!
//! Keys go to the input line or, while there is one, to the [`Picker`] that
//! is shown in its place.

use std::collections::VecDeque;
use std::future::Future as _;
use std::future::poll_fn;
use std::io;
use std::sync::Arc;
use std::task::{Context, Poll};

use edit::{Action, Editor, Outcome, Rows, Suggestion};
use os::{Modes, Size, TermEvent, Terminal};
use paint::{Painter, Span, Style};
use proto::{Ask, Change, Event, Tell, Usage};

use crate::Caps;
use crate::command::{self, COMPACT, Command, Exit, Id, Then, YES};
use crate::core::{Core, title};
use crate::mention::Mentions;
use crate::picker::{About, Picked, Picker, Question};
use crate::save::Saver;
use crate::transcript::{self, DIM, ERROR, Transcript, tokens};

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
/// The history file's name under the state directory.
pub const HISTORY_FILE: &str = "history";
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
    s.mentions.abort();
    let left = s.term.leave_raw();
    if r.is_ok() {
        // The terminal is free while a session ends.
        s.core.leave(s.quit != Some(Exit::Background)).await;
    }
    r.and(left)
}

/// What woke the loop.
enum Wake {
    Term(Vec<TermEvent>),
    Deadline,
    Hub(Vec<Tell>),
    Loaded(bool),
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

struct Session {
    term: Box<dyn Terminal>,
    history: Saver,
    core: Core,
    editor: Editor,
    /// Shown in place of the input line, and gets the keys.
    picker: Option<Picker>,
    /// Another editor than last time is to be painted.
    swapped: bool,
    painter: Painter,
    decoder: vt::Decoder,
    deadline: Option<rt::Sleep>,
    mentions: Mentions,
    out: Vec<u8>,
    dirty: bool,
    size: Size,
    transcript: Transcript,
    /// Lines that wait for the turn to end: commands, and what comes after
    /// them.
    queue: VecDeque<String>,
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
            fs,
            env,
            hub,
            open,
        } = caps;
        let core = Core::open(hub, open).await?;
        let caps = paint::Caps::for_env(env.term.as_deref(), env.no_color.as_deref());
        let history = env.state_dir.map(|d| d.join(HISTORY_FILE));
        let size = term.size();
        Ok(Self {
            term,
            mentions: Mentions::new(Arc::clone(&fs), env.cwd),
            history: Saver::new(fs, history),
            core,
            editor: Editor::new(),
            picker: None,
            swapped: false,
            painter: Painter::new(caps),
            decoder: vt::Decoder::new(),
            deadline: None,
            out: Vec::new(),
            dirty: true,
            size,
            transcript: Transcript::default(),
            queue: VecDeque::new(),
            quit: None,
        })
    }

    async fn main(&mut self, first: Option<&str>) -> io::Result<()> {
        self.banner();
        if let Some(msg) = first {
            self.core.say(msg.trim(), false);
        } else {
            // The prompt shows before the disk answers; keys wait in the
            // terminal meanwhile.
            self.frame();
            self.flush()?;
        }
        if let Some(history) = self.history.load().await {
            self.editor.set_history(history);
        }
        loop {
            self.decode()?;
            if self.quit.is_some() {
                break;
            }
            if self.dirty {
                self.frame();
            }
            self.flush()?;
            self.check();
            let wake = self.wait().await?;
            self.wake(wake)?;
        }
        self.close_picker();
        if self.core.is_busy() {
            self.end_transcript();
            if self.quit == Some(Exit::Background) {
                self.say(
                    "still running in the background: /resume gets back to it",
                    DIM,
                );
            }
        }
        self.paint(Mode::Final);
        self.flush()?;
        // The last history write lands before the process ends.
        poll_fn(|cx| self.history.poll(self.editor.history(), cx)).await;
        Ok(())
    }

    fn banner(&mut self) {
        self.say(&format!("harness \u{b7} {}", title(&self.core.model)), DIM);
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
        // This poll also starts the write, however busy the rest is.
        let _ = self.history.poll(self.editor.history(), cx);
        // The user goes first: a reply or a flood of output can be stopped.
        let mut events = Vec::new();
        while events.len() < BURST {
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
        if let Poll::Ready(changed) = self.mentions.poll_load(cx) {
            return Poll::Ready(Ok(Wake::Loaded(changed)));
        }
        if let Some(sleep) = &mut self.deadline
            && std::pin::Pin::new(sleep).poll(cx).is_ready()
        {
            self.deadline = None;
            return Poll::Ready(Ok(Wake::Deadline));
        }
        Poll::Pending
    }

    fn wake(&mut self, wake: Wake) -> io::Result<()> {
        match wake {
            Wake::Term(events) => {
                for ev in events {
                    self.event(ev)?;
                    if self.quit.is_some() {
                        break;
                    }
                }
            }
            Wake::Deadline => {
                self.decoder.expire(rt::now().since_origin());
                self.decode()?;
            }
            Wake::Hub(tells) => {
                for tell in tells {
                    if let Some(tell) = self.core.heard(tell) {
                        self.told(tell);
                    }
                }
            }
            Wake::Loaded(false) => {}
            Wake::Loaded(true) => {
                self.editor.refresh_suggestions();
                self.dirty = true;
            }
        }
        Ok(())
    }

    fn event(&mut self, ev: TermEvent) -> io::Result<()> {
        match ev {
            TermEvent::Bytes(b) => {
                self.decoder.extend(&b);
                self.decode()?;
            }
            TermEvent::Inputs(inputs) => {
                for i in inputs {
                    self.input(i)?;
                    if self.quit.is_some() {
                        break;
                    }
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
            TermEvent::Closed => {
                // Nobody is left to ask.
                self.quit = Some(if self.core.can_go_on() {
                    Exit::Background
                } else {
                    Exit::Stop
                });
            }
            _ => {}
        }
        Ok(())
    }

    fn decode(&mut self) -> io::Result<()> {
        let now = rt::now().since_origin();
        while self.quit.is_none() {
            match self.decoder.next(now) {
                vt::Step::Input(i) => self.input(i)?,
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
        Ok(())
    }

    // ── input ────────────────────────────────────────────────────────────

    fn input(&mut self, input: vt::Input) -> io::Result<()> {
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
        if action.uses_menu() {
            self.suggest();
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
                self.mentions.accepted(&s);
                self.dirty = true;
            }
            Outcome::Submit(text) => self.submit(text),
            Outcome::Interrupt => {
                self.leave();
                self.editor.new_line();
                self.dirty = true;
            }
            Outcome::Eof => self.quit(Exit::Ask),
            Outcome::Suspend => self.suspend()?,
            Outcome::ClearScreen => self.clear_screen(),
            _ => self.dirty = true,
        }
        Ok(())
    }

    /// Leave; or ask how, when that makes a difference.
    fn quit(&mut self, how: Exit) {
        if how == Exit::Ask && self.core.can_go_on() {
            self.open_picker(Id::Exit);
        } else {
            self.quit = Some(how);
        }
    }

    // ── choosing ─────────────────────────────────────────────────────────

    fn open_picker(&mut self, id: Id) {
        self.ask_user(command::question(id, &self.core, None));
    }

    fn ask_user(&mut self, question: Question) {
        self.picker = Some(Picker::new(question));
        self.swapped = true;
        self.dirty = true;
    }

    fn close_picker(&mut self) {
        if self.picker.take().is_some() {
            self.swapped = true;
            self.dirty = true;
        }
    }

    /// What `id` is about changed: so does the list to choose from.
    fn refresh_picker(&mut self, id: Id, list: Option<Vec<Suggestion>>) {
        if let Some(picker) = &mut self.picker
            && picker.question.about == About::Command(id)
        {
            picker.ask(command::question(id, &self.core, list));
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
        let mut rows = PaintRows {
            size,
            prompt: picker.question.prompt,
            painter: &mut self.painter,
        };
        match picker.apply(action, &mut rows) {
            Picked::No => {}
            Picked::Bell => self.out.push(0x07),
            Picked::Changed => self.dirty = true,
            Picked::Closed => {
                self.close_picker();
                self.next_line();
            }
            Picked::Chosen(answer) => {
                let about = picker.question.about.clone();
                self.close_picker();
                match about {
                    About::Command(id) => self.run_line(&command::line(id, &answer)),
                    About::Sure(to) => self.change(to, &answer),
                }
            }
        }
        Ok(())
    }

    /// Do that, or first sum the conversation up; or not.
    fn change(&mut self, to: Change, answer: &str) {
        match answer {
            YES => self.core.request(&Ask::Change { to, sure: true }),
            COMPACT => {
                self.queue.push_front(command::change_line(&to));
                self.run_line("/compact");
            }
            _ => self.next_line(),
        }
    }

    fn suspend(&mut self) -> io::Result<()> {
        if !self.term.has_job_control() {
            // Ctrl+Z on an empty line ends input, as on a console.
            if self.picker.is_none() && self.editor.text().is_empty() {
                self.quit(Exit::Ask);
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
        let line = text.trim();
        if !line.is_empty() {
            self.history.save(self.editor.history());
        }
        let exit = matches!(command::parse(line), Some(Command::Known(Id::Exit, _)));
        if self.is_busy() && !line.is_empty() && !exit {
            // Nothing may land between the lines of the reply streaming
            // above: the input leaves the region (no final frame), the
            // prompt says it is queued, and it is echoed once the model
            // hears it, or the command runs.
            self.editor.new_line();
            self.queue.push_back(text);
            self.next_line();
            self.dirty = true;
            return;
        }
        self.paint(Mode::Final);
        self.editor.new_line();
        self.dirty = true;
        if line.is_empty() {
            self.painter.command_done(None);
            return;
        }
        self.run_line(line);
    }

    /// Run a submitted (or dequeued) non-empty line: a command or a message.
    fn run_line(&mut self, line: &str) {
        match command::parse(line) {
            Some(command) => self.command(&command),
            None => self.core.say(line, true),
        }
    }

    /// Do what `command` says.
    fn command(&mut self, command: &Command<'_>) {
        self.dirty = true;
        let painter = &mut self.painter;
        let then = command::run(command, &mut self.core, &mut |line| {
            painter.print_above(line);
        });
        match then {
            Then::Failed(why) => return self.failed(&why),
            // The command is not done until the answer is here.
            Then::Wait => return,
            Then::Pick(id) => self.open_picker(id),
            Then::Keys => self.say(KEYS, DIM),
            Then::Exit(how) => self.quit(how),
        }
        self.painter.command_done(Some(0));
    }

    /// The command did not work.
    fn failed(&mut self, why: &str) {
        self.say(why, ERROR);
        self.painter.command_done(Some(1));
    }

    /// What was submitted has to wait.
    fn is_busy(&self) -> bool {
        self.core.is_busy() || self.core.is_waiting()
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
            Tell::Model { .. } => self.refresh_picker(Id::Effort, None),
            Tell::Offers { errors, .. } => {
                for e in errors {
                    self.say(&e, ERROR);
                }
                self.refresh_picker(Id::Model, None);
                // (With none, the menu would only ask again.)
                if !self.core.offers.is_empty() {
                    self.editor.refresh_suggestions();
                }
            }
            Tell::Sessions { sessions } => {
                let list = sessions.iter().map(command::session).collect();
                self.refresh_picker(Id::Resume, Some(list));
            }
            Tell::Turns { turns } => {
                self.refresh_picker(Id::Rewind, Some(command::turns(&turns)));
            }
            Tell::Answer { error } => {
                if let Some(why) = error {
                    self.failed(&why);
                } else {
                    self.say(&format!("model: {}", title(&self.core.model)), DIM);
                    self.painter.command_done(Some(0));
                }
                self.next_line();
            }
            Tell::Sure { to, cached, cost } => {
                self.ask_user(command::sure(to, cached, cost, &self.core));
                self.painter.command_done(Some(0));
            }
            Tell::Usage { context, usage } => {
                self.say(&crate::transcript::usage(context, usage), DIM);
                self.painter.command_done(Some(0));
                self.next_line();
            }
            Tell::Unsaid { kept, texts } => {
                self.core.unsaid(kept, texts.len());
                self.edit_queue(texts);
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
                } else if !self.core.is_shown(by) {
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
                self.say(&transcript::rewound(&text), DIM);
                self.painter.command_done(Some(0));
                // To say it in other words.
                if self.core.is_me(by) && self.editor.text().is_empty() {
                    self.edit_queue(vec![text]);
                }
                self.next_line();
            }
            Event::Cleared => {
                self.transcript = Transcript::default();
                self.clear_screen();
                self.painter.command_done(Some(0));
                self.next_line();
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
            self.say(&format!("{RULE} {}", tokens(usage)), DIM);
        }
        self.next_line();
    }

    /// Queued lines, in order, until one has to wait (or exits). Messages
    /// do not wait for the turn to end: the model hears them in the middle.
    fn next_line(&mut self) {
        while !self.core.is_waiting()
            && self.quit.is_none()
            && self.picker.is_none()
            && let Some(next) = self.queue.pop_front()
        {
            let line = next.trim();
            if command::parse(line).is_none() {
                self.core.say(line, false);
            } else if self.core.is_busy() {
                self.queue.push_front(next);
                break;
            } else {
                self.echo_user(line);
                self.run_line(line);
            }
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
        if above.is_some() || self.queued().next().is_none() {
            return false;
        }
        if self.core.queued().next().is_some() {
            // The model may hear it just now: the hub knows.
            self.core.ask(&Ask::Unsay);
        } else {
            self.edit_queue(Vec::new());
        }
        true
    }

    /// `lines` and what waits here go in front of what is being typed.
    fn edit_queue(&mut self, mut lines: Vec<String>) {
        lines.extend(self.queue.drain(..));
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

    /// Ask for suggestions if the text or cursor changed since last time.
    fn suggest(&mut self) {
        let Some(key) = self.editor.wants_suggestions() else {
            return;
        };
        let (text, cursor) = (self.editor.text(), self.editor.cursor());
        let mut discover = false;
        let found = command::suggest(text, cursor, |id| {
            discover = id == Id::Model;
            command::values(id, &self.core)
        })
        .or_else(|| self.mentions.suggest(text, cursor));
        if discover {
            self.core.discover();
        }
        let (start, items) = found.unwrap_or_default();
        self.editor.set_suggestions(key, start, items);
        self.dirty = true;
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
        let queued = self.queued().count();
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
        let lines = self.queued().take(shown);
        notes.extend(lines.map(|line| (PROMPT.to_owned(), first_line(line), DIM)));
        if shown < queued {
            let more = format!("  \u{2026} {} more", queued - shown);
            notes.push(note(more));
        }
        notes
    }

    /// What was submitted and waits, first to last.
    fn queued(&self) -> impl Iterator<Item = &String> {
        self.core.queued().chain(&self.queue)
    }

    fn frame(&mut self) {
        if self.picker.is_none() {
            self.suggest();
        }
        self.paint(Mode::Frame);
        self.dirty = false;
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
        let placeholder = match self.queued().next() {
            None => PLACEHOLDER,
            Some(_) => "\u{2191} to edit what waits",
        };
        let (ed, prompt, placeholder) = match &self.picker {
            Some(p) => (&p.editor, p.question.prompt, p.question.hint),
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
