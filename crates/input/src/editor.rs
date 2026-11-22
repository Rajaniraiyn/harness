//! Line editor: keys → [`Helper::action`] → buffer → painter → one write per burst.

use std::ffi::OsStr;
use std::io::{self, BufRead, IsTerminal, Write};
use std::task::{Context, Poll};

use super::bind::{Action, default_action};
use super::buffer::{Dir, LineBuf};
use super::history::History;
use super::keys::KeyEvent;
use super::menu::Suggestion;
use super::paint::{Caps, Painter, Repaint};
use super::platform::{Event, Term};

/// Extension points. Every method has a default; implement only what you need.
/// Static dispatch: [`Editor<H>`] owns the helper by value.
pub trait Helper {
    /// Map a key to an action. Delegate to [`default_action`] for unhandled keys.
    fn action(&mut self, key: KeyEvent) -> Action {
        default_action(key)
    }

    /// Live suggestions shown under the prompt while typing (`@` mentions,
    /// commands, paths). `Some((start, candidates))`: accepting one replaces
    /// `line[start..cursor]` with its [`insert`](Suggestion::insert) text.
    /// `None` (or no candidates) hides the list.
    ///
    /// Called at most once per painted frame and only for the latest input, so
    /// keystrokes typed faster than the screen updates never run a query.
    fn suggest(
        &mut self,
        line: &str,
        cursor: usize,
    ) -> Option<(usize, impl Iterator<Item = Suggestion>)> {
        let _ = (line, cursor);
        None::<(usize, std::iter::Empty<Suggestion>)>
    }

    /// A suggestion was accepted into the line (e.g. to rank it higher next time).
    fn accepted(&mut self, suggestion: &Suggestion) {
        let _ = suggestion;
    }

    /// Suggestions may have changed with no edit (a background load
    /// landed). The editor polls this while it waits for keys: `Ready` makes
    /// it ask [`suggest`](Helper::suggest) again for the line as it is.
    /// Return `Pending` with `cx`'s waker registered to be woken; the
    /// default never wakes.
    fn poll_changed(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let _ = cx;
        Poll::Pending
    }
}

impl Helper for () {}

/// How `read_line` talks to the terminal, decided on first use.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "one per editor; input buffers kept inline"
)]
enum Tty {
    /// Not an interactive terminal (pipe, console without VT): plain lines,
    /// each read on the runtime's blocking lane. A `read_line` dropped
    /// before its line came leaves the read here for the next call.
    Cooked(Option<rt::JoinHandle<io::Result<Option<String>>>>),
    Interactive {
        term: Term,
        caps: Caps,
    },
}

impl Tty {
    fn detect() -> io::Result<Self> {
        // Pipes use cooked input whatever `TERM` says (CI and editors' shells
        // often export `TERM=dumb`).
        if !Editor::is_interactive() {
            return Ok(Self::Cooked(None));
        }
        let term_env = std::env::var_os("TERM");
        // A `TERM=dumb` terminal cannot drive the line editor; reject for now
        // (no cooked fallback on a terminal).
        if term_env.as_deref() == Some(OsStr::new("dumb")) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "TERM=dumb is not supported",
            ));
        }
        Ok(match Term::open()? {
            Some(term) => Self::Interactive {
                term,
                caps: Caps::for_term(term_env.as_deref()),
            },
            None => Self::Cooked(None),
        })
    }
}

/// Most events applied before a frame is painted: past it, the editor
/// paints and yields before taking more, so a host flooding input neither
/// holds the thread nor hides every frame. Typing bursts stay far below.
const MAX_BURST: usize = 256;

/// What an action leaves the editor doing.
enum Flow {
    Edit(Repaint),
    Done(Option<String>),
}

/// Interactive line editor with history and terminal-host integration.
///
/// When stdin or stdout is not a terminal (or a console without VT support),
/// `read_line` reads a plain line with no raw mode and no escapes. `TERM=dumb`
/// returns [`ErrorKind::Unsupported`](io::ErrorKind::Unsupported). Terminal
/// state is probed once, on the first `read_line`.
pub struct Editor<H = ()> {
    s: Session<H>,
    /// The line being edited. A `read_line` dropped before it finished (a
    /// `select!` that took another branch) leaves its draft here for the next.
    line: LineBuf,
    /// Kept across lines, also when a read is dropped: type-ahead, the console
    /// probe and the reactor registrations live in it.
    tty: Option<Tty>,
}

/// What lines are edited with, borrowed apart from the terminal and the line.
struct Session<H> {
    helper: H,
    history: History,
    /// An OSC 133 `C` was sent; the next prompt closes it with `D`.
    executed: bool,
    /// Exit status of the accepted line's command, from [`Editor::set_exit_status`].
    status: Option<i32>,
    paint: Painter,
    /// Buffer revision and cursor the suggestions were computed for.
    suggested: Option<(u64, usize)>,
    /// Esc hid the suggestions; they return with the next edit.
    dismissed: bool,
}

impl<H> std::fmt::Debug for Editor<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Editor")
            .field("history", &self.s.history.len())
            .field("tty", &self.tty)
            .finish_non_exhaustive()
    }
}

impl Default for Editor {
    fn default() -> Self {
        Self::new()
    }
}

impl Editor {
    /// An editor with the default key map and no suggestions.
    pub fn new() -> Self {
        Self::with_helper(())
    }

    /// Whether [`read_line`](Editor::read_line) edits interactively: stdin
    /// and stdout are both terminals. Otherwise it reads plain lines.
    pub fn is_interactive() -> bool {
        io::stdin().is_terminal() && io::stdout().is_terminal()
    }
}

impl<H: Helper> Editor<H> {
    /// An editor customized by `helper`.
    pub fn with_helper(helper: H) -> Self {
        Self {
            s: Session::new(helper),
            line: LineBuf::default(),
            tty: None,
        }
    }

    /// Report the exit status of the command the last accepted line ran. The
    /// next prompt passes it to the terminal (OSC 133 `D;status`), which marks
    /// that command as passed or failed; a command left unreported closes with
    /// a bare `D` (status unknown).
    pub fn set_exit_status(&mut self, status: i32) {
        if self.s.executed {
            self.s.status = Some(status);
        }
    }

    /// Dim hint shown while the buffer is empty.
    pub fn set_placeholder(&mut self, text: impl Into<String>) {
        self.s.paint.set_placeholder(Some(text.into()));
    }

    /// Read one line. `Ok(None)` at end of input; `Err(Interrupted)` on Ctrl+C.
    /// `prompt` may contain SGR/OSC escapes (counted as zero width).
    ///
    /// Waiting for keys is asynchronous: the OS reactor (epoll, kqueue/GCD,
    /// the Windows Thread Pool) wakes the task, so other tasks on the same
    /// runtime — a streaming reply, a timer — run while the user types.
    /// Without a terminal ([`Editor::is_interactive`]) the plain line is read
    /// on the runtime's blocking lane ([`rt::spawn_blocking`]), so the
    /// polling thread is not held either.
    ///
    /// # Errors
    ///
    /// I/O errors from the terminal, `ResourceBusy` while another editor is
    /// reading, and `Interrupted` when the line is abandoned with Ctrl+C.
    ///
    /// # Cancellation
    ///
    /// Dropping the future restores the terminal and keeps the half-typed
    /// line and any type-ahead: the next call goes on with them, painting
    /// afresh where the cursor is (what was drawn stays on screen). Without
    /// a terminal the read in progress carries over to the next call, which
    /// does not show the prompt again.
    pub async fn read_line(&mut self, prompt: &str) -> io::Result<Option<String>> {
        let tty = match &mut self.tty {
            Some(tty) => tty,
            None => self.tty.insert(Tty::detect()?),
        };
        let (term, caps) = match tty {
            Tty::Interactive { term, caps } => (term, *caps),
            Tty::Cooked(reading) => {
                if reading.is_none() {
                    show_prompt(prompt)?;
                }
                let job = reading.get_or_insert_with(|| rt::spawn_blocking(cooked_line));
                let line = job.await;
                *reading = None;
                return line;
            }
        };
        let read = self
            .s
            .read_line_on(term, caps, prompt, &mut self.line)
            .await;
        // Finished, either way: the next line starts empty.
        self.line = LineBuf::default();
        read
    }
}

impl<H: Helper> Session<H> {
    fn new(helper: H) -> Self {
        Self {
            helper,
            history: History::default(),
            executed: false,
            status: None,
            paint: Painter::new(),
            suggested: None,
            dismissed: false,
        }
    }

    async fn read_line_on(
        &mut self,
        term: &mut Term,
        caps: Caps,
        prompt: &str,
        line: &mut LineBuf,
    ) -> io::Result<Option<String>> {
        // Earlier `print!` output must land before the first frame.
        io::stdout().flush()?;
        let mut term = term.raw()?;
        self.paint.begin(prompt, caps, term.size());
        if std::mem::take(&mut self.executed) {
            self.paint.mark_finished(self.status.take());
        }
        self.history.rewind();
        self.suggested = None;
        self.dismissed = false;
        self.edit(&mut term, line).await
    }

    /// Event loop. Everything already queued (key repeat, fast typing, pastes)
    /// is applied before painting, so a burst costs one frame and one write;
    /// then the task waits for more input without blocking its thread.
    async fn edit(&mut self, term: &mut Term, line: &mut LineBuf) -> io::Result<Option<String>> {
        let mut pending = Repaint::Full;
        let mut burst = 0;
        loop {
            let next = if burst == MAX_BURST {
                None
            } else {
                term.try_read()?
            };
            let Some(event) = next else {
                let mut repaint = std::mem::replace(&mut pending, Repaint::Nothing);
                if self.suggest(line) {
                    repaint = Repaint::Full;
                }
                self.paint.render(line, repaint);
                send(term, &mut self.paint)?;
                if std::mem::take(&mut burst) == MAX_BURST {
                    // More may be queued: other tasks of this thread go first.
                    yield_now().await;
                } else {
                    self.wait_input(term).await?;
                }
                continue;
            };
            burst += 1;
            let key = match event {
                Event::Key(key) => key,
                Event::Resize => {
                    // Reflow is derived from what is on screen: show it first,
                    // with the list as the keys before it left the line (its
                    // replaced range may have moved).
                    let mut repaint = std::mem::replace(&mut pending, Repaint::Full);
                    if self.suggest(line) {
                        repaint = Repaint::Full;
                    }
                    self.paint.render(line, repaint);
                    send(term, &mut self.paint)?;
                    self.paint.resize(line, term.size());
                    continue;
                }
                #[cfg(unix)]
                Event::Redraw => {
                    pending = Repaint::Full;
                    continue;
                }
                #[cfg(unix)]
                Event::Eof => {
                    self.paint.finish(line, "");
                    // After a hangup the final frame cannot be written (EIO):
                    // still end of input, not an error.
                    let _ = send(term, &mut self.paint);
                    return Ok(None);
                }
            };
            let action = self.helper.action(key);
            match self.act(action, term, line)? {
                Flow::Edit(repaint) => pending = pending.max(repaint),
                Flow::Done(text) => return Ok(text),
            }
        }
    }

    fn act(&mut self, action: Action, term: &mut Term, line: &mut LineBuf) -> io::Result<Flow> {
        use Repaint::{Cursor, Full, Nothing};

        if let Some(repaint) = self.menu_action(&action, line) {
            return Ok(Flow::Edit(repaint));
        }
        let is_eof = action == Action::Eof;
        let repaint = match action {
            Action::Insert(c) => {
                line.insert(c);
                Full
            }
            Action::InsertText(s) => {
                line.insert_str(&s);
                Full
            }
            Action::Newline => {
                line.insert('\n');
                Full
            }
            Action::Accept if line.take_shell_continuation() => Full,
            Action::Accept => {
                self.paint.finish(line, "");
                self.paint.mark_executed();
                send(term, &mut self.paint)?;
                self.executed = true;
                self.status = None;
                let text = line.take();
                self.history.push(&text);
                return Ok(Flow::Done(Some(text)));
            }
            Action::Interrupt => {
                self.paint.finish(line, "^C");
                send(term, &mut self.paint)?;
                return Err(io::ErrorKind::Interrupted.into());
            }
            // Ctrl+Z is job control on Unix, the console's EOF key on Windows.
            Action::Eof | Action::Suspend
                if line.text().is_empty() && (is_eof || cfg!(windows)) =>
            {
                self.paint.finish(line, "");
                send(term, &mut self.paint)?;
                return Ok(Flow::Done(None));
            }
            Action::Eof | Action::DeleteRight => edited(line, LineBuf::delete_right),
            #[cfg(unix)]
            Action::Suspend => self.suspend(term, line)?,
            Action::ClearScreen => {
                self.paint.clear_screen();
                Full
            }
            Action::MoveLeft => moved(line, LineBuf::move_left),
            Action::MoveRight => moved(line, LineBuf::move_right),
            Action::MoveWordLeft => moved(line, LineBuf::move_word_left),
            Action::MoveWordRight => moved(line, LineBuf::move_word_right),
            Action::MoveLineStart => moved(line, LineBuf::move_line_start),
            Action::MoveLineEnd => moved(line, LineBuf::move_line_end),
            Action::MoveBufStart => moved(line, LineBuf::move_buf_start),
            Action::MoveBufEnd => moved(line, LineBuf::move_buf_end),
            Action::PageUp => self.page(line, Dir::Up),
            Action::PageDown => self.page(line, Dir::Down),
            // Screen rows (soft wrap included); past the first / last one, history.
            Action::MoveUp if self.paint.move_rows(line, 1, Dir::Up) => Cursor,
            Action::MoveDown if self.paint.move_rows(line, 1, Dir::Down) => Cursor,
            Action::MoveUp | Action::HistoryPrev => self.history_step(line, Dir::Up),
            Action::MoveDown | Action::HistoryNext => self.history_step(line, Dir::Down),
            Action::DeleteLeft => edited(line, LineBuf::delete_left),
            Action::DeleteWordLeft => edited(line, LineBuf::delete_word_left),
            Action::DeleteWordRight => edited(line, LineBuf::delete_word_right),
            Action::DeleteToLineStart => edited(line, LineBuf::delete_to_line_start),
            Action::DeleteToLineEnd => edited(line, LineBuf::delete_to_line_end),
            // With no suggestions showing there is nothing to complete.
            Action::Complete => {
                self.paint.push("\x07");
                Nothing
            }
            // With no suggestions showing there is nothing to dismiss or step.
            Action::Dismiss | Action::CompletePrev => Nothing,
            #[cfg(unix)]
            Action::Ignore => Nothing,
            // No job control on Windows; on an empty buffer Ctrl+Z ended input above.
            #[cfg(windows)]
            Action::Ignore | Action::Suspend => Nothing,
        };
        Ok(Flow::Edit(repaint))
    }

    /// Ctrl+Z on a non-empty buffer: stop the job, repaint on resume.
    #[cfg(unix)]
    fn suspend(&mut self, term: &mut Term, line: &mut LineBuf) -> io::Result<Repaint> {
        self.paint.render(line, Repaint::Full);
        self.paint.leave("");
        send(term, &mut self.paint)?;
        term.suspend()?;
        Ok(Repaint::Full)
    }

    /// One page of screen rows; no history at the ends.
    fn page(&mut self, line: &mut LineBuf, dir: Dir) -> Repaint {
        let n = self.paint.page_rows();
        self.paint.move_rows(line, n, dir);
        Repaint::Cursor
    }

    /// Wait for input, for the deadline of an unfinished key (a lone `Esc`,
    /// a split sequence), or for the helper's suggestions to change,
    /// whichever comes first: on the runtime's reactor and timers, never
    /// blocking the thread.
    async fn wait_input(&mut self, term: &mut Term) -> io::Result<()> {
        let deadline = term.deadline();
        let input = std::future::poll_fn(|cx| {
            if self.poll_helper(cx).is_ready() {
                return Poll::Ready(Ok(()));
            }
            term.poll_input(cx)
        });
        let Some(at) = deadline else {
            return input.await;
        };
        let left = at.saturating_duration_since(std::time::Instant::now());
        if let Ok(r) = rt::timeout(left, input).await {
            r
        } else {
            term.expire(std::time::Instant::now());
            Ok(())
        }
    }

    /// [`Helper::poll_changed`]; when ready, the next frame asks for
    /// suggestions again.
    fn poll_helper(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let changed = self.helper.poll_changed(cx);
        if changed.is_ready() {
            self.suggested = None;
        }
        changed
    }

    /// Bring the suggestion list up to date with the buffer; `true` when what
    /// is shown changed. Asks the helper only when the text or cursor moved,
    /// or it reported a change.
    fn suggest(&mut self, line: &LineBuf) -> bool {
        let at = (line.rev(), line.cursor);
        if self.suggested == Some(at) {
            return false;
        }
        // An edit brings dismissed suggestions back; the helper's own change
        // does not.
        if self.suggested.is_some_and(|(rev, _)| rev != at.0) {
            self.dismissed = false;
        }
        self.suggested = Some(at);
        let menu = &mut self.paint.menu;
        let was_open = menu.is_open();
        menu.close();
        // Right after a token the mention is complete: nothing to suggest.
        let text = line.text();
        if !self.dismissed
            && !line.token_ends_at(line.cursor)
            && let Some((start, items)) = self.helper.suggest(text, line.cursor)
            // What accepting replaces must start where an edit can: never
            // inside a cluster or a token.
            && start <= line.cursor
            && line.is_edit_point(start)
        {
            menu.start = start;
            menu.items.extend(items);
        }
        was_open || menu.is_open()
    }

    /// Keys that act on a showing suggestion list: ↑/↓ and Shift+Tab move,
    /// Tab descends into a folder (or attaches a file), Enter attaches the
    /// selection (file or folder) as a token, Esc hides. `None` passes the
    /// action on.
    fn menu_action(&mut self, action: &Action, line: &mut LineBuf) -> Option<Repaint> {
        use Action::{
            Accept, Complete, CompletePrev, Dismiss, HistoryNext, HistoryPrev, MoveDown, MoveUp,
        };
        if !matches!(
            action,
            MoveUp
                | MoveDown
                | HistoryPrev
                | HistoryNext
                | Complete
                | CompletePrev
                | Accept
                | Dismiss
        ) {
            return None;
        }
        // Keys earlier in this burst may have changed what is suggested.
        self.suggest(line);
        let menu = &mut self.paint.menu;
        if !menu.is_open() {
            return None;
        }
        match action {
            MoveUp | HistoryPrev | CompletePrev => menu.step(Dir::Up),
            MoveDown | HistoryNext => menu.step(Dir::Down),
            Dismiss => {
                menu.close();
                self.dismissed = true;
            }
            Complete | Accept => {
                let start = menu.start;
                let pick = menu.take_selected();
                let folder = pick.insert.trim_end().ends_with('/');
                // Tab into a folder keeps the `@` query open; Enter attaches it.
                let descend = matches!(action, Complete) && folder;
                // An attached folder ends in a space, like an attached file.
                let insert = if folder && !descend {
                    format!("{} ", pick.insert.trim_end())
                } else {
                    pick.insert.clone()
                };
                line.replace_before_cursor(start, &insert);
                if !descend && let Some(label) = &pick.token {
                    let end = start + insert.trim_end().len();
                    line.add_token(start..end, label.clone());
                }
                self.helper.accepted(&pick);
            }
            // Other variants are rejected by the `matches!` above.
            _ => {}
        }
        Some(Repaint::Full)
    }

    fn history_step(&mut self, line: &mut LineBuf, dir: Dir) -> Repaint {
        match self.history.step(dir, line.text()) {
            Some(entry) => {
                line.set(entry);
                Repaint::Full
            }
            None => Repaint::Nothing,
        }
    }
}

fn moved(line: &mut LineBuf, motion: fn(&mut LineBuf)) -> Repaint {
    motion(line);
    Repaint::Cursor
}

fn edited(line: &mut LineBuf, edit: fn(&mut LineBuf) -> bool) -> Repaint {
    if edit(line) {
        Repaint::Full
    } else {
        Repaint::Nothing
    }
}

/// Pending once, waking itself: the executor runs its other ready tasks
/// before this one goes on.
async fn yield_now() {
    let mut yielded = false;
    std::future::poll_fn(|cx| {
        if std::mem::replace(&mut yielded, true) {
            Poll::Ready(())
        } else {
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await;
}

fn send(term: &mut Term, paint: &mut Painter) -> io::Result<()> {
    if !paint.frame().is_empty() {
        term.write(paint.frame())?;
        paint.clear_frame();
    }
    Ok(())
}

/// Non-interactive path: the prompt as is, before its line is read.
fn show_prompt(prompt: &str) -> io::Result<()> {
    if !prompt.is_empty() {
        let mut out = io::stdout().lock();
        out.write_all(prompt.as_bytes())?;
        out.flush()?;
    }
    Ok(())
}

/// Non-interactive path: plain buffered line read, no raw mode, no escapes.
/// Blocks until a whole line (or the end of input) is there.
fn cooked_line() -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    if io::stdin().lock().read_until(b'\n', &mut buf)? == 0 {
        return Ok(None);
    }
    let ending = match buf[..] {
        [.., b'\r', b'\n'] => 2,
        [.., b'\n'] => 1,
        _ => 0,
    };
    buf.truncate(buf.len() - ending);
    Ok(Some(String::from_utf8(buf).unwrap_or_else(|e| {
        String::from_utf8_lossy(e.as_bytes()).into_owned()
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Suggests from a fixed tree for an `@` word before the cursor; files
    /// become `@name` tokens.
    #[derive(Default)]
    struct Files {
        accepted: Vec<String>,
    }

    impl Helper for Files {
        fn suggest(
            &mut self,
            line: &str,
            cursor: usize,
        ) -> Option<(usize, impl Iterator<Item = Suggestion>)> {
            let word = line[..cursor].rsplit(' ').next()?;
            let query = word.strip_prefix('@')?;
            let hits = ["src/", "src/lib.rs", "src/main.rs", "README.md"]
                .into_iter()
                .filter(move |p| p.starts_with(query) && *p != query)
                .map(|p| {
                    let leaf = p.trim_end_matches('/').rsplit('/').next().unwrap_or(p);
                    let name = if p.ends_with('/') {
                        format!("{leaf}/")
                    } else {
                        leaf.to_owned()
                    };
                    let insert = if p.ends_with('/') {
                        format!("@{p}")
                    } else {
                        format!("@{p} ")
                    };
                    Suggestion::new(insert)
                        .label(name.clone())
                        .token(format!("@{name}"))
                });
            Some((cursor - word.len(), hits))
        }

        fn accepted(&mut self, s: &Suggestion) {
            self.accepted.push(s.insert.clone());
        }
    }

    fn shown(ed: &Session<Files>) -> Vec<&str> {
        ed.paint
            .menu
            .items
            .iter()
            .map(|s| s.label.as_str())
            .collect()
    }

    #[test]
    fn mention_suggest_cycle_accept_and_reopen() {
        let mut ed = Session::new(Files::default());
        let mut line = LineBuf::default();
        line.insert_str("see @");
        assert!(ed.suggest(&line), "opens on `@`");
        assert_eq!(shown(&ed).len(), 4);
        assert!(!ed.suggest(&line), "same input: no new query");

        line.insert_str("s");
        ed.suggest(&line);
        assert_eq!(shown(&ed), ["src/", "lib.rs", "main.rs"]);
        // Tab into a folder: no token yet, keep suggesting inside it.
        assert!(ed.menu_action(&Action::Complete, &mut line).is_some());
        assert_eq!(line.text(), "see @src/");
        assert_eq!(line.tokens_in(0..line.text().len()), []);
        ed.suggest(&line);
        assert_eq!(shown(&ed), ["lib.rs", "main.rs"]);
        // Cycle and accept a file with Enter: a token plus a space.
        ed.menu_action(&Action::MoveDown, &mut line);
        ed.menu_action(&Action::Accept, &mut line);
        assert_eq!(line.text(), "see @src/main.rs ");
        assert_eq!(line.tokens_in(0..line.text().len()).len(), 1);
        assert_eq!(ed.helper.accepted, ["@src/", "@src/main.rs "]);
        ed.suggest(&line);
        assert!(!ed.paint.menu.is_open(), "closed after the space");
        // Backspace: the space, then the token turns back into text and its
        // suggestions return.
        assert!(line.delete_left());
        ed.suggest(&line);
        assert!(!ed.paint.menu.is_open(), "a whole token is not a query");
        assert!(line.delete_left());
        assert_eq!(line.text(), "see @src/main.rs", "text kept");
        assert_eq!(line.tokens_in(0..line.text().len()).len(), 0);
        ed.suggest(&line);
        assert!(line.delete_left());
        ed.suggest(&line);
        assert_eq!(
            shown(&ed),
            ["main.rs"],
            "editing the mention suggests again"
        );

        // Enter on a folder attaches it as a token (Tab would have descended).
        let mut line = LineBuf::default();
        line.insert_str("@s");
        ed.suggest(&line);
        ed.menu_action(&Action::Accept, &mut line);
        assert_eq!(line.text(), "@src/ ");
        assert_eq!(
            line.tokens_in(0..line.text().len())
                .iter()
                .map(|t| t.label.as_str())
                .collect::<Vec<_>>(),
            ["@src/"]
        );
    }

    /// Suggests nothing until its listing "loads", then wakes the editor.
    #[derive(Default)]
    struct Loading {
        loaded: bool,
        landed: bool,
    }

    impl Helper for Loading {
        fn suggest(
            &mut self,
            line: &str,
            cursor: usize,
        ) -> Option<(usize, impl Iterator<Item = Suggestion>)> {
            let hits = self.loaded.then(|| Suggestion::new("@a.rs "));
            line[..cursor]
                .ends_with('@')
                .then(|| (cursor - 1, hits.into_iter()))
        }

        fn poll_changed(&mut self, _: &mut Context<'_>) -> Poll<()> {
            if std::mem::take(&mut self.landed) {
                self.loaded = true;
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }
    }

    #[test]
    fn a_change_from_the_helper_suggests_again_without_an_edit() {
        let mut ed = Session::new(Loading::default());
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let mut line = LineBuf::default();
        line.insert_str("see @");
        assert!(!ed.suggest(&line), "nothing loaded yet");
        assert!(ed.poll_helper(&mut cx).is_pending());
        assert!(!ed.suggest(&line), "no change, no new query");
        ed.helper.landed = true;
        assert!(ed.poll_helper(&mut cx).is_ready(), "the load landed");
        assert!(ed.suggest(&line), "asked again: the list opens");
        assert_eq!(ed.paint.menu.items.len(), 1);
        // A change after Esc keeps the list hidden until the next edit.
        ed.menu_action(&Action::Dismiss, &mut line);
        ed.helper.landed = true;
        assert!(ed.poll_helper(&mut cx).is_ready());
        ed.suggest(&line);
        assert!(!ed.paint.menu.is_open(), "still dismissed");
    }

    /// Run by [`plain_lines_leave_the_thread_free`] with stdin and stdout
    /// piped: a read with no line yet times out (its thread runs timers), and
    /// the next call gets the line the dropped read was waiting for.
    #[test]
    #[ignore = "run by plain_lines_leave_the_thread_free"]
    fn plain_lines_child() {
        let mut ed = Editor::new();
        let lines = rt::run(async {
            let early =
                rt::timeout(std::time::Duration::from_millis(100), ed.read_line("> ")).await;
            assert!(
                early.is_err(),
                "a line came before it was written: {early:?}"
            );
            println!("waiting");
            (ed.read_line("> ").await, ed.read_line("> ").await)
        });
        let (first, end) = lines;
        assert_eq!(first.expect("read"), Some("hello".to_owned()));
        assert_eq!(end.expect("read"), None, "end of input");
        println!("ok");
    }

    #[test]
    #[cfg_attr(miri, ignore = "spawns a process")]
    fn plain_lines_leave_the_thread_free() {
        use std::io::Read;
        use std::process::{Command, Stdio};
        let mut child = Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "editor::tests::plain_lines_child",
                "--ignored",
                "--nocapture",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn");
        let mut out = child.stdout.take().expect("stdout");
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut seen = Vec::new();
            let mut buf = [0; 256];
            while let Ok(n @ 1..) = out.read(&mut buf) {
                seen.extend_from_slice(&buf[..n]);
                if seen.windows(7).any(|w| w == b"waiting") {
                    let _ = tx.send(());
                }
            }
            String::from_utf8_lossy(&seen).into_owned()
        });
        // The line goes in once the first read timed out, or after a while
        // anyway (a read that holds its thread never times out).
        let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
        let mut stdin = child.stdin.take().expect("stdin");
        stdin.write_all(b"hello\n").expect("write");
        drop(stdin);
        let seen = reader.join().expect("reader");
        assert!(child.wait().expect("wait").success(), "{seen}");
        assert!(seen.contains("ok"), "{seen}");
        assert_eq!(seen.matches("> ").count(), 2, "one prompt per line: {seen}");
    }

    /// Offers a completion replacing from a fixed offset.
    struct From(usize);

    impl Helper for From {
        fn suggest(
            &mut self,
            _: &str,
            _: usize,
        ) -> Option<(usize, impl Iterator<Item = Suggestion>)> {
            Some((self.0, std::iter::once(Suggestion::new("x"))))
        }
    }

    #[test]
    fn a_completion_never_starts_inside_a_token_or_cluster() {
        let mut line = LineBuf::default();
        line.insert_str("a @x/y.rs e\u{301}");
        line.add_token(2..9, "@y.rs".into());
        for (start, opens) in [(2, true), (4, false), (11, false), (10, true)] {
            let mut ed = Session::new(From(start));
            ed.suggest(&line);
            assert_eq!(ed.paint.menu.is_open(), opens, "from {start}");
        }
    }

    #[test]
    fn esc_hides_until_the_next_edit() {
        let mut ed = Session::new(Files::default());
        let mut line = LineBuf::default();
        line.insert_str("@");
        ed.suggest(&line);
        ed.menu_action(&Action::Dismiss, &mut line);
        assert!(!ed.paint.menu.is_open());
        line.move_left();
        line.move_right();
        ed.suggest(&line);
        assert!(!ed.paint.menu.is_open(), "cursor motion keeps it hidden");
        line.insert_str("R");
        ed.suggest(&line);
        assert_eq!(shown(&ed), ["README.md"]);
        // Without suggestions, menu keys fall through to their usual meaning.
        let mut line = LineBuf::default();
        line.insert_str("plain");
        assert!(ed.menu_action(&Action::Accept, &mut line).is_none());
    }
}
