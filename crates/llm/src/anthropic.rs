use alloc::borrow::{Cow, ToOwned as _};
use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

use json::{Decode, Encode, Raw, With, Writer};

use crate::encode::{Turn, answers, capacity, input, items, list, parts, turns};
use crate::message::{Block, Image, Message, Part, Stop, ToolResult};
use crate::price::Price;
use crate::provider::{Error, Model, ModelPage, Prompt, Protocol, Provider, is_too_long};
use crate::stream::{Draft, Show};

/// Anthropic's Messages API.
#[derive(Clone, Copy, Debug)]
pub struct Anthropic;

const NAME: &str = "anthropic";

// ── what is sent ────────────────────────────────────────────────────────────

/// The request body. Fields the first-party server alone knows, or only some
/// models take, are optional.
#[derive(Encode)]
struct Body<'a, M> {
    model: &'a str,
    max_tokens: u64,
    stream: bool,
    /// The growing end of the conversation; `system` marks the fixed start.
    cache_control: Ephemeral,
    thinking: Option<Adaptive>,
    output_config: Option<Output<'a>>,
    fallbacks: Option<&'a str>,
    tools: Option<Vec<ToolSpec<'a>>>,
    system: Option<[System<'a>; 1]>,
    messages: M,
}

#[derive(Encode)]
#[json(tag = "type", name = "ephemeral")]
struct Ephemeral {}

#[derive(Encode)]
#[json(tag = "type", name = "adaptive")]
struct Adaptive {
    display: &'static str,
}

#[derive(Encode)]
struct Output<'a> {
    effort: &'a str,
}

#[derive(Encode)]
struct ToolSpec<'a> {
    name: &'a str,
    description: &'a str,
    input_schema: Raw<'a>,
    /// Large inputs arrive as they are written; `Call::object` checks them.
    eager_input_streaming: Option<bool>,
}

#[derive(Encode)]
#[json(tag = "type", name = "text")]
struct System<'a> {
    text: &'a str,
    cache_control: Ephemeral,
}

#[derive(Encode)]
struct Entry<C> {
    role: &'static str,
    content: C,
}

#[derive(Encode)]
#[json(tag = "type")]
enum Content<'a> {
    Text {
        text: &'a str,
    },
    Image {
        source: Source<'a>,
    },
    Thinking {
        thinking: &'a str,
        signature: &'a str,
    },
    ToolUse {
        id: Cow<'a, str>,
        name: &'a str,
        input: Json<'a>,
    },
    ToolResult {
        tool_use_id: Cow<'a, str>,
        content: Parts<'a>,
        is_error: Option<bool>,
    },
    #[json(other)]
    Raw(Json<'a>),
}

#[derive(Encode)]
#[json(tag = "type")]
enum Source<'a> {
    Base64 {
        media_type: &'a str,
        data: Base64<'a>,
    },
    Url {
        url: &'a str,
    },
}

/// Text that is JSON already.
struct Json<'a>(Cow<'a, str>);

impl Encode for Json<'_> {
    fn encode(&self, w: &mut Writer) {
        w.raw(&self.0);
    }
}

struct Base64<'a>(&'a [u8]);

impl Encode for Base64<'_> {
    fn encode(&self, w: &mut Writer) {
        w.base64("", self.0);
    }
}

struct Parts<'a>(&'a [Part]);

impl Encode for Parts<'_> {
    fn encode(&self, w: &mut Writer) {
        parts(w, self.0, |p| match p {
            Part::Text(text) => Content::Text { text },
            Part::Image(Image::Bytes { media_type, data }) => Content::Image {
                source: Source::Base64 {
                    media_type,
                    data: Base64(data),
                },
            },
            Part::Image(Image::Url(url)) => Content::Image {
                source: Source::Url { url },
            },
        });
    }
}

fn content<'a>((id, block): (Cow<'a, str>, &'a Block)) -> Content<'a> {
    match block {
        Block::ToolCall {
            name, input: json, ..
        } => Content::ToolUse {
            id,
            name,
            input: Json(input(name, json)),
        },
        Block::Text { text, .. } => Content::Text { text },
        Block::Thinking { text, native } => Content::Thinking {
            thinking: text,
            signature: native,
        },
        Block::Raw { json, .. } => Content::Raw(Json(json.into())),
    }
}

fn result<'a>((id, r): (Cow<'a, str>, &'a ToolResult)) -> Content<'a> {
    Content::ToolResult {
        tool_use_id: id,
        content: Parts(&r.content),
        is_error: r.is_error.then_some(true),
    }
}

/// `signed`: without its signature, reasoning is refused.
fn write_messages(messages: &[Message], to: &Provider, w: &mut Writer) {
    let signed = to.is_first_party();
    let known = |(_, b): &(_, &Block)| match b {
        Block::Thinking { native, .. } => !signed || !native.is_empty(),
        _ => true,
    };
    w.lit("[");
    for turn in turns(messages, to) {
        match turn {
            Turn::User(parts) => Entry {
                role: "user",
                content: Parts(parts),
            }
            .encode(w),
            Turn::Assistant(reply, at) => Entry {
                role: "assistant",
                content: With(|w: &mut Writer| {
                    list(w, items(reply, at, to).filter(known).map(content));
                }),
            }
            .encode(w),
            Turn::Tools(results, reply, at) => Entry {
                role: "user",
                content: With(|w: &mut Writer| {
                    list(w, answers(results, reply, at, to).map(result));
                }),
            }
            .encode(w),
        }
    }
    w.lit("]");
}

/// Claude models that think on their own terms, everything since 4.6, take
/// an effort. Other names (older models, other vendors behind a proxy) get no
/// such options.
fn efforts(model: &str) -> &'static [&'static str] {
    let version = |rest: &str| {
        // claude-<family>-<major>[-<minor>…]; older ids, claude-3-7-sonnet,
        // put the number first.
        let (family, rest) = rest.split_once('-')?;
        if family.starts_with(|c: char| c.is_ascii_digit()) {
            return None;
        }
        let mut parts = rest.split('-').map(|p| p.parse::<u32>().ok());
        Some((parts.next()??, parts.next().flatten()))
    };
    match model.strip_prefix("claude-").and_then(version) {
        Some((5..100, _) | (4, Some(7..100))) => &["low", "medium", "high", "xhigh", "max"],
        Some((4, Some(6))) => &["low", "medium", "high", "max"],
        _ => &[],
    }
}

/// Models whose declined requests the server can hand to another model.
fn falls_back(model: &str) -> bool {
    [
        "claude-fable-5-1",
        "claude-fable-5-2",
        "claude-opus-5",
        "claude-sonnet-5-5",
        "claude-sonnet-5-6",
    ]
    .iter()
    .any(|m| model.starts_with(m))
}

// ── what comes back ─────────────────────────────────────────────────────────

#[derive(Decode)]
#[json(tag = "type")]
enum Event<'a> {
    MessageStart {
        message: Start<'a>,
    },
    ContentBlockStart {
        index: u64,
        content_block: NewBlock<'a>,
    },
    ContentBlockDelta {
        index: u64,
        delta: BlockDelta<'a>,
    },
    MessageDelta {
        delta: Ending<'a>,
        #[json(default)]
        usage: Tokens,
    },
    MessageStop,
    Error {
        error: Failure<'a>,
    },
    /// `ping`, `content_block_stop`, and events yet to be invented.
    #[json(other)]
    Other,
}

#[derive(Decode)]
struct Start<'a> {
    #[json(default)]
    id: Cow<'a, str>,
    #[json(default)]
    model: Cow<'a, str>,
    #[json(default)]
    usage: Tokens,
}

#[derive(Decode)]
#[json(tag = "type")]
enum NewBlock<'a> {
    Text {
        #[json(default)]
        text: String,
    },
    Thinking {
        #[json(default)]
        thinking: String,
        #[json(default)]
        signature: String,
    },
    /// Its `input` is a placeholder; the real one follows in pieces.
    ToolUse { id: String, name: String },
    #[json(other)]
    Other(Raw<'a>),
}

#[derive(Decode)]
#[json(tag = "type")]
enum BlockDelta<'a> {
    TextDelta {
        text: Cow<'a, str>,
    },
    ThinkingDelta {
        thinking: Cow<'a, str>,
    },
    SignatureDelta {
        signature: Cow<'a, str>,
    },
    InputJsonDelta {
        partial_json: Cow<'a, str>,
    },
    #[json(other)]
    Other,
}

#[derive(Decode)]
struct Ending<'a> {
    stop_reason: Option<Cow<'a, str>>,
    stop_details: Option<Details>,
}

#[derive(Decode)]
struct Details {
    category: Option<String>,
    explanation: Option<String>,
}

/// Counts are totals so far; an event repeats only some of them.
#[derive(Decode, Default)]
struct Tokens {
    input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation: Option<Written>,
    output_tokens: Option<u64>,
}

/// The tokens written to the cache, by how long it keeps them.
#[derive(Decode)]
struct Written {
    #[json(default)]
    ephemeral_5m_input_tokens: u64,
    #[json(default)]
    ephemeral_1h_input_tokens: u64,
}

#[derive(Decode)]
struct Failure<'a> {
    #[json(name = "type", default)]
    kind: Cow<'a, str>,
    #[json(default)]
    message: String,
}

impl Tokens {
    fn add_to(&self, draft: &mut Draft) {
        let to = draft.usage();
        if let Some(fresh) = self.input_tokens {
            to.cached = self.cache_read_input_tokens.unwrap_or(0);
            to.written = self.cache_creation_input_tokens.unwrap_or(0);
            to.keeps = self.cache_creation.as_ref().and_then(|w| {
                // (All that is read is as old as the shortest of it.)
                let short = (w.ephemeral_5m_input_tokens > 0).then_some(Duration::from_mins(5));
                short.or((w.ephemeral_1h_input_tokens > 0).then_some(Duration::from_hours(1)))
            });
            to.input = fresh.saturating_add(to.cached).saturating_add(to.written);
        }
        if let Some(n) = self.output_tokens {
            to.output = n;
        }
    }
}

fn stop(ending: Ending<'_>) -> Option<Stop> {
    Some(match &*ending.stop_reason? {
        "end_turn" | "stop_sequence" => Stop::End,
        "tool_use" => Stop::Tools,
        "max_tokens" | "model_context_window_exceeded" => Stop::Length,
        "refusal" => Stop::Refused(
            ending
                .stop_details
                .and_then(|d| d.explanation.or(d.category))
                .unwrap_or_default(),
        ),
        // The server withdrew the reply: nothing in it may be used.
        "schema_enforcement_failed" => {
            Stop::Refused("the output did not match its schema".to_owned())
        }
        other => Stop::Other(other.to_owned()),
    })
}

#[derive(Decode)]
struct Page<'a> {
    #[json(default)]
    data: Vec<Listed>,
    #[json(default)]
    has_more: bool,
    last_id: Option<Cow<'a, str>>,
}

#[derive(Decode)]
struct Listed {
    id: String,
    #[json(default)]
    display_name: String,
    max_tokens: Option<u64>,
    max_input_tokens: Option<u64>,
}

impl Anthropic {
    /// The first-party server.
    pub const BASE: &'static str = "https://api.anthropic.com";
}

impl Protocol for Anthropic {
    fn name(&self) -> &'static str {
        NAME
    }

    fn home(&self) -> &'static str {
        Self::BASE
    }

    fn keeps(&self) -> Duration {
        // (What `cache_control` asks for without a `ttl`.)
        Duration::from_mins(5)
    }

    fn prices(&self) -> &'static [Price] {
        crate::price::CLAUDE
    }

    fn serves(&self, model: &str) -> bool {
        model.starts_with("claude")
    }

    fn efforts(&self, model: &str) -> &'static [&'static str] {
        efforts(model)
    }

    fn headers(&self, to: &Provider, headers: &mut Vec<(&'static str, String)>) {
        headers.push(("anthropic-version", "2026-10-21".to_owned()));
        if to.is_first_party() {
            headers.push((
                "anthropic-beta",
                "server-side-fallback-2026-07-01".to_owned(),
            ));
        }
        if to.bearer {
            headers.extend(to.bearer_header());
        } else if !to.key.is_empty() {
            headers.push(("x-api-key", to.key.clone()));
        }
    }

    fn prompt(&self, to: &Provider, p: &Prompt<'_>) -> (&'static str, String) {
        let first_party = to.is_first_party();
        let adaptive = !efforts(p.model).is_empty();
        let tools = p.tools.iter().map(|t| ToolSpec {
            name: &t.name,
            description: &t.description,
            input_schema: Raw::trusted(&t.schema),
            // Proxies may not know it.
            eager_input_streaming: first_party.then_some(true),
        });
        let mut w = Writer::with_capacity(capacity(p.messages) + p.system.len());
        Body {
            model: p.model,
            // (Without output there is nothing to stream, nor to fall back for.)
            max_tokens: if p.warm { 0 } else { p.max_output },
            stream: !p.warm,
            cache_control: Ephemeral {},
            thinking: adaptive.then_some(Adaptive {
                display: "summarized",
            }),
            // Asked for by name: whether the model takes it, the server says.
            output_config: p.effort.map(|effort| Output { effort }),
            fallbacks: (first_party && !p.warm && falls_back(p.model)).then_some("default"),
            tools: (!p.tools.is_empty()).then(|| tools.collect()),
            system: (!p.system.is_empty()).then_some([System {
                text: p.system,
                cache_control: Ephemeral {},
            }]),
            messages: With(|w: &mut Writer| write_messages(p.messages, to, w)),
        }
        .encode(&mut w);
        ("/v1/messages", w.finish())
    }

    fn window(&self, model: &str) -> Option<u64> {
        // (The first to take an effort by name was the first with a million.)
        let large = !efforts(model).is_empty();
        let claude = model.starts_with("claude-");
        claude.then_some(if large { 1_000_000 } else { 200_000 })
    }

    fn warms(&self, _: &str) -> bool {
        true
    }

    fn whole(&self) -> (&'static str, &'static str) {
        ("message_start", "message")
    }

    fn event(&self, event: &str, draft: &mut Draft, show: Show<'_>) -> Result<(), Error> {
        match json::decode(event)? {
            Event::MessageStart { message } => {
                draft.begin(&message.id, &message.model);
                message.usage.add_to(draft);
            }
            Event::ContentBlockStart {
                index,
                content_block,
            } => {
                let block = match content_block {
                    NewBlock::Text { text } => Block::text(text),
                    NewBlock::Thinking {
                        thinking,
                        signature,
                    } => Block::Thinking {
                        text: thinking,
                        native: signature,
                    },
                    NewBlock::ToolUse { id, name } => Block::ToolCall {
                        id,
                        name,
                        input: String::new(),
                        native: String::new(),
                    },
                    NewBlock::Other(raw) => Block::raw(raw)?,
                };
                draft.block(index, block, show);
            }
            Event::ContentBlockDelta { index, delta } => match delta {
                BlockDelta::TextDelta { text: more }
                | BlockDelta::ThinkingDelta { thinking: more }
                | BlockDelta::InputJsonDelta { partial_json: more } => {
                    draft.grow(index, &more, show)?;
                }
                BlockDelta::SignatureDelta { signature } => {
                    if let Block::Thinking { native, .. } = draft.slot(index)? {
                        native.push_str(&signature);
                    }
                }
                BlockDelta::Other => {}
            },
            Event::MessageDelta { delta, usage } => {
                usage.add_to(draft);
                if let Some(stop) = stop(delta) {
                    draft.stop(stop);
                }
            }
            Event::MessageStop => draft.done(),
            Event::Error { error } => {
                return Err(Error {
                    too_long: is_too_long(&error.message),
                    message: error.message,
                    transient: matches!(
                        &*error.kind,
                        "overloaded_error" | "api_error" | "rate_limit_error" | "timeout_error"
                    ),
                    retry_after: None,
                });
            }
            Event::Other => {}
        }
        Ok(())
    }

    fn models(&self, after: Option<&str>) -> String {
        let mut path = "/v1/models?limit=1000".to_owned();
        if let Some(id) = after {
            path.push_str("&after_id=");
            // Ids are plain; anything else would not be one.
            path.extend(
                id.chars()
                    .filter(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c)),
            );
        }
        path
    }

    fn model_page(&self, page: &str) -> Result<ModelPage, Error> {
        let page: Page<'_> = json::decode(page)?;
        // An empty page has nothing after it, whatever it claims.
        let more = page.has_more && !page.data.is_empty();
        Ok(ModelPage {
            next: page.last_id.filter(|_| more).map(Cow::into_owned),
            models: page
                .data
                .into_iter()
                .map(|m| Model {
                    id: m.id,
                    name: m.display_name,
                    max_output: m.max_tokens,
                    window: m.max_input_tokens.filter(|&n| n > 0),
                })
                .collect(),
        })
    }
}
