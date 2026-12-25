use alloc::borrow::{Cow, ToOwned as _};
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell;
use core::time::Duration;

use json::{Decode, Encode, Raw, With, Writer};

use crate::encode::{Turn, answers, capacity, input, items, parts, turns};
use crate::message::{Block, Image, Message, Part, Reply, Stop};
use crate::provider::{Error, Model, ModelPage, Prompt, Protocol, Provider, is_too_long};
use crate::socket::{Follows, Heard};
use crate::stream::{Draft, Show};

/// OpenAI's Responses API, which other servers speak too (vLLM, Ollama,
/// OpenRouter, …). Nothing is stored on the server: the whole conversation
/// goes along each time, with the reasoning encrypted; over a
/// [`socket`](crate::socket), which the first-party server has, only once.
///
/// [`Prompt::max_output`] is not sent; the models' own limits apply.
#[derive(Clone, Copy, Debug)]
pub struct OpenAi;

const NAME: &str = "openai";

// ── what is sent ────────────────────────────────────────────────────────────

#[derive(Encode)]
struct Body<'a, M> {
    /// First: over a socket something else is there ([`HTTP`](crate::socket::HTTP)).
    stream: bool,
    model: &'a str,
    store: bool,
    /// Servers other than the first want to be asked for it.
    include: [&'a str; 1],
    reasoning: Option<Reasoning<'a>>,
    instructions: Option<&'a str>,
    tools: Option<Vec<Function<'a>>>,
    prompt_cache_options: Option<CacheOptions>,
    /// Requests with the same one go to the same machine, where the cache is.
    prompt_cache_key: String,
    /// Claude behind a gateway caches only if asked to.
    cache_control: Option<Ephemeral>,
    /// Last, as each request only adds to the one before.
    input: M,
}

#[derive(Encode)]
#[json(tag = "type", name = "ephemeral")]
struct Ephemeral {}

/// The same for all requests of a conversation: it is made (FNV-1a) of what
/// they begin with.
fn cache_key(p: &Prompt<'_>) -> String {
    let first = p.messages.first().and_then(|m| match m {
        Message::User(parts) => parts.iter().find_map(|p| match p {
            Part::Text(text) => Some(&**text),
            _ => None,
        }),
        _ => None,
    });
    let bytes = p.system.bytes().chain(first.unwrap_or_default().bytes());
    let hash = bytes.fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    alloc::format!("{hash:016x}")
}

#[derive(Encode)]
struct CacheOptions {
    prewarm: bool,
}

#[derive(Encode)]
struct Reasoning<'a> {
    effort: Option<&'a str>,
    summary: Option<&'a str>,
}

#[derive(Encode)]
#[json(tag = "type", name = "function")]
struct Function<'a> {
    name: &'a str,
    description: &'a str,
    parameters: Raw<'a>,
    /// Off: strict schemas know no optional members.
    strict: bool,
}

#[derive(Encode)]
#[json(tag = "type")]
enum Input<'a> {
    Message {
        role: &'static str,
        id: Option<&'a str>,
        status: Option<&'a str>,
        phase: Option<Cow<'a, str>>,
        content: Content<'a>,
    },
    FunctionCall {
        id: Option<&'a str>,
        call_id: Cow<'a, str>,
        name: &'a str,
        arguments: Cow<'a, str>,
    },
    FunctionCallOutput {
        call_id: Cow<'a, str>,
        output: Content<'a>,
    },
    #[json(other)]
    Raw(Raw<'a>),
}

/// What a message or a tool result holds.
enum Content<'a> {
    /// Input.
    Parts(&'a [Part]),
    /// The model's own text, sent back.
    Said(&'a str),
    /// Text another model wrote.
    Text(&'a str),
}

#[derive(Encode)]
#[json(tag = "type")]
enum Piece<'a> {
    InputText {
        text: &'a str,
    },
    InputImage {
        image_url: Url<'a>,
    },
    OutputText {
        text: &'a str,
        annotations: [u64; 0],
    },
}

struct Url<'a>(&'a Image);

impl Encode for Url<'_> {
    fn encode(&self, w: &mut Writer) {
        match self.0 {
            Image::Url(url) => w.string(url),
            Image::Bytes { media_type, data } => {
                w.base64(&alloc::format!("data:{media_type};base64,"), data);
            }
        }
    }
}

impl Encode for Content<'_> {
    fn encode(&self, w: &mut Writer) {
        match *self {
            Self::Text(text) => w.string(text),
            Self::Said(text) => [Piece::OutputText {
                text,
                annotations: [],
            }]
            .encode(w),
            Self::Parts(all) => parts(w, all, |p| match p {
                Part::Text(text) => Piece::InputText { text },
                Part::Image(image) => Piece::InputImage {
                    image_url: Url(image),
                },
            }),
        }
    }
}

/// What a message is known by besides its text ([`Block`]'s `native`).
#[derive(Encode, Decode)]
struct Identity<'a> {
    id: Cow<'a, str>,
    phase: Option<Cow<'a, str>>,
}

/// Whether the server itself can read this reasoning again (else its text is
/// all there is).
fn sealed(item: &str) -> bool {
    matches!(
        json::decode(item),
        Ok(Output::Reasoning {
            encrypted_content: Some(_)
        })
    )
}

/// Whether the server remembers the reply at `at`, its own, just as it is
/// sent back: whole, with nothing left out, renamed or repaired. (Of a kind of
/// block that is not known here, nobody knows.)
fn remembered(reply: &Reply, at: usize, to: &Provider) -> bool {
    let same = |(call_id, block): &(Cow<'_, str>, &Block)| match block {
        Block::Text { native, .. } => json::decode::<Identity<'_>>(native).is_ok(),
        Block::Thinking { native, .. } => sealed(native),
        Block::ToolCall {
            id,
            name,
            input: json,
            native,
        } => !native.is_empty() && call_id == id && input(name, json) == **json,
        Block::Raw { .. } => false,
    };
    reply.is_from(to)
        && !reply.id.is_empty()
        && matches!(reply.stop, Stop::End | Stop::Tools)
        && items(reply, at, to).filter(same).count() == reply.content.len()
}

/// The first-party server takes only reasoning it can [read](sealed), and
/// caches `system` where it is the first message. The last reply, if it is
/// [`remembered`].
fn write_input(p: &Prompt<'_>, to: &Provider, w: &mut Writer) -> Option<Follows> {
    let first_party = to.is_first_party();
    let message = |role, content| Input::Message {
        role,
        id: None,
        status: None,
        phase: None,
        content,
    };
    w.lit("[");
    let begin = w.written();
    let mut follows = None;
    if first_party && !p.system.is_empty() {
        message("developer", Content::Text(p.system)).encode(w);
    }
    for turn in turns(p.messages, to) {
        match turn {
            Turn::User(parts) => message("user", Content::Parts(parts)).encode(w),
            Turn::Assistant(reply, at) => {
                let from = w.written();
                let own = reply.is_from(to) && reply.stop != Stop::Unfinished;
                for (call_id, block) in items(reply, at, to) {
                    match block {
                        Block::Text { text, native } => {
                            match json::decode::<Identity<'_>>(native) {
                                Ok(known) if own => Input::Message {
                                    role: "assistant",
                                    id: Some(&known.id),
                                    status: Some("completed"),
                                    phase: known.phase,
                                    content: Content::Said(text),
                                }
                                .encode(w),
                                _ => message("assistant", Content::Text(text)).encode(w),
                            }
                        }
                        Block::Thinking { native: json, .. }
                            if json.is_empty() || (first_party && !sealed(json)) => {}
                        Block::Thinking { native: json, .. } | Block::Raw { json, .. } => {
                            Input::Raw(Raw::trusted(json)).encode(w);
                        }
                        Block::ToolCall {
                            name,
                            input: json,
                            native,
                            ..
                        } => Input::FunctionCall {
                            id: (own && !native.is_empty()).then_some(native),
                            call_id,
                            name,
                            arguments: input(name, json),
                        }
                        .encode(w),
                    }
                }
                follows = remembered(reply, at, to).then(|| Follows {
                    id: reply.id.clone(),
                    input: begin,
                    from,
                    to: w.written(),
                });
            }
            Turn::Tools(results, reply, at) => {
                for (call_id, r) in answers(results, reply, at, to) {
                    Input::FunctionCallOutput {
                        call_id,
                        output: Content::Parts(&r.content),
                    }
                    .encode(w);
                }
            }
        }
    }
    w.lit("]");
    follows
}

/// Models that reason, by name; others refuse to be asked about it.
fn reasons(model: &str) -> bool {
    let version = |rest: &str| {
        let digits = rest.split(|c: char| !c.is_ascii_digit()).next();
        digits.and_then(|d| d.parse::<u32>().ok())
    };
    match (model.strip_prefix("gpt-"), model.strip_prefix('o')) {
        (Some(rest), _) => version(rest).is_some_and(|v| v >= 5),
        (_, Some(rest)) => version(rest).is_some(),
        _ => false,
    }
}

// ── what comes back ─────────────────────────────────────────────────────────

#[derive(Decode)]
#[json(tag = "type")]
enum Event<'a> {
    #[json(name = "response.created")]
    Created { response: Response<'a> },
    #[json(name = "response.output_item.added")]
    Added { output_index: u64, item: Output<'a> },
    #[json(name = "response.output_item.done")]
    Finished { output_index: u64, item: Raw<'a> },
    #[json(name = "response.output_text.delta")]
    Text {
        output_index: u64,
        delta: Cow<'a, str>,
    },
    #[json(name = "response.refusal.delta")]
    Refusal {
        output_index: u64,
        delta: Cow<'a, str>,
    },
    #[json(name = "response.function_call_arguments.delta")]
    Arguments {
        output_index: u64,
        delta: Cow<'a, str>,
    },
    #[json(name = "response.reasoning_summary_text.delta")]
    Summary {
        output_index: u64,
        delta: Cow<'a, str>,
    },
    #[json(name = "response.reasoning_text.delta")]
    Reasoning {
        output_index: u64,
        delta: Cow<'a, str>,
    },
    #[json(name = "response.reasoning_summary_part.added")]
    SummaryPart {
        output_index: u64,
        #[json(default)]
        summary_index: u64,
    },
    #[json(name = "response.completed")]
    Completed { response: Response<'a> },
    #[json(name = "response.incomplete")]
    Incomplete { response: Response<'a> },
    #[json(name = "response.failed")]
    Failed { response: Response<'a> },
    /// The stream's has the failure's members; a socket's has the failure,
    /// and the status a request would have got.
    Error {
        status: Option<u64>,
        error: Option<Failure<'a>>,
        code: Option<Cow<'a, str>>,
        message: Option<String>,
    },
    #[json(other)]
    Other,
}

#[derive(Decode)]
struct Response<'a> {
    #[json(default)]
    id: Cow<'a, str>,
    #[json(default)]
    model: Cow<'a, str>,
    usage: Option<Tokens>,
    error: Option<Failure<'a>>,
    incomplete_details: Option<Why<'a>>,
}

#[derive(Decode)]
struct Tokens {
    #[json(default)]
    input_tokens: u64,
    #[json(default)]
    output_tokens: u64,
    input_tokens_details: Option<Cached>,
}

#[derive(Decode)]
struct Cached {
    #[json(default)]
    cached_tokens: u64,
    #[json(default)]
    cache_write_tokens: u64,
    cache_write_tokens_details: Option<Written>,
}

/// Those, by how long it keeps them.
#[derive(Decode)]
struct Written {
    #[json(default)]
    ttl_30m_tokens: u64,
    #[json(default)]
    ttl_12h_tokens: u64,
}

#[derive(Decode)]
struct Failure<'a> {
    code: Option<Cow<'a, str>>,
    message: Option<String>,
    headers: Option<Headers<'a>>,
}

#[derive(Decode)]
struct Headers<'a> {
    #[json(name = "retry-after")]
    retry_after: Option<Cow<'a, str>>,
}

#[derive(Decode)]
struct Why<'a> {
    #[json(default)]
    reason: Cow<'a, str>,
}

/// An output item, as far as it is known when it begins or ends.
#[derive(Decode)]
#[json(tag = "type")]
enum Output<'a> {
    Message {
        #[json(default)]
        id: Cow<'a, str>,
        phase: Option<Cow<'a, str>>,
    },
    Reasoning {
        encrypted_content: Option<Raw<'a>>,
    },
    FunctionCall {
        #[json(default)]
        id: Cow<'a, str>,
        call_id: Cow<'a, str>,
        name: Cow<'a, str>,
        #[json(default)]
        arguments: Cow<'a, str>,
    },
    #[json(other)]
    Other(Raw<'a>),
}

#[derive(Decode)]
struct Page {
    #[json(default)]
    data: Vec<Listed>,
}

#[derive(Decode)]
struct Listed {
    id: String,
    /// OpenRouter and others say this,
    context_length: Option<u64>,
    /// and vLLM this.
    max_model_len: Option<u64>,
}

/// What a socket says that is too old, or does not know the reply.
const STALE: [&str; 2] = [
    "previous_response_not_found",
    "websocket_connection_limit_reached",
];

fn failure(code: Option<&str>, message: Option<String>) -> Error {
    let code = code.unwrap_or_default();
    let message = message.unwrap_or_default();
    Error {
        transient: code.is_empty()
            || STALE.contains(&code)
            || ["server", "overloaded", "rate_limit", "timeout"]
                .iter()
                .any(|k| code.contains(k)),
        too_long: is_too_long(code) || is_too_long(&message),
        message,
        retry_after: None,
    }
}

/// An `event` that says so: with a status it is what a request would have got.
fn refusal(status: Option<u64>, e: Failure<'_>, event: &str) -> Error {
    match status {
        Some(status) if !e.code.as_deref().is_some_and(|code| STALE.contains(&code)) => {
            let after = e.headers.and_then(|h| h.retry_after);
            Error::status(status as u16, after.as_deref(), event.as_bytes())
        }
        _ => failure(e.code.as_deref(), e.message),
    }
}

/// The finished item's own account of what was streamed: it is complete, and
/// carries what the pieces left out.
fn finish(item: Raw<'_>, block: &mut Block) -> Result<(), Error> {
    match (item.decode()?, block) {
        (Output::Message { id, phase }, Block::Text { native, .. }) => {
            *native = json::encode(&Identity { id, phase });
        }
        (Output::Reasoning { .. }, Block::Thinking { native, .. }) => {
            item.text().clone_into(native);
        }
        (
            Output::FunctionCall {
                id,
                call_id,
                name,
                arguments,
            },
            Block::ToolCall {
                id: call,
                name: tool,
                input,
                native,
            },
        ) => {
            *native = id.into_owned();
            *call = call_id.into_owned();
            *tool = name.into_owned();
            *input = arguments.into_owned();
        }
        (Output::Other(raw), block @ Block::Raw { .. }) => *block = Block::raw(raw)?,
        _ => return Err(Error::protocol("the server finished another item")),
    }
    Ok(())
}

pub(crate) fn heard(message: &str) -> Heard {
    // (Nearly all are more of a text: their type is enough.)
    let kind = json::Reader::new(message).open_tagged("type");
    match kind.as_deref() {
        Ok("response.completed") => match json::decode(message) {
            Ok(Event::Completed { response }) => Heard::Reply(response.id.into_owned()),
            _ => Heard::End,
        },
        Ok("error") if STALE.iter().any(|code| message.contains(code)) => Heard::Stale,
        Ok("response.incomplete" | "response.failed" | "error") => Heard::End,
        _ => Heard::More,
    }
}

impl OpenAi {
    /// The first-party server.
    pub const BASE: &'static str = "https://api.openai.com/v1";
}

impl Protocol for OpenAi {
    fn name(&self) -> &'static str {
        NAME
    }

    fn home(&self) -> &'static str {
        Self::BASE
    }

    fn keeps(&self) -> Duration {
        Duration::from_mins(30)
    }

    fn packs(&self) -> &'static str {
        "zstd"
    }

    fn serves(&self, model: &str) -> bool {
        let o_series = |m: &str| m.starts_with(|c: char| c.is_ascii_digit());
        model.starts_with("gpt") || model.strip_prefix('o').is_some_and(o_series)
    }

    fn thinks(&self, model: &str) -> bool {
        reasons(model)
    }

    fn headers(&self, to: &Provider, headers: &mut Vec<(&'static str, String)>) {
        headers.extend(to.bearer_header());
    }

    fn sockets(&self) -> bool {
        true
    }

    fn prompt(&self, to: &Provider, p: &Prompt<'_>) -> (&'static str, String, Option<Follows>) {
        let first_party = to.is_first_party();
        let tools = p.tools.iter().map(|t| Function {
            name: &t.name,
            description: &t.description,
            parameters: Raw::trusted(&t.schema),
            strict: false,
        });
        let summary = reasons(p.model).then_some("auto");
        let mut w = Writer::with_capacity(capacity(p.messages) + p.system.len());
        let follows = Cell::new(None);
        Body {
            stream: !p.warm,
            model: p.model,
            store: false,
            include: ["reasoning.encrypted_content"],
            reasoning: (summary.is_some() || p.effort.is_some()).then_some(Reasoning {
                effort: p.effort,
                summary,
            }),
            instructions: (!first_party && !p.system.is_empty()).then_some(p.system),
            tools: (!p.tools.is_empty()).then(|| tools.collect()),
            prompt_cache_options: p.warm.then_some(CacheOptions { prewarm: true }),
            prompt_cache_key: cache_key(p),
            cache_control: p.model.starts_with("anthropic/").then_some(Ephemeral {}),
            input: With(|w: &mut Writer| follows.set(write_input(p, to, w))),
        }
        .encode(&mut w);
        ("/responses", w.finish(), follows.into_inner())
    }

    /// From GPT-5.6 on.
    fn warms(&self, model: &str) -> bool {
        let version = model.strip_prefix("gpt-").unwrap_or_default();
        let mut parts = version.split(['.', '-']).map(|n| n.parse().ok());
        let mut part = || parts.next().flatten().unwrap_or(0_u32);
        (part(), part()) >= (5, 6)
    }

    fn whole(&self) -> (&'static str, &'static str) {
        ("response.completed", "response")
    }

    fn event(&self, event: &str, draft: &mut Draft, show: Show<'_>) -> Result<(), Error> {
        match json::decode(event)? {
            Event::Created { response } => draft.begin(&response.id, &response.model),
            Event::Added { output_index, item } => {
                let block = match item {
                    Output::Message { .. } => Block::text(String::new()),
                    Output::Reasoning { .. } => Block::Thinking {
                        text: String::new(),
                        native: String::new(),
                    },
                    Output::FunctionCall {
                        call_id,
                        name,
                        arguments,
                        ..
                    } => Block::ToolCall {
                        id: call_id.into_owned(),
                        name: name.into_owned(),
                        input: arguments.into_owned(),
                        native: String::new(),
                    },
                    Output::Other(raw) => Block::raw(raw)?,
                };
                draft.block(output_index, block, show);
            }
            Event::Finished { output_index, item } => {
                finish(item, draft.slot(output_index)?)?;
            }
            Event::SummaryPart {
                output_index,
                summary_index,
            } => {
                if summary_index > 0 {
                    draft.grow(output_index, "\n\n", show)?;
                }
            }
            Event::Refusal {
                output_index,
                delta,
            } => {
                draft.stop(Stop::Refused(String::new()));
                draft.grow(output_index, &delta, show)?;
            }
            Event::Text {
                output_index,
                delta,
            }
            | Event::Arguments {
                output_index,
                delta,
            }
            | Event::Summary {
                output_index,
                delta,
            }
            | Event::Reasoning {
                output_index,
                delta,
            } => draft.grow(output_index, &delta, show)?,
            Event::Completed { response } => {
                tokens(&response, draft);
                let content = &draft.reply().content;
                let called = content.iter().any(|b| matches!(b, Block::ToolCall { .. }));
                if draft.reply().stop == Stop::Unfinished {
                    draft.stop(if called { Stop::Tools } else { Stop::End });
                }
                draft.done();
            }
            Event::Incomplete { response } => {
                tokens(&response, draft);
                draft.stop(match response.incomplete_details {
                    Some(Why { reason }) => match &*reason {
                        "max_output_tokens" => Stop::Length,
                        "content_filter" => Stop::Refused("content filter".to_owned()),
                        other => Stop::Other(other.to_owned()),
                    },
                    None => Stop::Other("incomplete".to_owned()),
                });
                draft.done();
            }
            Event::Failed { response } => {
                return Err(match response.error {
                    Some(e) => failure(e.code.as_deref(), e.message),
                    None => failure(None, Some("the response failed".to_owned())),
                });
            }
            Event::Error {
                status,
                error,
                code,
                message,
            } => {
                return Err(match error {
                    Some(e) => refusal(status, e, event),
                    None => failure(code.as_deref(), message),
                });
            }
            Event::Other => {}
        }
        Ok(())
    }

    fn models(&self, _: Option<&str>) -> String {
        "/models".to_owned()
    }

    fn model_page(&self, page: &str) -> Result<ModelPage, Error> {
        let page: Page = json::decode(page)?;
        Ok(ModelPage {
            models: page
                .data
                .into_iter()
                .map(|m| Model {
                    id: m.id,
                    window: m.context_length.or(m.max_model_len).filter(|&n| n > 0),
                    ..Model::default()
                })
                .collect(),
            next: None,
        })
    }
}

fn tokens(response: &Response<'_>, draft: &mut Draft) {
    if let Some(u) = &response.usage {
        let details = u.input_tokens_details.as_ref();
        *draft.usage() = crate::Usage {
            input: u.input_tokens,
            cached: details.map_or(0, |d| d.cached_tokens),
            written: details.map_or(0, |d| d.cache_write_tokens),
            keeps: details
                .and_then(|d| d.cache_write_tokens_details.as_ref())
                .and_then(|w| {
                    let short = (w.ttl_30m_tokens > 0).then_some(Duration::from_mins(30));
                    short.or((w.ttl_12h_tokens > 0).then_some(Duration::from_hours(12)))
                }),
            output: u.output_tokens,
            cost: None,
        };
    }
}
