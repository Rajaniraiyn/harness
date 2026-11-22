//! harness: the reference CLI, built from the library's public items plus its own
//! modules ([`cli`]).
//!
//! Phase 0 walking skeleton (SPEC §10.2 step 3): the interactive path
//! `Term` → `Editor` → `Agent::turn` (echo provider) → `Term::print`, on `rt::block_on`.
//! U16 grows it into the six paths of §4.8 (arguments, mentions, providers, tools, ping).

use std::{
    future::poll_fn,
    io::{self, Write},
    num::NonZeroU16,
    pin::Pin,
    process::ExitCode,
    task::{Context, Poll},
};

use harness::{
    Stream,
    agent::{Agent, Conversation, Message, Turn, TurnEvent, echo::Echo},
    rt,
};

use crate::cli::term::{
    edit::{Editor, Frame, Outcome},
    tty::Term,
};

mod cli;

fn main() -> ExitCode {
    if !Term::is_terminal() {
        // U11 / U16: piped input through `tty::lines()`.
        return fail(&io::Error::new(
            io::ErrorKind::Unsupported,
            "not a terminal",
        ));
    }
    // Inside the root future: on Linux, rt objects need the epoll set block_on drives.
    match rt::block_on(async { Repl::open()?.run().await }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => fail(&error),
    }
}

fn fail(error: &io::Error) -> ExitCode {
    // Nothing more useful to do when stderr is gone.
    let _ = writeln!(io::stderr(), "harness: {error}");
    ExitCode::FAILURE
}

/// The REPL's state: one root future polls the terminal and the turn, then paints once.
struct Repl {
    term: Term,
    editor: Editor,
    frame: Frame,
    agent: Agent,
    /// `None` while a turn owns it.
    conversation: Option<Conversation>,
    turn: Option<Turn>,
}

impl Repl {
    fn open() -> io::Result<Self> {
        let term = Term::open()?;
        let mut editor = Editor::new();
        editor.set_prompt("> ");
        Ok(Repl {
            term,
            editor,
            frame: Frame::default(),
            agent: Agent::new(Echo),
            conversation: Some(Conversation::default()),
            turn: None,
        })
    }

    async fn run(mut self) -> io::Result<()> {
        poll_fn(|cx| self.poll(cx)).await
    }

    /// One wake: drain keys, drain the turn, paint and flush once.
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while let Poll::Ready(event) = Pin::new(&mut self.term).poll_next(cx) {
            let Some(event) = event.transpose()? else {
                return Poll::Ready(Ok(()));
            };
            match self.editor.event(event) {
                Outcome::Submit(submission) => self.submit(submission.text.into_string()),
                Outcome::Interrupt if self.turn.is_some() => self.finish_turn(),
                Outcome::Interrupt | Outcome::Eof => return Poll::Ready(Ok(())),
                _ => {}
            }
        }
        while let Some(turn) = &mut self.turn {
            match Pin::new(turn).poll_next(cx) {
                Poll::Ready(Some(Ok(TurnEvent::Text(text)))) => self.term.print(&text),
                Poll::Ready(Some(Ok(_))) => {}
                Poll::Ready(Some(Err(error))) => self.term.print(&format!("error: {error}")),
                Poll::Ready(None) => self.finish_turn(),
                Poll::Pending => break,
            }
        }
        let cols = NonZeroU16::new(self.term.size().0).unwrap_or(NonZeroU16::MIN);
        self.frame.clear();
        self.editor.render(cols, &mut self.frame);
        self.term.draw(&self.frame);
        match self.term.poll_flush(cx) {
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            _ => Poll::Pending,
        }
    }

    fn submit(&mut self, text: String) {
        if self.turn.is_some() {
            return; // U16: type-ahead queues the next prompt
        }
        self.term.print(&format!("> {text}"));
        let conversation = self.conversation.take().unwrap_or_default();
        self.turn = Some(self.agent.turn(conversation, Message::user(text)));
    }

    /// Ends the turn (done or cancelled), keeping only its completed steps.
    fn finish_turn(&mut self) {
        if let Some(turn) = self.turn.take() {
            self.conversation = Some(turn.into_conversation());
        }
    }
}
