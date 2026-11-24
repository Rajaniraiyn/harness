//! The two ways to run the chat: the interactive session on a terminal, and one prompt per
//! input line without one. Both are one future on [`rt::block_on`](harness::rt::block_on):
//! each wake drains what arrived, drives the turn, then paints and flushes once.

use std::{
    env,
    future::poll_fn,
    io,
    num::NonZeroU16,
    pin::Pin,
    process::ExitCode,
    task::{Context, Poll, ready},
};

use harness::{Stream, agent::Decision, rt};

use crate::cli::{
    args,
    chat::{Chat, Mode, Sink, brief, shown},
    mentions::{Mentions, Menu},
    term::{
        edit::{Editor, Event, Frame, Key, KeyCode, Mods, Outcome, Style},
        tty::{self, Lines, Term},
    },
};

/// Runs the chat the way the process's standard streams ask for.
///
/// # Errors
///
/// The terminal or standard streams failing.
pub(crate) fn run(chat: &args::Chat) -> io::Result<ExitCode> {
    // Inside the root future: on Linux, rt objects need the epoll set `block_on` drives.
    if Term::is_terminal() {
        rt::block_on(async { Session::open(chat)?.run().await })
    } else {
        rt::block_on(async { Piped::open(chat)?.run().await })
    }
}

/// Words that end a session when they are the whole line.
fn is_exit(line: &str) -> bool {
    matches!(line, "exit" | "quit" | ":q" | "/exit" | "/quit")
}

/// The interactive session.
struct Session {
    // Declared first: the terminal drops (and restores) before anything else does.
    term: Term,
    editor: Editor,
    frame: Frame,
    mentions: Mentions,
    chat: Chat,
}

impl Session {
    fn open(args: &args::Chat) -> io::Result<Self> {
        let cwd = env::current_dir()?;
        let mut term = Term::open()?;
        let mut editor = Editor::new();
        editor.set_prompt("> ");
        editor.set_placeholder("message");
        // Staged now, written with the first frame: one write paints banner and prompt.
        term.print(&format!("harness \u{b7} {}\n", args.model));
        term.mark_prompt();
        let mut chat = Chat::new(args, Mode::Ask);
        if let Some(prompt) = args
            .prompt
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            chat.submit(prompt.to_owned());
        }
        Ok(Self {
            term,
            editor,
            frame: Frame::default(),
            mentions: Mentions::new(cwd),
            chat,
        })
    }

    async fn run(mut self) -> io::Result<ExitCode> {
        poll_fn(|cx| self.poll(cx)).await?;
        Ok(ExitCode::SUCCESS)
    }

    /// One wake: keys, the load, the turn, then one paint and flush.
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while let Poll::Ready(event) = Pin::new(&mut self.term).poll_next(cx) {
            let Some(event) = event.transpose()? else {
                return Poll::Ready(Ok(()));
            };
            if !self.event(event)? {
                return Poll::Ready(Ok(()));
            }
        }
        let menu = self.mentions.poll(cx);
        self.show(menu);
        // `Ready` only says the chat is idle: the session goes on.
        let _ = self.chat.poll(cx, &mut Sink::Term(&mut self.term))?;
        self.paint();
        match self.term.poll_flush(cx) {
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            _ => Poll::Pending,
        }
    }

    /// Handles one input event; `false` ends the session.
    fn event(&mut self, event: Event) -> io::Result<bool> {
        if let Event::Key(key) = event
            && self.answer(key)?
        {
            return Ok(true);
        }
        match self.editor.event(event) {
            Outcome::Submit(submission) => {
                let line = submission.text.trim();
                if is_exit(line) {
                    return Ok(false);
                }
                if !line.is_empty() {
                    self.chat.submit(line.to_owned());
                }
            }
            Outcome::Query(query) => {
                let menu = self.mentions.query(query);
                self.show(menu);
            }
            Outcome::QueryClosed => self.mentions.close(),
            Outcome::Accepted { item, rev } => {
                if let Some(attachment) = self.mentions.accept(item) {
                    // Stale only if the draft moved on in the same burst: nothing to attach.
                    let _ = self.editor.attach(rev, attachment);
                }
            }
            Outcome::Eof => return Ok(false),
            _ => {}
        }
        Ok(true)
    }

    /// Keys that talk to the turn instead of the draft: Esc and Ctrl+C cancel it, `y` and
    /// `n` answer the tool call being asked about. Whether the key was used.
    fn answer(&mut self, key: Key) -> io::Result<bool> {
        let plain = !key.mods.contains(Mods::CTRL) && !key.mods.contains(Mods::ALT);
        let mut sink = Sink::Term(&mut self.term);
        let interrupt = key.code == KeyCode::Char('c') && key.mods.contains(Mods::CTRL)
            || key.code == KeyCode::Esc && !self.mentions.is_open();
        if self.chat.is_busy() && interrupt {
            self.chat.cancel(&mut sink)?;
            return Ok(true);
        }
        let decision = match key.code {
            KeyCode::Char('y' | 'Y') if plain => Decision::Allow,
            KeyCode::Char('n' | 'N') if plain => Decision::Deny,
            _ => return Ok(false),
        };
        if self.chat.awaiting().is_none() {
            return Ok(false);
        }
        self.chat.decide(&mut sink, decision)?;
        Ok(true)
    }

    /// Gives the editor the menu a query or a landed load produced.
    fn show(&mut self, menu: Option<Menu>) {
        if let Some((rev, items)) = menu {
            // Ignored when the draft moved on: the next query answers that one.
            self.editor.set_menu(rev, items);
        }
    }

    /// Renders the draft, and under it the question when a tool call awaits an answer.
    fn paint(&mut self) {
        let cols = NonZeroU16::new(self.term.size().0).unwrap_or(NonZeroU16::MIN);
        self.editor.render(cols, &mut self.frame);
        if let Some(call) = self.chat.awaiting() {
            let question = format!(
                "allow {} {}? [y/n]",
                call.name,
                brief(&shown(call.input.as_str()))
            );
            self.frame.push_row().push(&question, Style::DIM);
        }
        self.term.draw(&self.frame);
    }
}

/// Without a terminal: the prompt argument alone, or one prompt per line of standard input,
/// each answered before the next is read. Tools that need approval are denied.
struct Piped {
    chat: Chat,
    /// `None` when the prompt came from the arguments.
    lines: Option<Lines>,
}

impl Piped {
    fn open(args: &args::Chat) -> io::Result<Self> {
        let mut chat = Chat::new(args, Mode::Deny);
        let lines = match args
            .prompt
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            Some(prompt) => {
                chat.submit(prompt.to_owned());
                None
            }
            None => Some(tty::lines()?),
        };
        Ok(Self { chat, lines })
    }

    async fn run(mut self) -> io::Result<ExitCode> {
        poll_fn(|cx| self.poll(cx)).await?;
        Ok(if self.chat.had_error {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        })
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            if self.chat.is_busy() {
                ready!(self.chat.poll(cx, &mut Sink::Pipe))?;
                continue;
            }
            let Some(lines) = &mut self.lines else {
                return Poll::Ready(Ok(()));
            };
            match ready!(Pin::new(lines).poll_next(cx)) {
                None => return Poll::Ready(Ok(())),
                Some(Ok(line)) if is_exit(line.trim()) => return Poll::Ready(Ok(())),
                Some(Ok(line)) if !line.trim().is_empty() => {
                    self.chat.submit(line.trim().to_owned());
                }
                Some(Ok(_)) => {}
                // A line that is not text, or too long: reported, and the next one is read.
                Some(Err(error)) => {
                    self.chat.had_error = true;
                    io::Write::write_all(
                        &mut io::stderr(),
                        format!("harness: {error}\n").as_bytes(),
                    )?;
                }
            }
        }
    }
}
