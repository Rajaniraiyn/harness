//! The world's one tool. What it does is written in its input, so the
//! oracles know what it printed and what the model must hear.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use agent::{Progress, Ready, Running, Tool};
use llm::ToolResult;

use crate::rng::Rng;
use crate::transport::{ServerLog, nonce};

/// Its name.
pub const NAME: &str = "run";
/// Output lines shown from the start (`app`'s choice).
const HEAD: u64 = 10;

/// What a call asks for.
#[derive(Clone, Debug, PartialEq, Eq, json::Decode)]
pub struct Input {
    /// A word of its own.
    pub id: String,
    /// Lines it prints.
    lines: u64,
    /// Milliseconds before each piece of output, and before its end.
    gap: u64,
    /// Bytes in a piece of output.
    piece: u64,
    /// It fails.
    fail: bool,
}

/// A call as the model makes it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Call {
    /// A good one.
    Run(Input),
    /// To a tool there is not.
    Unknown,
    /// With an input that is no JSON.
    Garbled,
}

impl Call {
    /// Draw one; a `long` one gives the user time to cancel it.
    pub(crate) fn draw(rng: &mut Rng, long: bool) -> Self {
        match rng.below(12) {
            0 if !long => Self::Unknown,
            1 if !long => Self::Garbled,
            _ => Self::Run(Input {
                id: nonce(rng, 'c', 0),
                lines: if long {
                    rng.range(20, 40)
                } else {
                    *rng.pick(&[0, 1, 3, 10, 11, 12, 30])
                },
                gap: if long {
                    rng.range(200, 500)
                } else {
                    rng.range(0, 40)
                },
                piece: rng.range(1, 40),
                fail: rng.chance(1, 4),
            }),
        }
    }

    /// Name and input, as the protocols carry them.
    pub(crate) fn wire(&self) -> (String, String) {
        match self {
            Self::Run(i) => (
                NAME.to_owned(),
                format!(
                    r#"{{"id":"{}","lines":{},"gap":{},"piece":{},"fail":{}}}"#,
                    i.id, i.lines, i.gap, i.piece, i.fail
                ),
            ),
            Self::Unknown => ("nope".to_owned(), "{}".to_owned()),
            Self::Garbled => (NAME.to_owned(), r#"{"id":"#.to_owned()),
        }
    }

    /// Whether `said` is what the model has to hear back.
    pub(crate) fn answered_by(&self, said: &str) -> bool {
        match self {
            Self::Run(i) => said == i.answer(),
            Self::Unknown => said.contains("no tool named"),
            Self::Garbled => said.starts_with("INVALID_JSON"),
        }
    }
}

impl Input {
    /// Its title on the screen.
    pub(crate) fn title(&self) -> String {
        format!("{NAME}:{}", self.id)
    }

    fn answer(&self) -> String {
        let how = if self.fail { "failed" } else { "done" };
        format!("{} {how}", self.id)
    }

    fn output(&self) -> String {
        let mut out = String::new();
        for n in 0..self.lines {
            let _ = writeln!(out, "{}.{n}.", self.id);
        }
        out
    }

    /// What the screen shows of it, title first.
    pub(crate) fn shown(&self) -> Vec<String> {
        let mut shown = vec![self.title()];
        shown.extend(self.output().lines().take(HEAD as usize).map(str::to_owned));
        match self.lines.saturating_sub(HEAD + 1) {
            0 => {}
            1 => shown.push("\u{2026} 1 more line".to_owned()),
            n => shown.push(format!("\u{2026} {n} more lines")),
        }
        if self.lines > HEAD {
            shown.push(format!("{}.{}.", self.id, self.lines - 1));
        }
        if self.lines == 0 && self.fail {
            shown.push(self.answer());
        }
        shown
    }
}

/// The tool.
#[derive(Clone, Debug)]
pub struct SimTool {
    /// Where runs are noted.
    pub log: ServerLog,
}

impl Tool for SimTool {
    fn spec(&self) -> &llm::Tool {
        const SPEC: &llm::Tool = &llm::Tool {
            name: Cow::Borrowed(NAME),
            description: Cow::Borrowed("Runs."),
            schema: Cow::Borrowed(r#"{"type":"object"}"#),
        };
        SPEC
    }

    fn start(&self, input: &str) -> Box<dyn Running + Send> {
        match json::decode::<Input>(input) {
            Ok(input) => {
                self.log.tool_started(&input.id);
                Box::new(Run {
                    out: input.output(),
                    input,
                    at: 0,
                    sleep: None,
                    log: self.log.clone(),
                })
            }
            Err(e) => Box::new(Ready::new(ToolResult::error(format!("{e:?}")))),
        }
    }

    fn title(&self, input: &str) -> String {
        json::decode::<Input>(input).map_or_else(|_| NAME.to_owned(), |i| i.title())
    }
}

struct Run {
    input: Input,
    out: String,
    at: usize,
    sleep: Option<rt::Sleep>,
    log: ServerLog,
}

impl Running for Run {
    fn poll_progress(&mut self, cx: &mut Context<'_>) -> Poll<Progress> {
        let gap = Duration::from_millis(self.input.gap);
        let sleep = self.sleep.get_or_insert_with(|| rt::sleep(gap));
        ready!(Pin::new(sleep).poll(cx));
        self.sleep = None;
        Poll::Ready(if self.at == self.out.len() {
            let result = if self.input.fail {
                ToolResult::error
            } else {
                ToolResult::ok
            };
            Progress::Done(result(self.input.answer()))
        } else {
            let to = (self.at + self.input.piece as usize).min(self.out.len());
            let piece = self.out[self.at..to].to_owned();
            self.at = to;
            Progress::Output(piece)
        })
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.log.tool_stopped(&self.input.id);
    }
}
