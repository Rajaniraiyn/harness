use alloc::borrow::ToOwned as _;
use alloc::collections::VecDeque;
use alloc::string::{String, ToString as _};
use alloc::vec::Vec;
use core::fmt;
use core::future::Future;
use core::mem;
use core::pin::Pin;
use core::task::{Context, Poll};
use core::time::Duration;

use llm::{Call, Delta, Error, Message, Part, Request, ToolResult};

use crate::core::{Agent, Outcome, Step};

/// What a turn runs on. The futures decide whether it is `Send`, and which
/// runtime wakes it.
pub trait Host {
    /// A request on its way.
    type Sending: Future<Output = Result<Response<Self::Body>, Error>> + Unpin;
    /// A response body.
    type Body: Body + Unpin;
    /// A tool at work. Dropping it stops the tool.
    type Tool: Running + Unpin;
    /// A timer.
    type Sleep: Future<Output = ()> + Unpin;

    /// Send `request` (a `POST` if it has a body, else a `GET`).
    fn send(&mut self, request: Request) -> Self::Sending;
    /// Start a tool, for `agent`. Its input is a JSON object; its shape is for
    /// the tool to check.
    fn call(&mut self, call: Call<'_>, agent: &Agent) -> Self::Tool;
    /// Wait.
    fn sleep(&mut self, time: Duration) -> Self::Sleep;
}

/// The head of a response, and its body to come.
#[derive(Debug)]
pub struct Response<B> {
    /// The status code.
    pub status: u16,
    /// The `retry-after` header.
    pub retry_after: Option<String>,
    /// The body. Dropping it before its end cancels the transfer.
    pub body: B,
}

/// A response body arriving in chunks.
pub trait Body {
    /// Some bytes.
    type Chunk: AsRef<[u8]>;
    /// The next ones; `None` at the end.
    fn poll_chunk(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Self::Chunk, Error>>>;
}

/// A tool at work.
pub trait Running {
    /// What it did next. Not polled again after [`Progress::Done`].
    fn poll_progress(&mut self, cx: &mut Context<'_>) -> Poll<Progress>;
}

/// What a tool reports.
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "tools are written against exactly this"
)]
pub enum Progress {
    /// Something to show while it runs; the model does not get it.
    Output(String),
    /// Its answer, and the last of what there is to show.
    Done(ToolResult, String),
}

/// What happens in a turn, to show it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(clippy::exhaustive_enums, reason = "hosts tell all of it")]
pub enum Event {
    /// More of the model's prose.
    Text(String),
    /// More of its reasoning.
    Thinking(String),
    /// It is writing a call to this tool.
    Calling(String),
    /// The log has it now: the reply that all pieces since the last one were
    /// of, or the results of the calls.
    Added(Message),
    /// Tool call `nth` starts (its input is in the log's last reply).
    Started {
        /// Its number in the reply.
        nth: usize,
        /// Which tool.
        name: String,
        /// With what input.
        input: String,
    },
    /// More output of call `nth`.
    Output {
        /// Its number in the reply.
        nth: usize,
        /// The new output.
        text: String,
    },
    /// Call `nth` is done.
    Finished {
        /// Its number in the reply.
        nth: usize,
        /// The first line of what went wrong, if it failed.
        error: Option<String>,
    },
    /// What was said during the turn ([`Agent::steer`]) is in the log now,
    /// except for what is still [`Agent::waiting`].
    Heard,
    /// The conversation is about as long as the model can read: it sums it up
    /// before it goes on.
    Compacting,
    /// It did, and goes on.
    Compacted,
    /// A request failed; it is sent again after `wait`.
    Retrying {
        /// How long.
        wait: Duration,
        /// What went wrong.
        error: Error,
    },
    /// The turn is over; nothing follows.
    Done(Outcome),
}

/// The most bytes of an error page worth reading.
const MAX_ERROR_BODY: usize = 64 << 10;
/// Chunks taken in one poll without anything to show for it, before others
/// get their turn.
const BURST: usize = 32;

/// A turn in progress: drives an [`Agent`] on a [`Host`].
///
/// ```ignore
/// let mut turn = Turn::start(&mut agent, &mut host, vec!["hi".into()]);
/// loop {
///     match turn.next(&mut agent, &mut host).await {
///         Event::Done(outcome) => break,
///         event => show(event),
///     }
/// }
/// ```
///
/// Dropping it stops all its I/O at once; call [`Agent::cancel`] too, or let
/// [`Turn::cancel`] do both.
pub struct Turn<H: Host> {
    io: Io<H>,
    events: VecDeque<Event>,
    /// A body whose reply is complete. Reading it to its end lets the
    /// connection be used again.
    rest: Option<H::Body>,
}

enum Io<H: Host> {
    None,
    Sending(H::Sending),
    Reading(H::Body),
    /// The body of an error response.
    Failing {
        status: u16,
        retry_after: Option<String>,
        body: H::Body,
        read: Vec<u8>,
    },
    Sleeping(H::Sleep),
    Tools(Vec<(usize, H::Tool)>),
}

impl<H: Host> fmt::Debug for Turn<H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let io = match &self.io {
            Io::None => "none",
            Io::Sending(_) => "sending",
            Io::Reading(_) | Io::Failing { .. } => "reading",
            Io::Sleeping(_) => "sleeping",
            Io::Tools(_) => "tools",
        };
        f.debug_struct("Turn")
            .field("io", &io)
            .field("events", &self.events)
            .finish_non_exhaustive()
    }
}

impl<H: Host> Turn<H> {
    /// Say `content` and begin.
    pub fn start(agent: &mut Agent, host: &mut H, content: Vec<Part>) -> Self {
        let step = agent.prompt(content);
        let mut turn = Self::begin(agent, host, step);
        if agent.is_compacting() {
            turn.events.push_back(Event::Compacting);
        }
        turn
    }

    /// Make the conversation shorter: see [`Agent::compact`].
    pub fn compact(agent: &mut Agent, host: &mut H, focus: Option<&str>) -> Self {
        let step = agent.compact(focus);
        Self::begin(agent, host, step)
    }

    fn begin(agent: &Agent, host: &mut H, step: Step) -> Self {
        let mut turn = Self {
            io: Io::None,
            events: VecDeque::new(),
            rest: None,
        };
        turn.step(agent, host, step);
        turn
    }

    /// Stop everything under way; the agent is free again.
    pub fn cancel(self, agent: &mut Agent) {
        drop(self);
        agent.cancel();
    }

    /// The next event. After [`Event::Done`] it never resolves again.
    pub async fn next(&mut self, agent: &mut Agent, host: &mut H) -> Event {
        core::future::poll_fn(|cx| self.poll_next(agent, host, cx)).await
    }

    /// See [`next`](Self::next).
    pub fn poll_next(
        &mut self,
        agent: &mut Agent,
        host: &mut H,
        cx: &mut Context<'_>,
    ) -> Poll<Event> {
        if let Some(body) = &mut self.rest
            && let Poll::Ready(None | Some(Err(_))) = body.poll_chunk(cx)
        {
            self.rest = None;
        }
        for _ in 0..BURST {
            if let Some(event) = self.events.pop_front() {
                return Poll::Ready(event);
            }
            if self.advance(agent, host, cx).is_pending() {
                return Poll::Pending;
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }

    /// Carry on with what is under way; ready if something came of it.
    fn advance(&mut self, agent: &mut Agent, host: &mut H, cx: &mut Context<'_>) -> Poll<()> {
        let (waiting, compacting) = (agent.waiting(), agent.is_compacting());
        let (start, end) = (agent.start(), agent.log().len());
        let step = match &mut self.io {
            Io::None => return Poll::Pending,
            Io::Sending(sending) => match core::task::ready!(Pin::new(sending).poll(cx)) {
                Ok(r) if (200..300).contains(&r.status) => {
                    self.io = Io::Reading(r.body);
                    return Poll::Ready(());
                }
                Ok(r) => {
                    self.io = Io::Failing {
                        status: r.status,
                        retry_after: r.retry_after,
                        body: r.body,
                        read: Vec::new(),
                    };
                    return Poll::Ready(());
                }
                Err(e) => Some(agent.ended(Some(e))),
            },
            Io::Reading(body) => match core::task::ready!(body.poll_chunk(cx)) {
                Some(Ok(chunk)) => {
                    let events = &mut self.events;
                    let step = agent.bytes(chunk.as_ref(), &mut |d| show(events, d));
                    if step.is_some()
                        && let Io::Reading(body) = mem::replace(&mut self.io, Io::None)
                    {
                        self.rest = Some(body);
                    }
                    step
                }
                Some(Err(e)) => Some(agent.ended(Some(e))),
                None => Some(agent.ended(None)),
            },
            Io::Failing {
                status,
                retry_after,
                body,
                read,
            } => match core::task::ready!(body.poll_chunk(cx)) {
                Some(Ok(chunk)) if read.len() < MAX_ERROR_BODY => {
                    read.extend_from_slice(chunk.as_ref());
                    return Poll::Ready(());
                }
                _ => {
                    let error = Error::status(*status, retry_after.as_deref(), read);
                    Some(agent.ended(Some(error)))
                }
            },
            Io::Sleeping(sleep) => {
                core::task::ready!(Pin::new(sleep).poll(cx));
                Some(agent.retry())
            }
            Io::Tools(tools) => {
                let ready = tools.iter_mut().enumerate().find_map(|(i, (nth, tool))| {
                    match tool.poll_progress(cx) {
                        Poll::Ready(p) => Some((i, *nth, p)),
                        Poll::Pending => None,
                    }
                });
                match ready {
                    None => return Poll::Pending,
                    Some((_, nth, Progress::Output(text))) => {
                        // A chatty tool must not keep the others waiting.
                        tools.rotate_left(1);
                        self.events.push_back(Event::Output { nth, text });
                        None
                    }
                    Some((i, nth, Progress::Done(result, text))) => {
                        tools.remove(i);
                        if !text.is_empty() {
                            self.events.push_back(Event::Output { nth, text });
                        }
                        let error = result.is_error.then(|| first_line(&result));
                        self.events.push_back(Event::Finished { nth, error });
                        agent.result(nth, result)
                    }
                }
            }
        };
        if let Some(step) = step {
            if !compacting
                && let Some(added @ (Message::Assistant(_) | Message::Tools(_))) =
                    agent.log().get(end)
            {
                self.events.push_back(Event::Added(added.clone()));
            }
            if agent.waiting() < waiting {
                self.events.push_back(Event::Heard);
            }
            match (compacting, agent.is_compacting()) {
                (false, true) => self.events.push_back(Event::Compacting),
                (true, false) if agent.is_busy() => self.events.push_back(Event::Compacted),
                // (It was too long even for that, and is cut.)
                (false, false) if agent.start() != start => {
                    self.events.extend([Event::Compacting, Event::Compacted]);
                }
                _ => {}
            }
            self.step(agent, host, step);
        }
        Poll::Ready(())
    }

    fn step(&mut self, agent: &Agent, host: &mut H, step: Step) {
        self.io = match step {
            Step::Send(request) => Io::Sending(host.send(request)),
            Step::Wait(wait, error) => {
                self.events.push_back(Event::Retrying { wait, error });
                Io::Sleeping(host.sleep(wait))
            }
            Step::Run => Io::Tools(
                agent
                    .pending()
                    .map(|(nth, call)| {
                        self.events.push_back(Event::Started {
                            nth,
                            name: call.name.to_owned(),
                            input: call.input.to_owned(),
                        });
                        (nth, host.call(call, agent))
                    })
                    .collect(),
            ),
            Step::Done(outcome) => {
                self.events.push_back(Event::Done(outcome));
                Io::None
            }
        };
    }
}

fn first_line(result: &ToolResult) -> String {
    let text = result.content.iter().find_map(|part| match part {
        Part::Text(text) => text.trim().lines().next(),
        _ => None,
    });
    text.unwrap_or_default().to_owned()
}

/// Queue a delta, joining it to the one before if it only continues it.
fn show(events: &mut VecDeque<Event>, delta: Delta<'_>) {
    match (events.back_mut(), delta) {
        (Some(Event::Text(text)), Delta::Text(more))
        | (Some(Event::Thinking(text)), Delta::Thinking(more)) => text.push_str(more),
        (_, Delta::Text(text)) => events.push_back(Event::Text(text.to_string())),
        (_, Delta::Thinking(text)) => events.push_back(Event::Thinking(text.to_string())),
        (_, Delta::Call { name }) => events.push_back(Event::Calling(name.to_string())),
        _ => {}
    }
}
