//! The agent turn against scripted providers and probe tools (SPEC §4.7, §10.4): tool round
//! trips, parallel calls, per-call approval, cancellation, limits and malformed streams.

use std::{
    collections::VecDeque,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    task::{Context, Poll, Waker},
    thread,
};

use harness::{
    Stream,
    agent::{
        Agent, BoxStream, Bytes, CallId, Content, Conversation, Decision, Delta, Error, Message,
        ModelRequest, Provider, RawJson, Role, Stale, StopReason, Text, Tool, ToolCall, ToolCx,
        ToolEvent, ToolOutcome, ToolResult, ToolSpec, Turn, TurnEvent, Usage, echo::Echo,
    },
    next,
};

// ---- a scripted provider -------------------------------------------------------------------

/// What a scripted step does after its deltas.
#[derive(Clone, Copy)]
enum After {
    /// The stream ends (a well-formed script ends with a stop delta of its own).
    End,
    /// The stream stays pending forever, like a request waiting on the network.
    Hang,
}

struct Step {
    deltas: Vec<Delta>,
    after: After,
}

/// Yields scripted steps, one per request, and records every request's conversation.
#[derive(Clone)]
struct Script {
    steps: Arc<Mutex<VecDeque<Step>>>,
    requests: Arc<Mutex<Vec<Conversation>>>,
    dropped: Arc<AtomicUsize>,
}

impl Script {
    fn new(steps: Vec<Vec<Delta>>) -> Self {
        Self::with(steps.into_iter().map(|deltas| Step {
            deltas,
            after: After::End,
        }))
    }

    fn with(steps: impl IntoIterator<Item = Step>) -> Self {
        Self {
            steps: Arc::new(Mutex::new(steps.into_iter().collect())),
            requests: Arc::default(),
            dropped: Arc::default(),
        }
    }

    fn requests(&self) -> Vec<Conversation> {
        self.requests.lock().unwrap().clone()
    }
}

impl Provider for Script {
    fn stream(&self, request: ModelRequest<'_>) -> BoxStream<'static, Result<Delta, Error>> {
        self.requests
            .lock()
            .unwrap()
            .push(request.conversation.clone());
        let step = self.steps.lock().unwrap().pop_front();
        let (items, after) = match step {
            Some(Step { deltas, after }) => (deltas.into_iter().map(Ok).collect(), after),
            None => (
                VecDeque::from([Err(Error::Decode("script exhausted"))]),
                After::End,
            ),
        };
        Box::pin(Scripted {
            items,
            after,
            dropped: Arc::clone(&self.dropped),
        })
    }
}

struct Scripted {
    items: VecDeque<Result<Delta, Error>>,
    after: After,
    dropped: Arc<AtomicUsize>,
}

impl Stream for Scripted {
    type Item = Result<Delta, Error>;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match (self.items.pop_front(), self.after) {
            (Some(item), _) => Poll::Ready(Some(item)),
            (None, After::End) => Poll::Ready(None),
            (None, After::Hang) => Poll::Pending,
        }
    }
}

impl Drop for Scripted {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

// ---- probe tools ---------------------------------------------------------------------------

/// How a probe's stream ends once its chunks are out.
#[derive(Clone, Copy)]
enum Finish {
    Done(&'static str),
    /// The stream just ends, without the `Done` it owes.
    Silent,
    /// The stream never ends.
    Hang,
}

/// A tool that streams its chunks, then finishes as told; counts starts and drops.
#[derive(Clone)]
struct Probe {
    spec: ToolSpec,
    chunks: &'static [&'static str],
    finish: Finish,
    started: Arc<AtomicUsize>,
    dropped: Arc<AtomicUsize>,
}

impl Probe {
    #[expect(clippy::fn_params_excessive_bools, reason = "a test helper")]
    fn new(
        name: &'static str,
        needs_approval: bool,
        chunks: &'static [&'static str],
        finish: Finish,
    ) -> Self {
        Self {
            spec: ToolSpec {
                name: Text::from_static(name),
                description: Text::from_static("a probe"),
                schema: RawJson::from_static("{}"),
                needs_approval,
            },
            chunks,
            finish,
            started: Arc::default(),
            dropped: Arc::default(),
        }
    }

    fn started(&self) -> usize {
        self.started.load(Ordering::SeqCst)
    }

    fn dropped(&self) -> usize {
        self.dropped.load(Ordering::SeqCst)
    }
}

impl Tool for Probe {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn call(&self, input: RawJson, _: ToolCx) -> BoxStream<'static, ToolEvent> {
        self.started.fetch_add(1, Ordering::SeqCst);
        let mut events: VecDeque<_> = self
            .chunks
            .iter()
            .map(|c| ToolEvent::Output(Bytes::from_static(c.as_bytes())))
            .collect();
        if let Finish::Done(output) = self.finish {
            events.push_back(ToolEvent::Done(ToolOutcome {
                output: Text::from(format!("{output}{input}")),
                is_error: false,
                truncated: false,
            }));
        }
        Box::pin(ProbeStream {
            events,
            hang: matches!(self.finish, Finish::Hang),
            dropped: Arc::clone(&self.dropped),
        })
    }
}

struct ProbeStream {
    events: VecDeque<ToolEvent>,
    hang: bool,
    dropped: Arc<AtomicUsize>,
}

impl Stream for ProbeStream {
    type Item = ToolEvent;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<ToolEvent>> {
        match self.events.pop_front() {
            Some(event) => Poll::Ready(Some(event)),
            None if self.hang => Poll::Pending,
            None => Poll::Ready(None),
        }
    }
}

impl Drop for ProbeStream {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

// ---- helpers -------------------------------------------------------------------------------

fn text(s: &'static str) -> Text {
    Text::from_static(s)
}

fn id(s: &'static str) -> CallId {
    CallId::new(s)
}

fn call(call: &'static str, tool: &'static str, input: &'static str) -> ToolCall {
    ToolCall {
        id: id(call),
        name: text(tool),
        input: RawJson::from_static(input),
    }
}

fn stop(reason: StopReason) -> Delta {
    Delta::Stop {
        reason,
        usage: Usage::default(),
    }
}

/// A step that calls `(id, tool, input)` triples in one go.
fn calls(calls: &[(&'static str, &'static str, &'static str)]) -> Vec<Delta> {
    let mut deltas = Vec::new();
    for (index, (call, tool, input)) in (0..).zip(calls) {
        deltas.push(Delta::ToolCallStart {
            index,
            id: id(call),
            name: text(tool),
        });
        deltas.push(Delta::ToolCallInput {
            index,
            fragment: text(input),
        });
    }
    deltas.push(stop(StopReason::ToolUse));
    deltas
}

fn answer(s: &'static str) -> Vec<Delta> {
    vec![Delta::Text(text(s)), stop(StopReason::EndTurn)]
}

fn hi() -> Message {
    Message::user("hi")
}

/// Polls with a waker that does nothing: the test providers and tools never need waking.
fn poll(turn: &mut Turn) -> Poll<Option<Result<TurnEvent, Error>>> {
    Pin::new(turn).poll_next(&mut Context::from_waker(Waker::noop()))
}

/// Every event until the turn ends or stalls; `Err` carries the turn's error.
fn pump(turn: &mut Turn) -> Result<Vec<TurnEvent>, Error> {
    let mut events = Vec::new();
    while let Poll::Ready(Some(event)) = poll(turn) {
        events.push(event?);
    }
    Ok(events)
}

fn run(turn: &mut Turn) -> Result<Vec<TurnEvent>, Error> {
    testkit::block_on(async {
        let mut events = Vec::new();
        while let Some(event) = next(turn).await {
            events.push(event?);
        }
        Ok(events)
    })
}

#[expect(clippy::fn_params_excessive_bools, reason = "a test helper")]
fn result(call: &'static str, output: &str, is_error: bool) -> ToolResult {
    ToolResult {
        id: id(call),
        output: Text::from(output.to_owned()),
        is_error,
        truncated: false,
    }
}

/// The tool results of the message at `at`.
fn results(conversation: &Conversation, at: usize) -> Vec<ToolResult> {
    conversation.messages[at]
        .content
        .iter()
        .map(|c| match c {
            Content::ToolResult(result) => result.clone(),
            other => panic!("not a result: {other:?}"),
        })
        .collect()
}

// ---- tests ---------------------------------------------------------------------------------

#[test]
fn a_tool_round_trip() {
    let probe = Probe::new("probe", false, &["a", "b"], Finish::Done("out:"));
    let script = Script::new(vec![
        [
            vec![Delta::Text(text("looking"))],
            calls(&[("c1", "probe", "{\"q\":1}")]),
        ]
        .concat(),
        answer("done"),
    ]);
    let agent = Agent::new(script.clone()).tool(probe);
    let mut turn = agent.turn(Conversation::default(), hi());

    let events = run(&mut turn).unwrap();
    assert_eq!(
        events,
        [
            TurnEvent::Text(text("looking")),
            TurnEvent::Usage(Usage::default()),
            TurnEvent::ToolStarted(call("c1", "probe", "{\"q\":1}")),
            TurnEvent::ToolOutput(id("c1"), Bytes::from_static(b"a")),
            TurnEvent::ToolOutput(id("c1"), Bytes::from_static(b"b")),
            TurnEvent::ToolDone(result("c1", "out:{\"q\":1}", false)),
            TurnEvent::Text(text("done")),
            TurnEvent::Usage(Usage::default()),
            TurnEvent::Done(StopReason::EndTurn),
        ]
    );
    assert!(next_none(&mut turn), "fused");

    let conversation = turn.into_conversation();
    let roles: Vec<Role> = conversation.messages.iter().map(|m| m.role).collect();
    assert_eq!(
        roles,
        [Role::User, Role::Assistant, Role::User, Role::Assistant]
    );
    assert_eq!(
        conversation.messages[1].content,
        [
            Content::Text(text("looking")),
            Content::ToolCall(ToolCall {
                id: id("c1"),
                name: text("probe"),
                input: RawJson::from_static("{\"q\":1}"),
            }),
        ]
    );
    assert_eq!(
        results(&conversation, 2),
        [result("c1", "out:{\"q\":1}", false)]
    );

    // The second request carried the first step and its results.
    let requests = script.requests();
    assert_eq!(requests[0].messages.len(), 1);
    assert_eq!(requests[1].messages, conversation.messages[..3]);
}

fn next_none(turn: &mut Turn) -> bool {
    matches!(poll(turn), Poll::Ready(None))
}

#[test]
fn parallel_calls_interleave_and_commit_in_provider_order() {
    let slow = Probe::new("slow", false, &["s1", "s2"], Finish::Done("slow:"));
    let fast = Probe::new("fast", false, &["f1", "f2"], Finish::Done("fast:"));
    let script = Script::new(vec![
        calls(&[("c1", "slow", "1"), ("c2", "fast", "2")]),
        answer("ok"),
    ]);
    let agent = Agent::new(script).tool(slow).tool(fast);
    let mut turn = agent.turn(Conversation::default(), hi());
    let events = run(&mut turn).unwrap();

    let tools: Vec<&TurnEvent> = events
        .iter()
        .filter(|e| {
            matches!(
                e,
                TurnEvent::ToolStarted(_) | TurnEvent::ToolOutput(..) | TurnEvent::ToolDone(_)
            )
        })
        .collect();
    // Both started at once; then the calls take turns.
    assert_eq!(tools[0], &TurnEvent::ToolStarted(call("c1", "slow", "1")));
    assert_eq!(tools[1], &TurnEvent::ToolStarted(call("c2", "fast", "2")));
    let who: Vec<&str> = tools[2..]
        .iter()
        .map(|e| match e {
            TurnEvent::ToolOutput(call, _) => call.as_str(),
            TurnEvent::ToolDone(r) => r.id.as_str(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        who,
        ["c1", "c2", "c1", "c2", "c1", "c2"],
        "fair interleaving"
    );

    let conversation = turn.into_conversation();
    assert_eq!(
        results(&conversation, 2),
        [result("c1", "slow:1", false), result("c2", "fast:2", false)],
        "results in provider order"
    );
}

#[test]
fn a_call_finishing_first_is_still_committed_in_its_place() {
    let slow = Probe::new("slow", false, &["1", "2", "3"], Finish::Done("s"));
    let fast = Probe::new("fast", false, &[], Finish::Done("f"));
    let script = Script::new(vec![
        calls(&[("c1", "slow", "1"), ("c2", "fast", "2")]),
        answer("ok"),
    ]);
    let agent = Agent::new(script).tool(slow).tool(fast);
    let mut turn = agent.turn(Conversation::default(), hi());
    let events = run(&mut turn).unwrap();
    let done: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            TurnEvent::ToolDone(r) => Some(r.id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(done, ["c2", "c1"], "events in completion order");
    let conversation = turn.into_conversation();
    let committed = results(&conversation, 2);
    assert_eq!(committed[0].id, id("c1"));
    assert_eq!(committed[1].id, id("c2"));
}

#[test]
fn approval_is_per_call() {
    let danger = Probe::new("danger", true, &[], Finish::Done("ran:"));
    let safe = Probe::new("safe", false, &["x"], Finish::Done("ok:"));
    let script = Script::new(vec![
        calls(&[
            ("c1", "danger", "1"),
            ("c2", "safe", "2"),
            ("c3", "danger", "3"),
        ]),
        answer("fin"),
    ]);
    let agent = Agent::new(script).tool(danger.clone()).tool(safe.clone());
    let mut turn = agent.turn(Conversation::default(), hi());

    // The safe call runs at once; each dangerous call asks, in provider order.
    let first = pump(&mut turn).unwrap();
    assert_eq!(
        first,
        [
            TurnEvent::Usage(Usage::default()),
            TurnEvent::Approve(call("c1", "danger", "1")),
            TurnEvent::ToolStarted(call("c2", "safe", "2")),
            TurnEvent::Approve(call("c3", "danger", "3")),
            TurnEvent::ToolOutput(id("c2"), Bytes::from_static(b"x")),
            TurnEvent::ToolDone(result("c2", "ok:2", false)),
        ]
    );
    assert_eq!((danger.started(), safe.started()), (0, 1));
    assert!(
        matches!(poll(&mut turn), Poll::Pending),
        "stalls until decided"
    );

    assert_eq!(turn.decide(&id("nope"), Decision::Allow), Err(Stale));
    assert_eq!(
        turn.decide(&id("c2"), Decision::Allow),
        Err(Stale),
        "not awaiting approval"
    );
    assert_eq!(turn.decide(&id("c1"), Decision::Allow), Ok(()));
    assert_eq!(
        turn.decide(&id("c1"), Decision::Deny),
        Err(Stale),
        "already decided"
    );
    assert_eq!(turn.decide(&id("c3"), Decision::Deny), Ok(()));

    let rest = pump(&mut turn).unwrap();
    assert_eq!(
        rest,
        [
            TurnEvent::ToolStarted(call("c1", "danger", "1")),
            TurnEvent::ToolDone(result("c3", "denied by the user", true)),
            TurnEvent::ToolDone(result("c1", "ran:1", false)),
            TurnEvent::Text(text("fin")),
            TurnEvent::Usage(Usage::default()),
            TurnEvent::Done(StopReason::EndTurn),
        ]
    );
    assert_eq!(danger.started(), 1, "the denied call never ran");

    let conversation = turn.into_conversation();
    assert_eq!(
        results(&conversation, 2),
        [
            result("c1", "ran:1", false),
            result("c2", "ok:2", false),
            result("c3", "denied by the user", true),
        ]
    );
    assert_eq!(turn_stale_after_done(), Err(Stale));
}

/// A finished turn has nothing to decide.
fn turn_stale_after_done() -> Result<(), Stale> {
    let mut turn = Agent::new(Script::new(vec![answer("x")])).turn(Conversation::default(), hi());
    run(&mut turn).unwrap();
    turn.decide(&id("c1"), Decision::Allow)
}

#[test]
fn decide_from_another_thread_wakes_the_turn() {
    let danger = Probe::new("danger", true, &[], Finish::Done("ran:"));
    let script = Script::new(vec![calls(&[("c1", "danger", "1")]), answer("fin")]);
    let agent = Agent::new(script).tool(danger.clone());
    let turn = Arc::new(Mutex::new(agent.turn(Conversation::default(), hi())));

    let parked = Arc::new(AtomicBool::new(false));
    let (asked, answers) = mpsc::channel::<CallId>();
    let decider = {
        let (turn, parked) = (Arc::clone(&turn), Arc::clone(&parked));
        thread::spawn(move || {
            let call = answers.recv().unwrap();
            // Gate on state, not time: answer once the polling task has returned Pending.
            while !parked.load(Ordering::SeqCst) {
                thread::yield_now();
            }
            turn.lock().unwrap().decide(&call, Decision::Allow).unwrap();
        })
    };

    let events = testkit::block_on(async {
        let mut events = Vec::new();
        loop {
            let item = std::future::poll_fn(|cx| {
                let polled = Pin::new(&mut *turn.lock().unwrap()).poll_next(cx);
                if polled.is_pending() {
                    parked.store(true, Ordering::SeqCst);
                }
                polled
            })
            .await;
            let Some(event) = item else { break };
            let event = event.unwrap();
            if let TurnEvent::Approve(call) = &event {
                asked.send(call.id.clone()).unwrap();
            }
            events.push(event);
        }
        events
    });
    decider.join().unwrap();
    assert!(
        events.contains(&TurnEvent::ToolDone(result("c1", "ran:1", false))),
        "{events:?}"
    );
    assert_eq!(events.last(), Some(&TurnEvent::Done(StopReason::EndTurn)));
    assert_eq!(danger.started(), 1);
}

#[test]
fn dropping_a_turn_cancels_the_provider_stream() {
    let script = Script::with([Step {
        deltas: vec![Delta::Text(text("par"))],
        after: After::Hang,
    }]);
    let before = Conversation::new("s");
    let mut turn = Agent::new(script.clone()).turn(before.clone(), hi());
    assert!(matches!(
        poll(&mut turn),
        Poll::Ready(Some(Ok(TurnEvent::Text(_))))
    ));
    assert!(matches!(poll(&mut turn), Poll::Pending));
    assert_eq!(script.dropped.load(Ordering::SeqCst), 0);
    assert_eq!(
        turn.conversation().messages.len(),
        1,
        "the input is pending"
    );
    assert_eq!(turn.into_conversation(), before, "no partial step");
    assert_eq!(script.dropped.load(Ordering::SeqCst), 1);
}

#[test]
fn dropping_a_turn_cancels_every_tool_stream() {
    let hang = Probe::new("hang", false, &["x"], Finish::Hang);
    let script = Script::new(vec![
        calls(&[("c1", "hang", "1"), ("c2", "hang", "2")]),
        answer("never"),
    ]);
    let mut turn = Agent::new(script)
        .tool(hang.clone())
        .turn(Conversation::default(), hi());
    let events = pump(&mut turn).unwrap();
    assert_eq!(events.len(), 1 + 2 + 2, "usage, two starts, two outputs");
    assert_eq!((hang.started(), hang.dropped()), (2, 0));
    drop(turn);
    assert_eq!(hang.dropped(), 2);
}

#[test]
fn a_cancel_between_steps_leaves_a_valid_history() {
    let probe = Probe::new("probe", false, &[], Finish::Done("r:"));
    let script = Script::with([
        Step {
            deltas: calls(&[("c1", "probe", "1")]),
            after: After::End,
        },
        Step {
            deltas: vec![Delta::Text(text("thinking"))],
            after: After::Hang,
        },
    ]);
    let agent = Agent::new(script.clone()).tool(probe);
    let mut turn = agent.turn(Conversation::new("s"), hi());
    let _ = pump(&mut turn).unwrap();
    assert!(matches!(poll(&mut turn), Poll::Pending));

    let conversation = turn.into_conversation();
    let roles: Vec<Role> = conversation.messages.iter().map(|m| m.role).collect();
    assert_eq!(
        roles,
        [Role::User, Role::Assistant, Role::User],
        "complete steps only"
    );
    assert_eq!(results(&conversation, 2), [result("c1", "r:1", false)]);
    assert_eq!(
        script.dropped.load(Ordering::SeqCst),
        2,
        "both provider streams are gone"
    );
}

#[test]
fn max_steps_bounds_the_loop() {
    let probe = Probe::new("probe", false, &[], Finish::Done("r:"));
    let script = Script::new(vec![
        calls(&[("c1", "probe", "1")]),
        calls(&[("c2", "probe", "1")]),
        calls(&[("c3", "probe", "1")]),
    ]);
    let agent = Agent::new(script.clone())
        .tool(probe.clone())
        .max_steps(2.try_into().unwrap());
    let mut turn = agent.turn(Conversation::default(), hi());
    let mut events = Vec::new();
    let error = loop {
        match poll(&mut turn) {
            Poll::Ready(Some(Ok(event))) => events.push(event),
            Poll::Ready(Some(Err(error))) => break error,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(error, Error::Limit("max steps"));
    assert_eq!(probe.started(), 2);
    assert_eq!(script.requests().len(), 2, "no third request");
    assert!(next_none(&mut turn));
    assert_eq!(
        turn.into_conversation().messages.len(),
        1 + 2 * 2,
        "two complete steps"
    );
}

#[test]
fn the_fragment_total_is_capped() {
    let big: &'static str = Box::leak("x".repeat((4 << 20) + 1).into_boxed_str());
    let script = Script::new(vec![vec![
        Delta::ToolCallStart {
            index: 0,
            id: id("c1"),
            name: text("probe"),
        },
        Delta::ToolCallInput {
            index: 0,
            fragment: text(big),
        },
        stop(StopReason::ToolUse),
    ]]);
    let probe = Probe::new("probe", false, &[], Finish::Done(""));
    let mut turn = Agent::new(script)
        .tool(probe.clone())
        .turn(Conversation::default(), hi());
    assert_eq!(pump(&mut turn), Err(Error::Limit("tool call input")));
    assert_eq!(probe.started(), 0);
}

#[test]
fn malformed_steps_end_the_turn_with_an_error() {
    let probe = Probe::new("probe", false, &[], Finish::Done(""));
    let cases: [(Vec<Delta>, Error); 5] = [
        (
            vec![
                Delta::ToolCallStart {
                    index: 0,
                    id: id("c1"),
                    name: text("probe"),
                },
                Delta::ToolCallStart {
                    index: 1,
                    id: id("c1"),
                    name: text("probe"),
                },
                stop(StopReason::ToolUse),
            ],
            Error::Decode("duplicate tool call"),
        ),
        (
            calls(&[("c1", "probe", "{\"a\":")]),
            Error::Decode("invalid json"),
        ),
        (
            vec![Delta::Text(text("part"))],
            Error::Decode("stream ended without stop"),
        ),
        (
            vec![Delta::ToolCallInput {
                index: 5,
                fragment: text("{}"),
            }],
            Error::Decode("input for an unknown tool call"),
        ),
        (
            vec![stop(StopReason::ToolUse)],
            Error::Decode("stop reason disagrees with the tool calls"),
        ),
    ];
    for (deltas, expected) in cases {
        let before = Conversation::new("s");
        let mut turn = Agent::new(Script::new(vec![deltas]))
            .tool(probe.clone())
            .turn(before.clone(), hi());
        let mut error = None;
        while let Poll::Ready(Some(item)) = poll(&mut turn) {
            if let Err(e) = item {
                error = Some(e);
            }
        }
        assert_eq!(error, Some(expected));
        assert!(next_none(&mut turn), "fused after an error");
        assert_eq!(turn.into_conversation(), before, "no partial step is kept");
    }
    assert_eq!(probe.started(), 0, "nothing ran");
}

#[test]
fn a_provider_error_ends_the_turn() {
    let script = Script::with([]);
    let mut turn = Agent::new(script).turn(Conversation::default(), hi());
    assert_eq!(pump(&mut turn), Err(Error::Decode("script exhausted")));
}

#[test]
fn a_tool_stream_without_done_is_an_error_result() {
    let silent = Probe::new("silent", false, &["x"], Finish::Silent);
    let script = Script::new(vec![calls(&[("c1", "silent", "1")]), answer("ok")]);
    let mut turn = Agent::new(script)
        .tool(silent)
        .turn(Conversation::default(), hi());
    let events = run(&mut turn).unwrap();
    assert!(
        events.contains(&TurnEvent::ToolDone(result(
            "c1",
            "the tool ended without a result",
            true
        ))),
        "{events:?}"
    );
    let conversation = turn.into_conversation();
    assert_eq!(
        results(&conversation, 2),
        [result("c1", "the tool ended without a result", true)]
    );
}

#[test]
fn a_call_without_input_runs_with_an_empty_object() {
    let probe = Probe::new("probe", false, &[], Finish::Done("in:"));
    let script = Script::new(vec![
        vec![
            Delta::ToolCallStart {
                index: 0,
                id: id("c1"),
                name: text("probe"),
            },
            stop(StopReason::ToolUse),
        ],
        answer("ok"),
    ]);
    let mut turn = Agent::new(script)
        .tool(probe)
        .turn(Conversation::default(), hi());
    let events = run(&mut turn).unwrap();
    assert!(
        events.contains(&TurnEvent::ToolDone(result("c1", "in:{}", false))),
        "{events:?}"
    );
}

#[test]
fn max_tokens_and_refusal_end_the_turn() {
    for reason in [StopReason::MaxTokens, StopReason::Refusal] {
        let script = Script::new(vec![vec![Delta::Text(text("cut")), stop(reason.clone())]]);
        let mut turn = Agent::new(script).turn(Conversation::default(), hi());
        let events = run(&mut turn).unwrap();
        assert_eq!(events.last(), Some(&TurnEvent::Done(reason)));
        assert_eq!(turn.into_conversation().messages.len(), 2);
    }
}

#[test]
fn the_echo_provider_echoes_text_even_when_it_looks_like_a_tool_call() {
    let probe = Probe::new("probe", false, &[], Finish::Done(""));
    let mut turn = Agent::new(Echo)
        .tool(probe.clone())
        .turn(Conversation::default(), Message::user("@probe {}"));
    let events = run(&mut turn).unwrap();
    assert_eq!(probe.started(), 0);
    assert_eq!(
        events,
        [
            TurnEvent::Text(text("@probe {}")),
            TurnEvent::Usage(Usage::default()),
            TurnEvent::Done(StopReason::EndTurn),
        ]
    );
}

#[test]
fn an_unknown_tool_is_an_error_result_and_the_other_calls_run() {
    let probe = Probe::new("probe", false, &[], Finish::Done("ok:"));
    let script = Script::new(vec![
        calls(&[("c1", "missing", "{}"), ("c2", "probe", "{}")]),
        answer("done"),
    ]);
    let mut turn = Agent::new(script)
        .tool(probe.clone())
        .turn(Conversation::default(), hi());
    let events = run(&mut turn).unwrap();
    assert_eq!(probe.started(), 1);
    assert!(
        events.contains(&TurnEvent::ToolDone(result(
            "c1",
            "unknown tool `missing`",
            true
        ))),
        "{events:?}"
    );
    assert_eq!(events.last(), Some(&TurnEvent::Done(StopReason::EndTurn)));
    let conversation = turn.into_conversation();
    assert_eq!(
        results(&conversation, 2),
        [
            result("c1", "unknown tool `missing`", true),
            result("c2", "ok:{}", false)
        ],
        "one result per call, in provider order"
    );
}

#[test]
fn a_call_id_is_unique_over_the_whole_turn() {
    let probe = Probe::new("probe", true, &[], Finish::Done("ok:"));
    let script = Script::new(vec![
        calls(&[("c1", "probe", "{\"n\":1}")]),
        calls(&[("c1", "probe", "{\"n\":2}")]),
    ]);
    let mut turn = Agent::new(script)
        .tool(probe.clone())
        .turn(Conversation::default(), hi());
    assert!(matches!(
        poll(&mut turn),
        Poll::Ready(Some(Ok(TurnEvent::Usage(_))))
    ));
    assert!(matches!(
        poll(&mut turn),
        Poll::Ready(Some(Ok(TurnEvent::Approve(_))))
    ));
    turn.decide(&id("c1"), Decision::Allow).unwrap();
    let mut error = None;
    while let Poll::Ready(Some(item)) = poll(&mut turn) {
        if let Err(e) = item {
            error = Some(e);
        }
    }
    assert_eq!(error, Some(Error::Decode("duplicate tool call")));
    assert_eq!(probe.started(), 1, "the reused id never reached approval");
    assert_eq!(turn.decide(&id("c1"), Decision::Allow), Err(Stale));
}

#[test]
fn a_tool_call_cut_by_the_token_limit_ends_the_turn_with_that_reason() {
    let probe = Probe::new("probe", false, &[], Finish::Done(""));
    let script = Script::new(vec![vec![
        Delta::Text(text("starting")),
        Delta::ToolCallStart {
            index: 0,
            id: id("c1"),
            name: text("probe"),
        },
        Delta::ToolCallInput {
            index: 0,
            fragment: text("{\"a\":"),
        },
        stop(StopReason::MaxTokens),
    ]]);
    let mut turn = Agent::new(script)
        .tool(probe.clone())
        .turn(Conversation::default(), hi());
    let events = run(&mut turn).unwrap();
    assert_eq!(events.last(), Some(&TurnEvent::Done(StopReason::MaxTokens)));
    assert_eq!(probe.started(), 0);
    assert_eq!(turn.into_conversation().messages.len(), 2);
}
