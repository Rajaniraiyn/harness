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
use paint::{Color, Line, Painter, Span, Style};

use crate::agent::{Agent, Next, Turn};
use crate::command::{self, COMMANDS, Command};
use crate::mention::Mentions;
use crate::transcript::Stream;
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

const DIM: Style = Style::PLAIN.dim();
const ERROR: Style = Style::PLAIN.fg(Color::Ansi(1));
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
    let Caps { term, fs, env, net } = caps;
    let mut s = Session::new(term, fs, &env, net, &config);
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

/// A reply in progress.
#[derive(Debug)]
struct Running {
    turn: Turn,
    reply: String,
}

/// What woke the loop.
enum Wake {
    Term(Vec<TermEvent>),
    Deadline,
    Turn(Next),
    Loaded(bool),
    Saved,
}

struct Session {
    term: Box<dyn Terminal>,
    fs: Arc<dyn os::Fs>,
    history_path: Option<PathBuf>,
    agent: Agent,
    editor: Editor,
    painter: Painter,
    decoder: vt::Decoder,
    deadline: Option<rt::Sleep>,
    mentions: Mentions,
    out: Vec<u8>,
    dirty: bool,
    size: os::Size,
    running: Option<Running>,
    queue: VecDeque<String>,
    stream: Stream,
    saving: Option<rt::JoinHandle<()>>,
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
    fn new(
        term: Box<dyn Terminal>,
        fs: Arc<dyn os::Fs>,
        env: &os::Env,
        net: net::Client,
        config: &Config,
    ) -> Self {
        let caps = paint::Caps::for_env(env.term.as_deref(), env.no_color.as_deref());
        let history_path = config
            .history_file
            .then(|| env.state_dir.as_ref().map(|d| d.join(HISTORY_FILE)))
            .flatten();
        let size = term.size().or_fallback();
        Self {
            term,
            mentions: Mentions::new(Arc::clone(&fs), env.cwd.clone()),
            fs,
            history_path,
            agent: Agent::new(config.agent.clone(), net),
            editor: Editor::new(),
            painter: Painter::new(caps),
            decoder: vt::Decoder::new(),
            deadline: None,
            out: Vec::new(),
            dirty: true,
            size,
            running: None,
            queue: VecDeque::new(),
            stream: Stream::default(),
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
        let banner = Line {
            spans: vec![Span::new(
                format!("harness \u{b7} {}", self.agent.model()),
                DIM,
            )],
        };
        self.print(&[banner]);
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
        if self.running.take().is_some() {
            self.stream = Stream::default();
        }
        self.paint(true);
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
        if let Some(r) = &mut self.running
            && let Poll::Ready(next) = r.turn.poll_next(cx)
        {
            return Poll::Ready(Ok(Wake::Turn(next)));
        }
        if let Poll::Ready(changed) = self.mentions.poll_load(cx) {
            return Poll::Ready(Ok(Wake::Loaded(changed)));
        }
        if let Some(job) = &mut self.saving
            && std::pin::Pin::new(job).poll(cx).is_ready()
        {
            self.saving = None;
            return Poll::Ready(Ok(Wake::Saved));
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
            Wake::Turn(Next::Text(t)) => self.reply_text(&t),
            Wake::Turn(Next::Done(r)) => self.end_turn(r.map_err(Some)),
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
                let cancel = self.running.is_some()
                    && (action == Action::Interrupt
                        || (action == Action::Dismiss
                            && self.editor.menu().is_none()
                            && self.editor.search().is_none()));
                if cancel {
                    self.end_turn(Err(None));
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
        if self.running.is_some() && !line.is_empty() && !exit {
            // Nothing may land between the lines of the reply streaming
            // above: the input leaves the region (no final frame), the
            // prompt says it is queued, and it is echoed and run when the
            // reply ends.
            self.editor.new_line();
            self.queue.push_back(text);
            self.dirty = true;
            return;
        }
        self.paint(true);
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
                let mut lines: Vec<Line> = COMMANDS
                    .iter()
                    .map(|c| {
                        let name = if c.args.is_empty() {
                            format!("  /{}", c.name)
                        } else {
                            format!("  /{} {}", c.name, c.args)
                        };
                        Line {
                            spans: vec![
                                Span::new(format!("{name:<16}"), Style::PLAIN.bold()),
                                Span::new(c.help, DIM),
                            ],
                        }
                    })
                    .collect();
                lines.push(Line::styled(
                    "  @path attaches a file \u{b7} Esc / Ctrl+C cancels a reply \u{b7} Ctrl+R searches history",
                    DIM,
                ));
                self.print(&lines);
                0
            }
            Command::Clear => {
                self.agent.clear();
                self.clear_screen();
                0
            }
            Command::Model(None) => {
                let m = format!("model: {}", self.agent.model());
                self.print(&[Line::styled(m, DIM)]);
                0
            }
            Command::Model(Some(name)) => {
                if self.agent.set_model(name) {
                    let m = format!("model: {name}");
                    self.print(&[Line::styled(m, DIM)]);
                    0
                } else {
                    self.print(&[Line::styled(
                        "the echo agent has no models (start with --endpoint)",
                        ERROR,
                    )]);
                    1
                }
            }
            Command::Exit => {
                self.quit = Some(0);
                0
            }
            Command::Unknown(w) => {
                let m = format!("unknown command /{w} (try /help)");
                self.print(&[Line::styled(m, ERROR)]);
                1
            }
        }
    }

    fn echo_user(&mut self, msg: &str) {
        let lines: Vec<Line> = msg
            .split('\n')
            .enumerate()
            .map(|(i, l)| Line {
                spans: vec![
                    Span::new(if i == 0 { PROMPT } else { "  " }, DIM),
                    Span::new(l, USER),
                ],
            })
            .collect();
        self.print(&lines);
    }

    // ── turns ────────────────────────────────────────────────────────────

    fn message(&mut self, text: &str) {
        let turn = self.agent.start(text.trim());
        self.running = Some(Running {
            turn,
            reply: String::new(),
        });
        self.stream = Stream::default();
        self.dirty = true;
    }

    /// Columns a streamed line may take (the footer's room); unknown size
    /// (0): no wrapping of our own, the terminal wraps.
    fn width(&self) -> usize {
        match self.size.cols {
            0 => usize::MAX,
            c => usize::from(c).saturating_sub(1).max(1),
        }
    }

    fn reply_text(&mut self, t: &str) {
        if let Some(r) = &mut self.running {
            r.reply.push_str(t);
        }
        let mut lines = Vec::new();
        self.stream.push(t, self.width(), Style::PLAIN, &mut lines);
        self.print(&lines);
        self.dirty = true;
    }

    /// The turn ended: `Ok` completed, `Err(Some)` failed, `Err(None)` cancelled.
    fn end_turn(&mut self, r: Result<(), Option<String>>) {
        let Some(run) = self.running.take() else {
            return;
        };
        let mut lines = Vec::new();
        self.stream.flush(Style::PLAIN, &mut lines);
        let ok = r.is_ok();
        let status = match r {
            Ok(()) => 0,
            Err(Some(e)) => {
                lines.push(Line::styled(format!("error: {e}"), ERROR));
                1
            }
            Err(None) => {
                lines.push(Line::styled("cancelled", DIM));
                CANCELLED
            }
        };
        self.agent.finish(run.reply, ok);
        self.print(&lines);
        self.painter.command_done(Some(status));
        self.dirty = true;
        // Queued lines, in order, until one starts a reply (or exits).
        while self.running.is_none()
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
        self.saving = Some(rt::spawn(async move {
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
        self.paint(false);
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

    fn print(&mut self, lines: &[Line]) {
        if !lines.is_empty() {
            self.sync_size();
            let size = self.psize();
            self.painter.print_above(lines, size, &mut self.out);
            self.dirty = true;
        }
    }

    /// Ask for suggestions if the text or cursor changed since last time.
    fn suggest(&mut self) {
        let Some(key) = self.editor.wants_suggestions() else {
            return;
        };
        let (text, cursor) = (self.editor.text(), self.editor.cursor());
        let found = command::suggest(text, cursor).or_else(|| self.mentions.suggest(text, cursor));
        let (start, items) = found.unwrap_or_default();
        self.editor.set_suggestions(key, start, items);
        self.dirty = true;
    }

    fn footer(&self) -> Option<Line> {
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
            return Some(Line {
                spans: vec![
                    Span::new(format!("({label}) '{}': ", s.query()), DIM),
                    Span::new(entry, Style::PLAIN),
                ],
            });
        }
        self.running.as_ref()?;
        Some(if self.stream.tail().is_empty() {
            Line::styled("\u{2026} (Esc to cancel)", DIM)
        } else {
            Line::plain(self.stream.tail())
        })
    }

    fn frame(&mut self) {
        self.suggest();
        self.paint(false);
        self.dirty = false;
    }

    /// A frame (or with `finish`, the final frame of a submitted line).
    fn paint(&mut self, finish: bool) {
        self.sync_size();
        let size = self.psize();
        let rows = usize::from(self.size.rows).max(1);
        self.editor
            .set_menu_rows(paint::MENU_ROWS.min(rows.saturating_sub(1)).max(1));
        let unchanged = self.editor.take_unchanged();
        let footer = if finish { None } else { self.footer() };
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
            footer: footer.as_ref(),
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
