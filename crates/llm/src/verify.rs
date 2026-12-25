//! Properties of the protocols and the decoder. The bolero harnesses only
//! choose inputs.

use bolero::TypeGenerator;
use json::{Decode, Raw, Writer};
use std::collections::BTreeSet;
use std::time::Duration;

use crate::message::{Block, Image, Message, Part, Reply, Stop, Tool, ToolResult, Usage};
use crate::provider::{Error, Prompt, Provider};
use crate::socket::{Heard, heard};
use crate::stream::Delta;

/// `bolero::check!()`; under Miri with inputs of about 1 KB, or a single
/// one (lists of lists of strings, a megabyte) takes half an hour.
macro_rules! check {
    () => {{
        let check = bolero::check!();
        #[cfg(miri)]
        let check = check.with_max_len(1024);
        check
    }};
}

/// What decoding a body gives, however it is cut: the reply, what was shown,
/// and the first error.
#[derive(Debug, PartialEq)]
struct Decoded {
    reply: Reply,
    text: String,
    thinking: String,
    calls: Vec<String>,
    error: Option<Error>,
    done: bool,
}

fn decode(p: &Provider, body: &[u8], cuts: &[u8]) -> Decoded {
    let (mut text, mut thinking, mut calls) = (String::new(), String::new(), Vec::new());
    let mut stream = p.stream();
    let mut error = None;
    let mut rest = body;
    let mut cuts = cuts.iter();
    while !rest.is_empty() && error.is_none() {
        let n = cuts
            .next()
            .map_or(rest.len(), |&c| usize::from(c).min(rest.len()));
        let (now, later) = rest.split_at(n);
        rest = later;
        error = stream
            .push(now, &mut |d| match d {
                Delta::Text(t) => text.push_str(t),
                Delta::Thinking(t) => thinking.push_str(t),
                Delta::Call { name } => calls.push(name.to_owned()),
            })
            .err();
    }
    let done = stream.is_done();
    Decoded {
        reply: stream.into_reply(),
        text,
        thinking,
        calls,
        error,
        done,
    }
}

fn providers() -> [Provider; 2] {
    [Provider::anthropic("k"), Provider::openai("k")]
}

/// A block of a reply, as a server could send it.
#[derive(Clone, Debug, TypeGenerator)]
enum Piece {
    Text(Vec<String>, u8),
    Thinking(Vec<String>, String),
    Call(String, String, bool),
    BadCall(String),
    Raw(bool),
}

/// A reply, or something the user or a tool says.
type Step = (Option<Vec<Piece>>, u8, String);

fn object(write: impl FnOnce(&mut Writer)) -> String {
    let mut w = Writer::default();
    w.lit("{");
    write(&mut w);
    w.lit("}");
    w.finish()
}

fn field(w: &mut Writer, key: &str, value: &str) {
    w.string(key);
    w.lit(":");
    w.string(value);
}

fn raw(w: &mut Writer, key: &str, json: &str) {
    w.string(key);
    w.lit(":");
    w.lit(json);
}

impl Piece {
    fn deltas(&self) -> String {
        match self {
            Self::Text(t, _) | Self::Thinking(t, _) => t.concat(),
            _ => String::new(),
        }
    }

    /// The block it becomes, `n`th in its reply.
    fn block(&self, protocol: &str, n: usize) -> Block {
        let claude = protocol == "anthropic";
        let native = |json: String| if claude { String::new() } else { json };
        match self {
            Self::Text(_, phase) => Block::Text {
                text: self.deltas(),
                native: native(object(|w| {
                    field(w, "id", &format!("msg_{n}"));
                    if phase & 1 == 0 {
                        field(w, "phase", "commentary");
                    }
                })),
            },
            Self::Thinking(_, sig) => Block::Thinking {
                text: self.deltas(),
                native: if claude {
                    sig.clone()
                } else {
                    object(|w| {
                        field(w, "type", "reasoning");
                        field(w, "id", &format!("rs_{n}"));
                        raw(w, "summary", "[]");
                        field(w, "encrypted_content", sig);
                    })
                },
            },
            Self::Call(name, arg, _) => Block::ToolCall {
                id: format!("id{n}"),
                name: name.clone(),
                input: object(|w| field(w, "arg", arg)),
                native: native(format!("fc_{n}")),
            },
            Self::BadCall(input) => Block::ToolCall {
                id: String::new(),
                name: "x".into(),
                input: input.clone(),
                native: String::new(),
            },
            Self::Raw(fallback) => {
                let kind = if *fallback {
                    "fallback"
                } else {
                    "redacted_thinking"
                };
                Block::Raw {
                    kind: kind.into(),
                    json: format!("{{\"type\":\"{kind}\",\"data\":\"x{n}\"}}"),
                }
            }
        }
    }
}

const STOPS: [Stop; 6] = [
    Stop::Tools,
    Stop::End,
    Stop::Length,
    Stop::Unfinished,
    Stop::Refused(String::new()),
    Stop::Other(String::new()),
];

fn parts(how: u8, text: &str) -> Vec<Part> {
    let image = Image::from_bytes(b"GIF89a".as_slice()).expect("a picture");
    match how % 4 {
        0 => vec![],
        1 => vec![text.into()],
        2 => vec![text.into(), image.into()],
        _ => vec![Image::Url(text.into()).into(), text.into(), text.into()],
    }
}

/// Any log an agent can build: replies of either protocol, each one that
/// waits for tools followed by as many results.
fn log(steps: &[Step]) -> Vec<Message> {
    let mut log = Vec::new();
    for (pieces, how, text) in steps {
        let Some(pieces) = pieces else {
            log.push(Message::User(parts(*how, text)));
            continue;
        };
        let protocol = if how & 1 == 0 { "anthropic" } else { "openai" };
        let blocks = pieces.iter().enumerate();
        let reply = Reply {
            protocol,
            content: blocks.map(|(n, p)| p.block(protocol, n)).collect(),
            stop: STOPS[usize::from(how >> 1) % STOPS.len()].clone(),
            ..Reply::default()
        };
        let result = ToolResult {
            content: parts(*how >> 4, text),
            is_error: how & 128 != 0,
        };
        let results = vec![result; reply.calls().count()];
        log.push(reply.into());
        if !results.is_empty() {
            log.push(results.into());
        }
    }
    log
}

/// The conversation as sent.
fn wire(p: &Provider, log: &[Message]) -> Vec<String> {
    #[derive(Decode)]
    struct Body<'a> {
        messages: Option<Vec<Raw<'a>>>,
        input: Option<Vec<Raw<'a>>>,
    }
    let tool = Tool {
        name: "t".into(),
        description: "\"d\"".into(),
        schema: "{\"type\":\"object\"}".into(),
    };
    let request = p.request(&Prompt {
        system: "be\nkind",
        tools: &[tool],
        effort: Some("high"),
        ..Prompt::new("claude-opus-5-6", log)
    });
    let body = request.body.expect("a POST");
    let doc: Body<'_> = json::decode(&body).expect("the body is JSON");
    let list = doc.messages.or(doc.input).expect("a conversation");
    list.into_iter().map(|m| m.text().to_owned()).collect()
}

/// A longer conversation starts with exactly the messages of the shorter one.
fn prop_append_only(steps: &[Step]) {
    let log = log(steps);
    for p in providers() {
        let whole = wire(&p, &log);
        for n in 0..log.len() {
            let part = wire(&p, &log[..n]);
            assert_eq!(part[..], whole[..part.len()], "{n} of {log:?}");
        }
    }
}

fn check_id(id: &str) {
    assert!(!id.is_empty() && !id.contains(|c: char| !c.is_ascii_alphanumeric() && c != '_'));
}

fn is_object(json: &str) -> bool {
    json::decode::<Raw<'_>>(json).is_ok_and(|v| v.text().starts_with('{'))
}

/// Servers take the conversation: each call has a fresh, well-formed id and
/// an object for input, and is answered once, in order, right after its
/// message; no text is blank; nothing of another protocol leaks.
fn prop_well_formed_anthropic(steps: &[Step]) {
    #[derive(Decode)]
    struct Entry<'a> {
        role: String,
        content: Raw<'a>,
    }
    #[derive(Decode)]
    #[json(tag = "type")]
    enum Content {
        Text { text: String },
        Image,
        Thinking { signature: String },
        ToolUse { id: String, input: Raw2 },
        ToolResult { tool_use_id: String },
        Fallback,
        RedactedThinking,
    }
    let mut open: Vec<String> = Vec::new();
    for m in wire(&Provider::anthropic("k"), &log(steps)) {
        let m: Entry<'_> = json::decode(&m).expect("an entry");
        let user = m.role == "user";
        if let Ok(text) = m.content.decode::<String>() {
            assert!(user && open.is_empty() && !text.trim().is_empty());
            continue;
        }
        let blocks: Vec<Content> = m.content.decode().expect("blocks");
        let mut answered = open.clone().into_iter();
        if !user {
            assert!(open.is_empty(), "calls left without results");
            assert!(!matches!(blocks.last(), Some(Content::Thinking { .. })));
        }
        open.clear();
        for b in blocks {
            match b {
                Content::Text { text } => assert_ne!(text.trim(), ""),
                Content::Image => assert!(user),
                Content::Thinking { signature } => assert!(!user && !signature.is_empty()),
                Content::ToolUse { id, input } => {
                    assert!(!user && is_object(&input.0));
                    check_id(&id);
                    open.push(id);
                }
                Content::ToolResult { tool_use_id } => {
                    assert!(user);
                    assert_eq!(Some(tool_use_id), answered.next());
                }
                Content::Fallback | Content::RedactedThinking => assert!(!user),
            }
        }
        assert!(
            !user || answered.next().is_none(),
            "calls left without results"
        );
        assert_eq!(open.iter().collect::<BTreeSet<_>>().len(), open.len());
    }
    assert_eq!(open, [""; 0]);
}

struct Raw2(String);

impl<'a> Decode<'a> for Raw2 {
    fn decode(r: &mut json::Reader<'a>) -> Result<Self, json::Error> {
        r.skip().map(|s| Self(s.to_owned()))
    }
}

/// See [`prop_well_formed_anthropic`].
fn prop_well_formed_openai(steps: &[Step]) {
    #[derive(Decode)]
    #[json(tag = "type")]
    enum Item {
        Message { role: String, id: Option<String> },
        Reasoning { id: String },
        FunctionCall { call_id: String, arguments: String },
        FunctionCallOutput { call_id: String },
        Fallback,
        RedactedThinking,
    }
    let mut open: Vec<String> = Vec::new();
    let mut reasoning = false;
    for m in wire(&Provider::openai("k"), &log(steps)) {
        let was = std::mem::take(&mut reasoning);
        match json::decode(&m).expect("an item") {
            Item::Message { role, id } => {
                // Results come right after the calls, before anyone speaks.
                assert!(role == "assistant" || (open.is_empty() && !was && id.is_none()));
            }
            Item::Reasoning { id } => {
                assert_ne!(id, "");
                reasoning = true;
            }
            Item::FunctionCall { call_id, arguments } => {
                assert!(is_object(&arguments));
                check_id(&call_id);
                assert!(!open.contains(&call_id));
                open.push(call_id);
            }
            Item::FunctionCallOutput { call_id } => {
                assert!(!was, "reasoning without what follows it");
                assert_eq!(call_id, open.remove(0));
            }
            Item::Fallback | Item::RedactedThinking => {}
        }
    }
    assert!(open.is_empty() && !reasoning);
}

/// Body bytes decode alike wherever they are cut, and never panic.
fn prop_cuts(body: &[u8], cuts: &[u8]) {
    let cuts: Vec<u8> = cuts.iter().map(|c| c % 24).collect();
    for p in providers() {
        assert_eq!(decode(&p, body, &cuts), decode(&p, body, &[]));
    }
}

fn event(body: &mut String, fields: impl FnOnce(&mut Writer)) {
    body.push_str("event: x\r\ndata: ");
    body.push_str(&object(fields));
    body.push_str("\r\n\r\n");
}

/// Claude's stream saying `pieces`.
fn anthropic_body(pieces: &[Piece]) -> (String, Vec<Block>) {
    let mut out = String::new();
    event(&mut out, |w| {
        field(w, "type", "message_start");
        raw(
            w,
            "message",
            r#"{"id":"m1","model":"c","usage":{"input_tokens":3,"cache_read_input_tokens":4,"output_tokens":1}}"#,
        );
    });
    let mut blocks = Vec::new();
    for (n, piece) in pieces.iter().enumerate() {
        let index = n.to_string();
        let block = piece.block("anthropic", n);
        let mut deltas: Vec<(&str, &str, &str)> = Vec::new();
        let start = match (piece, &block) {
            (Piece::Text(t, _), _) => {
                deltas.extend(t.iter().map(|t| ("text_delta", "text", &**t)));
                r#"{"type":"text","text":""}"#.to_owned()
            }
            (Piece::Thinking(t, s), _) => {
                deltas.extend(t.iter().map(|t| ("thinking_delta", "thinking", &**t)));
                deltas.push(("signature_delta", "signature", s));
                r#"{"type":"thinking","thinking":"","signature":""}"#.to_owned()
            }
            (
                _,
                Block::ToolCall {
                    id, name, input, ..
                },
            ) => {
                deltas.push(("input_json_delta", "partial_json", input));
                object(|w| {
                    field(w, "type", "tool_use");
                    field(w, "id", id);
                    field(w, "name", name);
                    raw(w, "input", "{}");
                })
            }
            (_, Block::Raw { json, .. }) => json.clone(),
            other => unreachable!("{other:?}"),
        };
        event(&mut out, |w| {
            field(w, "type", "content_block_start");
            raw(w, "index", &index);
            raw(w, "content_block", &start);
        });
        for (kind, key, value) in deltas {
            let delta = object(|w| {
                field(w, "type", kind);
                field(w, key, value);
            });
            event(&mut out, |w| {
                field(w, "type", "content_block_delta");
                raw(w, "index", &index);
                raw(w, "delta", &delta);
            });
        }
        blocks.push(block);
    }
    event(&mut out, |w| {
        field(w, "type", "message_delta");
        raw(w, "delta", r#"{"stop_reason":"tool_use"}"#);
        raw(w, "usage", r#"{"output_tokens":9}"#);
    });
    event(&mut out, |w| field(w, "type", "message_stop"));
    (out, blocks)
}

/// The Responses API's stream saying `pieces`.
fn openai_body(pieces: &[Piece]) -> (String, Vec<Block>) {
    let mut out = String::new();
    event(&mut out, |w| {
        field(w, "type", "response.created");
        raw(
            w,
            "response",
            r#"{"id":"m1","model":"c","usage":null,"error":null}"#,
        );
    });
    let mut blocks = Vec::new();
    for (n, piece) in pieces.iter().enumerate() {
        let index = n.to_string();
        let block = piece.block("openai", n);
        let (kind, texts) = match piece {
            Piece::Text(t, _) => ("response.output_text.delta", t.clone()),
            Piece::Thinking(t, _) => ("response.reasoning_summary_text.delta", t.clone()),
            _ => ("response.function_call_arguments.delta", vec![]),
        };
        let item = |done: bool| match &block {
            Block::Text { native, .. } => {
                let known = native.trim_matches(['{', '}']);
                format!("{{{known},\"type\":\"message\",\"role\":\"assistant\",\"content\":[]}}")
            }
            Block::Thinking { native, .. } if done => native.clone(),
            Block::Thinking { .. } => r#"{"type":"reasoning","summary":[]}"#.to_owned(),
            Block::Raw { json, .. } => json.clone(),
            Block::ToolCall {
                id,
                name,
                input,
                native,
            } => object(|w| {
                field(w, "type", "function_call");
                field(w, "id", native);
                field(w, "call_id", id);
                field(w, "name", name);
                field(w, "arguments", if done { input } else { "" });
            }),
        };
        event(&mut out, |w| {
            field(w, "type", "response.output_item.added");
            raw(w, "output_index", &index);
            raw(w, "item", &item(false));
        });
        for t in &texts {
            event(&mut out, |w| {
                raw(w, "output_index", &index);
                field(w, "delta", t);
                // The tag may come last.
                field(w, "type", kind);
            });
        }
        event(&mut out, |w| {
            field(w, "type", "response.output_item.done");
            raw(w, "output_index", &index);
            raw(w, "item", &item(true));
        });
        blocks.push(block);
    }
    event(&mut out, |w| {
        field(w, "type", "response.completed");
        raw(
            w,
            "response",
            r#"{"id":"m1","usage":{"input_tokens":7,"output_tokens":9,"input_tokens_details":{"cached_tokens":4}}}"#,
        );
    });
    (out, blocks)
}

/// Everything a server says ends up in the reply, exactly, and is shown.
fn prop_lossless(pieces: &[Piece], cuts: &[u8]) {
    for (p, (body, blocks)) in providers()
        .iter()
        .zip([anthropic_body(pieces), openai_body(pieces)])
    {
        let got = decode(p, body.as_bytes(), cuts);
        assert_eq!(got.error, None, "{body}");
        assert!(got.done);
        assert_eq!(got.reply.content, blocks);
        let called = blocks.iter().any(|b| matches!(b, Block::ToolCall { .. }));
        let claude = p.name == "anthropic";
        let stop = if called || claude {
            Stop::Tools
        } else {
            Stop::End
        };
        assert_eq!(got.reply.stop, stop);
        let usage = Usage {
            input: 7,
            cached: 4,
            output: 9,
            ..Usage::default()
        };
        assert_eq!(got.reply.usage, usage);
        assert_eq!((&*got.reply.id, &*got.reply.model), ("m1", "c"));
        assert_eq!(got.text, got.reply.text());
    }
}

/// Any reply, also ones no provider sends: strings of anything, counts of
/// any size.
type AnyReply = ([String; 5], Vec<(u8, [String; 4])>, [u64; 6], u8);

fn any_reply((words, blocks, counts, how): &AnyReply) -> Reply {
    let block = |(kind, [a, b, c, d]): &(u8, [String; 4])| {
        let [a, b, c, d] = [a, b, c, d].map(Clone::clone);
        match kind % 4 {
            0 => Block::Text { text: a, native: b },
            1 => Block::Thinking { text: a, native: b },
            2 => Block::ToolCall {
                id: a,
                name: b,
                input: c,
                native: d,
            },
            _ => Block::Raw { kind: a, json: b },
        }
    };
    let [server, id, model, why, _] = words.clone();
    let mut stop = STOPS[usize::from(how >> 1) % STOPS.len()].clone();
    if let Stop::Refused(w) | Stop::Other(w) = &mut stop {
        *w = why;
    }
    Reply {
        protocol: ["anthropic", "openai"][usize::from(how & 1)],
        server,
        id,
        model,
        content: blocks.iter().map(block).collect(),
        usage: Usage {
            input: counts[0],
            cached: counts[1],
            written: counts[2],
            keeps: (how & 16 == 0).then_some(Duration::from_secs(counts[3])),
            output: counts[4],
            cost: (how & 32 == 0).then_some(counts[5]),
        },
        stop,
    }
}

/// A saved message is one line of JSON and comes back as it was.
fn prop_saved(message: &Message) {
    let line = json::encode(message);
    assert!(!line.contains(['\n', '\r']), "one line: {line}");
    assert!(is_object(&line), "{line}");
    assert_eq!(json::decode::<Message>(&line).as_ref(), Ok(message));
}

mod tests {
    use super::*;

    #[test]
    fn saved_replies() {
        check!()
            .with_type::<AnyReply>()
            .for_each(|r| prop_saved(&any_reply(r).into()));
    }

    #[test]
    fn saved_conversations() {
        check!()
            .with_type::<(Vec<Step>, Vec<u8>)>()
            .for_each(|(steps, bytes)| {
                log(steps).iter().for_each(prop_saved);
                let image = Image::Bytes {
                    media_type: "image/webp",
                    data: bytes.as_slice().into(),
                };
                prop_saved(&Message::user(image));
            });
    }

    /// What is on disk today has to be read by every later version.
    #[test]
    fn saved_format() {
        let reply = Reply {
            protocol: "anthropic",
            server: "https://api.anthropic.com".into(),
            id: "msg_1".into(),
            model: "claude-opus-5-6".into(),
            content: vec![
                Block::Thinking {
                    text: "hm".into(),
                    native: "c2ln".into(),
                },
                Block::ToolCall {
                    id: "toolu_1".into(),
                    name: "shell".into(),
                    input: "{\"command\": \"ls\"}".into(),
                    native: String::new(),
                },
                // Line breaks between members, and an escape: every byte.
                Block::Raw {
                    kind: "new".into(),
                    json: "{\"type\":\"new\",\n \"n\": 1.0e2, \"s\":\"\\ud800\"}".into(),
                },
            ],
            usage: Usage {
                input: 12,
                cached: 3,
                keeps: Some(Duration::from_mins(5)),
                output: 4,
                ..Usage::default()
            },
            stop: Stop::Refused("no".into()),
        };
        let messages = [
            (
                Message::User(parts(2, "hi")),
                r#"{"role":"user","content":[{"type":"text","text":"hi"},{"type":"image","media_type":"image/gif","data":"R0lGODlh"}]}"#,
            ),
            (
                reply.into(),
                r#"{"role":"assistant","protocol":"anthropic","server":"https://api.anthropic.com","id":"msg_1","model":"claude-opus-5-6","content":[{"type":"thinking","text":"hm","native":"c2ln"},{"type":"tool_call","id":"toolu_1","name":"shell","input":"{\"command\": \"ls\"}","native":""},{"type":"raw","kind":"new","json":"{\"type\":\"new\",\n \"n\": 1.0e2, \"s\":\"\\ud800\"}"}],"usage":{"input":12,"cached":3,"written":0,"keeps":300,"output":4},"stop":"refused","why":"no"}"#,
            ),
            (
                vec![ToolResult::error(Image::Url("https://x/y".into()))].into(),
                r#"{"role":"tools","results":[{"content":[{"type":"image","url":"https://x/y"}],"is_error":true}]}"#,
            ),
        ];
        for (message, line) in messages {
            assert_eq!(json::encode(&message), line);
            prop_saved(&message);
        }
        // Of a version to come: what has no place here is refused, what
        // only adds to something known is passed over.
        let decode = |line: &str| json::decode::<Message>(line);
        for line in [
            r#"{"role":"system","content":[]}"#,
            r#"{"role":"user","content":[{"type":"sound","data":""}]}"#,
            r#"{"role":"user","content":[{"type":"image","file":"x.png"}]}"#,
            r#"{"role":"user","content":[{"type":"image","media_type":"image/x","data":""}]}"#,
        ] {
            assert!(decode(line).is_err(), "{line}");
        }
        let line = r#"{"role":"user","by":"me","content":[{"type":"text","text":"hi"}]}"#;
        assert_eq!(decode(line), Ok(Message::user("hi")));
        let line = r#"{"role":"assistant","protocol":"new","server":"s","id":"","model":"m","content":[],"usage":{"input":1,"output":2},"stop":"end"}"#;
        let Ok(Message::Assistant(reply)) = decode(line) else {
            panic!("a reply");
        };
        assert_eq!((reply.protocol, &*reply.server), ("", "s"));
    }

    /// The first `end` bytes of a well-formed stream, cut at `cuts`.
    fn cut(body: &[u8], cuts: &[u8], end: u16) {
        prop_cuts(&body[..body.len().min(usize::from(end))], cuts);
    }

    #[test]
    fn who_takes_an_effort() {
        let claude = Provider::anthropic("k");
        for (model, efforts) in [
            ("claude-opus-5-6", 5),
            ("claude-opus-5", 5),
            ("claude-opus-4-7", 5),
            ("claude-opus-4-6", 4),
            ("claude-opus-4-5-20251101", 0),
            ("claude-sonnet-4-20250514", 0),
            // Not version 7.
            ("claude-3-7-sonnet-20250219", 0),
            ("claude-3-haiku-20240307", 0),
            ("another", 0),
        ] {
            let known = claude.facts(model).efforts.unwrap_or_default();
            assert_eq!(known.names().count(), efforts, "{model}");
            assert_eq!(claude.protocol.thinks(model), efforts > 0, "{model}");
        }
    }

    #[test]
    fn append_only() {
        check!()
            .with_type::<Vec<Step>>()
            .for_each(|s| prop_append_only(&s[..s.len().min(8)]));
    }

    #[test]
    fn well_formed_anthropic() {
        check!()
            .with_type::<Vec<Step>>()
            .for_each(|s| prop_well_formed_anthropic(s));
    }

    #[test]
    fn well_formed_openai() {
        check!()
            .with_type::<Vec<Step>>()
            .for_each(|s| prop_well_formed_openai(s));
    }

    #[test]
    fn cuts_bytes() {
        check!()
            .with_type::<(Vec<u8>, Vec<u8>)>()
            .for_each(|(b, c)| prop_cuts(b, c));
    }

    #[test]
    fn cuts_anthropic() {
        check!()
            .with_type::<(Vec<Piece>, Vec<u8>, u16)>()
            .for_each(|(p, c, end)| cut(anthropic_body(p).0.as_bytes(), c, *end));
    }

    #[test]
    fn cuts_openai() {
        check!()
            .with_type::<(Vec<Piece>, Vec<u8>, u16)>()
            .for_each(|(p, c, end)| cut(openai_body(p).0.as_bytes(), c, *end));
    }

    #[test]
    fn lossless() {
        check!()
            .with_type::<(Vec<Piece>, Vec<u8>)>()
            .for_each(|(p, c)| prop_lossless(p, c));
    }

    /// An event like the one before it but for its string is not read whole:
    /// it means the same as if it were.
    #[test]
    fn events_alike() {
        let start = |n: u8| {
            let start = r#"{"type":"content_block_start","content_block":{"type":"text"},"index":"#;
            format!("{start}{n}}}")
        };
        let more = |n: u8, text: &str, end: &str| {
            let head = r#"{"type":"content_block_delta","index":"#;
            format!(r#"{head}{n},"delta":{{"type":"text_delta","text":{text}}}{end}}}"#)
        };
        let mut stream = Provider::anthropic("k").stream();
        let mut say = |event: &str| stream.event(event, &mut |_| {});
        say(&start(0)).unwrap();
        say(&start(1)).unwrap();
        for (n, text) in [
            (0, r#""a""#),
            (0, r#""\u0062\n""#),
            (0, r#""""#),
            (0, r#" "c""#),
            (1, r#""d""#),
            (1, r#""e""#),
            (0, r#""f\\""#),
        ] {
            say(&more(n, text, "")).unwrap();
        }
        say(&more(1, r#""g""#, r#","more":[1]"#)).unwrap();
        // One that is cut, or has something behind it, is no event at all.
        let whole = more(1, r#""h""#, r#","more":[1]"#);
        for bad in [&whole[..whole.len() - 1], &format!("{whole}}}")] {
            assert!(say(bad).is_err(), "{bad}");
        }
        say(&start(0)).unwrap();
        say(&more(0, r#""i""#, "")).unwrap();
        say(&more(0, r#""j""#, "")).unwrap();
        let reply = stream.into_reply();
        let texts = reply.content.iter().map(|b| match b {
            Block::Text { text, .. } => &**text,
            other => panic!("{other:?}"),
        });
        assert_eq!(texts.collect::<Vec<_>>(), ["ab\ncf\\", "deg", "ij"]);
    }

    #[test]
    fn failures() {
        let a = Provider::anthropic("k");
        let got = decode(
            &a,
            b"data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"busy\"}}\n\n",
            &[],
        );
        assert_eq!(
            got.error.map(|e| (e.message, e.transient)),
            Some(("busy".into(), true))
        );
        let got = decode(&a, b"data: nope\n\n", &[]);
        assert!(got.error.is_some_and(|e| !e.transient));
        let got = decode(
            &a,
            b"data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"x\"}}\n\n",
            &[],
        );
        assert!(got.error.is_some(), "a delta without a block");
        assert!(
            a.stream().end().is_err_and(|e| e.transient),
            "cut before the end"
        );
        let e = Error::status(429, Some("7"), br#"{"error":{"message":"slow down"}}"#);
        assert_eq!(e.to_string(), "HTTP 429: slow down");
        assert!(e.transient && e.retry_after.is_some_and(|d| d.as_secs() == 7));
        let e = Error::status(
            429,
            None,
            br#"{"error":{"message":"x","code":"project_spend_limit_exceeded"}}"#,
        );
        assert!(!e.transient, "no use in waiting");
        assert_eq!(
            Error::status(502, None, b"<html>\n").to_string(),
            "HTTP 502"
        );
        assert_eq!(
            Error::status(404, None, b"no such model\n").to_string(),
            "HTTP 404: no such model"
        );
        assert!(!Error::status(401, None, b"").transient);
        let got = decode(
            &a,
            b"data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\",\"stop_details\":{\"category\":\"cyber\"}}}\n\n",
            &[],
        );
        assert_eq!(got.reply.stop, Stop::Refused("cyber".into()));
    }

    /// A prompt to be kept warm differs in nothing the cache goes by.
    #[test]
    fn warm() {
        let log = [Message::user("hi")];
        for (provider, model, keep, says) in [
            (
                Provider::anthropic("k"),
                "claude-opus-5-6",
                r#""max_tokens":0,"stream":false,"#,
                r#"{"id":"m","model":"c","content":[],"stop_reason":"max_tokens","usage":{"input_tokens":2,"cache_read_input_tokens":90,"cache_creation_input_tokens":8,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":8},"output_tokens":0}}"#,
            ),
            (
                Provider::openai("k"),
                "gpt-6.3-astra",
                r#""prompt_cache_options":{"prewarm":true},"#,
                r#"{"id":"r","model":"c","output":[],"usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":90,"cache_write_tokens":8,"cache_write_tokens_details":{"ttl_12h_tokens":8}},"output_tokens":0}}"#,
            ),
        ] {
            assert!(provider.warms && provider.protocol.warms(model));
            let body = |warm| {
                let prompt = Prompt {
                    warm,
                    ..Prompt::new(model, &log)
                };
                provider.request(&prompt).body.unwrap()
            };
            let (cold, warm) = (body(false), body(true));
            assert!(warm.contains(keep), "{warm}");
            let end = |s: &str| s[s.rfind("[{").unwrap()..].to_owned();
            assert_eq!(end(&cold), end(&warm));
            let usage = provider.warmed(says.as_bytes()).unwrap();
            assert_eq!((usage.input, usage.cached, usage.written), (100, 90, 8));
            let hours = if provider.name == "openai" { 12 } else { 1 };
            assert_eq!(usage.keeps, Some(Duration::from_hours(hours)));
            assert!(provider.warmed(b"[]").is_err() && provider.warmed(b"\xff").is_err());
        }
        let known = |model| crate::Protocol::warms(&crate::OpenAi, model);
        assert!(known("gpt-5.6") && known("gpt-6") && known("gpt-5.10-mini"));
        assert!(!known("gpt-5.5") && !known("gpt-5") && !known("o3") && !known("gpt-oss"));
    }

    #[test]
    fn windows() {
        let a = |model| Provider::anthropic("k").facts(model).window;
        assert_eq!(a("claude-opus-5-6"), Some(1_000_000));
        assert_eq!(a("claude-haiku-4-5-20251001"), Some(200_000));
        assert_eq!(a("claude-opus-5-7"), None);
        let o = |model| Provider::openai("k").facts(model).window;
        assert_eq!(o("gpt-6.3-astra"), Some(1_050_000));
        let reads = Provider::openai("k").facts("gpt-5.2").input;
        assert_eq!((reads, o("other")), (Some(272_000), None));
        let listed = |p: &Provider, page: &str| {
            let models = p.model_page(page.as_bytes()).unwrap().models;
            models.iter().map(|m| m.window).collect::<Vec<_>>()
        };
        assert_eq!(
            listed(
                &Provider::anthropic("k"),
                r#"{"data":[{"id":"a","max_input_tokens":7},{"id":"b","max_input_tokens":0},{"id":"c","max_input_tokens":null}]}"#
            ),
            [Some(7), None, None]
        );
        assert_eq!(
            listed(
                &Provider::openai("k"),
                r#"{"data":[{"id":"a","context_length":7},{"id":"b","max_model_len":8},{"id":"c"}]}"#
            ),
            [Some(7), Some(8), None]
        );
    }

    /// All requests of a conversation go where its cache is; Claude behind a
    /// gateway has one only if asked to.
    #[test]
    fn cache_key() {
        let o = Provider::new(&crate::OpenAi, "https://gate.test/v1", "k");
        let body = |system, model, log: &[Message]| {
            let prompt = Prompt {
                system,
                ..Prompt::new(model, log)
            };
            o.request(&prompt).body.unwrap()
        };
        let key = |body: &str| {
            let (_, rest) = body.split_once(r#""prompt_cache_key":""#).unwrap();
            rest[..16].to_owned()
        };
        let one = [Message::user("hi")];
        let more = [Message::user("hi"), Message::user("so")];
        let first = body("S", "x", &one);
        assert_eq!(key(&first), key(&body("S", "x", &more)));
        assert_ne!(key(&first), key(&body("S", "x", &more[1..])));
        assert_ne!(key(&first), key(&body("T", "x", &one)));
        assert!(!first.contains("cache_control"));
        let claude = body("S", "anthropic/claude-opus-5.6", &one);
        assert!(claude.contains(r#""cache_control":{"type":"ephemeral"},"#));
    }

    /// Requests in full, once each: what a server sees.
    #[test]
    #[expect(clippy::too_many_lines, reason = "one conversation, twice in full")]
    fn requests() {
        let text = |s: &str| Block::Text {
            text: s.into(),
            native: String::new(),
        };
        let call = |id: &str, input: &str| Block::ToolCall {
            id: id.into(),
            name: "sh".into(),
            input: input.into(),
            native: String::new(),
        };
        let log = [
            Message::user("hi"),
            Message::from(Reply {
                protocol: "anthropic",
                server: crate::Anthropic::BASE.into(),
                content: vec![
                    Block::Thinking {
                        text: String::new(),
                        native: "sig".into(),
                    },
                    text("ok"),
                    call("t1", "{\"c\":1}"),
                    call("t2", "{\"c\":"),
                ],
                stop: Stop::Tools,
                ..Reply::default()
            }),
            Message::from(vec![
                ToolResult {
                    content: vec![
                        "1".into(),
                        Image::from_bytes(b"GIF89a".as_slice()).expect("gif").into(),
                    ],
                    is_error: false,
                },
                ToolResult::error("bad"),
            ]),
            Message::from(Reply {
                protocol: "openai",
                server: "https://localhost:1/v1".into(),
                content: vec![
                    Block::Thinking {
                        text: "hm".into(),
                        native: r#"{"type":"reasoning","id":"rs"}"#.into(),
                    },
                    Block::Text {
                        text: "so".into(),
                        native: r#"{"id":"msg","phase":"commentary"}"#.into(),
                    },
                    Block::ToolCall {
                        id: "c1".into(),
                        name: "sh".into(),
                        input: String::new(),
                        native: "fc".into(),
                    },
                ],
                stop: Stop::Tools,
                ..Reply::default()
            }),
            vec![ToolResult::ok("2")].into(),
        ];
        let a = Provider::anthropic("k").request(&Prompt {
            system: "S",
            ..Prompt::new("claude-opus-5-6", &log)
        });
        assert_eq!(
            a.headers,
            [
                ("content-type", "application/json".to_owned()),
                ("anthropic-version", "2026-10-21".to_owned()),
                (
                    "anthropic-beta",
                    "server-side-fallback-2026-07-01".to_owned()
                ),
                ("x-api-key", "k".to_owned()),
            ]
        );
        assert_eq!(
            a.body.as_deref(),
            Some(concat!(
                r#"{"model":"claude-opus-5-6","max_tokens":64000,"stream":true,"cache_control":{"type":"ephemeral"},"#,
                r#""thinking":{"type":"adaptive","display":"summarized"},"fallbacks":"default","#,
                r#""system":[{"type":"text","text":"S","cache_control":{"type":"ephemeral"}}],"#,
                r#""messages":[{"role":"user","content":"hi"},{"role":"assistant","content":["#,
                r#"{"type":"thinking","thinking":"","signature":"sig"},{"type":"text","text":"ok"},"#,
                r#"{"type":"tool_use","id":"t1","name":"sh","input":{"c":1}},"#,
                r#"{"type":"tool_use","id":"t2","name":"sh","input":{"INVALID_JSON":"{\"c\":"}}]},"#,
                r#"{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":["#,
                r#"{"type":"text","text":"1"},{"type":"image","source":{"type":"base64","media_type":"image/gif","data":"R0lGODlh"}}]},"#,
                r#"{"type":"tool_result","tool_use_id":"t2","content":"bad","is_error":true}]},"#,
                r#"{"role":"assistant","content":[{"type":"text","text":"so"},{"type":"tool_use","id":"call_3_1","name":"sh","input":{}}]},"#,
                r#"{"role":"user","content":[{"type":"tool_result","tool_use_id":"call_3_1","content":"2"}]}]}"#,
            ))
        );
        let o = Provider::new(&crate::OpenAi, "localhost:1/v1/", "");
        let r = o.request(&Prompt {
            system: "S",
            ..Prompt::new("gpt-6.3-astra", &log)
        });
        assert_eq!(r.url, "https://localhost:1/v1/responses");
        assert_eq!(r.headers.len(), 1, "no key, no header");
        assert_eq!(
            r.body.as_deref(),
            Some(concat!(
                r#"{"stream":true,"model":"gpt-6.3-astra","store":false,"include":["reasoning.encrypted_content"],"#,
                r#""reasoning":{"summary":"auto"},"instructions":"S","prompt_cache_key":"984ec619faa3a3b5","input":["#,
                r#"{"type":"message","role":"user","content":"hi"},{"type":"message","role":"assistant","content":"ok"},"#,
                r#"{"type":"function_call","call_id":"call_1_1","name":"sh","arguments":"{\"c\":1}"},"#,
                r#"{"type":"function_call","call_id":"call_1_2","name":"sh","arguments":"{\"INVALID_JSON\":\"{\\\"c\\\":\"}"},"#,
                r#"{"type":"function_call_output","call_id":"call_1_1","output":[{"type":"input_text","text":"1"},"#,
                r#"{"type":"input_image","image_url":"data:image/gif;base64,R0lGODlh"}]},"#,
                r#"{"type":"function_call_output","call_id":"call_1_2","output":"bad"},"#,
                r#"{"type":"reasoning","id":"rs"},"#,
                r#"{"type":"message","role":"assistant","id":"msg","status":"completed","phase":"commentary","content":[{"type":"output_text","text":"so","annotations":[]}]},"#,
                r#"{"type":"function_call","id":"fc","call_id":"c1","name":"sh","arguments":"{}"},"#,
                r#"{"type":"function_call_output","call_id":"c1","output":"2"}]}"#,
            ))
        );
        // Behind a proxy, and for models that know nothing of it, no extras.
        let proxy = Provider::new(&crate::Anthropic, "http://h", "k");
        let r = proxy.request(&Prompt::new("claude-haiku-4-5", &log[..1]));
        let body = r.body.expect("body");
        for extra in ["fallbacks", "thinking", "eager"] {
            assert!(!body.contains(extra), "{extra}");
        }
        assert!(
            !format!("{r:?} {proxy:?}", r = proxy.models(None)).contains("\"k\""),
            "no key in debug output"
        );
    }

    /// Reasoning nobody sealed goes back to servers that made it so, and not
    /// to those that refuse it.
    #[test]
    fn open_reasoning() {
        let item =
            r#"{"type":"reasoning","id":"rs","content":[{"type":"reasoning_text","text":"hm"}]}"#;
        for (home, away, native) in [
            (
                Provider::anthropic("k"),
                Provider::new(&crate::Anthropic, "h", "k"),
                "",
            ),
            (
                Provider::openai("k"),
                Provider::new(&crate::OpenAi, "h", "k"),
                item,
            ),
        ] {
            let reply = |from: &Provider| Reply {
                protocol: from.protocol.about().name,
                server: from.base.clone(),
                content: vec![
                    Block::Thinking {
                        text: "hm".into(),
                        native: native.into(),
                    },
                    Block::text("ok".into()),
                ],
                stop: Stop::End,
                ..Reply::default()
            };
            let sent = |from: &Provider, to: &Provider| {
                let log = [Message::user("hi"), reply(from).into(), Message::user("so")];
                to.request(&Prompt::new("m", &log)).body.expect("a body")
            };
            assert!(!sent(&home, &home).contains("hm"));
            assert!(sent(&away, &away).contains("hm"));
            // Another vendor speaking the same protocol: only what was said.
            for (from, to) in [(&home, &away), (&away, &home)] {
                let body = sent(from, to);
                assert!(!body.contains("hm") && body.contains("ok"), "{body}");
            }
        }
    }

    /// `OpenAI` caches what is ahead of the conversation only as a message.
    #[test]
    fn instructions_are_cached() {
        let body = Provider::openai("k").request(&Prompt {
            system: "S",
            ..Prompt::new("gpt-6.3-astra", &[Message::user("hi")])
        });
        let body = body.body.expect("a body");
        let first = r#""input":[{"type":"message","role":"developer","content":"S"},"#;
        assert!(
            body.contains(first) && !body.contains("instructions"),
            "{body}"
        );
    }

    #[test]
    fn model_lists() {
        let a = Provider::anthropic("k");
        assert_eq!(
            a.models(Some("m&x=1")).url,
            "https://api.anthropic.com/v1/models?limit=1000&after_id=mx1"
        );
        let page = a
            .model_page(br#"{"data":[{"id":"c","display_name":"C","max_tokens":128000,"capabilities":{}}],"has_more":true,"last_id":"c"}"#)
            .expect("a page");
        assert_eq!((page.models.len(), page.next.as_deref()), (1, Some("c")));
        assert_eq!(page.models[0].max_output, Some(128_000));
        let empty = a
            .model_page(br#"{"data":[],"has_more":true,"last_id":"c"}"#)
            .expect("a page");
        assert_eq!(empty.next, None, "no endless paging");
        assert!(a.model_page(b"<html>").is_err());
        let o = Provider::openai("k")
            .model_page(br#"{"object":"list","data":[{"id":"g"}]}"#)
            .expect("a page");
        assert_eq!(o.models[0].id, "g");
    }

    #[test]
    fn openai_endings() {
        let o = Provider::openai("k");
        let end = |body: &str| decode(&o, format!("data: {body}\n\n").as_bytes(), &[]);
        let got = end(
            r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#,
        );
        assert_eq!((got.reply.stop, got.done), (Stop::Length, true));
        let got = end(
            r#"{"type":"response.failed","response":{"error":{"code":"rate_limit_exceeded","message":"slow"}}}"#,
        );
        assert_eq!(
            got.error.map(|e| (e.message, e.transient)),
            Some(("slow".into(), true))
        );
        let got = end(r#"{"type":"error","code":"invalid_prompt","message":"no","param":null}"#);
        assert_eq!(got.error.map(|e| e.transient), Some(false));
        let got = end(r#"{"type":"response.output_text.delta","output_index":4,"delta":"x"}"#);
        assert!(got.error.is_some(), "a delta without its item");
    }

    /// What a request that failed says, both ways a socket may put it.
    #[test]
    fn errors_over_a_socket() {
        let error = |event: &str| {
            let mut stream = Provider::openai("k").stream();
            let e = stream.event(event, &mut |_| {}).expect_err("an error");
            (e.message, e.transient, e.too_long, e.retry_after)
        };
        let second = Some(Duration::from_secs(1));
        assert_eq!(
            error(
                r#"{"type":"error","status":429,"error":{"code":"rate_limit_exceeded","message":"slow","headers":{"retry-after":"1"}}}"#
            ),
            ("HTTP 429: slow".into(), true, false, second)
        );
        assert_eq!(
            error(
                r#"{"type":"error","status":429,"error":{"code":"insufficient_quota","message":"pay","headers":null}}"#
            ),
            ("HTTP 429: pay".into(), false, false, None)
        );
        let long = r#""code":"context_length_exceeded","message":"much""#;
        assert_eq!(
            error(&format!(
                r#"{{"type":"error","status":400,"error":{{{long}}}}}"#
            )),
            ("HTTP 400: much".into(), false, true, None)
        );
        for event in [
            format!(r#"{{"type":"error",{long},"param":null}}"#),
            format!(r#"{{"type":"error","error":{{{long}}}}}"#),
        ] {
            assert_eq!(error(&event), ("much".into(), false, true, None));
        }
        assert!(error(r#"{"type":"error","code":null,"message":"hm"}"#).1);
        // Too late to ask again here: that is for the next request.
        for code in [
            "previous_response_not_found",
            "websocket_connection_limit_reached",
        ] {
            for event in [
                format!(r#"{{"type":"error","code":"{code}","message":"no"}}"#),
                format!(
                    r#"{{"type":"error","status":400,"error":{{"code":"{code}","message":"no"}}}}"#
                ),
            ] {
                assert_eq!(heard(&event), Heard::Stale);
                assert_eq!(error(&event), ("no".into(), true, false, None));
            }
        }
    }

    #[test]
    fn what_a_message_means() {
        let more = r#"{"type":"response.output_text.delta","delta":"\"type\":\"error\""}"#;
        assert_eq!(heard(more), Heard::More);
        assert_eq!(heard("nonsense"), Heard::More, "the stream says so");
        let whole = r#"{"type":"response.completed","response":{"id":"resp_7"}}"#;
        assert_eq!(heard(whole), Heard::Reply("resp_7".into()));
        for end in [
            r#"{"type":"response.incomplete","response":{"id":"resp_7"}}"#,
            r#"{"type":"response.failed","response":{"id":"resp_7"}}"#,
            r#"{"type":"error","status":500,"error":{"message":"x"}}"#,
        ] {
            assert_eq!(heard(end), Heard::End);
        }
    }

    /// Only a reply that goes back just as it came may be left out.
    #[test]
    fn what_a_server_remembers() {
        let p = Provider::openai("k");
        let sealed = r#"{"type":"reasoning","id":"rs","summary":[],"encrypted_content":"x"}"#;
        let good = Reply {
            protocol: "openai",
            server: p.base.clone(),
            id: "resp_1".into(),
            content: vec![
                Block::Thinking {
                    text: String::new(),
                    native: sealed.into(),
                },
                Block::Text {
                    text: "so".into(),
                    native: r#"{"id":"msg"}"#.into(),
                },
                Block::ToolCall {
                    id: "call_a".into(),
                    name: "sh".into(),
                    input: "{}".into(),
                    native: "fc".into(),
                },
            ],
            stop: Stop::Tools,
            ..Reply::default()
        };
        let follows = |p: &Provider, reply: &Reply| {
            let log = [
                Message::user("hi"),
                reply.clone().into(),
                vec![ToolResult::ok("1")].into(),
                Message::user("and"),
            ];
            let request = p.request(&Prompt::new("gpt-6", &log));
            let follows = request.follows().map(|(id, said)| {
                let before = p.request(&Prompt::new("gpt-6", &log[..1]));
                assert_eq!(said, before.says());
                id.to_owned()
            });
            (follows, request.rest())
        };
        let (id, rest) = follows(&p, &good);
        assert_eq!(id.as_deref(), Some("resp_1"));
        let rest = rest.expect("the rest");
        assert!(rest.starts_with(
            r#"{"type":"response.create","previous_response_id":"resp_1","model":"gpt-6","store":false,"#
        ));
        assert!(rest.ends_with(
            r#""input":[{"type":"function_call_output","call_id":"call_a","output":"1"},{"type":"message","role":"user","content":"and"}]}"#
        ));
        let bad = |change: &dyn Fn(&mut Reply)| {
            let mut reply = good.clone();
            change(&mut reply);
            assert_eq!(follows(&p, &reply), (None, None), "{reply:?}");
        };
        bad(&|r| r.id.clear());
        bad(&|r| r.server = "https://gate.test".into());
        bad(&|r| r.stop = Stop::Unfinished);
        bad(&|r| r.stop = Stop::Length);
        bad(&|r| r.stop = Stop::Refused(String::new()));
        // (Calls it did not stop for are not sent.)
        bad(&|r| r.stop = Stop::End);
        let block = |at: usize, block: Block| bad(&|r| r.content[at] = block.clone());
        block(
            0,
            Block::Thinking {
                text: "hm".into(),
                native: r#"{"type":"reasoning"}"#.into(),
            },
        );
        block(1, Block::text("so".into()));
        block(1, Block::text(" ".into()));
        block(1, Block::raw(Raw::trusted(sealed)).expect("a block"));
        for (id, input, native) in [
            ("call_a", r#"{"a":"#, "fc"),
            ("call_a", "", "fc"),
            ("call_a", "[1]", "fc"),
            ("call_a", "{}", ""),
            ("a b", "{}", "fc"),
        ] {
            let call = Block::ToolCall {
                id: id.into(),
                name: "sh".into(),
                input: input.into(),
                native: native.into(),
            };
            block(2, call);
        }
        bad(&|r| r.content.truncate(1));

        // Others get all of it, in a plain request.
        let gate = Provider::new(&crate::OpenAi, "https://gate.test/v1", "k");
        assert!(gate.request(&Prompt::new("m", &[])).socket.is_none());
        let warm = Prompt {
            warm: true,
            ..Prompt::new("gpt-6", &[])
        };
        assert!(p.request(&warm).socket.is_none());
    }
}

/// How many items a request says.
fn count(body: &str) -> usize {
    #[derive(Decode)]
    struct Body<'a> {
        input: Vec<Raw<'a>>,
    }
    json::decode::<Body<'_>>(body).expect("a body").input.len()
}

/// A server that remembers, asked for one thing after the other, is asked for
/// just what a plain request has: however the conversation goes on, and
/// whatever was not remembered in between.
#[test]
fn the_rest_is_enough() {
    use crate::testing::{Memory, Script, events};
    type Turn = (String, Vec<String>, u8, String);
    check!().with_type::<Vec<Turn>>().for_each(|turns| {
        let p = Provider::openai("k");
        let mut memory = Memory::default();
        // (The last reply's id and what it answered.)
        let mut known: Option<(String, String)> = None;
        let mut log: Vec<Message> = Vec::new();
        for (say, calls, how, model) in turns {
            let begun = [2, 4].contains(&(how % 7)) && !log.is_empty();
            if begun {
                log.truncate(log.len() / 2);
            }
            log.push(Message::user(format!("u{say}")));
            let mut asks = Prompt::new("gpt-6", &log);
            if how % 5 == 1 {
                asks.model = model;
            }
            let mut request = p.request(&asks);
            let body = request.body.clone().expect("a body");
            let follows = request.follows();
            let goes_on = known.is_some() && follows == known.as_ref().map(|(i, s)| (&**i, &**s));
            let message = if goes_on {
                request.rest().expect("a rest")
            } else {
                request.whole()
            };
            let heard_all = memory.asks(&message).expect("a request");
            let heard_all = heard_all.expect("a reply that is remembered");
            // (The server has its items as it wrote them.)
            let read = |body: &str| crate::testing::asked(body).expect("a request");
            assert_eq!(read(&heard_all), read(&body));
            assert_eq!(count(&heard_all), count(&body));
            let calls = calls.iter().take(2);
            let script = Script {
                thinking: vec!["hm".into()],
                text: vec![say.clone()],
                calls: calls.map(|c| ("sh".into(), c.clone())).collect(),
                cut: how % 11 == 3,
                cached: 0,
            };
            let said = p.request(&asks).says().to_owned();
            let mut stream = p.stream();
            known = None;
            for event in events("openai", &script, &mut |s| json::encode(s)) {
                let event = memory.says(&event);
                stream.event(&event, &mut |_| {}).expect("an event");
                if let Heard::Reply(id) = heard(&event) {
                    known = Some((id, said.clone()));
                }
            }
            let reply = stream.into_reply();
            let results = vec![ToolResult::ok("1"); reply.calls().count()];
            log.push(reply.into());
            if !results.is_empty() {
                log.push(results.into());
            }
        }
    });
}
