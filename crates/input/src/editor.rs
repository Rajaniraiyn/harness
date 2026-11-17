//! Line editor: keys → [`Helper::action`] → buffer → painter → one write per frame.

use std::io::{self, BufRead, IsTerminal, Write};

use super::bind::{Action, default_action};
use super::buffer::LineBuf;
use super::keys::KeyEvent;
use super::paint::{Caps, DEFAULT_MAX_ROWS, Painter};
use super::platform::{Event, Term};

/// Extension points. Every method has a default; implement only what you need.
/// Static dispatch: [`Editor<H>`] owns the helper by value.
pub trait Helper {
    /// Map a key to an action. Delegate to [`default_action`] for unhandled keys.
    fn action(&mut self, key: &KeyEvent) -> Action {
        default_action(key)
    }

    /// Tab completion: `Some((start, text))` replaces `line[start..cursor]` with `text`.
    fn complete(&mut self, line: &str, cursor: usize) -> Option<(usize, String)> {
        let _ = (line, cursor);
        None
    }

    /// Append one painted row of input to `out`, optionally styled. `row` is already
    /// display-safe (no control characters, tabs expanded); add only zero-width
    /// SGR sequences — the cursor math assumes `row`'s width.
    fn highlight(&self, row: &str, out: &mut String) {
        out.push_str(row);
    }
}

impl Helper for () {}

/// Interactive line editor with history and terminal-host integration.
///
/// When stdin or stdout is not a terminal (or `TERM=dumb`, or a console without
/// VT support), `readline` reads a plain line with no raw mode and no escapes.
pub struct Editor<H = ()> {
    helper: H,
    history: Vec<String>,
    hist_idx: usize,
    draft: String,
    placeholder: Option<String>,
    max_rows: usize,
    status: i32,
    /// An OSC 133 `C` was sent; the next prompt closes it with `D`.
    executed: bool,
}

impl Default for Editor {
    fn default() -> Self {
        Self::new()
    }
}

impl Editor {
    pub fn new() -> Self {
        Self::with_helper(())
    }
}

impl<H: Helper> Editor<H> {
    pub fn with_helper(helper: H) -> Self {
        Self {
            helper,
            history: Vec::new(),
            hist_idx: 0,
            draft: String::new(),
            placeholder: None,
            max_rows: DEFAULT_MAX_ROWS,
            status: 0,
            executed: false,
        }
    }

    pub fn helper(&self) -> &H {
        &self.helper
    }

    pub fn helper_mut(&mut self) -> &mut H {
        &mut self.helper
    }

    /// Exit status of whatever ran for the last accepted line (OSC 133 `D`).
    pub fn set_status(&mut self, status: i32) {
        self.status = status;
    }

    /// Dim hint shown while the buffer is empty.
    pub fn set_placeholder(&mut self, text: impl Into<String>) {
        self.placeholder = Some(text.into());
    }

    /// Screen rows the editor may occupy (default 8, also capped by the terminal
    /// height). Taller input scrolls; `↑`/`↓` in the gutter mark hidden rows.
    pub fn set_max_height(&mut self, rows: usize) {
        self.max_rows = rows.max(1);
    }

    /// Read one line. `Ok(None)` at end of input; `Err(Interrupted)` on Ctrl+C.
    /// `prompt` may contain SGR/OSC escapes (counted as zero width).
    pub fn readline(&mut self, prompt: &str) -> io::Result<Option<String>> {
        if !interactive() {
            return cooked_line(prompt);
        }
        // Earlier `print!` output must land before the first frame.
        io::stdout().flush()?;
        let Some(mut term) = Term::enter()? else {
            return cooked_line(prompt);
        };
        let mut paint = Painter::new(
            prompt,
            self.placeholder.as_deref(),
            self.max_rows,
            Caps::from_env(),
            term.size(),
        );
        if std::mem::take(&mut self.executed) {
            paint.mark_finished(self.status);
        }
        let mut line = LineBuf::default();
        self.hist_idx = self.history.len();
        self.draft.clear();
        paint.render(&line, &self.helper, true);
        self.edit(&mut term, &mut paint, &mut line)
    }

    fn edit(
        &mut self,
        term: &mut Term,
        paint: &mut Painter,
        line: &mut LineBuf,
    ) -> io::Result<Option<String>> {
        use Repaint::{Cursor, Full, Nothing};

        loop {
            send(term, paint)?;
            let key = match term.read()? {
                Event::Key(key) => key,
                Event::Resize => {
                    paint.resize(line, term.size());
                    paint.render(line, &self.helper, true);
                    continue;
                }
                Event::Redraw => {
                    paint.render(line, &self.helper, true);
                    continue;
                }
                Event::Eof => {
                    paint.finish(line, &self.helper, "");
                    send(term, paint)?;
                    return Ok(None);
                }
            };
            let action = self.helper.action(&key);
            let key_is_eof = action == Action::Eof;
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
                    paint.finish(line, &self.helper, "");
                    paint.mark_executed();
                    send(term, paint)?;
                    self.executed = true;
                    let text = std::mem::take(&mut line.text);
                    if !text.is_empty() && self.history.last() != Some(&text) {
                        self.history.push(text.clone());
                    }
                    return Ok(Some(text));
                }
                Action::Interrupt => {
                    paint.finish(line, &self.helper, "^C");
                    send(term, paint)?;
                    self.status = 130;
                    return Err(io::ErrorKind::Interrupted.into());
                }
                // Ctrl+Z is job control on Unix, the console's EOF key on Windows.
                Action::Eof | Action::Suspend
                    if line.text.is_empty() && (key_is_eof || cfg!(windows)) =>
                {
                    paint.finish(line, &self.helper, "");
                    send(term, paint)?;
                    return Ok(None);
                }
                Action::Eof => edited(line.delete_right()),
                Action::Suspend if cfg!(unix) => {
                    paint.leave("");
                    send(term, paint)?;
                    term.suspend()?;
                    Full
                }
                Action::Suspend => Nothing,
                Action::ClearScreen => {
                    paint.clear_screen();
                    Full
                }
                Action::MoveLeft => {
                    line.move_left();
                    Cursor
                }
                Action::MoveRight => {
                    line.move_right();
                    Cursor
                }
                Action::MoveWordLeft => {
                    line.move_word_left();
                    Cursor
                }
                Action::MoveWordRight => {
                    line.move_word_right();
                    Cursor
                }
                Action::MoveLineStart => {
                    line.move_line_start();
                    Cursor
                }
                Action::MoveLineEnd => {
                    line.move_line_end();
                    Cursor
                }
                Action::MoveBufStart => {
                    line.move_buf_start();
                    Cursor
                }
                Action::MoveBufEnd => {
                    line.move_buf_end();
                    Cursor
                }
                Action::PageUp => {
                    line.move_rows(paint.page_rows(), true);
                    Cursor
                }
                Action::PageDown => {
                    line.move_rows(paint.page_rows(), false);
                    Cursor
                }
                Action::MoveUp if line.move_up() => Cursor,
                Action::MoveDown if line.move_down() => Cursor,
                Action::MoveUp | Action::HistoryPrev => self.history_step(line, true),
                Action::MoveDown | Action::HistoryNext => self.history_step(line, false),
                Action::DeleteLeft => edited(line.delete_left()),
                Action::DeleteRight => edited(line.delete_right()),
                Action::DeleteWordLeft => edited(line.delete_word_left()),
                Action::DeleteWordRight => edited(line.delete_word_right()),
                Action::DeleteToLineStart => edited(line.delete_to_line_start()),
                Action::DeleteToLineEnd => edited(line.delete_to_line_end()),
                Action::Complete => match self.helper.complete(&line.text, line.cursor) {
                    Some((start, text)) => {
                        line.replace_before_cursor(start, &text);
                        Full
                    }
                    None => {
                        paint.push("\x07");
                        Nothing
                    }
                },
                Action::Ignore => Nothing,
            };
            match repaint {
                Full => paint.render(line, &self.helper, true),
                Cursor => paint.render(line, &self.helper, false),
                Nothing => {}
            }
        }
    }

    fn history_step(&mut self, line: &mut LineBuf, up: bool) -> Repaint {
        if up {
            if self.hist_idx == 0 {
                return Repaint::Nothing;
            }
            if self.hist_idx == self.history.len() {
                self.draft.clone_from(&line.text);
            }
            self.hist_idx -= 1;
        } else {
            if self.hist_idx >= self.history.len() {
                return Repaint::Nothing;
            }
            self.hist_idx += 1;
        }
        let entry = self.history.get(self.hist_idx).unwrap_or(&self.draft);
        line.set(entry);
        Repaint::Full
    }
}

enum Repaint {
    Nothing,
    Cursor,
    Full,
}

fn edited(changed: bool) -> Repaint {
    if changed {
        Repaint::Full
    } else {
        Repaint::Nothing
    }
}

fn send(term: &mut Term, paint: &mut Painter) -> io::Result<()> {
    if !paint.frame().is_empty() {
        term.write(paint.frame())?;
        paint.clear_frame();
    }
    Ok(())
}

fn interactive() -> bool {
    io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && std::env::var_os("TERM").is_none_or(|t| t != "dumb")
}

/// Non-interactive path: plain buffered line read, no raw mode, no escapes.
fn cooked_line(prompt: &str) -> io::Result<Option<String>> {
    if !prompt.is_empty() {
        let mut out = io::stdout().lock();
        out.write_all(prompt.as_bytes())?;
        out.flush()?;
    }
    let mut buf = Vec::new();
    if io::stdin().lock().read_until(b'\n', &mut buf)? == 0 {
        return Ok(None);
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
    }
    Ok(Some(String::from_utf8(buf).unwrap_or_else(|e| {
        String::from_utf8_lossy(e.as_bytes()).into_owned()
    })))
}
