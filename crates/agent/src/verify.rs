//! The loop against a server, tools and a user that do anything they like.

use std::collections::BTreeSet;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use bolero::TypeGenerator;
use llm::{Block, Call, Error, Message, Provider, Request, Stop, Tool, ToolResult};

use crate::{
    Agent, Body, CANCELLED, Config, Event, Host, MAX_RETRIES, Model, Outcome, Progress, Response,
    Running, Turn,
};

/// What the server does with one request.
#[derive(Clone, Debug, TypeGenerator)]
enum Answer {
    /// No connection.
    Refuse,
    Status(bool, u8),
    /// A reply: text, calls (good, bad input, unknown tool), how it stops,
    /// and where it is cut if it is.
    Reply(Vec<String>, Vec<u8>, u8, Option<u16>),
}

/// The world: answers in order (then refusals for good), tools that take
/// their time.
#[derive(Debug)]
struct World {
    claude: bool,
    answers: Vec<Answer>,
    /// Bits deciding what is ready when.
    luck: Vec<u8>,
    turn: usize,
    sent: Vec<String>,
    slept: Vec<Duration>,
    started: usize,
}

impl World {
    /// How long something takes, in polls.
    fn delay(&mut self) -> u8 {
        self.turn += 1;
        let n = self.luck.get(self.turn % self.luck.len().max(1));
        n.map_or(0, |n| n % 4)
    }
}

#[derive(Debug)]
struct After<T>(u8, Option<T>);

impl<T: Unpin> Future for After<T> {
    type Output = T;
    fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<T> {
        if self.0 > 0 {
            self.0 -= 1;
            return Poll::Pending;
        }
        Poll::Ready(self.1.take().expect("polled once more than it should"))
    }
}

#[derive(Debug)]
struct Chunks(u8, u8, Vec<Vec<u8>>, bool);

impl Body for Chunks {
    type Chunk = Vec<u8>;
    fn poll_chunk(&mut self, _: &mut Context<'_>) -> Poll<Option<Result<Vec<u8>, Error>>> {
        if self.1 > 0 {
            self.1 -= 1;
            return Poll::Pending;
        }
        self.1 = self.0;
        if self.2.is_empty() {
            let cut = std::mem::take(&mut self.3);
            return Poll::Ready(cut.then(|| Err(Error::network("cut".into()))));
        }
        Poll::Ready(Some(Ok(self.2.remove(0))))
    }
}

#[derive(Debug)]
struct Work(u8, String);

impl Running for Work {
    fn poll_progress(&mut self, _: &mut Context<'_>) -> Poll<Progress> {
        if self.0 == 0 {
            return Poll::Ready(Progress::Done(ToolResult::ok(&*self.1)));
        }
        self.0 -= 1;
        if self.0.is_multiple_of(2) {
            Poll::Pending
        } else {
            Poll::Ready(Progress::Output(".".into()))
        }
    }
}

impl Host for World {
    type Sending = After<Result<Response<Chunks>, Error>>;
    type Body = Chunks;
    type Tool = Work;
    type Sleep = After<()>;

    fn send(&mut self, request: Request) -> Self::Sending {
        self.sent.push(request.body.expect("a prompt"));
        let answer = if self.answers.is_empty() {
            Answer::Status(false, 0)
        } else {
            self.answers.remove(0)
        };
        let delay = self.delay();
        let head = |status, retry_after, body| {
            Ok(Response {
                status,
                retry_after,
                body,
            })
        };
        let r = match answer {
            Answer::Refuse => Err(Error::network("refused".into())),
            Answer::Status(busy, wait) => head(
                if busy { 529 } else { 400 },
                (wait > 9).then(|| wait.to_string()),
                Chunks(
                    delay,
                    0,
                    vec![br#"{"error":{"message":"no"}}"#.to_vec()],
                    false,
                ),
            ),
            Answer::Reply(text, calls, stop, cut) => {
                let mut body = stream(self.claude, &text, &calls, stop).into_bytes();
                let cut = cut.map(usize::from).filter(|&c| c < body.len());
                body.truncate(cut.unwrap_or(body.len()));
                let size = usize::from(self.delay()) * 97 + 1;
                let chunks = body.chunks(size.max(50)).map(<[u8]>::to_vec).collect();
                head(200, None, Chunks(delay, 0, chunks, cut.is_some()))
            }
        };
        After(delay, Some(r))
    }

    fn call(&mut self, call: Call<'_>) -> Work {
        assert_eq!(call.name, "do");
        assert!(call.object().is_some(), "only checked input reaches a tool");
        self.started += 1;
        Work(self.delay() * 3, call.input.to_owned())
    }

    fn sleep(&mut self, time: Duration) -> After<()> {
        self.slept.push(time);
        After(self.delay(), Some(()))
    }
}

fn stream(claude: bool, text: &[String], calls: &[u8], stop: u8) -> String {
    let text = json::encode(&text.concat());
    let called = |c: u8| match c % 4 {
        0 => ("do", "{\\\"a\\\":1"),
        1 => ("nope", "{}"),
        2 => ("do", ""),
        _ => ("do", "{\\\"a\\\":1}"),
    };
    let mut out = String::new();
    let mut event = |e: String| {
        out.push_str("data: ");
        out.push_str(&e);
        out.push_str("\n\n");
    };
    if claude {
        event(r#"{"type":"message_start","message":{"id":"m","model":"c"}}"#.into());
        event(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#
                .into(),
        );
        event(format!(
            r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":{text}}}}}"#
        ));
        for (n, (name, input)) in calls.iter().map(|&c| called(c)).enumerate() {
            let n = n + 1;
            event(format!(
                r#"{{"type":"content_block_start","index":{n},"content_block":{{"type":"tool_use","id":"t{n}","name":"{name}","input":{{}}}}}}"#
            ));
            event(format!(
                r#"{{"type":"content_block_delta","index":{n},"delta":{{"type":"input_json_delta","partial_json":"{input}"}}}}"#
            ));
        }
        let stop = match stop % 4 {
            0 => "refusal",
            1 => "max_tokens",
            _ if calls.is_empty() => "end_turn",
            _ => "tool_use",
        };
        event(format!(
            r#"{{"type":"message_delta","delta":{{"stop_reason":"{stop}"}}}}"#
        ));
        event(r#"{"type":"message_stop"}"#.into());
        return out;
    }
    event(r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"i"}}"#.into());
    event(format!(
        r#"{{"type":"response.output_text.delta","output_index":0,"delta":{text}}}"#
    ));
    for (n, (name, input)) in calls.iter().map(|&c| called(c)).enumerate() {
        let n = n + 1;
        event(format!(
            r#"{{"type":"response.output_item.added","output_index":{n},"item":{{"type":"function_call","call_id":"c{n}","name":"{name}","arguments":"{input}"}}}}"#
        ));
    }
    event(match stop % 4 {
        0 => r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"content_filter"}}}"#.into(),
        1 => r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#.into(),
        _ => r#"{"type":"response.completed","response":{}}"#.into(),
    });
    out
}

fn agent(claude: bool) -> Agent {
    let provider = if claude {
        Provider::anthropic("k")
    } else {
        Provider::openai("k")
    };
    let model = Model {
        provider: Arc::new(provider),
        id: "claude-opus-5-6".into(),
        max_output: Some(100),
    };
    let tool = Tool {
        name: "do".into(),
        description: "does".into(),
        schema: r#"{"type":"object"}"#.into(),
    };
    Agent::new(
        model,
        Config {
            tools: vec![tool],
            ..Config::default()
        },
    )
}

/// One turn, cancelled after `patience` polls if it is not over by then.
fn turn(agent: &mut Agent, world: &mut World, patience: u16) -> Option<Outcome> {
    let mut cx = Context::from_waker(Waker::noop());
    let mut turn = Turn::start(agent, world, vec!["hi".into()]);
    let (mut open, mut before) = (BTreeSet::new(), agent.log().to_vec());
    let mut shown = String::new();
    for _ in 0..patience {
        let event = turn.poll_next(agent, world, &mut cx);
        agent.check();
        if agent.log().len() != before.len() {
            assert!(agent.log().starts_with(&before), "the log only grows");
            before = agent.log().to_vec();
            shown.clear();
        }
        match event {
            Poll::Ready(Event::Text(t)) => shown.push_str(&t),
            Poll::Ready(Event::Started { nth, name, .. }) => {
                assert!(name == "do" && open.insert(nth), "started once");
            }
            Poll::Ready(Event::Output { nth, .. }) => assert!(open.contains(&nth)),
            Poll::Ready(Event::Finished { nth, .. }) => {
                assert!(open.remove(&nth), "finished once");
            }
            Poll::Ready(Event::Retrying { wait, error }) => {
                assert!(error.transient && wait <= Duration::from_secs(60));
                assert_eq!(shown, "", "nothing is said twice");
            }
            Poll::Ready(Event::Done(outcome)) => {
                assert!(open.is_empty() && !agent.is_busy());
                assert!(turn.poll_next(agent, world, &mut cx).is_pending());
                return Some(outcome);
            }
            Poll::Ready(_) | Poll::Pending => {}
        }
    }
    turn.cancel(agent);
    agent.check();
    assert!(!agent.is_busy() && agent.log().starts_with(&before));
    None
}

type Input = (bool, Vec<Answer>, Vec<u8>, Vec<u16>);

/// Whatever happens: the conversation stays well-formed and only grows, each
/// call runs at most once, a turn ends once, and every request is JSON that
/// contains the one before it.
fn prop_turns((claude, answers, luck, patience): &Input) {
    let mut world = World {
        claude: *claude,
        answers: answers.clone(),
        luck: luck.clone(),
        turn: 0,
        sent: vec![],
        slept: vec![],
        started: 0,
    };
    let mut agent = agent(*claude);
    for p in patience.iter().take(4) {
        let out = turn(&mut agent, &mut world, p % 512);
        if let Some(Outcome::Failed(e)) = out {
            assert_ne!(e.message, "");
        }
        if let Some(Message::Tools(r)) = agent.log().last() {
            let cancelled = ToolResult::error(CANCELLED);
            assert!(r.contains(&cancelled) || world.sent.len() > 1);
        }
    }
    let mut before = String::new();
    for body in &world.sent {
        let doc = json::decode::<json::Raw<'_>>(body).expect("JSON").text();
        // All but the brackets closing the list and the body.
        let open = doc.trim_end_matches(['}', ']']);
        let stem = before.trim_end_matches(['}', ']']);
        assert!(open.starts_with(stem), "{doc} does not continue {before}");
        doc.clone_into(&mut before);
    }
    let calls: usize = agent
        .log()
        .iter()
        .map(|m| match m {
            Message::Assistant(r) => r.calls().count(),
            _ => 0,
        })
        .sum();
    assert!(world.started <= calls);
}

#[test]
fn turns() {
    bolero::check!().with_type::<Input>().for_each(prop_turns);
}

#[test]
fn retries_give_up() {
    for claude in [true, false] {
        let mut world = World {
            claude,
            answers: vec![Answer::Status(true, 0); 9],
            luck: vec![],
            turn: 0,
            sent: vec![],
            slept: vec![],
            started: 0,
        };
        let mut agent = agent(claude);
        let out = turn(&mut agent, &mut world, 999);
        let Some(Outcome::Failed(e)) = out else {
            panic!("{out:?}");
        };
        assert_eq!(e.message, "HTTP 529: no");
        assert_eq!(world.sent.len(), MAX_RETRIES as usize + 1);
        assert_eq!(world.slept[0] * 8, world.slept[3], "backs off");
        assert_eq!(agent.log().len(), 1, "nothing was said");
        // The server said how long.
        world.answers = vec![
            Answer::Status(true, 30),
            Answer::Reply(vec!["ok".into()], vec![], 3, None),
        ];
        assert_eq!(turn(&mut agent, &mut world, 999), Some(Outcome::Finished));
        assert_eq!(world.slept.last(), Some(&Duration::from_secs(30)));
    }
}

#[test]
fn a_cut_reply_is_kept_but_not_continued() {
    let mut world = World {
        claude: true,
        answers: vec![Answer::Reply(vec!["half a".into()], vec![3], 3, Some(330))],
        luck: vec![],
        turn: 0,
        sent: vec![],
        slept: vec![],
        started: 0,
    };
    let mut agent = agent(true);
    let out = turn(&mut agent, &mut world, 999);
    assert!(matches!(out, Some(Outcome::Failed(_))), "{out:?}");
    let Some(Message::Assistant(r)) = agent.log().last() else {
        panic!("{:?}", agent.log());
    };
    assert_eq!((r.text().as_str(), &r.stop), ("half a", &Stop::Unfinished));
    assert_eq!((world.started, world.slept.len()), (0, 0));
}

/// Results go back in the order of the calls, whichever is done first, and
/// calls nothing can run are answered without running anything.
#[test]
fn tools_in_parallel() {
    let mut world = World {
        claude: true,
        answers: vec![
            Answer::Reply(vec![], vec![3, 0, 1, 2], 3, None),
            Answer::Reply(vec!["done".into()], vec![], 3, None),
        ],
        luck: vec![3, 0, 1],
        turn: 0,
        sent: vec![],
        slept: vec![],
        started: 0,
    };
    let mut agent = agent(true);
    assert_eq!(turn(&mut agent, &mut world, 999), Some(Outcome::Finished));
    assert_eq!((world.started, world.sent.len()), (2, 2));
    let Message::Tools(r) = &agent.log()[2] else {
        panic!("{:?}", agent.log());
    };
    let errors: Vec<bool> = r.iter().map(|r| r.is_error).collect();
    assert_eq!(errors, [false, true, true, false]);
    assert_eq!(r[0], ToolResult::ok("{\"a\":1}"));
    assert_eq!(r[3], ToolResult::ok("{}"));
    let Message::Assistant(reply) = &agent.log()[1] else {
        panic!();
    };
    assert!(matches!(&reply.content[2], Block::ToolCall { input, .. } if input == "{\"a\":1"));
}
