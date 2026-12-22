//! A small REPL built straight from the pure crates (`vt` → `edit` →
//! `paint`, `find` mentions, `net` streaming) over the same capabilities
//! the app gets. It is the world's self-test and a localizing suite: when a
//! seed fails here, the bug is in the world or a pure crate, not in `app`.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Poll, Waker};
use std::time::Duration;

use edit::{Action, Editor, Outcome, Suggestion};
use net::{Client, Request};
use os::{Fs, Modes, TermEvent, Terminal};
use paint::{Line, Painter};
use vt::{Input, KeyCode, KeyEvent, Mods};

use crate::json::{self, Value};

/// What the mini REPL runs with.
pub struct MiniCaps {
    /// The terminal.
    pub term: Box<dyn Terminal>,
    /// Files.
    pub fs: Arc<dyn Fs>,
    /// Working directory.
    pub cwd: PathBuf,
    /// HTTP.
    pub net: Client,
}

impl std::fmt::Debug for MiniCaps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MiniCaps")
            .field("cwd", &self.cwd)
            .finish_non_exhaustive()
    }
}

/// Where replies come from.
#[derive(Clone, Debug)]
pub struct MiniConfig {
    /// Chat completions URL.
    pub url: String,
    /// Model name.
    pub model: String,
}

enum Msg {
    Delta(String),
    Done(Result<(), String>),
}

type Queue = (VecDeque<(u64, Msg)>, Option<Waker>);

#[derive(Default)]
struct Inbox {
    q: Mutex<Queue>,
}

impl Inbox {
    fn push(&self, id: u64, m: Msg) {
        let w = {
            let mut g = self.q.lock().unwrap_or_else(PoisonError::into_inner);
            g.0.push_back((id, m));
            g.1.take()
        };
        if let Some(w) = w {
            w.wake();
        }
    }
}

const COMMANDS: &[&str] = &["/help", "/clear", "/model", "/exit"];

/// The request body for one message.
fn chat_body(model: &str, text: &str) -> String {
    format!(
        r#"{{"model":{},"stream":true,"messages":[{{"role":"user","content":{}}}]}}"#,
        json::quote(model, None),
        json::quote(text, None)
    )
}

/// One streamed turn: deltas into the inbox, then `Done`.
async fn turn(
    client: Client,
    url: String,
    model: String,
    text: String,
    inbox: Arc<Inbox>,
    id: u64,
) {
    let res = stream(&client, &url, &model, &text, &inbox, id).await;
    inbox.push(id, Msg::Done(res));
}

async fn stream(
    client: &Client,
    url: &str,
    model: &str,
    text: &str,
    inbox: &Inbox,
    id: u64,
) -> Result<(), String> {
    let req = Request::post(url)
        .header("content-type", "application/json")
        .map_err(|e| e.to_string())?
        .body(chat_body(model, text));
    let resp = client.send(req).await.map_err(|e| e.to_string())?;
    if resp.status.as_u16() != 200 {
        let status = resp.status.as_u16();
        let body = resp.bytes().await.map_err(|e| e.to_string())?;
        let msg = json::parse(&body)
            .ok()
            .and_then(|v| v.get("error")?.get("message")?.as_str().map(str::to_owned))
            .unwrap_or_else(|| String::from_utf8_lossy(&body).into_owned());
        return Err(format!("HTTP {status}: {msg}"));
    }
    let mut events = resp.events();
    while let Some(ev) = events.next_frame().await {
        let ev = ev.map_err(|e| e.to_string())?;
        let data = ev.data_str().map_err(|e| e.to_string())?;
        if data == "[DONE]" {
            return Ok(());
        }
        let v = json::parse(data.as_bytes()).map_err(|e| format!("bad event: {e}"))?;
        if let Some(c) = v
            .get("choices")
            .and_then(Value::as_arr)
            .and_then(|c| c.first())
            .and_then(|c| c.get("delta"))
            .and_then(|d| d.get("content"))
            .and_then(Value::as_str)
            && !c.is_empty()
        {
            inbox.push(id, Msg::Delta(c.to_owned()));
        }
    }
    Err("stream ended without [DONE]".into())
}

async fn load_files(fs: Arc<dyn Fs>, cwd: PathBuf) -> Option<find::Files> {
    let mut d = find::Discover::new(&cwd);
    let mut answer = find::Answer::Start;
    let repo = loop {
        answer = match d.step(answer) {
            find::Step::Stat(p) => find::Answer::Stat(match fs.metadata(&p).await {
                Ok(m) if m.is_dir => Some(find::Kind::Dir),
                Ok(_) => Some(find::Kind::File),
                Err(_) => None,
            }),
            find::Step::Read(p) => find::Answer::Read(fs.read(&p).await.ok()),
            find::Step::Done(repo) => break repo?,
            _ => return None,
        };
    };
    let bytes = fs.read(&repo.index).await.ok()?;
    find::Files::parse(&bytes, repo.hash, &repo.prefix).ok()
}

struct Repl {
    term: Box<dyn Terminal>,
    size: os::Size,
    painter: Painter,
    ed: Editor,
    files: Arc<Mutex<Option<find::Files>>>,
    out: Vec<u8>,
    model: String,
    url: String,
    net: Client,
    inbox: Arc<Inbox>,
    turn: Option<(u64, rt::JoinHandle<()>, String)>,
    next_turn: u64,
    exit: bool,
}

fn psize(s: os::Size) -> paint::Size {
    paint::Size::new(s.cols.max(1), s.rows.max(1))
}

impl Repl {
    fn view_frame(&mut self, finish: bool) {
        let tokens: Vec<paint::Token<'_>> = self
            .ed
            .tokens()
            .iter()
            .map(|t| paint::Token {
                range: t.range(),
                label: t.label(),
            })
            .collect();
        let items: Vec<paint::Item<'_>> = self.ed.menu().map_or_else(Vec::new, |m| {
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
        let menu = self.ed.menu().map(|m| paint::Menu {
            items: &items,
            selected: m.selected(),
            top: m.top(),
            start: m.start(),
        });
        let view = paint::View {
            prompt: "> ",
            text: self.ed.text(),
            cursor: self.ed.cursor(),
            tokens: &tokens,
            placeholder: "message",
            menu,
            footer: None,
            unchanged: None,
        };
        let size = psize(self.size);
        if finish {
            self.painter.finish(&view, size, &mut self.out);
        } else {
            self.painter.frame(&view, size, &mut self.out);
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.out.is_empty() {
            let out = std::mem::take(&mut self.out);
            self.term.write(&out)?;
        }
        Ok(())
    }

    fn print(&mut self, text: &str) {
        let lines: Vec<Line> = text.split('\n').map(Line::plain).collect();
        self.painter
            .print_above(&lines, psize(self.size), &mut self.out);
    }

    fn suggest(&mut self) {
        let Some(key) = self.ed.wants_suggestions() else {
            return;
        };
        let text = self.ed.text();
        let before = &text[..self.ed.cursor()];
        let (start, items) = if before.starts_with('/') && !before.contains(char::is_whitespace) {
            let items = COMMANDS
                .iter()
                .filter(|c| c.starts_with(before))
                .map(|c| Suggestion::new(format!("{c} ")).label(*c))
                .collect();
            (0, items)
        } else if let Some(at) = before.rfind('@')
            && (at == 0 || before[..at].ends_with(char::is_whitespace))
            && !before[at + 1..].contains(char::is_whitespace)
        {
            let query = &before[at + 1..];
            let mut files = self.files.lock().unwrap_or_else(PoisonError::into_inner);
            let items = files.as_mut().map_or_else(Vec::new, |f| {
                f.search(query, 20)
                    .into_iter()
                    .map(|m| {
                        let trimmed = m.path.trim_end_matches('/');
                        let name = trimmed.rsplit('/').next().unwrap_or(trimmed).to_owned();
                        let folder =
                            m.path[..m.path.len() - name.len() - usize::from(m.folder)].to_owned();
                        if m.folder {
                            Suggestion::new(format!("@{}", m.path))
                                .label(format!("{name}/"))
                                .detail(folder)
                        } else {
                            Suggestion::new(format!("@{} ", m.path))
                                .label(name.clone())
                                .detail(folder)
                                .token(format!("@{name}"))
                        }
                    })
                    .collect()
            });
            (at, items)
        } else {
            (0, Vec::new())
        };
        self.ed.set_suggestions(key, start, items);
    }

    fn cancel_turn(&mut self) {
        if let Some((_, h, partial)) = self.turn.take() {
            h.abort();
            self.print(&format!("{partial} [cancelled]"));
            self.painter.command_done(Some(130));
        }
    }

    fn submit(&mut self, line: &str) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            self.painter.command_done(None);
            return;
        }
        if let Some(cmd) = trimmed.strip_prefix('/') {
            self.painter.command_done(Some(0));
            let (name, arg) = cmd.split_once(' ').unwrap_or((cmd, ""));
            match name {
                "help" => self.print("commands: /help /clear /model <name> /exit"),
                "clear" => {
                    self.painter.leave(&mut self.out);
                    self.out.extend_from_slice(b"\x1b[H\x1b[2J\x1b[3J");
                    self.painter.invalidate();
                }
                "model" if !arg.trim().is_empty() => {
                    arg.trim().clone_into(&mut self.model);
                    let m = self.model.clone();
                    self.print(&format!("model: {m}"));
                }
                "exit" => self.exit = true,
                _ => self.print(&format!("unknown command /{name}")),
            }
            return;
        }
        self.cancel_turn();
        let id = self.next_turn;
        self.next_turn += 1;
        let h = rt::spawn(turn(
            self.net.clone(),
            self.url.clone(),
            self.model.clone(),
            line.to_owned(),
            Arc::clone(&self.inbox),
            id,
        ));
        self.turn = Some((id, h, String::new()));
    }

    fn input(&mut self, input: Input) -> io::Result<()> {
        let action = match input {
            Input::Key(k) => {
                let cancel = k == KeyEvent::new(KeyCode::Esc, Mods::NONE)
                    && self.ed.menu().is_none()
                    || k == KeyEvent::new(KeyCode::Char('c'), Mods::CTRL);
                if cancel && self.turn.is_some() {
                    self.cancel_turn();
                    return Ok(());
                }
                edit::default_action(k)
            }
            Input::Paste(s) => Action::InsertText(s),
            _ => return Ok(()),
        };
        if action.uses_menu() {
            self.suggest();
        }
        match self.ed.apply(action) {
            Outcome::Submit(line) => {
                self.view_frame(true);
                self.ed.new_line();
                self.submit(&line);
            }
            Outcome::Interrupt => {
                self.painter.leave(&mut self.out);
                self.ed.new_line();
            }
            Outcome::Eof => self.exit = true,
            Outcome::Suspend => {
                self.painter.leave(&mut self.out);
                self.flush()?;
                self.term.suspend()?;
            }
            Outcome::ClearScreen => {
                self.painter.leave(&mut self.out);
                self.out.extend_from_slice(b"\x1b[H\x1b[2J");
                self.painter.invalidate();
            }
            Outcome::Completed(s) => {
                let path = s.insert.trim_end().trim_start_matches('@').to_owned();
                if let Some(f) = self
                    .files
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_mut()
                {
                    f.boost(&path);
                }
            }
            Outcome::Bell => self.out.push(0x07),
            _ => {}
        }
        Ok(())
    }

    fn turn_msg(&mut self, id: u64, m: Msg) {
        let Some((cur, _, partial)) = &mut self.turn else {
            return;
        };
        if *cur != id {
            return;
        }
        match m {
            Msg::Delta(s) => partial.push_str(&s),
            Msg::Done(res) => {
                let (_, _, text) = self.turn.take().unwrap_or_else(|| unreachable!("checked"));
                self.painter.command_done(Some(i32::from(res.is_err())));
                match res {
                    Ok(()) => self.print(&text),
                    Err(e) => {
                        if !text.is_empty() {
                            self.print(&text);
                        }
                        self.print(&format!("error: {e}"));
                    }
                }
            }
        }
    }
}

enum Ev {
    Term(io::Result<TermEvent>),
    Deadline,
    Turn(u64, Msg),
    Files,
}

/// Run the REPL; the exit status.
#[expect(clippy::too_many_lines, reason = "the event loop, read top to bottom")]
///
/// # Errors
/// The terminal failed.
pub async fn run(caps: MiniCaps, cfg: MiniConfig) -> io::Result<i32> {
    let MiniCaps {
        mut term,
        fs,
        cwd,
        net,
    } = caps;
    if !term.is_interactive() {
        return piped(term, net, cfg).await;
    }
    term.enter_raw(Modes {
        enable: vt::modes::UNIX_ENABLE.to_vec(),
        restore: vt::modes::UNIX_RESTORE.to_vec(),
    })?;
    let files = Arc::new(Mutex::new(None));
    let loaded = Arc::new(Mutex::new(false));
    let inbox = Arc::new(Inbox::default());
    {
        let files = Arc::clone(&files);
        let loaded = Arc::clone(&loaded);
        let inbox = Arc::clone(&inbox);
        drop(rt::spawn(async move {
            let f = load_files(fs, cwd).await;
            *files.lock().unwrap_or_else(PoisonError::into_inner) = f;
            *loaded.lock().unwrap_or_else(PoisonError::into_inner) = true;
            // Wake the loop (an empty delta for no turn).
            inbox.push(u64::MAX, Msg::Delta(String::new()));
        }));
    }
    let mut r = Repl {
        size: term.size(),
        term,
        painter: Painter::new(paint::Caps::ALL),
        ed: Editor::new(),
        files,
        out: Vec::new(),
        model: cfg.model,
        url: cfg.url,
        net,
        inbox: Arc::clone(&inbox),
        turn: None,
        next_turn: 0,
        exit: false,
    };
    let mut dec = vt::Decoder::new();
    let mut deadline: Option<Pin<Box<rt::Sleep>>> = None;
    let mut seen_load = false;
    r.view_frame(false);
    r.flush()?;
    while !r.exit {
        let ev = poll_fn(|cx| {
            if let Poll::Ready(e) = r.term.poll_event(cx) {
                return Poll::Ready(Ev::Term(e));
            }
            if let Some(d) = &mut deadline
                && d.as_mut().poll(cx).is_ready()
            {
                return Poll::Ready(Ev::Deadline);
            }
            let mut g = inbox.q.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((id, m)) = g.0.pop_front() {
                return Poll::Ready(if id == u64::MAX {
                    Ev::Files
                } else {
                    Ev::Turn(id, m)
                });
            }
            g.1 = Some(cx.waker().clone());
            Poll::Pending
        })
        .await;
        let now = rt::now().since_origin();
        let mut closed = false;
        match ev {
            Ev::Term(Ok(TermEvent::Bytes(b))) => dec.extend(&b),
            Ev::Term(Ok(TermEvent::Inputs(v))) => {
                for i in v {
                    r.input(i)?;
                }
            }
            Ev::Term(Ok(TermEvent::Resize(s))) => r.size = s,
            Ev::Term(Ok(TermEvent::Resumed)) => r.painter.invalidate(),
            Ev::Term(Ok(_) | Err(_)) => {
                dec.time_out();
                closed = true;
            }
            Ev::Deadline => {
                deadline = None;
                dec.expire(now);
            }
            Ev::Turn(id, m) => r.turn_msg(id, m),
            Ev::Files => {
                if !seen_load && *loaded.lock().unwrap_or_else(PoisonError::into_inner) {
                    seen_load = true;
                    r.ed.refresh_suggestions();
                }
            }
        }
        loop {
            match dec.next(now) {
                vt::Step::Input(i) => {
                    r.input(i)?;
                    if r.exit {
                        break;
                    }
                }
                vt::Step::NeedMore { deadline: d } => {
                    deadline = d.map(|d| Box::pin(rt::sleep(d.saturating_sub(now))));
                    break;
                }
                _ => break,
            }
        }
        dec.check();
        if closed {
            r.exit = true;
        }
        if r.exit {
            break;
        }
        r.suggest();
        r.ed.check();
        r.view_frame(false);
        r.painter.check();
        r.flush()?;
    }
    r.cancel_turn();
    r.painter.leave(&mut r.out);
    r.flush()?;
    r.term.leave_raw()?;
    Ok(0)
}

async fn piped(mut term: Box<dyn Terminal>, net: Client, cfg: MiniConfig) -> io::Result<i32> {
    let mut buf: Vec<u8> = Vec::new();
    let inbox = Arc::new(Inbox::default());
    let mut id = 0;
    let mut status = 0;
    loop {
        let ev = poll_fn(|cx| term.poll_event(cx)).await?;
        let done = match ev {
            TermEvent::Bytes(b) => {
                buf.extend_from_slice(&b);
                false
            }
            TermEvent::Closed => true,
            _ => false,
        };
        while let Some(i) = buf.iter().position(|&b| b == b'\n' || b == b'\r') {
            let line: Vec<u8> = buf.drain(..=i).collect();
            let line = String::from_utf8_lossy(&line).trim().to_owned();
            if line.is_empty() {
                continue;
            }
            turn(
                net.clone(),
                cfg.url.clone(),
                cfg.model.clone(),
                line,
                Arc::clone(&inbox),
                id,
            )
            .await;
            let mut text = String::new();
            let mut err = None;
            let msgs: Vec<(u64, Msg)> = inbox
                .q
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .0
                .drain(..)
                .collect();
            for (_, m) in msgs {
                match m {
                    Msg::Delta(s) => text.push_str(&s),
                    Msg::Done(Err(e)) => err = Some(e),
                    Msg::Done(Ok(())) => {}
                }
            }
            let mut out = text.into_bytes();
            out.push(b'\n');
            if let Some(e) = err {
                status = 1;
                out.extend_from_slice(format!("error: {e}\n").as_bytes());
            }
            // Plain output: never an escape, even from the reply.
            let mut clean = String::new();
            for l in String::from_utf8_lossy(&out).split_inclusive('\n') {
                text::visible(l.trim_end_matches('\n'), &mut clean);
                if l.ends_with('\n') {
                    clean.push_str("\r\n");
                }
            }
            term.write(clean.as_bytes())?;
            id += 1;
        }
        if done {
            return Ok(status);
        }
        // Keep polling (nothing to do between reads).
        let _ = Duration::ZERO;
    }
}
