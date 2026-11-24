//! The built-in providers against recorded wire bodies (SPEC §4.7, §10.4).
//!
//! Responses are hand-written API bodies from `tests/fixtures/providers/` replayed through the
//! scripted transport, split at awkward byte boundaries; the request bodies are compared with
//! golden files; `Agent::turn` runs a tool round trip over each provider. No network.

#![cfg(all(feature = "anthropic", feature = "openai"))]

use std::{
    collections::VecDeque,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
};

use harness::{
    Stream,
    agent::{
        Agent, ApiKind, BoxStream, CallId, Content, Conversation, Credentials, Delta, Error,
        Message, ModelRequest, Provider, RawJson, Role, Secret, StopReason, Text, Tool, ToolCall,
        ToolCx, ToolEvent, ToolOutcome, ToolResult, ToolSpec, TurnEvent, Usage,
        anthropic::Anthropic, openai::OpenAi,
    },
    net::{
        Body, BoxFuture, Bytes, Client, Config, Headers, Kind, Method, Request, Response, Status,
        Transport, Version,
        testing::{MockTransport, Reply, Seen},
    },
    next,
    rt::block_on,
};

const KEY: &str = "sk-test-key-0123456789";

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!("fixtures/providers/", $name))
    };
}

// ---- helpers --------------------------------------------------------------------------------

fn client(mock: &MockTransport) -> Client {
    Client::with_transport(Config::default(), mock.clone())
}

fn anthropic(mock: &MockTransport) -> Anthropic {
    Anthropic::new(
        client(mock),
        "https://api.test/v1".parse().expect("url"),
        Credentials::fixed(Secret::new(KEY)),
        "claude-test",
    )
}

fn openai(mock: &MockTransport) -> OpenAi {
    OpenAi::new(
        client(mock),
        "https://api.test/v1/".parse().expect("url"),
        Some(Credentials::fixed(Secret::new(KEY))),
        "gpt-test",
    )
}

/// A `200` event stream over `body`, cut into pieces of the given sizes (the last size repeats).
fn sse(body: &str, sizes: &[usize]) -> Reply {
    let mut reply = Reply::new(200).header("content-type", "text/event-stream");
    let mut rest = body.as_bytes();
    let mut sizes = sizes.iter().copied().cycle();
    while !rest.is_empty() {
        let (piece, tail) = rest.split_at(sizes.next().unwrap_or(rest.len()).min(rest.len()));
        reply = reply.chunk(Bytes::copy_from_slice(piece));
        rest = tail;
    }
    reply
}

fn failure(status: u16, body: &'static str) -> Reply {
    Reply::new(status)
        .header("content-type", "application/json")
        .chunk(Bytes::from_static(body.as_bytes()))
}

fn drain(mut stream: BoxStream<'static, Result<Delta, Error>>) -> Vec<Result<Delta, Error>> {
    block_on(async {
        let mut items = Vec::new();
        while let Some(item) = next(&mut stream).await {
            items.push(item);
        }
        items
    })
}

fn weather() -> ToolSpec {
    ToolSpec {
        name: Text::from_static("get_weather"),
        description: Text::from_static("Current weather for a city."),
        schema: RawJson::from_static(
            r#"{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}"#,
        ),
        needs_approval: false,
    }
}

fn run(provider: &dyn Provider, conversation: &Conversation) -> Vec<Result<Delta, Error>> {
    let tools = [weather()];
    let request = ModelRequest::new(conversation, &tools, 1024.try_into().expect("non-zero"));
    drain(provider.stream(request))
}

fn ask() -> Conversation {
    let mut conversation = Conversation::new("You are a weather assistant.");
    conversation.messages.push(Message::user("hi"));
    conversation
}

/// The deltas of a stream that must not fail.
fn ok(items: Vec<Result<Delta, Error>>) -> Vec<Delta> {
    items
        .into_iter()
        .map(|item| item.expect("a delta"))
        .collect()
}

fn text(s: &str) -> Delta {
    Delta::Text(Text::from(s.to_owned()))
}

fn start(index: u32, id: &str, name: &str) -> Delta {
    Delta::ToolCallStart {
        index,
        id: CallId::new(id.to_owned()),
        name: Text::from(name.to_owned()),
    }
}

fn input(index: u32, fragment: &str) -> Delta {
    Delta::ToolCallInput {
        index,
        fragment: Text::from(fragment.to_owned()),
    }
}

fn stop(reason: StopReason, usage: Usage) -> Delta {
    Delta::Stop { reason, usage }
}

fn usage(input: u32, output: u32, cache_read: u32, cache_write: u32) -> Usage {
    Usage {
        input,
        output,
        cache_read,
        cache_write,
    }
}

/// JSON text without the whitespace outside its strings, to compare with pretty-printed goldens.
fn compact(json: &str) -> String {
    let (mut out, mut in_string, mut escaped) = (String::new(), false, false);
    for c in json.chars() {
        if in_string {
            out.push(c);
            match (escaped, c) {
                (true, _) => escaped = false,
                (false, '\\') => escaped = true,
                (false, '"') => in_string = false,
                _ => {}
            }
        } else if !c.is_whitespace() {
            out.push(c);
            in_string = c == '"';
        }
    }
    out
}

fn body_of(seen: &Seen) -> String {
    String::from_utf8(seen.body.clone().expect("a replayable body").to_vec()).expect("utf-8")
}

/// The conversation the request goldens are for: a tool round trip with parallel calls, an
/// error result, thinking, and every kind of file.
fn round_trip() -> Conversation {
    let mut conversation = Conversation::new("You are a weather assistant. Reply \"briefly\".");
    conversation.messages = vec![
        Message::user("What is the weather in Paris?"),
        Message {
            role: Role::Assistant,
            content: vec![
                Content::Thinking {
                    text: Text::from_static("Need the tool."),
                    signature: Some(Text::from_static("sig1")),
                },
                Content::Text(Text::from_static("Looking it up.")),
                Content::ToolCall(ToolCall {
                    id: CallId::new("toolu_1"),
                    name: Text::from_static("get_weather"),
                    input: RawJson::from_static(r#"{"city": "Paris"}"#),
                }),
                Content::ToolCall(ToolCall {
                    id: CallId::new("toolu_2"),
                    name: Text::from_static("get_time"),
                    input: RawJson::from_static(r#"{"zone": "UTC"}"#),
                }),
            ],
        },
        Message {
            role: Role::User,
            content: vec![
                Content::ToolResult(ToolResult {
                    id: CallId::new("toolu_1"),
                    output: Text::from_static("18 °C and sunny"),
                    is_error: false,
                    truncated: false,
                }),
                Content::ToolResult(ToolResult {
                    id: CallId::new("toolu_2"),
                    output: Text::from_static("boom"),
                    is_error: true,
                    truncated: false,
                }),
            ],
        },
        Message::assistant("It is 18 °C in Paris."),
        Message {
            role: Role::User,
            content: vec![
                Content::Text(Text::from_static("Thanks. And this picture?")),
                Content::File {
                    path: "img/cat.png".into(),
                    bytes: Bytes::from_static(b"\x89PNG"),
                    media: Text::from_static("image/png"),
                },
                Content::File {
                    path: "docs/a b.pdf".into(),
                    bytes: Bytes::from_static(b"%PDF"),
                    media: Text::from_static("application/pdf"),
                },
                Content::File {
                    path: "notes.bin".into(),
                    bytes: Bytes::from_static(&[1, 2, 3]),
                    media: Text::from_static("application/octet-stream"),
                },
            ],
        },
    ];
    conversation
}

fn send_round_trip(provider: &dyn Provider, mock: &MockTransport) -> Seen {
    mock.push(sse(fixture!("anthropic_text.sse"), &[usize::MAX]));
    mock.push(sse(fixture!("openai_text.sse"), &[usize::MAX]));
    let conversation = round_trip();
    let tools = [weather()];
    let request = ModelRequest::new(&conversation, &tools, 1024.try_into().expect("non-zero"));
    ok(drain(provider.stream(request)));
    mock.requests().remove(0)
}

// ---- anthropic: responses -------------------------------------------------------------------

/// Each fixture replayed whole, byte by byte, in odd pieces and cut in two at every position.
fn replay(provider: &dyn Provider, mock: &MockTransport, body: &str) -> Vec<Vec<Delta>> {
    let mut runs = Vec::new();
    let mut play = |reply: Reply| {
        mock.push(reply);
        runs.push(ok(run(provider, &ask())));
    };
    play(sse(body, &[usize::MAX]));
    play(sse(body, &[1]));
    play(sse(body, &[1, 2, 3, 5, 7, 11]));
    for at in 1..body.len() {
        play(sse(body, &[at, usize::MAX]));
    }
    runs
}

#[track_caller]
fn assert_replays(provider: &dyn Provider, mock: &MockTransport, body: &str, want: &[Delta]) {
    for (i, got) in replay(provider, mock, body).iter().enumerate() {
        assert_eq!(got, want, "replay {i}");
    }
}

#[test]
fn anthropic_plain_text() {
    let mock = MockTransport::new();
    assert_replays(
        &anthropic(&mock),
        &mock,
        fixture!("anthropic_text.sse"),
        &[
            text("Héllo"),
            text(" 😀, \"world\"\n"),
            stop(StopReason::EndTurn, usage(25, 15, 0, 0)),
        ],
    );
}

#[test]
fn anthropic_thinking_with_signature() {
    let mock = MockTransport::new();
    assert_replays(
        &anthropic(&mock),
        &mock,
        fixture!("anthropic_thinking.sse"),
        &[
            Delta::Thinking(Text::from_static("Let me work this out: 2 + 2")),
            Delta::Thinking(Text::from_static(" is four.")),
            Delta::ThinkingSignature(Text::from_static(
                "EqQBCgIYAhIM1gbcDa9GJwZA2b3hGgxBzlrfDsOd0rQiMA==",
            )),
            text("Four."),
            stop(StopReason::EndTurn, usage(40, 30, 0, 0)),
        ],
    );
}

#[test]
fn anthropic_one_tool_call() {
    let mock = MockTransport::new();
    assert_replays(
        &anthropic(&mock),
        &mock,
        fixture!("anthropic_tool.sse"),
        &[
            text("Looking it up."),
            start(1, "toolu_01A09q90qw90lq917835lq9", "get_weather"),
            input(1, "{\"city\": \"Par"),
            input(1, "is\", \"unit\": \"célsius\"}"),
            stop(StopReason::ToolUse, usage(472, 89, 0, 0)),
        ],
    );
}

#[test]
fn anthropic_parallel_tool_calls_interleave() {
    let mock = MockTransport::new();
    assert_replays(
        &anthropic(&mock),
        &mock,
        fixture!("anthropic_parallel.sse"),
        &[
            start(0, "toolu_a", "get_weather"),
            start(1, "toolu_b", "get_time"),
            input(0, "{\"city\":"),
            input(1, "{\"zone\":"),
            input(0, " \"Oslo\"}"),
            input(1, " \"UTC\"}"),
            stop(StopReason::ToolUse, usage(50, 60, 0, 0)),
        ],
    );
}

#[test]
fn anthropic_prompt_cache_usage() {
    let mock = MockTransport::new();
    mock.push(sse(fixture!("anthropic_cache.sse"), &[13]));
    assert_eq!(
        ok(run(&anthropic(&mock), &ask())),
        [
            text("cached"),
            stop(StopReason::MaxTokens, usage(12, 3, 2000, 100))
        ]
    );
}

#[test]
fn anthropic_skips_what_it_does_not_know() {
    let mock = MockTransport::new();
    assert_replays(
        &anthropic(&mock),
        &mock,
        fixture!("anthropic_future.sse"),
        &[
            text("Found it."),
            stop(StopReason::EndTurn, usage(5, 8, 0, 0)),
        ],
    );
}

fn api_error(status: u16, kind: ApiKind, message: &str) -> Error {
    Error::Api {
        status: Status::try_from(status).expect("status"),
        kind,
        message: message.into(),
    }
}

#[test]
fn anthropic_error_event_ends_the_stream() {
    let mock = MockTransport::new();
    mock.push(sse(fixture!("anthropic_error_event.sse"), &[9]));
    assert_eq!(
        run(&anthropic(&mock), &ask()),
        [
            Ok(text("Partial")),
            Err(api_error(529, ApiKind::Overloaded, "Overloaded"))
        ]
    );
}

#[test]
fn anthropic_cut_stream_ends_without_stop() {
    let mock = MockTransport::new();
    mock.push(sse(fixture!("anthropic_cut.sse"), &[usize::MAX]));
    assert_eq!(
        run(&anthropic(&mock), &ask()),
        [Ok(text("Cut off"))],
        "no stop, no error: the turn reports the cut"
    );
}

#[test]
fn anthropic_error_statuses() {
    let mock = MockTransport::new();
    let provider = anthropic(&mock);
    for (reply, want) in [
        (
            failure(401, fixture!("anthropic_401.json")),
            api_error(401, ApiKind::Auth, "invalid x-api-key"),
        ),
        (
            failure(429, fixture!("anthropic_429.json")),
            api_error(
                429,
                ApiKind::RateLimited,
                "Number of request tokens has exceeded your per-minute rate limit",
            ),
        ),
        (
            failure(529, fixture!("anthropic_529.json")),
            api_error(529, ApiKind::Overloaded, "Overloaded"),
        ),
        (
            failure(500, "upstream connect error"),
            api_error(500, ApiKind::Server, "upstream connect error"),
        ),
        (
            failure(
                400,
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: required"}}"#,
            ),
            api_error(400, ApiKind::InvalidRequest, "max_tokens: required"),
        ),
    ] {
        mock.push(reply);
        assert_eq!(run(&provider, &ask()), [Err(want)]);
    }
}

// ---- anthropic: requests --------------------------------------------------------------------

#[test]
fn anthropic_request_is_the_golden_body() {
    let mock = MockTransport::new();
    let seen = send_round_trip(&anthropic(&mock), &mock);
    assert_eq!(seen.method, Method::Post);
    assert_eq!(seen.url.to_string(), "https://api.test/v1/messages");
    assert_eq!(seen.headers.get("x-api-key"), Some(KEY));
    assert_eq!(seen.headers.get("anthropic-version"), Some("2023-06-01"));
    assert_eq!(seen.headers.get("content-type"), Some("application/json"));
    assert_eq!(seen.headers.get("accept"), Some("text/event-stream"));
    assert_eq!(seen.headers.get("authorization"), None);
    assert_eq!(
        compact(&body_of(&seen)),
        compact(fixture!("anthropic_request.json"))
    );
}

// ---- openai: responses ----------------------------------------------------------------------

#[test]
fn openai_plain_text_with_usage_chunk() {
    let mock = MockTransport::new();
    assert_replays(
        &openai(&mock),
        &mock,
        fixture!("openai_text.sse"),
        &[
            text("Héllo"),
            text(" 😀, \"world\"\n"),
            stop(StopReason::EndTurn, usage(20, 15, 10, 0)),
        ],
    );
}

#[test]
fn openai_one_tool_call() {
    let mock = MockTransport::new();
    assert_replays(
        &openai(&mock),
        &mock,
        fixture!("openai_tool.sse"),
        &[
            start(0, "call_9a8b7c", "get_weather"),
            input(0, "{\"city\": \"Par"),
            input(0, "is\", \"unit\": \"célsius\"}"),
            stop(StopReason::ToolUse, usage(80, 20, 0, 0)),
        ],
    );
}

#[test]
fn openai_parallel_tool_calls_interleave() {
    let mock = MockTransport::new();
    assert_replays(
        &openai(&mock),
        &mock,
        fixture!("openai_parallel.sse"),
        &[
            start(0, "call_a", "get_weather"),
            start(1, "call_b", "get_time"),
            input(0, "{\"city\":"),
            input(1, "{\"zone\":"),
            input(0, " \"Oslo\"}"),
            input(1, " \"UTC\"}"),
            stop(StopReason::ToolUse, usage(60, 40, 0, 0)),
        ],
    );
}

#[test]
fn openai_server_without_usage() {
    let mock = MockTransport::new();
    assert_replays(
        &openai(&mock),
        &mock,
        fixture!("openai_no_usage.sse"),
        &[
            text("Local"),
            text(" reply"),
            stop(StopReason::MaxTokens, Usage::default()),
        ],
    );
}

#[test]
fn openai_cut_stream_ends_without_stop() {
    let mock = MockTransport::new();
    mock.push(sse(fixture!("openai_cut.sse"), &[usize::MAX]));
    assert_eq!(run(&openai(&mock), &ask()), [Ok(text("Cut off"))]);
}

#[test]
fn openai_error_chunk_ends_the_stream() {
    let mock = MockTransport::new();
    mock.push(sse(fixture!("openai_error_event.sse"), &[5]));
    assert_eq!(
        run(&openai(&mock), &ask()),
        [
            Ok(text("Partial")),
            Err(api_error(
                500,
                ApiKind::Server,
                "The server had an error while processing your request. Sorry about that!"
            ))
        ]
    );
}

#[test]
fn openai_error_statuses() {
    let mock = MockTransport::new();
    let provider = openai(&mock);
    for (reply, want) in [
        (
            failure(401, fixture!("openai_401.json")),
            api_error(
                401,
                ApiKind::Auth,
                "Incorrect API key provided: sk-test. You can find your API key at https://platform.openai.com/account/api-keys.",
            ),
        ),
        (
            failure(429, fixture!("openai_429.json")),
            api_error(
                429,
                ApiKind::RateLimited,
                "Rate limit reached for gpt-test in organization org-x on requests per min.",
            ),
        ),
        (
            failure(
                503,
                r#"{"error":{"message":"The engine is currently overloaded","type":"server_error"}}"#,
            ),
            api_error(503, ApiKind::Server, "The engine is currently overloaded"),
        ),
        (
            failure(404, r#"{"error":"model 'x' not found"}"#),
            api_error(404, ApiKind::InvalidRequest, "model 'x' not found"),
        ),
    ] {
        mock.push(reply);
        assert_eq!(run(&provider, &ask()), [Err(want)]);
    }
}

#[test]
fn a_successful_answer_must_be_an_event_stream() {
    let mock = MockTransport::new();
    mock.push(failure(200, "{}"));
    let items = run(&openai(&mock), &ask());
    assert!(
        matches!(&items[..], [Err(Error::Net(e))] if e.kind == Kind::Protocol),
        "{items:?}"
    );
}

// ---- openai: requests -----------------------------------------------------------------------

#[test]
fn openai_request_is_the_golden_body() {
    let mock = MockTransport::new();
    let seen = send_round_trip(&openai(&mock), &mock);
    assert_eq!(seen.method, Method::Post);
    assert_eq!(seen.url.to_string(), "https://api.test/v1/chat/completions");
    assert_eq!(
        seen.headers.get("authorization"),
        Some(format!("Bearer {KEY}").as_str())
    );
    assert_eq!(seen.headers.get("x-api-key"), None);
    assert_eq!(seen.headers.get("accept"), Some("text/event-stream"));
    assert_eq!(
        compact(&body_of(&seen)),
        compact(fixture!("openai_request.json"))
    );
}

#[test]
fn keyless_servers_get_no_authorization() {
    let mock = MockTransport::new();
    mock.push(sse(fixture!("openai_no_usage.sse"), &[usize::MAX]));
    let provider = OpenAi::new(
        client(&mock),
        "http://localhost:8080/v1".parse().expect("url"),
        None,
        "local",
    );
    ok(run(&provider, &ask()));
    let seen = &mock.requests()[0];
    assert_eq!(
        seen.url.to_string(),
        "http://localhost:8080/v1/chat/completions"
    );
    assert!(seen.headers.iter().all(|(name, _)| name != "authorization"));
}

// ---- what the server says, and where the request goes ---------------------------------------

#[test]
fn a_key_the_server_echoes_never_reaches_an_error() {
    let mock = MockTransport::new();
    let echo = |wrap: &str| wrap.replace("KEY", KEY);
    let anthropic = anthropic(&mock);
    let openai = openai(&mock);
    for provider in [&anthropic as &dyn Provider, &openai] {
        mock.push(failure(
            401,
            Box::leak(echo(r#"{"error":{"message":"bad key KEY, try again"}}"#).into_boxed_str()),
        ));
        // In an event the key is also cut by the chunking and sits where the budget would cut.
        let event =
            echo(r#"data: {"type":"error","error":{"type":"api_error","message":"KEY rejected"}}"#);
        mock.push(sse(
            &format!(
                "{event}

"
            ),
            &[7],
        ));
        mock.push(sse(
            &format!(
                "{event}

"
            )
            .replace("api_error", "overloaded_error"),
            &[1],
        ));
        for _ in 0..3 {
            let items = run(provider, &ask());
            let [Err(Error::Api { message, .. })] = &items[..] else {
                panic!("not one api error: {items:?}");
            };
            assert!(!message.contains(KEY), "{message}");
            assert!(message.contains("<redacted>"), "{message}");
            assert!(!format!("{items:?}").contains(KEY));
        }
    }
}

#[test]
fn a_query_on_the_base_stays_a_query() {
    let mock = MockTransport::new();
    mock.push(sse(fixture!("anthropic_text.sse"), &[usize::MAX]));
    mock.push(sse(fixture!("openai_no_usage.sse"), &[usize::MAX]));
    let base = "https://gw.test/v1/?tenant=blue&x=1";
    let anthropic = Anthropic::new(
        client(&mock),
        base.parse().expect("url"),
        Credentials::fixed(Secret::new(KEY)),
        "m",
    );
    let openai = OpenAi::new(client(&mock), base.parse().expect("url"), None, "m");
    ok(run(&anthropic, &ask()));
    ok(run(&openai, &ask()));
    let urls: Vec<_> = mock.requests().iter().map(|s| s.url.to_string()).collect();
    assert_eq!(
        urls,
        [
            "https://gw.test/v1/messages?tenant=blue&x=1",
            "https://gw.test/v1/chat/completions?tenant=blue&x=1"
        ]
    );
}

#[test]
fn an_oversized_error_body_is_cut_to_the_budget() {
    let mock = MockTransport::new();
    mock.push(Reply::new(500).chunk(Bytes::from(format!(
        r#"{{"error":{{"message":"{}"}}}}"#,
        "x".repeat(4 << 20)
    ))));
    let items = run(&openai(&mock), &ask());
    let [
        Err(Error::Api {
            kind: ApiKind::Server,
            message,
            ..
        }),
    ] = &items[..]
    else {
        panic!("{items:?}");
    };
    assert!(message.len() <= 512);
}

/// A transport that answers with one event stream and notes whether its body was read to the end.
struct Probe {
    body: &'static str,
    ended: Arc<AtomicBool>,
}

struct Pieces {
    pieces: VecDeque<Bytes>,
    ended: Arc<AtomicBool>,
}

impl Stream for Pieces {
    type Item = Result<Bytes, harness::net::Error>;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let next = self.pieces.pop_front();
        if next.is_none() {
            self.ended.store(true, Ordering::SeqCst);
        }
        Poll::Ready(next.map(Ok))
    }
}

impl Transport for Probe {
    fn send(&self, request: Request) -> BoxFuture<'static, Result<Response, harness::net::Error>> {
        // The event stream in one piece, then a trailing comment in another, then the end.
        let pieces = VecDeque::from([
            Bytes::from_static(self.body.as_bytes()),
            Bytes::from_static(
                b": end of stream

",
            ),
        ]);
        let ended = Arc::clone(&self.ended);
        Box::pin(async move {
            let mut headers = Headers::new();
            headers.insert("content-type", "text/event-stream")?;
            Ok(Response {
                status: Status::try_from(200)?,
                version: Version::Http1,
                url: request.url,
                headers,
                body: Body::from_stream(Pieces { pieces, ended }, None),
            })
        })
    }
}

#[test]
fn the_body_is_read_to_its_end_after_the_stop_so_the_connection_can_pool() {
    for (provider, body) in [
        (true, fixture!("anthropic_text.sse")),
        (false, fixture!("openai_text.sse")),
    ] {
        let ended = Arc::new(AtomicBool::new(false));
        let client = Client::with_transport(
            Config::default(),
            Probe {
                body,
                ended: Arc::clone(&ended),
            },
        );
        let url = "https://api.test/v1".parse().expect("url");
        let provider: Box<dyn Provider> = if provider {
            Box::new(Anthropic::new(
                client,
                url,
                Credentials::fixed(Secret::new(KEY)),
                "m",
            ))
        } else {
            Box::new(OpenAi::new(client, url, None, "m"))
        };
        let items = run(&*provider, &ask());
        assert!(matches!(items.last(), Some(Ok(Delta::Stop { .. }))));
        assert!(
            ended.load(Ordering::SeqCst),
            "the stop came before the body was drained"
        );
    }
}

// ---- credentials ----------------------------------------------------------------------------

/// A credential source that counts its lookups and records what each was asked for.
fn counting() -> (Credentials, Arc<AtomicUsize>, Arc<Mutex<Vec<String>>>) {
    let count = Arc::new(AtomicUsize::new(0));
    let asked = Arc::new(Mutex::new(Vec::new()));
    let credentials = {
        let (count, asked) = (Arc::clone(&count), Arc::clone(&asked));
        Credentials::new(move |request| {
            count.fetch_add(1, Ordering::SeqCst);
            asked.lock().expect("lock").push(format!(
                "{} {} {}",
                request.provider, request.endpoint, &*request.model
            ));
            std::future::ready(Ok(Secret::new(KEY)))
        })
    };
    (credentials, count, asked)
}

#[test]
fn one_lookup_per_request_right_before_sending() {
    let mock = MockTransport::new();
    let (credentials, count, asked) = counting();
    let provider = Anthropic::new(
        client(&mock),
        "https://api.test/v1".parse().expect("url"),
        credentials,
        "claude-test",
    );
    mock.push(sse(fixture!("anthropic_text.sse"), &[4]));
    mock.push(sse(fixture!("anthropic_text.sse"), &[4]));
    // Building the stream looks nothing up; polling it does, once, however many chunks follow.
    let history = ask();
    let request = ModelRequest::new(&history, &[], 1.try_into().expect("non-zero"));
    let first = provider.stream(request);
    assert_eq!(count.load(Ordering::SeqCst), 0);
    ok(drain(first));
    assert_eq!(count.load(Ordering::SeqCst), 1);
    ok(run(&provider, &ask()));
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert_eq!(
        asked.lock().expect("lock")[0],
        "anthropic https://api.test/v1/messages claude-test"
    );
    assert_eq!(mock.requests().len(), 2);
}

#[test]
fn a_dropped_stream_looks_nothing_up() {
    let mock = MockTransport::new();
    let (credentials, count, _) = counting();
    let provider = OpenAi::new(
        client(&mock),
        "https://api.test/v1".parse().expect("url"),
        Some(credentials),
        "m",
    );
    drop(provider.stream(ModelRequest::new(
        &ask(),
        &[],
        1.try_into().expect("non-zero"),
    )));
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert!(mock.requests().is_empty());
}

#[test]
fn a_failed_lookup_ends_the_stream_and_sends_nothing() {
    let mock = MockTransport::new();
    mock.push(sse(fixture!("anthropic_text.sse"), &[usize::MAX]));
    let count = Arc::new(AtomicUsize::new(0));
    let failing = {
        let count = Arc::clone(&count);
        Credentials::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Err(Error::Credentials("vault locked")))
        })
    };
    let provider = Anthropic::new(
        client(&mock),
        "https://api.test/v1".parse().expect("url"),
        failing,
        "claude-test",
    );
    assert_eq!(
        run(&provider, &ask()),
        [Err(Error::Credentials("vault locked"))],
        "that error, once, and the stream ends"
    );
    assert_eq!(count.load(Ordering::SeqCst), 1, "never retried");
    assert!(mock.requests().is_empty(), "nothing was sent");
}

#[test]
fn a_value_that_is_no_header_is_a_credentials_error() {
    let mock = MockTransport::new();
    let provider = Anthropic::new(
        client(&mock),
        "https://api.test/v1".parse().expect("url"),
        Credentials::fixed(Secret::new("key\nwith newline")),
        "m",
    );
    let items = run(&provider, &ask());
    assert_eq!(items, [Err(Error::Credentials("not a valid header value"))]);
    assert!(!format!("{items:?}").contains("newline"));
}

#[test]
fn nothing_prints_the_secret() {
    let mock = MockTransport::new();
    let secret = Secret::new(KEY);
    let credentials = Credentials::fixed(secret.clone());
    let mut headers = Headers::new();
    headers
        .insert_sensitive("x-api-key", secret.expose())
        .expect("header");
    let mut request = Request::new(Method::Post, "https://api.test/".parse().expect("url"));
    request.headers = headers.clone();
    let anthropic = anthropic(&mock);
    let openai = openai(&mock);
    mock.push(sse(fixture!("anthropic_text.sse"), &[usize::MAX]));
    ok(run(&anthropic, &ask()));
    for shown in [
        format!("{secret:?}"),
        format!("{credentials:?}"),
        format!("{headers:?}"),
        format!("{request:?}"),
        format!("{anthropic:?}"),
        format!("{openai:?}"),
        format!("{:?}", mock.requests()),
        format!("{:?}", mock.requests()[0].headers),
    ] {
        assert!(!shown.contains(KEY), "{shown}");
    }
    assert!(format!("{headers:?}").contains("<redacted>"));
}

// ---- turns ----------------------------------------------------------------------------------

/// A tool that answers `sunny, 18 °C` and records its inputs.
struct Weather {
    spec: ToolSpec,
    inputs: Arc<Mutex<Vec<String>>>,
}

struct Once(Option<ToolEvent>);

impl Stream for Once {
    type Item = ToolEvent;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<ToolEvent>> {
        Poll::Ready(self.0.take())
    }
}

impl Tool for Weather {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn call(&self, input: RawJson, _: ToolCx) -> BoxStream<'static, ToolEvent> {
        self.inputs
            .lock()
            .expect("lock")
            .push(input.as_str().to_owned());
        Box::pin(Once(Some(ToolEvent::Done(ToolOutcome {
            output: Text::from_static("sunny, 18 °C"),
            is_error: false,
            truncated: false,
        }))))
    }
}

/// Runs a turn to its end: the events, or the turn's error after the events before it.
fn turn(
    provider: impl Provider + 'static,
    inputs: &Arc<Mutex<Vec<String>>>,
) -> (Vec<TurnEvent>, Option<Error>, Conversation) {
    let agent = Agent::new(provider).tool(Weather {
        spec: weather(),
        inputs: Arc::clone(inputs),
    });
    let mut turn = agent.turn(
        Conversation::new("You are a weather assistant."),
        Message::user("What is the weather in Paris?"),
    );
    let (events, error) = block_on(async {
        let (mut events, mut error) = (Vec::new(), None);
        while let Some(event) = next(&mut turn).await {
            match event {
                Ok(event) => events.push(event),
                Err(e) => error = Some(e),
            }
        }
        (events, error)
    });
    (events, error, turn.into_conversation())
}

#[track_caller]
fn assert_tool_round_trip(
    events: &[TurnEvent],
    conversation: &Conversation,
    inputs: &Mutex<Vec<String>>,
    first_text: &str,
    call_id: &str,
) {
    let said: String = events
        .iter()
        .filter_map(|e| match e {
            TurnEvent::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(said, format!("{first_text}Héllo 😀, \"world\"\n"));
    assert!(matches!(
        events.last(),
        Some(TurnEvent::Done(StopReason::EndTurn))
    ));
    let started = events
        .iter()
        .find_map(|e| match e {
            TurnEvent::ToolStarted(call) => Some(call),
            _ => None,
        })
        .expect("the tool started");
    assert_eq!(started.id, CallId::new(call_id.to_owned()));
    assert_eq!(started.name.as_str(), "get_weather");
    assert_eq!(
        started.input.as_str(),
        inputs.lock().expect("lock")[0],
        "the event shows the call the tool received"
    );
    assert!(events.contains(&TurnEvent::ToolDone(ToolResult {
        id: CallId::new(call_id.to_owned()),
        output: Text::from_static("sunny, 18 °C"),
        is_error: false,
        truncated: false,
    })));
    assert_eq!(
        *inputs.lock().expect("lock"),
        [r#"{"city": "Paris", "unit": "célsius"}"#]
    );
    assert_eq!(conversation.messages.len(), 4, "{conversation:?}");
}

#[test]
fn anthropic_turn_runs_a_tool_round_trip() {
    let mock = MockTransport::new();
    mock.push(sse(fixture!("anthropic_tool.sse"), &[17]));
    mock.push(sse(fixture!("anthropic_text.sse"), &[17]));
    let inputs = Arc::default();
    let (events, error, conversation) = turn(anthropic(&mock), &inputs);
    assert_eq!(error, None);
    assert_tool_round_trip(
        &events,
        &conversation,
        &inputs,
        "Looking it up.",
        "toolu_01A09q90qw90lq917835lq9",
    );
    let seen = mock.requests();
    assert_eq!(seen.len(), 2);
    assert_eq!(
        compact(&body_of(&seen[1])),
        compact(fixture!("anthropic_second_request.json"))
    );
}

#[test]
fn openai_turn_runs_a_tool_round_trip() {
    let mock = MockTransport::new();
    mock.push(sse(fixture!("openai_tool.sse"), &[17]));
    mock.push(sse(fixture!("openai_text.sse"), &[17]));
    let inputs = Arc::default();
    let (events, error, conversation) = turn(openai(&mock), &inputs);
    assert_eq!(error, None);
    assert_tool_round_trip(&events, &conversation, &inputs, "", "call_9a8b7c");
    let seen = mock.requests();
    assert_eq!(seen.len(), 2);
    assert_eq!(
        compact(&body_of(&seen[1])),
        compact(fixture!("openai_second_request.json"))
    );
}

#[test]
fn a_cut_stream_fails_the_turn_and_keeps_the_history() {
    let mock = MockTransport::new();
    mock.push(sse(fixture!("anthropic_cut.sse"), &[usize::MAX]));
    let (events, error, conversation) = turn(anthropic(&mock), &Arc::default());
    assert_eq!(events, [TurnEvent::Text(Text::from_static("Cut off"))]);
    assert_eq!(error, Some(Error::Decode("stream ended without stop")));
    assert!(
        conversation.messages.is_empty(),
        "only completed steps are kept"
    );

    let mock = MockTransport::new();
    mock.push(sse(fixture!("openai_cut.sse"), &[usize::MAX]));
    let (_, error, _) = turn(openai(&mock), &Arc::default());
    assert_eq!(error, Some(Error::Decode("stream ended without stop")));
}

#[test]
fn a_failed_lookup_fails_the_turn() {
    let mock = MockTransport::new();
    let provider = OpenAi::new(
        client(&mock),
        "https://api.test/v1".parse().expect("url"),
        Some(Credentials::new(|_| async {
            Err(Error::Credentials("denied"))
        })),
        "m",
    );
    let (events, error, _) = turn(provider, &Arc::default());
    assert_eq!(events.len(), 0);
    assert_eq!(error, Some(Error::Credentials("denied")));
    assert!(mock.requests().is_empty());
}
