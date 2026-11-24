//! The chat: a lazily built agent, the conversation, the running turn and what it prints.
//!
//! One [`Chat`] serves both modes. The interactive one prints through [`Term`] and asks
//! before a tool runs; the piped one prints the model's text on stdout, everything else on
//! stderr, and denies the tools it cannot ask about. [`Chat::poll`] is the only place a
//! [`Turn`] is driven.

use std::{
    collections::VecDeque,
    env,
    io::{self, Write},
    net::IpAddr,
    pin::Pin,
    str,
    task::{Context, Poll, ready},
};

use harness::agent::files::{ListDir, ReadFile, WriteFile};
use harness::agent::openai::OpenAi;
use harness::agent::shell::Shell;
use harness::agent::{Credentials, anthropic::Anthropic};
use harness::{
    Stream,
    agent::{
        Agent, CallId, Conversation, Decision, Message, StopReason, ToolCall, Turn, TurnEvent,
        echo::Echo,
    },
    net::{Client, Config, Url},
};

use crate::cli::{
    args::{self, Provider},
    term::tty::Term,
};

/// What the model is told about itself.
const SYSTEM: &str = "You are harness, a command-line assistant. \
Use your tools to read, list and change files and to run programs in the working directory.";

/// `OpenAI`'s own endpoint, for `openai:` models without `--base`.
const OPENAI_BASE: &str = "https://api.openai.com/v1";

/// Where the chat's output goes.
#[derive(Debug)]
pub(crate) enum Sink<'a> {
    /// The process's terminal, above the live frame.
    Term(&'a mut Term),
    /// Standard output and error.
    Pipe,
}

/// What a piece of output is, which decides how it looks and where it goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// The model's answer.
    Text,
    /// Reasoning, tool calls and tool output.
    Dim,
    /// Something that went wrong.
    Error,
}

impl Sink<'_> {
    fn write(&mut self, kind: Kind, text: &str) -> io::Result<()> {
        match (self, kind) {
            (Sink::Term(term), Kind::Dim) => term.print_dim(text),
            (Sink::Term(term), _) => term.print(text),
            (Sink::Pipe, Kind::Text) => {
                let mut out = io::stdout().lock();
                out.write_all(text.as_bytes())?;
                out.flush()?;
            }
            (Sink::Pipe, _) => io::stderr().lock().write_all(text.as_bytes())?,
        }
        Ok(())
    }

    /// A submitted prompt, as a prompt line above the output it starts.
    fn start(&mut self, prompt: &str) {
        if let Sink::Term(term) = self {
            term.print(&format!("> {prompt}\n"));
            term.mark_command();
        }
    }

    /// The turn ended with `status` (a shell's: 0 is success, 130 an interrupt).
    fn end(&mut self, status: i32) {
        if let Sink::Term(term) = self {
            term.mark_end(status);
            term.mark_prompt();
        }
    }
}

/// The agent's makings, until the first prompt needs them: no HTTP stack loads before that.
#[derive(Debug)]
struct Session {
    model: args::Model,
    base: Option<Url>,
    agent: Option<Agent>,
}

impl Session {
    fn agent(&mut self) -> io::Result<&Agent> {
        match &mut self.agent {
            Some(agent) => Ok(agent),
            slot @ None => Ok(slot.insert(build(&self.model, self.base.as_ref())?)),
        }
    }
}

/// The agent for `model`, with the file and shell tools in the current directory.
fn build(model: &args::Model, base: Option<&Url>) -> io::Result<Agent> {
    let agent = match model.provider {
        Provider::Echo => Agent::new(Echo),
        Provider::Anthropic => {
            let base = url(base, Anthropic::DEFAULT_BASE)?;
            let credentials = Credentials::env(Anthropic::ENV_VAR);
            Agent::new(Anthropic::new(client()?, base, credentials, &model.name))
        }
        Provider::OpenAi => {
            let base = url(base, OPENAI_BASE)?;
            // A local server needs no key; anything else is looked up per request.
            let keyless = is_loopback(&base);
            let credentials = (!keyless).then(|| Credentials::env(OpenAi::ENV_VAR));
            Agent::new(OpenAi::new(client()?, base, credentials, &model.name))
        }
    };
    let workdir = env::current_dir()?;
    let agent = agent.tool(Shell::new());
    let agent = agent
        .tool(ReadFile::new())
        .tool(WriteFile::new())
        .tool(ListDir::new());
    Ok(agent.workdir(workdir))
}

/// The HTTP client, identified as this program.
fn client() -> io::Result<Client> {
    let mut config = Config::default();
    config.user_agent = concat!("harness/", env!("CARGO_PKG_VERSION")).into();
    Client::new(config).map_err(io::Error::other)
}

/// `base`, or the provider's own endpoint.
fn url(base: Option<&Url>, default: &str) -> io::Result<Url> {
    match base {
        Some(base) => Ok(base.clone()),
        None => default.parse().map_err(io::Error::other),
    }
}

/// `localhost` and the loopback addresses.
fn is_loopback(url: &Url) -> bool {
    url.host() == "localhost"
        || url
            .host()
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Whether the user can be asked before a tool runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// A terminal: the user answers `y` or `n`.
    Ask,
    /// Piped: a tool that needs approval is denied.
    Deny,
}

/// A conversation with one agent.
#[derive(Debug)]
pub(crate) struct Chat {
    session: Session,
    /// `None` while a turn owns it.
    conversation: Option<Conversation>,
    turn: Option<Turn>,
    /// Prompts typed while a turn ran, in order.
    queue: VecDeque<String>,
    /// Tool calls the user has yet to answer (interactive only), oldest first.
    approvals: VecDeque<ToolCall>,
    /// Calls the running turn showed already, when they asked for approval.
    shown: Vec<CallId>,
    /// Whether the user is asked before a tool runs.
    mode: Mode,
    /// The kind of the unterminated line on the output, if any.
    open: Option<Kind>,
    /// Bytes of a tool's output that stop inside a character, held for the next chunk.
    carry: Vec<u8>,
    /// How the running turn stopped.
    stop: Option<StopReason>,
    /// The running turn hit an error.
    failed: bool,
    /// Any turn did.
    pub(crate) had_error: bool,
}

impl Chat {
    /// A chat in `mode`.
    pub(crate) fn new(chat: &args::Chat, mode: Mode) -> Self {
        Self {
            session: Session {
                model: chat.model.clone(),
                base: chat.base.clone(),
                agent: None,
            },
            conversation: Some(Conversation::new(SYSTEM)),
            turn: None,
            queue: VecDeque::new(),
            approvals: VecDeque::new(),
            shown: Vec::new(),
            mode,
            open: None,
            carry: Vec::new(),
            stop: None,
            failed: false,
            had_error: false,
        }
    }

    /// Queues a prompt: it starts when the running turn, and the prompts before it, end.
    pub(crate) fn submit(&mut self, prompt: String) {
        self.queue.push_back(prompt);
    }

    /// Whether a turn runs or a prompt waits.
    pub(crate) fn is_busy(&self) -> bool {
        self.turn.is_some() || !self.queue.is_empty()
    }

    /// The tool call the user is being asked about.
    pub(crate) fn awaiting(&self) -> Option<&ToolCall> {
        self.approvals.front()
    }

    /// Answers [`awaiting`](Chat::awaiting).
    pub(crate) fn decide(&mut self, sink: &mut Sink<'_>, decision: Decision) -> io::Result<()> {
        let Some(call) = self.approvals.pop_front() else {
            return Ok(());
        };
        if let Some(turn) = &mut self.turn {
            // `Stale` only if the turn moved on by itself: nothing left to answer.
            let _ = turn.decide(&call.id, decision);
        }
        let said = if decision == Decision::Allow {
            "allowed"
        } else {
            "denied"
        };
        self.put(sink, Kind::Dim, &format!("{said}\n"))
    }

    /// Drops the running turn (its requests, tools and children with it) and the prompts
    /// behind it; the history keeps the steps that completed.
    pub(crate) fn cancel(&mut self, sink: &mut Sink<'_>) -> io::Result<()> {
        self.queue.clear();
        self.approvals.clear();
        if let Some(turn) = self.turn.take() {
            self.conversation = Some(turn.into_conversation());
            self.put(sink, Kind::Dim, "cancelled\n")?;
            self.end_line(sink)?;
            sink.end(130);
        }
        Ok(())
    }

    /// Runs the queue and the turn as far as they go: `Ready` once nothing is left to do,
    /// `Pending` (with `cx` registered) while a request, a tool or an answer is awaited.
    pub(crate) fn poll(
        &mut self,
        cx: &mut Context<'_>,
        sink: &mut Sink<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            let Some(turn) = &mut self.turn else {
                let Some(prompt) = self.queue.pop_front() else {
                    return Poll::Ready(Ok(()));
                };
                self.start(sink, prompt)?;
                continue;
            };
            match ready!(Pin::new(turn).poll_next(cx)) {
                Some(Ok(event)) => self.event(sink, event)?,
                Some(Err(error)) => {
                    self.failed = true;
                    self.put(sink, Kind::Error, &format!("error: {error}\n"))?;
                }
                None => self.finish(sink)?,
            }
        }
    }

    fn start(&mut self, sink: &mut Sink<'_>, prompt: String) -> io::Result<()> {
        sink.start(&prompt);
        self.stop = None;
        self.failed = false;
        self.shown.clear();
        match self.session.agent() {
            Ok(agent) => {
                let conversation = self.conversation.take().unwrap_or_default();
                self.turn = Some(agent.turn(conversation, Message::user(prompt)));
            }
            Err(error) => {
                self.queue.clear();
                self.failed = true;
                self.put(sink, Kind::Error, &format!("error: {error}\n"))?;
                self.finish(sink)?;
            }
        }
        Ok(())
    }

    fn event(&mut self, sink: &mut Sink<'_>, event: TurnEvent) -> io::Result<()> {
        match event {
            TurnEvent::Text(text) => self.put(sink, Kind::Text, &text),
            TurnEvent::Thinking(text) => self.put(sink, Kind::Dim, &text),
            TurnEvent::Approve(call) => {
                self.put(
                    sink,
                    Kind::Dim,
                    &format!("{} {}\n", call.name, shown(call.input.as_str())),
                )?;
                self.shown.push(call.id.clone());
                if self.mode == Mode::Ask {
                    self.approvals.push_back(call);
                    Ok(())
                } else {
                    self.deny_unasked(sink, &call)
                }
            }
            TurnEvent::ToolStarted(call) if !self.shown.contains(&call.id) => self.put(
                sink,
                Kind::Dim,
                &format!(
                    "{} {}
",
                    call.name,
                    brief(&shown(call.input.as_str()))
                ),
            ),
            TurnEvent::ToolOutput(_, bytes) => self.tool_output(sink, &bytes),
            TurnEvent::ToolDone(result) if result.is_error => {
                self.put(sink, Kind::Dim, "(the tool failed)\n")
            }
            TurnEvent::Done(reason) => {
                self.stop = Some(reason);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// There is nobody to ask: the call is refused, and the model is told so.
    fn deny_unasked(&mut self, sink: &mut Sink<'_>, call: &ToolCall) -> io::Result<()> {
        if let Some(turn) = &mut self.turn {
            let _ = turn.decide(&call.id, Decision::Deny);
        }
        self.put(sink, Kind::Dim, "denied: there is no terminal to ask\n")
    }

    /// A chunk of tool output: complete characters now, a split one with the next chunk.
    fn tool_output(&mut self, sink: &mut Sink<'_>, bytes: &[u8]) -> io::Result<()> {
        self.carry.extend_from_slice(bytes);
        let held = match str::from_utf8(&self.carry) {
            Err(error) if error.error_len().is_none() => self.carry.len() - error.valid_up_to(),
            _ => 0,
        };
        let ready = self.carry.len() - held;
        let text = String::from_utf8_lossy(&self.carry[..ready]).into_owned();
        self.carry.drain(..ready);
        self.put(sink, Kind::Dim, &text)
    }

    /// The turn is over: keep its history, end the line, mark the status.
    fn finish(&mut self, sink: &mut Sink<'_>) -> io::Result<()> {
        if let Some(turn) = self.turn.take() {
            self.conversation = Some(turn.into_conversation());
        }
        self.approvals.clear();
        self.carry.clear();
        let status = match &self.stop {
            Some(StopReason::EndTurn) if !self.failed => 0,
            Some(reason) => {
                self.put(sink, Kind::Dim, &format!("stopped: {reason:?}\n"))?;
                1
            }
            None => 1,
        };
        self.had_error |= status != 0;
        self.end_line(sink)?;
        sink.end(status);
        Ok(())
    }

    /// Writes `text`, starting a new line when the line left open was of another kind.
    fn put(&mut self, sink: &mut Sink<'_>, kind: Kind, text: &str) -> io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        if self.open.is_some_and(|open| open != kind) {
            self.end_line(sink)?;
        }
        sink.write(kind, text)?;
        self.open = (!text.ends_with('\n')).then_some(kind);
        Ok(())
    }

    fn end_line(&mut self, sink: &mut Sink<'_>) -> io::Result<()> {
        match self.open.take() {
            Some(kind) => sink.write(kind, "\n"),
            None => Ok(()),
        }
    }
}

/// The first line of `text`, cut to a length one row of a terminal holds.
pub(crate) fn brief(text: &str) -> String {
    const MAX: usize = 100;
    let line = text.lines().next().unwrap_or_default();
    match line.char_indices().nth(MAX) {
        Some((cut, _)) => format!("{}...", &line[..cut]),
        None => line.to_owned(),
    }
}

/// The whole of a tool call's input, for the line the user approves it by: control characters
/// escaped, so the model cannot repaint the screen or hide text behind a line break, and cut
/// at 4 KiB with the size of the rest.
pub(crate) fn shown(text: &str) -> String {
    use std::fmt::Write as _;

    const MAX: usize = 4096;
    let cut = text.floor_char_boundary(MAX);
    let mut out = String::with_capacity(cut);
    for c in text[..cut].chars() {
        if c.is_control() {
            out.extend(c.escape_debug());
        } else {
            out.push(c);
        }
    }
    if cut < text.len() {
        let _ = write!(out, "... ({} more bytes)", text.len() - cut);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_approval_shows_the_whole_input_escaped() {
        assert_eq!(shown("{\"argv\":[\"ls\"]}"), "{\"argv\":[\"ls\"]}");
        assert_eq!(
            shown("{\n \"a\":\"\u{1b}[2J\"\n}"),
            "{\\n \"a\":\"\\u{1b}[2J\"\\n}"
        );
        let long = format!("{}TAIL", "x".repeat(5000));
        let text = shown(&long);
        assert!(text.ends_with("... (908 more bytes)"), "{text}");
        assert_eq!(text.len(), 4096 + "... (908 more bytes)".len());
        assert!(
            shown(&"\u{e9}".repeat(3000)).contains("more bytes"),
            "cuts on a character"
        );
    }

    #[test]
    fn a_call_is_shown_as_one_short_line() {
        assert_eq!(brief("{\"argv\":[\"ls\"]}"), "{\"argv\":[\"ls\"]}");
        assert_eq!(brief("a\nb"), "a");
        assert_eq!(brief(""), "");
        let long = "x".repeat(300);
        assert_eq!(brief(&long).len(), 103, "100 characters and the ellipsis");
        assert!(
            brief(&"\u{e9}".repeat(300)).starts_with('\u{e9}'),
            "cuts on a character"
        );
    }

    #[test]
    fn local_servers_get_no_key() {
        let loopback = |url: &str| is_loopback(&url.parse().unwrap());
        assert!(loopback("http://localhost:8080/v1"));
        assert!(loopback("http://127.0.0.1:11434/v1"));
        assert!(loopback("http://[::1]:8000/v1"));
        assert!(!loopback("https://api.openai.com/v1"));
        assert!(!loopback("http://192.168.1.2/v1"));
    }
}
