//! The interactive session: raw terminal, line editor, painter, mentions,
//! commands and streaming agent turns, in one task.
//!
//! The loop decodes what arrived, applies it, paints once, writes once,
//! then waits for the next of: terminal events, the decoder's deadline
//! (lone `Esc`, split sequences), the running turn, the mention load, or the
//! history save. Typing stays live while a reply streams above the prompt.

use std::collections::VecDeque;
use std::future::Future as _;
use std::future::poll_fn;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::task::{Context, Poll};

use edit::{Action, Editor, History, Outcome, Rows};
use os::{Modes, TermEvent, Terminal};
use paint::{Painter, Span, Style};

use crate::chat::Chat;
use crate::command::{self, COMMANDS, Command};
use crate::mention::Mentions;
use crate::transcript::{DIM, ERROR, Transcript, tokens};
use crate::{Caps, Config};

/// The prompt.
pub const PROMPT: &str = "> ";
/// Shown dim while the input is empty.
pub const PLACEHOLDER: &str = "message";
/// The history file's name under the state directory.
pub const HISTORY_FILE: &str = "history";
/// Terminal events taken per wake-up before painting (keeps a paste flood
/// from starving the frame).
const BURST: usize = 256;

/// Exit status of a cancelled turn (as a shell reports SIGINT).
const CANCELLED: i32 = 130;

const USER: Style = Style::PLAIN.bold();

/// The terminal's input style (which enable/restore bytes).
fn style() -> vt::modes::Style {
    if cfg!(windows) {
        vt::modes::Style::WindowsVt
    } else {
        vt::modes::Style::Unix
    }
}

/// Run the interactive session on a raw terminal.
pub(crate) async fn run(caps: Caps, config: Config) -> io::Result<i32> {
    let mut s = Session::new(caps, &config);
    let st = style();
    s.term.enter_raw(Modes {
        enable: vt::modes::enable(st).to_vec(),
        restore: vt::modes::restore(st).to_vec(),
    })?;
    let r = s.main(config.first_message).await;
    s.mentions.abort();
    let left = s.term.leave_raw();
    let status = r?;
    left?;
    Ok(status)
}

/// What woke the loop.
enum Wake {
    Term(Vec<TermEvent>),
    Deadline,
    Turn(agent::Event),
    Offers(Vec<String>),
    Loaded(bool),
    Saved,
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
    fs: Arc<dyn os::Fs>,
    history_path: Option<PathBuf>,
    chat: Chat,
    editor: Editor,
    painter: Painter,
    decoder: vt::Decoder,
    deadline: Option<rt::Sleep>,
    mentions: Mentions,
    out: Vec<u8>,
    dirty: bool,
    size: os::Size,
    transcript: Transcript,
    /// Lines submitted during a reply.
    queue: VecDeque<String>,
    /// `/model` waits for the list.
    list_models: bool,
    saving: Option<os::BoxFuture<'static, ()>>,
    save_again: bool,
    quit: Option<i32>,
}

/// Vertical motion through the painter's layout (soft wrap aware).
struct PaintRows<'a> {
    painter: &'a mut Painter,
    tokens: &'a [paint::Token<'a>],
    size: paint::Size,
}

impl Rows for PaintRows<'_> {
    fn move_rows(&mut self, text: &str, cursor: usize, rows: usize, up: bool) -> Option<usize> {
        let view = paint::View {
            prompt: PROMPT,
            text,
            cursor,
            tokens: self.tokens,
            ..paint::View::default()
        };
        let n = rows.min(isize::MAX as usize) as isize;
        self.painter
            .vertical(&view, self.size, if up { -n } else { n })
    }

    fn page_rows(&self) -> usize {
        self.painter.page_rows(self.size)
    }
}

impl Session {
    fn new(caps: Caps, config: &Config) -> Self {
        let Caps {
            term,
            fs,
            env,
            net,
            tools,
        } = caps;
        let caps = paint::Caps::for_env(env.term.as_deref(), env.no_color.as_deref());
        let history_path = env.state_dir.as_ref().map(|d| d.join(HISTORY_FILE));
        let size = term.size().or_fallback();
        Self {
            term,
            mentions: Mentions::new(Arc::clone(&fs), env.cwd),
            fs,
            history_path,
            chat: Chat::new(config, net, tools),
            editor: Editor::new(),
            painter: Painter::new(caps),
            decoder: vt::Decoder::new(),
            deadline: None,
            out: Vec::new(),
            dirty: true,
            size,
            transcript: Transcript::default(),
            queue: VecDeque::new(),
            list_models: false,
            saving: None,
            save_again: false,
            quit: None,
        }
    }

    fn psize(&self) -> paint::Size {
        paint::Size::new(self.size.cols, self.size.rows)
    }

    async fn main(&mut self, first: Option<String>) -> io::Result<i32> {
        if let Some(path) = &self.history_path
            && let Ok(bytes) = self.fs.read(path).await
        {
            self.editor.set_history(History::from_bytes(&bytes));
        }
        self.say(&format!("harness \u{b7} {}", self.chat.model()), DIM);
        if let Some(msg) = first.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
            self.echo_user(msg);
            self.message(msg);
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
            if self.quit.is_some() {
                break;
            }
        }
        if self.chat.is_busy() {
            self.stop_turn();
        }
        self.paint(Mode::Final);
        self.flush()?;
        // The last history write lands before the process ends.
        if let Some(job) = self.saving.take() {
            job.await;
        }
        if self.save_again {
            self.save_now().await;
        }
        Ok(self.quit.unwrap_or(0))
    }

    /// Assert the editor's and painter's invariants (debug builds, tests, sim).
    fn check(&self) {
        if cfg!(debug_assertions) {
            self.editor.check();
            self.painter.check();
            self.chat.check();
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.out.is_empty() {
            self.term.write(&self.out)?;
            self.out.clear();
        }
        Ok(())
    }

    // ── waiting ──────────────────────────────────────────────────────────

    async fn wait(&mut self) -> io::Result<Wake> {
        poll_fn(|cx| self.poll_wake(cx)).await
    }

    fn poll_wake(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Wake>> {
        // First: this poll also starts the write, however busy the reply is.
        if let Some(job) = &mut self.saving
            && job.as_mut().poll(cx).is_ready()
        {
            self.saving = None;
            return Poll::Ready(Ok(Wake::Saved));
        }
        if let Poll::Ready(event) = self.chat.poll_event(cx) {
            return Poll::Ready(Ok(Wake::Turn(event)));
        }
        if let Poll::Ready(errors) = self.chat.poll_offers(cx) {
            return Poll::Ready(Ok(Wake::Offers(errors)));
        }
        if let Poll::Ready(changed) = self.mentions.poll_load(cx) {
            return Poll::Ready(Ok(Wake::Loaded(changed)));
        }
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
            Wake::Turn(event) => self.turn_event(event),
            Wake::Offers(errors) => {
                for e in errors {
                    self.say(&e, ERROR);
                }
                if std::mem::take(&mut self.list_models) {
                    self.print_models();
                }
                self.editor.refresh_suggestions();
                self.dirty = true;
            }
            Wake::Loaded(false) => {}
            Wake::Loaded(true) => {
                self.editor.refresh_suggestions();
                self.dirty = true;
            }
            Wake::Saved => {
                if std::mem::take(&mut self.save_again) {
                    self.save();
                }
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
            TermEvent::Resize(size) => self.resized(size.or_fallback()),
            TermEvent::Resumed => {
                self.painter.invalidate();
                self.dirty = true;
            }
            TermEvent::Closed => self.quit = Some(0),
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
                let cancel = self.chat.is_busy()
                    && (action == Action::Interrupt
                        || (action == Action::Dismiss
                            && self.editor.menu().is_none()
                            && self.editor.search().is_none()));
                if cancel {
                    self.stop_turn();
                    self.say("cancelled", DIM);
                    self.end_turn(CANCELLED);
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
        if matches!(action, Action::Insert(_) | Action::InsertText(_)) {
            self.chat.warm_up();
        }
        if action.uses_menu() {
            self.suggest();
        }
        let vertical = matches!(
            action,
            Action::MoveUp | Action::MoveDown | Action::PageUp | Action::PageDown
        );
        let outcome = if vertical {
            let owned: Vec<(std::ops::Range<usize>, String)> = self
                .editor
                .tokens()
                .iter()
                .map(|t| (t.range(), t.label().to_owned()))
                .collect();
            let tokens: Vec<paint::Token<'_>> = owned
                .iter()
                .map(|(r, l)| paint::Token {
                    range: r.clone(),
                    label: l,
                })
                .collect();
            let size = self.psize();
            let mut rows = PaintRows {
                painter: &mut self.painter,
                tokens: &tokens,
                size,
            };
            self.editor.apply_with(action, &mut rows)
        } else {
            self.editor.apply(action)
        };
        match outcome {
            Outcome::Nothing => {}
            Outcome::Bell => self.out.push(0x07),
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
            Outcome::Eof => self.quit = Some(0),
            Outcome::Suspend => self.suspend()?,
            Outcome::ClearScreen => self.clear_screen(),
            _ => self.dirty = true,
        }
        Ok(())
    }

    fn suspend(&mut self) -> io::Result<()> {
        if cfg!(windows) {
            // No job control: Ctrl+Z on an empty line ends input, as on a console.
            if self.editor.text().is_empty() {
                self.quit = Some(0);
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
        self.leave();
        self.out.extend_from_slice(b"\x1b[H\x1b[2J");
        self.painter.invalidate();
        self.dirty = true;
    }

    fn submit(&mut self, text: String) {
        if self.history_path.is_some() && !text.trim().is_empty() {
            self.save();
        }
        let line = text.trim();
        let exit = command::parse(line) == Some(Command::Exit);
        if self.chat.is_busy() && !line.is_empty() && !exit {
            // Nothing may land between the lines of the reply streaming
            // above: the input leaves the region (no final frame), the
            // prompt says it is queued, and it is echoed and run when the
            // reply ends.
            self.editor.new_line();
            self.queue.push_back(text);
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
            Some(cmd) => {
                let status = self.command(&cmd);
                self.painter.command_done(Some(status));
            }
            None => self.message(line),
        }
    }

    fn command(&mut self, cmd: &Command<'_>) -> i32 {
        match cmd {
            Command::Help => {
                for c in COMMANDS {
                    let name = format!("  {:<16}", c.usage());
                    self.painter.print_above(&[
                        Span::new(&name, Style::PLAIN.bold()),
                        Span::new(c.help, DIM),
                    ]);
                }
                self.say(
                    "  @path attaches a file \u{b7} Esc / Ctrl+C cancels a reply \u{b7} Ctrl+R searches history",
                    DIM,
                );
            }
            Command::Clear => {
                self.chat.clear();
                self.transcript = Transcript::default();
                self.clear_screen();
            }
            Command::Model(None) => {
                self.say(&format!("model: {}", self.chat.model()), DIM);
                self.chat.discover();
                if self.chat.offers().next().is_some() {
                    self.print_models();
                } else {
                    self.list_models = true;
                }
            }
            Command::Model(Some(name)) => {
                if !self.chat.select(name) {
                    self.say("no provider: set an API key first", ERROR);
                    return 1;
                }
                self.say(&format!("model: {}", self.chat.model()), DIM);
            }
            Command::Exit => self.quit = Some(0),
            Command::Unknown(w) => {
                self.say(&format!("unknown command /{w} (try /help)"), ERROR);
                return 1;
            }
        }
        0
    }

    fn print_models(&mut self) {
        for (id, name) in self.chat.offers() {
            let name = format!("  {name}");
            self.painter
                .print_above(&[Span::plain("  "), Span::plain(&id), Span::new(&name, DIM)]);
        }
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

    fn message(&mut self, text: &str) {
        self.transcript = Transcript::default();
        self.dirty = true;
        if !self.chat.start(text.trim()) {
            self.say(&self.chat.model(), ERROR);
            self.painter.command_done(Some(1));
        }
    }

    fn turn_event(&mut self, event: agent::Event) {
        use agent::{Event, Outcome};
        let status = match &event {
            Event::Done(Outcome::Finished) => Some(0),
            Event::Done(_) => Some(1),
            _ => None,
        };
        let title = |name: &str, input: &str| self.chat.title(name, input);
        self.transcript
            .event(event, title, &mut |line| self.painter.print_above(line));
        self.dirty = true;
        if let Some(status) = status {
            self.end_turn(status);
        }
    }

    /// Stop the reply; what there is of it is printed.
    fn stop_turn(&mut self) {
        self.chat.cancel();
        self.transcript
            .stop(&mut |line| self.painter.print_above(line));
        self.dirty = true;
    }

    /// The turn ended with this exit status.
    fn end_turn(&mut self, status: i32) {
        let usage = self.chat.usage();
        if usage != llm::Usage::default() {
            self.say(&tokens(usage), DIM);
        }
        self.transcript = Transcript::default();
        self.painter.command_done(Some(status));
        self.dirty = true;
        // Queued lines, in order, until one starts a reply (or exits).
        while !self.chat.is_busy()
            && self.quit.is_none()
            && let Some(next) = self.queue.pop_front()
        {
            self.echo_user(next.trim());
            self.run_line(next.trim());
        }
    }

    // ── history ──────────────────────────────────────────────────────────

    /// Persist the history in the background, one write at a time.
    fn save(&mut self) {
        let Some(path) = self.history_path.clone() else {
            return;
        };
        if self.saving.is_some() {
            self.save_again = true;
            return;
        }
        let fs = Arc::clone(&self.fs);
        let bytes = self.editor.history().to_bytes();
        self.saving = Some(Box::pin(async move {
            // Best effort: a read-only state directory must not end the session.
            let _ = fs.write_atomic(&path, &bytes).await;
        }));
    }

    async fn save_now(&mut self) {
        if let Some(path) = &self.history_path {
            let _ = self
                .fs
                .write_atomic(path, &self.editor.history().to_bytes())
                .await;
        }
    }

    // ── painting ─────────────────────────────────────────────────────────

    /// Put the cursor below the region, after laying it out for the
    /// current size (leaving climbs through the painted rows).
    fn leave(&mut self) {
        self.paint(Mode::Leave);
        self.painter.leave(&mut self.out);
    }

    /// Adopt a new terminal size (from an event or a query).
    fn resized(&mut self, size: os::Size) {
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
        let size = self.term.size().or_fallback();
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
        if command::names_model(text) {
            self.chat.discover();
        }
        let found = command::suggest(text, cursor, self.chat.offers())
            .or_else(|| self.mentions.suggest(text, cursor));
        let (start, items) = found.unwrap_or_default();
        self.editor.set_suggestions(key, start, items);
        self.dirty = true;
    }

    /// The hint under the input: styled pieces.
    fn footer(&self) -> Option<Vec<(String, Style)>> {
        if let Some(s) = self.editor.search() {
            let entry = s
                .hit()
                .and_then(|(i, _)| self.editor.history().get(i))
                .unwrap_or("");
            let entry = entry.split('\n').next().unwrap_or("");
            let label = if s.failed() {
                "failed search"
            } else {
                "search"
            };
            return Some(vec![
                (format!("({label}) '{}': ", s.query()), DIM),
                (entry.to_owned(), Style::PLAIN),
            ]);
        }
        let hint = || format!("\u{2026} {} (Esc to cancel)", self.transcript.status());
        self.chat.is_busy().then(|| vec![(hint(), DIM)])
    }

    fn frame(&mut self) {
        self.suggest();
        self.paint(Mode::Frame);
        self.dirty = false;
    }

    fn paint(&mut self, mode: Mode) {
        let finish = mode == Mode::Final;
        self.sync_size();
        let size = self.psize();
        let rows = usize::from(self.size.rows).max(1);
        self.editor
            .set_menu_rows(paint::MENU_ROWS.min(rows.saturating_sub(1)).max(1));
        let unchanged = self.editor.take_unchanged();
        let live = match mode {
            Mode::Frame => self.transcript.live(),
            _ => Span::default(),
        };
        let footer = if finish { None } else { self.footer() };
        let footer: Vec<Span<'_>> = footer
            .iter()
            .flatten()
            .map(|(t, s)| Span::new(t, *s))
            .collect();
        let placeholder = match self.queue.len() {
            0 => PLACEHOLDER.to_owned(),
            1 => "1 message queued".to_owned(),
            n => format!("{n} messages queued"),
        };
        let ed = &self.editor;
        let tokens: Vec<paint::Token<'_>> = ed
            .tokens()
            .iter()
            .map(|t| paint::Token {
                range: t.range(),
                label: t.label(),
            })
            .collect();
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
            prompt: PROMPT,
            text: ed.text(),
            cursor: ed.cursor(),
            tokens: &tokens,
            placeholder: &placeholder,
            menu,
            footer: &footer,
            live,
            unchanged: Some(paint::Unchanged {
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
