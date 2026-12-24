//! The loop against a server, tools and a user that do anything they like.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use bolero::TypeGenerator;
use llm::testing::{self, Script};
use llm::{Block, Call, Error, Message, Provider, Request, Stop, Tool, ToolResult};

use crate::{
    Agent, Body, CANCELLED, Config, Event, Host, MAX_RETRIES, Model, Outcome, Progress, Response,
    Running, Step, Turn,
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
    /// How many pieces of a body were read, and how many when it was last asked.
    read: Rc<Cell<usize>>,
    read_before: usize,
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
struct Chunks(u8, u8, Vec<Vec<u8>>, bool, Rc<Cell<usize>>);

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
        self.4.set(self.4.get() + 1);
        Poll::Ready(Some(Ok(self.2.remove(0))))
    }
}

#[derive(Debug)]
struct Work(u8, String);

impl Running for Work {
    fn poll_progress(&mut self, _: &mut Context<'_>) -> Poll<Progress> {
        if self.0 == 0 {
            return Poll::Ready(Progress::Done(ToolResult::ok(&*self.1), String::new()));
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
        self.read_before = self.read.get();
        let read = Rc::clone(&self.read);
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
                    read,
                ),
            ),
            Answer::Reply(text, calls, stop, cut) => {
                let mut body = stream(self.claude, &text, &calls, stop).into_bytes();
                let cut = cut.map(usize::from).filter(|&c| c < body.len());
                body.truncate(cut.unwrap_or(body.len()));
                let size = usize::from(self.delay()) * 97 + 1;
                let chunks = body.chunks(size.max(50)).map(<[u8]>::to_vec).collect();
                head(200, None, Chunks(delay, 0, chunks, cut.is_some(), read))
            }
        };
        After(delay, Some(r))
    }

    fn call(&mut self, call: Call<'_>, _: &Agent) -> Work {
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
    let call = |c: &u8| match c % 4 {
        0 => ("do", "{\"a\":1"),
        1 => ("nope", "{}"),
        2 => ("do", ""),
        _ => ("do", "{\"a\":1}"),
    };
    let script = Script {
        thinking: text.get(2).cloned().into_iter().collect(),
        text: text.to_vec(),
        calls: (calls.iter().map(call))
            .map(|(name, input)| (name.to_owned(), input.to_owned()))
            .collect(),
        cut: stop % 4 == 1,
        ..Script::default()
    };
    let protocol = if claude { "anthropic" } else { "openai" };
    let mut events = testing::events(protocol, &script, &mut |s| json::encode(s));
    if stop.is_multiple_of(4) && claude {
        let refused = r#"{"type":"message_delta","delta":{"stop_reason":"refusal"}}"#;
        events.insert(events.len() - 1, refused.to_owned());
    }
    testing::body(&events)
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
        window: None,
        dear: None,
        effort: None,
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
/// `more` is said at some point, if it comes to that.
fn turn(
    agent: &mut Agent,
    world: &mut World,
    patience: u16,
    mut more: Option<u16>,
) -> Option<Outcome> {
    let mut cx = Context::from_waker(Waker::noop());
    let mut turn = Turn::start(agent, world, vec!["hi".into()]);
    let (mut open, mut before) = (BTreeSet::new(), agent.log().to_vec());
    if agent.is_compacting() {
        before.pop();
    }
    // What was shown of a reply that is not in the log; pieces up to `kept`
    // are of one that is, though they may show only after it got there.
    let (mut shown, mut kept) = (String::new(), 0);
    for at in 0..patience {
        let asked = world.sent.len();
        if more.take_if(|m| *m <= at).is_some() {
            agent.steer("more".into());
        }
        let event = turn.poll_next(agent, world, &mut cx);
        agent.check();
        if agent.log().len() != before.len() {
            assert!(agent.log().starts_with(&before), "the log only grows");
            // (What asks for a summary stays only if there is one.)
            if !agent.is_compacting() {
                before = agent.log().to_vec();
            }
            shown.clear();
            kept = if world.sent.len() > asked {
                world.read_before
            } else {
                world.read.get()
            };
        }
        match event {
            Poll::Ready(Event::Text(t)) if world.read.get() > kept => shown.push_str(&t),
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
            Poll::Ready(Event::Heard) => {
                assert!(open.is_empty(), "calls come first");
                assert_eq!(agent.waiting(), 0);
                assert_eq!(agent.log().last(), Some(&Message::user("more")));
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

/// Sum the conversation up, or try to for `patience` polls: nothing of it
/// shows, and either the model goes on from the summary or all is as it was.
fn compact(agent: &mut Agent, world: &mut World, patience: u16) -> bool {
    let mut cx = Context::from_waker(Waker::noop());
    let (before, seen) = (agent.log().to_vec(), agent.context().to_vec());
    let mut turn = Turn::compact(agent, world, None);
    agent.steer("meanwhile".into());
    let mut done = None;
    for _ in 0..patience {
        let event = turn.poll_next(agent, world, &mut cx);
        agent.check();
        match event {
            Poll::Ready(Event::Done(outcome)) => {
                done = Some(outcome);
                break;
            }
            Poll::Ready(Event::Retrying { .. }) | Poll::Pending => {}
            Poll::Ready(event) => panic!("{event:?} shows"),
        }
    }
    assert_eq!(agent.waiting(), 1, "it is not part of the summary");
    if done.is_none() {
        turn.cancel(agent);
    }
    agent.check();
    assert!(!agent.is_busy() && agent.log().starts_with(&before));
    let made = done == Some(Outcome::Finished);
    if made {
        let [Message::User(_), Message::Assistant(reply), summary] = &agent.log()[before.len()..]
        else {
            panic!("{:?}", agent.log());
        };
        assert_eq!(agent.context(), std::slice::from_ref(summary));
        let Message::User(parts) = summary else {
            panic!("{summary:?}");
        };
        let [llm::Part::Text(text)] = &parts[..] else {
            panic!("{parts:?}");
        };
        assert!(text.ends_with(reply.text().trim()));
    } else {
        assert_eq!((agent.log(), agent.context()), (&before[..], &seen[..]));
    }
    made
}

/// `body` has all of `before`, and then more.
fn continues(body: &str, before: &str) {
    assert!(
        is_continued(body, before),
        "{body} does not continue {before}"
    );
}

fn is_continued(body: &str, before: &str) -> bool {
    let doc = json::decode::<json::Raw<'_>>(body).expect("JSON").text();
    // All but the brackets closing the list and the body.
    let open = doc.trim_end_matches(['}', ']']);
    let stem = before.trim_end_matches(['}', ']']);
    open.starts_with(stem)
}

fn is_summary(parts: &[llm::Part]) -> bool {
    matches!(parts, [llm::Part::Text(text), ..] if text.starts_with("The conversation so far, "))
}

type Input = (bool, Vec<Answer>, Vec<u8>, Vec<u16>);

/// Whatever happens: the conversation stays well-formed and only grows, each
/// call runs at most once, a turn ends once, and every request is JSON that
/// contains the one before it, unless that was summed up.
fn prop_turns((claude, answers, luck, patience): &Input) {
    let mut world = World {
        claude: *claude,
        answers: answers.clone(),
        luck: luck.clone(),
        turn: 0,
        sent: vec![],
        slept: vec![],
        started: 0,
        read: Rc::default(),
        read_before: 0,
    };
    let mut agent = agent(*claude);
    // With so small a window it sums up all the time.
    let small = luck.first().is_some_and(|n| n % 4 == 3);
    agent.set_model(Model {
        window: small.then_some(50),
        ..agent.model().clone()
    });
    let summaries = |agent: &Agent| {
        let log = agent.log().iter();
        log.filter(|m| matches!(m, Message::User(p) if is_summary(p)))
            .count()
    };
    let mut chain = String::new();
    for p in patience.iter().take(6) {
        // (Only what a provider was asked is worth a summary.)
        if p % 4 == 3 && !agent.log().is_empty() {
            let asked = world.sent.len();
            let made = compact(&mut agent, &mut world, p % 512);
            for body in world.sent.drain(asked..) {
                continues(&body, &chain);
            }
            if made {
                chain.clear();
            }
            continue;
        }
        let (asked, had) = (world.sent.len(), summaries(&agent));
        let more = (p % 3 > 0).then_some(p / 512);
        let out = turn(&mut agent, &mut world, p % 512, more);
        if let Some(Outcome::Failed(e)) = out {
            assert_ne!(e.message, "");
        }
        if let Some(Message::Tools(r)) = agent.log().last() {
            let cancelled = ToolResult::error(CANCELLED);
            assert!(r.contains(&cancelled) || world.sent.len() > 1);
        }
        let mut anew = 0;
        for body in &world.sent[asked..] {
            // (What asks for a summary is gone with the next request.)
            if body.contains("Pause the work and sum up") {
                continues(body, &chain);
                continue;
            }
            anew += usize::from(!is_continued(body, &chain));
            body.clone_into(&mut chain);
        }
        assert_eq!(anew, summaries(&agent) - had, "only summaries start over");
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
    let check = bolero::check!();
    // One conversation of a megabyte can take Miri many minutes.
    #[cfg(miri)]
    let check = check.with_max_len(1024);
    check.with_type::<Input>().for_each(prop_turns);
}

/// Runs `test` once for every way to answer what it asks: `pick(n)` is each
/// of `0..n` in turn. How often that was.
fn every(mut test: impl FnMut(&mut dyn FnMut(usize) -> usize)) -> usize {
    // What was picked, of how many.
    let mut path: Vec<(usize, usize)> = Vec::new();
    let mut runs = 0;
    loop {
        let mut at = 0;
        test(&mut |n| {
            if at == path.len() {
                path.push((0, n));
            }
            assert_eq!(path[at].1, n, "it asks the same again");
            at += 1;
            path[at - 1].0
        });
        assert_eq!(at, path.len(), "it asks the same again");
        runs += 1;
        // The last one that is not through goes on.
        while path.pop_if(|(k, n)| *k + 1 == *n).is_some() {}
        match path.last_mut() {
            Some((k, _)) => *k += 1,
            None => return runs,
        }
    }
}

/// Not a sample: every conversation of two turns with up to three answers of
/// each kind, stopped, steered or summed up at every point that differs.
#[test]
fn every_small_conversation() {
    // Under Miri half a dozen of those with one answer less, seconds each.
    let most = if cfg!(miri) { 2 } else { 3 };
    let mut nth = 0_u32;
    let runs = every(|pick| {
        let claude = pick(2) == 0;
        // The first also decides whether the model's window is small.
        let luck = [vec![0], vec![1, 2], vec![3, 0, 1]][pick(3)].clone();
        let answers = (0..pick(most + 1)).map(|_| match pick(7) {
            0 => Answer::Refuse,
            1 => Answer::Status(true, 12),
            2 => Answer::Status(false, 0),
            3 => Answer::Reply(vec!["a".into()], vec![], 3, None),
            4 => Answer::Reply(vec!["b".into()], vec![3, 1], 3, None),
            5 => Answer::Reply(vec![], vec![0, 3], 1, None),
            _ => Answer::Reply(vec!["cut".into()], vec![3], 3, Some(300)),
        });
        let answers = answers.collect();
        // (See `prop_turns`: not stopped, steered at once and late, stopped
        // early and late, summed up.)
        let turn = |k| [510, 508, 5 * 512 + 508, 2, 9, 511][k];
        let turns = vec![turn(pick(6)), turn(pick(6))];
        nth += 1;
        if !cfg!(miri) || nth.is_multiple_of(1999) {
            prop_turns(&(claude, answers, luck, turns));
        }
    });
    let answers: usize = [1, 7, 49, 343][..=most].iter().sum();
    assert_eq!(runs, 2 * 3 * answers * 36);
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
            read: Rc::default(),
            read_before: 0,
        };
        let mut agent = agent(claude);
        let out = turn(&mut agent, &mut world, 999, None);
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
        assert_eq!(
            turn(&mut agent, &mut world, 999, None),
            Some(Outcome::Finished)
        );
        assert_eq!(world.slept.last(), Some(&Duration::from_secs(30)));
    }
}

#[test]
fn a_cut_reply_goes_on_without_its_calls() {
    // In the middle of a call.
    let whole = stream(true, &["half a".into()], &[3], 3);
    let cut = whole.find("input_json").map(|at| at as u16);
    let mut world = World {
        claude: true,
        answers: vec![Answer::Reply(vec!["half a".into()], vec![3], 3, cut)],
        luck: vec![],
        turn: 0,
        sent: vec![],
        slept: vec![],
        started: 0,
        read: Rc::default(),
        read_before: 0,
    };
    let mut agent = agent(true);
    let out = turn(&mut agent, &mut world, 999, None);
    // (Then the server refuses.)
    assert!(matches!(out, Some(Outcome::Failed(_))), "{out:?}");
    let [_, Message::Assistant(r), Message::User(on)] = agent.log() else {
        panic!("{:?}", agent.log());
    };
    assert_eq!((r.text().as_str(), &r.stop), ("half a", &Stop::Unfinished));
    assert_ne!(on[0], "hi".into());
    assert_eq!((world.started, world.slept.len()), (0, 1));
    assert!(world.sent[1].contains("half a") && !world.sent[1].contains("tool_use"));
}

/// What is said while tools run goes along with their results; what is said
/// too late for that stays behind.
#[test]
fn steering() {
    for claude in [true, false] {
        let mut world = World {
            claude,
            answers: vec![
                Answer::Reply(vec![], vec![3], 3, None),
                Answer::Reply(vec!["done".into()], vec![], 3, None),
            ],
            luck: vec![],
            turn: 0,
            sent: vec![],
            slept: vec![],
            started: 0,
            read: Rc::default(),
            read_before: 0,
        };
        let mut agent = agent(claude);
        let mut cx = Context::from_waker(Waker::noop());
        let mut turn = Turn::start(&mut agent, &mut world, vec!["hi".into()]);
        let mut seen = Vec::new();
        loop {
            match turn.poll_next(&mut agent, &mut world, &mut cx) {
                Poll::Ready(Event::Started { .. }) => {
                    agent.steer("a".into());
                    agent.steer("b".into());
                }
                Poll::Ready(e @ (Event::Finished { .. } | Event::Heard)) => seen.push(e),
                Poll::Ready(Event::Text(_)) => agent.steer("late".into()),
                Poll::Ready(Event::Done(_)) => break,
                Poll::Ready(_) | Poll::Pending => {}
            }
        }
        assert!(matches!(seen[..], [Event::Finished { .. }, Event::Heard]));
        let said = Message::User(vec!["a".into(), "b".into()]);
        assert_eq!(agent.log()[3], said);
        assert_eq!((agent.log().len(), agent.waiting()), (5, 1));
        assert!(matches!(agent.prompt(vec!["late".into()]), Step::Send(_)) && agent.waiting() == 0);
    }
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
        read: Rc::default(),
        read_before: 0,
    };
    let mut agent = agent(true);
    assert_eq!(
        turn(&mut agent, &mut world, 999, None),
        Some(Outcome::Finished)
    );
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
    assert!(matches!(&reply.content[1], Block::ToolCall { input, .. } if input == "{\"a\":1"));
}

/// What is asked for a summary is one more message to a conversation the
/// provider knows, and the next request has the summary and not much else.
#[test]
fn a_summary_takes_the_place_of_what_it_sums_up() {
    for claude in [true, false] {
        let mut world = World {
            claude,
            answers: vec![
                Answer::Reply(vec!["long story".into()], vec![], 3, None),
                Answer::Status(true, 0),
                Answer::Reply(vec!["in short".into()], vec![], 3, None),
                Answer::Reply(vec!["ok".into()], vec![], 3, None),
                // No summary: a call, nothing, half of one.
                Answer::Reply(vec!["let me".into()], vec![3], 3, None),
                Answer::Reply(vec![], vec![], 3, None),
                Answer::Reply(vec!["half".into()], vec![], 1, None),
            ],
            luck: vec![],
            turn: 0,
            sent: vec![],
            slept: vec![],
            started: 0,
            read: Rc::default(),
            read_before: 0,
        };
        let mut agent = agent(claude);
        turn(&mut agent, &mut world, 999, None);
        assert!(compact(&mut agent, &mut world, 999));
        turn(&mut agent, &mut world, 999, None);
        let [_, _, asked, after] = &world.sent[..] else {
            panic!("{:?}", world.sent);
        };
        continues(asked, &world.sent[0]);
        assert!(!after.contains("long story") && after.contains("in short"));
        for _ in 0..3 {
            assert!(!compact(&mut agent, &mut world, 999));
        }
        assert_eq!(world.started, 0);
    }
}

/// Before the model has more to read than it can, a turn sums up and goes on:
/// between two steps, or ahead of what the user says, which stays as it is.
#[test]
fn a_full_window_is_summed_up_in_the_turn() {
    for claude in [true, false] {
        let mut world = World {
            claude,
            answers: vec![
                Answer::Reply(vec!["long story".into()], vec![3], 3, None),
                Answer::Reply(vec!["in short".into()], vec![], 3, None),
                Answer::Reply(vec!["ok".into()], vec![], 3, None),
                Answer::Reply(vec!["shorter".into()], vec![], 3, None),
                Answer::Reply(vec!["done".into()], vec![], 3, None),
                Answer::Status(false, 0),
            ],
            luck: vec![],
            turn: 0,
            sent: vec![],
            slept: vec![],
            started: 0,
            read: Rc::default(),
            read_before: 0,
        };
        let mut agent = agent(claude);
        agent.set_model(Model {
            window: Some(50),
            ..agent.model().clone()
        });
        for n in 1..=2 {
            let out = turn(&mut agent, &mut world, 999, None);
            assert_eq!(out, Some(Outcome::Finished));
            assert_eq!(world.sent.len(), [3, 5][n - 1]);
            assert_eq!(agent.context().len(), 2);
            let Message::User(parts) = &agent.context()[0] else {
                panic!("{:?}", agent.context());
            };
            assert!(is_summary(parts) && parts.len() == 2);
            assert_eq!(parts[1] == "hi".into(), n == 2);
        }
        continues(&world.sent[1], &world.sent[0]);
        assert!(!world.sent[2].contains("long story") && world.sent[2].contains("in short"));
        assert!(!world.sent[3].contains(r#""hi""#), "it is said once");
        // No summary, no turn; what was said stays.
        let out = turn(&mut agent, &mut world, 999, None);
        assert!(matches!(out, Some(Outcome::Failed(_))));
        assert_eq!(agent.log().last(), Some(&Message::user("hi")));
        assert_eq!(world.started, 1);
    }
}

fn world(claude: bool, answers: Vec<Answer>) -> World {
    World {
        claude,
        answers,
        luck: vec![],
        turn: 0,
        sent: vec![],
        slept: vec![],
        started: 0,
        read: Rc::default(),
        read_before: 0,
    }
}

/// From how much on a conversation is summed up, for windows of all sizes.
#[test]
fn a_conversation_is_full_well_before_the_window_is() {
    let full = |window, dear| {
        let model = agent(true).model().clone();
        Model {
            window,
            dear,
            ..model
        }
        .full()
    };
    assert_eq!(full(Some(1_000_000), None), 250_000);
    assert_eq!(full(Some(1_050_000), Some(272_000)), 244_800);
    assert_eq!(full(Some(1_000_000), Some(100_000)), 90_000);
    assert_eq!(full(Some(200_000), None), 100_000);
    assert_eq!(full(Some(32_000), None), 25_600);
    assert_eq!(full(None, None), 100_000);
    assert_eq!(full(Some(u64::MAX), Some(u64::MAX)), u64::MAX / 100);
}

/// A reply that ran into its limit goes on, but not for ever.
#[test]
fn long_replies_go_on() {
    for claude in [true, false] {
        let long = |calls: &[u8]| Answer::Reply(vec!["and".into()], calls.to_vec(), 1, None);
        let end = Answer::Reply(vec!["end".into()], vec![], 3, None);
        let mut host = world(claude, vec![long(&[]), long(&[]), long(&[0]), end]);
        let mut talk = agent(claude);
        let out = turn(&mut talk, &mut host, 999, None);
        assert_eq!((out, host.started), (Some(Outcome::Finished), 0));
        assert_eq!(host.sent.len(), 4);
        for calls in [&[][..], &[3, 0]] {
            let mut host = world(claude, vec![long(calls); 9]);
            let out = turn(&mut talk, &mut host, 999, None);
            assert_eq!((out, host.sent.len()), (Some(Outcome::Length), 4));
            assert_eq!(host.started, 0, "half a reply does nothing");
        }
    }
}

/// The same calls with the same results: the model is told, then stopped.
#[test]
fn going_in_circles_ends() {
    let same = || Answer::Reply(vec![], vec![3], 3, None);
    let mut host = world(true, (0..99).map(|_| same()).collect());
    let mut talk = agent(true);
    let out = turn(&mut talk, &mut host, 9999, None);
    assert!(matches!(out, Some(Outcome::Stopped(_))), "{out:?}");
    assert_eq!(host.started, 10);
    let told = talk.log()[1..].iter();
    let told = told.filter(|m| matches!(m, Message::User(_)));
    assert_eq!(told.count(), 1);
    // Another call in between, and it counts anew.
    let mut answers: Vec<_> = (0..4).map(|_| same()).collect();
    answers.push(Answer::Reply(vec![], vec![1], 3, None));
    answers.extend((0..4).map(|_| same()));
    answers.push(Answer::Reply(vec!["done".into()], vec![], 3, None));
    let mut host = world(true, answers);
    let mut talk = agent(true);
    let out = turn(&mut talk, &mut host, 9999, None);
    assert_eq!((out, host.started), (Some(Outcome::Finished), 8));
}

/// More than the model reads: the new results are cut, then all is; the
/// conversation goes on, and the window is known from then on.
#[test]
fn a_conversation_too_long_is_cut() {
    let mut show = |_: llm::Delta<'_>| {};
    for claude in [true, false] {
        let mut talk = agent(claude);
        let replies = |text: &str, calls: &[u8]| stream(claude, &[text.into()], calls, 3);
        assert!(matches!(talk.prompt(vec!["hi".into()]), Step::Send(_)));
        let step = talk.bytes(replies("look", &[3]).as_bytes(), &mut show);
        assert!(matches!(step, Some(Step::Run)));
        let huge = format!("{}end", "\u{e9}".repeat(50_000));
        let step = talk.result(0, ToolResult::ok(&*huge));
        assert!(matches!(step, Some(Step::Send(_))));
        let refuse = || {
            let body = br#"{"error":{"message":"prompt is too long: 9 tokens > 8 maximum"}}"#;
            Some(Error::status(400, None, body))
        };
        let mut sizes = Vec::new();
        for _ in 0..3 {
            let Step::Send(request) = talk.ended(refuse()) else {
                panic!("it asks again");
            };
            talk.check();
            let body = request.body.unwrap();
            assert!(body.contains("end") && body.contains("hi"));
            sizes.push(body.len());
        }
        assert!(sizes[0] < 10_000 && sizes[1] < 3_000, "{sizes:?}");
        assert_eq!(talk.context().len(), 1, "it starts over");
        assert!(talk.model().window.is_some());
        let Step::Done(Outcome::Failed(e)) = talk.ended(refuse()) else {
            panic!("there is nothing left to cut");
        };
        assert!(e.too_long && !talk.is_busy());
    }
}

/// Going back undoes summaries made since, a fork goes its own way, and
/// neither disturbs what the provider has in its cache.
#[test]
fn going_back_and_apart() {
    for claude in [true, false] {
        let says = |text: &str| Answer::Reply(vec![text.into()], vec![], 3, None);
        let answers = ["one", "GIST", "two", "other", "fork"].map(says);
        let mut host = world(claude, answers.into());
        let mut talk = agent(claude);
        turn(&mut talk, &mut host, 999, None);
        let (first, before) = (talk.log().len(), talk.context().to_vec());
        assert!(compact(&mut talk, &mut host, 999));
        turn(&mut talk, &mut host, 999, None);
        let mut fork = talk.fork("elsewhere");
        assert_eq!((fork.log(), fork.context()), (talk.log(), talk.context()));
        talk.rewind(first);
        talk.check();
        assert_eq!(talk.context(), before, "the summary is undone");
        turn(&mut talk, &mut host, 999, None);
        assert_eq!(fork.log().len(), first + 3 + 2, "it did not hear that");
        turn(&mut fork, &mut host, 999, None);
        fork.check();
        let [first, _, second, back, forked] = &host.sent[..] else {
            panic!("{:?}", host.sent);
        };
        continues(back, first);
        continues(forked, second);
        assert!(!back.contains("GIST") && !forked.contains("other"));
        // In the middle of a turn, with a tool at work.
        let step = talk.prompt(vec!["do".into()]);
        assert!(matches!(step, Step::Send(_)));
        talk.bytes(
            stream(claude, &[], &[3, 3], 3).as_bytes(),
            &mut |_: llm::Delta<'_>| {},
        );
        talk.result(1, ToolResult::ok("done"));
        let fork = talk.fork("elsewhere");
        fork.check();
        let results = vec![ToolResult::ok("elsewhere"), ToolResult::ok("done")];
        assert_eq!(fork.log().last(), Some(&Message::Tools(results)));
        assert!(talk.is_busy() && !fork.is_busy());
        talk.rewind(0);
        assert!(talk.log().is_empty() && !talk.is_busy());
    }
}
