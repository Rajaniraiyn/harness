//! Line editor: keys → bindings → buffer → [`PaintSession`].

use std::io::{self, IsTerminal, Write};

use super::bind::{self, Action};
use super::buffer::{self, LineBuf};
use super::host::{HostFeatures, PromptMarks};
use super::keys;
use super::paint::{PaintMode, PaintSession, DEFAULT_MAX_HEIGHT};
use super::platform::RawMode;

/// Tab-completion hook.
pub trait Completer {
    fn complete(&self, line: &str, cursor: usize) -> Vec<String>;
}

/// Interactive editor (history + host integration). Draw state is per-`readline`.
pub struct Editor {
    history: Vec<String>,
    hist_idx: usize,
    draft: String,
    completer: Option<Box<dyn Completer>>,
    placeholder: Option<String>,
    /// Visible buffer rows before scrolling (`↑`/`↓` when clipped).
    max_height: usize,
    last_status: i32,
}

impl Default for Editor {
    fn default() -> Self {
        Self::new()
    }
}

impl Editor {
    pub fn new() -> Self {
        Self {
            history: Vec::new(),
            hist_idx: 0,
            draft: String::new(),
            completer: None,
            placeholder: None,
            max_height: DEFAULT_MAX_HEIGHT,
            last_status: 0,
        }
    }

    pub fn set_status(&mut self, status: i32) {
        self.last_status = status;
    }

    pub fn set_completer(&mut self, completer: impl Completer + 'static) {
        self.completer = Some(Box::new(completer));
    }

    pub fn set_placeholder(&mut self, text: impl Into<String>) {
        self.placeholder = Some(text.into());
    }

    /// Cap painted rows (1..=32). Overflow scrolls; `↑`/`↓` mark navigable content.
    pub fn set_max_height(&mut self, rows: usize) {
        self.max_height = rows;
    }

    pub fn readline(&mut self, prompt: &str) -> io::Result<Option<String>> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return super::canonical_line(prompt);
        }

        let _raw = RawMode::enter()?;
        let mut out = io::stdout().lock();
        let mut stdin = io::stdin().lock();
        let _host = HostFeatures::enter(&mut out)?;

        PromptMarks::finished(&mut out, self.last_status)?;

        let mut line = LineBuf::default();
        let mut paint =
            PaintSession::with_max_height(prompt, self.placeholder.as_deref(), self.max_height);
        self.hist_idx = self.history.len();
        self.draft.clear();
        paint.open(&mut out)?;

        loop {
            let Some(key) = keys::read_key(&mut stdin)? else {
                writeln!(out)?;
                out.flush()?;
                return Ok(None);
            };

            match bind::action_for(key) {
                Action::Accept => {
                    if line.take_shell_continuation() {
                        paint.paint(&mut out, &line, PaintMode::Restructure)?;
                        continue;
                    }
                    paint.dismiss(&mut out)?;
                    writeln!(out)?;
                    PromptMarks::executed(&mut out)?;
                    let text = std::mem::take(&mut line.text);
                    if !text.is_empty()
                        && self.history.last().map(String::as_str) != Some(text.as_str())
                    {
                        self.history.push(text.clone());
                    }
                    self.hist_idx = self.history.len();
                    return Ok(Some(text));
                }
                Action::Newline => {
                    line.insert('\n');
                    paint.paint(&mut out, &line, PaintMode::Restructure)?;
                }
                Action::Eof => {
                    if line.text.is_empty() {
                        writeln!(out)?;
                        out.flush()?;
                        return Ok(None);
                    }
                    if line.delete_right() {
                        paint.paint(&mut out, &line, PaintMode::Edit)?;
                    }
                }
                Action::Cancel => {
                    paint.dismiss(&mut out)?;
                    writeln!(out, "^C")?;
                    out.flush()?;
                    line.clear();
                    self.hist_idx = self.history.len();
                    self.draft.clear();
                    self.last_status = 130;
                    paint = PaintSession::with_max_height(
                        prompt,
                        self.placeholder.as_deref(),
                        self.max_height,
                    );
                    PromptMarks::finished(&mut out, self.last_status)?;
                    paint.open(&mut out)?;
                }
                Action::Insert(ch) => {
                    let at_end = line.cursor == line.text.len();
                    let single = buffer::is_single_line(&line.text);
                    line.insert(ch);
                    if at_end && single && ch != '\n' {
                        paint.echo_append(&mut out, ch)?;
                    } else {
                        paint.paint(&mut out, &line, PaintMode::Edit)?;
                    }
                }
                Action::Paste(text) => {
                    line.insert_str(&text);
                    paint.paint(&mut out, &line, PaintMode::Restructure)?;
                }
                Action::MoveLeft => move_then(&mut line, &mut paint, &mut out, LineBuf::move_left)?,
                Action::MoveRight => {
                    move_then(&mut line, &mut paint, &mut out, LineBuf::move_right)?
                }
                Action::MoveWordLeft => {
                    move_then(&mut line, &mut paint, &mut out, LineBuf::move_word_left)?
                }
                Action::MoveWordRight => {
                    move_then(&mut line, &mut paint, &mut out, LineBuf::move_word_right)?
                }
                Action::MoveLineStart => {
                    move_then(&mut line, &mut paint, &mut out, LineBuf::move_line_start)?
                }
                Action::MoveLineEnd => {
                    move_then(&mut line, &mut paint, &mut out, LineBuf::move_line_end)?
                }
                Action::MoveBufStart => {
                    move_then(&mut line, &mut paint, &mut out, LineBuf::move_buf_start)?
                }
                Action::MoveBufEnd => {
                    move_then(&mut line, &mut paint, &mut out, LineBuf::move_buf_end)?
                }
                Action::PageUp => {
                    let step = paint.max_height().saturating_sub(1).max(1) as i32;
                    line.move_rows(-step);
                    paint.follow_cursor(&mut out, &line)?;
                }
                Action::PageDown => {
                    let step = paint.max_height().saturating_sub(1).max(1) as i32;
                    line.move_rows(step);
                    paint.follow_cursor(&mut out, &line)?;
                }
                Action::MoveUp => {
                    if line.move_up() {
                        paint.follow_cursor(&mut out, &line)?;
                    } else {
                        self.history_step(&mut out, &mut paint, &mut line, -1)?;
                    }
                }
                Action::MoveDown => {
                    if line.move_down() {
                        paint.follow_cursor(&mut out, &line)?;
                    } else {
                        self.history_step(&mut out, &mut paint, &mut line, 1)?;
                    }
                }
                Action::DeleteLeft => {
                    delete_then(&mut line, &mut paint, &mut out, LineBuf::delete_left)?
                }
                Action::DeleteRight => {
                    delete_then(&mut line, &mut paint, &mut out, LineBuf::delete_right)?
                }
                Action::DeleteWordLeft => {
                    delete_then(&mut line, &mut paint, &mut out, LineBuf::delete_word_left)?
                }
                Action::DeleteWordRight => {
                    delete_then(&mut line, &mut paint, &mut out, LineBuf::delete_word_right)?
                }
                Action::DeleteToLineStart => delete_then(
                    &mut line,
                    &mut paint,
                    &mut out,
                    LineBuf::delete_to_line_start,
                )?,
                Action::DeleteToLineEnd => {
                    delete_then(&mut line, &mut paint, &mut out, LineBuf::delete_to_line_end)?
                }
                Action::HistoryPrev => self.history_step(&mut out, &mut paint, &mut line, -1)?,
                Action::HistoryNext => self.history_step(&mut out, &mut paint, &mut line, 1)?,
                Action::Complete => {
                    if let Some(comp) = self.completer.as_ref() {
                        let hits = comp.complete(&line.text, line.cursor);
                        if let Some(hit) = hits.first() {
                            line.set(hit.clone());
                            paint.paint(&mut out, &line, PaintMode::Restructure)?;
                            continue;
                        }
                    }
                    write!(out, "\x07")?;
                    out.flush()?;
                }
                Action::Ignore => {}
            }
        }
    }

    fn history_step(
        &mut self,
        out: &mut impl Write,
        paint: &mut PaintSession,
        line: &mut LineBuf,
        dir: i8,
    ) -> io::Result<()> {
        if dir < 0 {
            if self.hist_idx == 0 {
                return Ok(());
            }
            if self.hist_idx == self.history.len() {
                self.draft.clone_from(&line.text);
            }
            self.hist_idx -= 1;
        } else {
            if self.hist_idx >= self.history.len() {
                return Ok(());
            }
            self.hist_idx += 1;
        }
        if self.hist_idx == self.history.len() {
            line.set(self.draft.clone());
        } else {
            line.set(self.history[self.hist_idx].clone());
        }
        paint.paint(out, line, PaintMode::Restructure)
    }
}

fn move_then(
    line: &mut LineBuf,
    paint: &mut PaintSession,
    out: &mut impl Write,
    op: fn(&mut LineBuf),
) -> io::Result<()> {
    op(line);
    paint.follow_cursor(out, line)
}

fn delete_then(
    line: &mut LineBuf,
    paint: &mut PaintSession,
    out: &mut impl Write,
    op: fn(&mut LineBuf) -> bool,
) -> io::Result<()> {
    if op(line) {
        paint.paint(out, line, PaintMode::Edit)?;
    }
    Ok(())
}
