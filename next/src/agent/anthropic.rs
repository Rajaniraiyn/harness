//! The Anthropic Messages API provider.

use std::{borrow::Cow, collections::VecDeque, fmt};

use net::{Client, Url};

use crate::agent::{
    BoxStream, CallId, Content, Credentials, Delta, Error, ModelRequest, Provider, Role,
    StopReason, Text, Usage,
    http::{self, Decoder, Endpoint, Media},
    json::{Value, Writer},
};

/// Streams model steps from the Anthropic Messages API: SSE events, thinking with its
/// signature, tool use and prompt-cache usage.
///
/// The key is looked up through the [`Credentials`] right before each request.
///
/// On the wire: thinking without a signature is not sent back (the API rejects it); a file
/// is an `image` part (PNG, JPEG, GIF, WebP), a `document` part (PDF) or, for any other type,
/// a text note saying it was not sent. Unknown event and content block types in the response
/// are skipped.
pub struct Anthropic {
    endpoint: Endpoint,
}

impl Anthropic {
    /// The conventional environment variable holding the API key.
    pub const ENV_VAR: &'static str = "ANTHROPIC_API_KEY";

    /// The public API's base URL; the Messages endpoint is `{base}/messages`.
    pub const DEFAULT_BASE: &'static str = "https://api.anthropic.com/v1";

    /// A provider for `model` that sends through `client` to the API under `base` (the public
    /// [`Anthropic::DEFAULT_BASE`], or a gateway or proxy) with keys from `credentials`.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "SPEC §C.6 freezes the signature"
    )]
    #[must_use]
    pub fn new(client: Client, base: Url, credentials: Credentials, model: &str) -> Self {
        Self {
            endpoint: Endpoint::new(
                client,
                &base,
                "messages",
                "anthropic",
                model,
                &[("anthropic-version", "2023-06-01")],
                Some((credentials, "x-api-key", "")),
            ),
        }
    }
}

impl fmt::Debug for Anthropic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Anthropic")
            .field("endpoint", &self.endpoint)
            .finish()
    }
}

impl Provider for Anthropic {
    fn stream(&self, request: ModelRequest<'_>) -> BoxStream<'static, Result<Delta, Error>> {
        let body = body(&request, self.endpoint.model());
        let decoder = Decoder {
            state: State::default(),
            event,
            end: |_, _| {},
        };
        self.endpoint.stream(body, decoder)
    }
}

// ---- the request ----------------------------------------------------------------------------

fn body(request: &ModelRequest<'_>, model: &str) -> String {
    let conversation = request.conversation;
    let mut w = Writer::new();
    w.object()
        .key("model")
        .str(model)
        .key("max_tokens")
        .uint(request.max_tokens.get().into())
        .key("stream")
        .bool(true);
    if !conversation.system.is_empty() {
        w.key("system").str(&conversation.system);
    }
    w.key("messages").array();
    for message in &conversation.messages {
        let blocks: Vec<&Content> = message.content.iter().filter(|c| sendable(c)).collect();
        if blocks.is_empty() {
            continue;
        }
        let role = match message.role {
            Role::User => "user",
            Role::Assistant => "assistant",
        };
        w.object().key("role").str(role).key("content").array();
        for block in blocks {
            write_block(&mut w, block);
        }
        w.end().end();
    }
    w.end();
    if !request.tools.is_empty() {
        w.key("tools").array();
        for tool in request.tools {
            w.object()
                .key("name")
                .str(&tool.name)
                .key("description")
                .str(&tool.description)
                .key("input_schema")
                .raw(&tool.schema)
                .end();
        }
        w.end();
    }
    w.end();
    w.finish()
}

/// Whether the API accepts `content`: it rejects empty text and unsigned thinking.
fn sendable(content: &Content) -> bool {
    match content {
        Content::Text(text) => !text.is_empty(),
        Content::Thinking { signature, .. } => signature.is_some(),
        _ => true,
    }
}

fn write_block(w: &mut Writer, content: &Content) {
    match content {
        Content::Text(text) => {
            w.object()
                .key("type")
                .str("text")
                .key("text")
                .str(text)
                .end();
        }
        Content::Thinking { text, signature } => {
            w.object()
                .key("type")
                .str("thinking")
                .key("thinking")
                .str(text)
                .key("signature")
                .str(signature.as_deref().unwrap_or_default())
                .end();
        }
        Content::RedactedThinking(data) => {
            w.object()
                .key("type")
                .str("redacted_thinking")
                .key("data")
                .str(data)
                .end();
        }
        Content::ToolCall(call) => {
            w.object()
                .key("type")
                .str("tool_use")
                .key("id")
                .str(call.id.as_str())
                .key("name")
                .str(&call.name)
                .key("input")
                .raw(&call.input)
                .end();
        }
        Content::ToolResult(result) => {
            w.object()
                .key("type")
                .str("tool_result")
                .key("tool_use_id")
                .str(result.id.as_str())
                .key("content")
                .str(&result.output);
            if result.is_error {
                w.key("is_error").bool(true);
            }
            w.end();
        }
        Content::File { path, bytes, media } => {
            let (class, media) = Media::parse(media);
            let kind = match class {
                Media::Image => "image",
                Media::Pdf => "document",
                Media::Other => {
                    let note = http::file_note(path, &media, bytes.len());
                    w.object()
                        .key("type")
                        .str("text")
                        .key("text")
                        .str(&note)
                        .end();
                    return;
                }
            };
            let mut data = String::new();
            http::base64(bytes, &mut data);
            w.object()
                .key("type")
                .str(kind)
                .key("source")
                .object()
                .key("type")
                .str("base64")
                .key("media_type")
                .str(&media)
                .key("data")
                .str(&data)
                .end()
                .end();
        }
    }
}

// ---- the response ---------------------------------------------------------------------------

/// What the events so far add up to.
#[derive(Debug, Default)]
struct State {
    usage: Usage,
    stop: Option<StopReason>,
    /// The content block indexes of the `tool_use` blocks begun: input for any other block
    /// (a block type this provider skips) is dropped.
    calls: Vec<u32>,
}

/// A field the format requires: its absence is a malformed event.
fn required<'a>(value: Value<'a>, path: &[&str]) -> Result<Cow<'a, str>, Error> {
    value
        .at(path)
        .and_then(Value::str)
        .ok_or(Error::Decode("malformed event"))
}

fn text(
    value: Value<'_>,
    path: &[&str],
    make: impl FnOnce(Text) -> Delta,
    out: &mut VecDeque<Delta>,
) {
    if let Some(text) = value
        .at(path)
        .and_then(Value::str)
        .filter(|t| !t.is_empty())
    {
        out.push_back(make(Text::from(text.into_owned())));
    }
}

fn tokens(usage: Value<'_>, key: &str, into: &mut u32) {
    if let Some(n) = usage.get(key).and_then(Value::uint) {
        *into = u32::try_from(n).unwrap_or(u32::MAX);
    }
}

impl State {
    fn add_usage(&mut self, usage: Value<'_>) {
        tokens(usage, "input_tokens", &mut self.usage.input);
        tokens(usage, "output_tokens", &mut self.usage.output);
        tokens(usage, "cache_read_input_tokens", &mut self.usage.cache_read);
        tokens(
            usage,
            "cache_creation_input_tokens",
            &mut self.usage.cache_write,
        );
    }
}

/// One server-sent event's data (its `type` field names the event; the `event:` line only
/// repeats it).
fn event(state: &mut State, data: &str, out: &mut VecDeque<Delta>) -> Result<(), Error> {
    let json = Value::parse(data).ok_or(Error::Decode("invalid json in event"))?;
    let index = || {
        json.get("index")
            .and_then(Value::uint)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or(Error::Decode("malformed event"))
    };
    match json.get("type").and_then(Value::str).as_deref() {
        Some("message_start") => {
            if let Some(usage) = json.at(&["message", "usage"]) {
                state.add_usage(usage);
            }
        }
        Some("content_block_start") => {
            let block = json
                .get("content_block")
                .ok_or(Error::Decode("malformed event"))?;
            match block.get("type").and_then(Value::str).as_deref() {
                Some("text") => text(block, &["text"], Delta::Text, out),
                Some("thinking") => text(block, &["thinking"], Delta::Thinking, out),
                Some("redacted_thinking") => {
                    let data = required(block, &["data"])?.into_owned();
                    out.push_back(Delta::RedactedThinking(Text::from(data)));
                }
                Some("tool_use") => {
                    let index = index()?;
                    state.calls.push(index);
                    out.push_back(Delta::ToolCallStart {
                        index,
                        id: CallId::new(required(block, &["id"])?.into_owned()),
                        name: Text::from(required(block, &["name"])?.into_owned()),
                    });
                }
                _ => {}
            }
        }
        Some("content_block_delta") => {
            let delta = json.get("delta").ok_or(Error::Decode("malformed event"))?;
            match delta.get("type").and_then(Value::str).as_deref() {
                Some("text_delta") => text(delta, &["text"], Delta::Text, out),
                Some("thinking_delta") => text(delta, &["thinking"], Delta::Thinking, out),
                Some("signature_delta") => {
                    text(delta, &["signature"], Delta::ThinkingSignature, out);
                }
                Some("input_json_delta") => {
                    let index = index()?;
                    if state.calls.contains(&index) {
                        let make = |fragment| Delta::ToolCallInput { index, fragment };
                        text(delta, &["partial_json"], make, out);
                    }
                }
                _ => {}
            }
        }
        Some("message_delta") => {
            if let Some(reason) = json.at(&["delta", "stop_reason"]).and_then(Value::str) {
                state.stop = Some(stop_reason(&reason));
            }
            if let Some(usage) = json.get("usage") {
                state.add_usage(usage);
            }
        }
        Some("message_stop") => {
            let reason = state
                .stop
                .take()
                .ok_or(Error::Decode("stop without a reason"))?;
            out.push_back(Delta::Stop {
                reason,
                usage: state.usage,
            });
        }
        Some("error") => return Err(http::api_error(None, data)),
        // `ping`, `content_block_stop` and event types added later.
        _ => {}
    }
    Ok(())
}

fn stop_reason(reason: &str) -> StopReason {
    match reason {
        "end_turn" | "stop_sequence" => StopReason::EndTurn,
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        "refusal" => StopReason::Refusal,
        other => StopReason::Other(Text::from(other.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{Conversation, Message, RawJson, ToolCall, ToolResult, ToolSpec};

    /// The deltas the events decode to, or the first error.
    fn decode(events: &[&str]) -> Result<Vec<Delta>, Error> {
        let mut state = State::default();
        let mut out = VecDeque::new();
        for data in events {
            event(&mut state, data, &mut out)?;
        }
        Ok(out.into())
    }

    fn text_delta(s: &str) -> Delta {
        Delta::Text(Text::from(s.to_owned()))
    }

    #[test]
    fn text_with_usage() {
        let deltas = decode(&[
            r#"{"type":"message_start","message":{"usage":{"input_tokens":25,"cache_read_input_tokens":7,"cache_creation_input_tokens":3,"output_tokens":1}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"ping"}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"lo é\n"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":15}}"#,
            r#"{"type":"message_stop"}"#,
        ])
        .expect("decodes");
        assert_eq!(
            deltas,
            [
                text_delta("Hel"),
                text_delta("lo é\n"),
                Delta::Stop {
                    reason: StopReason::EndTurn,
                    usage: Usage {
                        input: 25,
                        output: 15,
                        cache_read: 7,
                        cache_write: 3
                    }
                }
            ]
        );
    }

    #[test]
    fn redacted_thinking_is_kept_whole() {
        let deltas = decode(&[
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":"EmwKAhgB"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
            r#"{"type":"message_stop"}"#,
        ])
        .expect("decodes");
        assert_eq!(
            deltas[0],
            Delta::RedactedThinking(Text::from_static("EmwKAhgB"))
        );
        assert_eq!(
            decode(&[
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking"}}"#
            ]),
            Err(Error::Decode("malformed event"))
        );
    }

    #[test]
    fn thinking_and_tool_calls() {
        let deltas = decode(&[
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hm"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"EqQB"}}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"a","input":{}}}"#,
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_2","name":"b","input":{}}}"#,
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":""}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"x\":"}}"#,
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{}"}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"1}"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":9}}"#,
            r#"{"type":"message_stop"}"#,
        ])
        .expect("decodes");
        let input = |index, fragment: &str| Delta::ToolCallInput {
            index,
            fragment: Text::from(fragment.to_owned()),
        };
        let start = |index, id: &str, name: &str| Delta::ToolCallStart {
            index,
            id: CallId::new(id.to_owned()),
            name: Text::from(name.to_owned()),
        };
        assert_eq!(
            deltas[..8],
            [
                Delta::Thinking(Text::from_static("hm")),
                Delta::ThinkingSignature(Text::from_static("EqQB")),
                start(1, "toolu_1", "a"),
                start(2, "toolu_2", "b"),
                input(1, "{\"x\":"),
                input(2, "{}"),
                input(1, "1}"),
                Delta::Stop {
                    reason: StopReason::ToolUse,
                    usage: Usage {
                        output: 9,
                        ..Usage::default()
                    }
                },
            ]
        );
        assert_eq!(deltas.len(), 8);
    }

    #[test]
    fn unknown_events_and_blocks_are_skipped() {
        let deltas = decode(&[
            r#"{"type":"future_event","x":1}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"srv_1","name":"web_search","input":{}}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"q\":1}"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"citations_delta","citation":{}}}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":"hi"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"pause_turn"}}"#,
            r#"{"type":"message_stop"}"#,
        ])
        .expect("decodes");
        assert_eq!(
            deltas,
            [
                text_delta("hi"),
                Delta::Stop {
                    reason: StopReason::Other(Text::from_static("pause_turn")),
                    usage: Usage::default()
                }
            ]
        );
    }

    #[test]
    fn stop_reasons() {
        for (reason, want) in [
            ("end_turn", StopReason::EndTurn),
            ("stop_sequence", StopReason::EndTurn),
            ("tool_use", StopReason::ToolUse),
            ("max_tokens", StopReason::MaxTokens),
            ("refusal", StopReason::Refusal),
        ] {
            assert_eq!(stop_reason(reason), want);
        }
    }

    #[test]
    fn malformed_events_are_errors() {
        assert_eq!(
            decode(&["not json"]),
            Err(Error::Decode("invalid json in event"))
        );
        assert_eq!(
            decode(&[r#"{"type":"content_block_start","index":0}"#]),
            Err(Error::Decode("malformed event"))
        );
        assert_eq!(
            decode(&[
                r#"{"type":"content_block_start","content_block":{"type":"tool_use","id":"a","name":"b"}}"#
            ]),
            Err(Error::Decode("malformed event"))
        );
        assert_eq!(
            decode(&[r#"{"type":"message_stop"}"#]),
            Err(Error::Decode("stop without a reason"))
        );
    }

    #[test]
    fn error_events_are_api_errors() {
        let err = decode(&[
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
        ])
        .expect_err("an error");
        assert!(matches!(
            err,
            Error::Api { kind: crate::agent::ApiKind::Overloaded, ref message, .. } if &**message == "Overloaded"
        ));
    }

    #[test]
    fn request_body_shape() {
        let tool = ToolSpec {
            name: Text::from_static("get"),
            description: Text::from_static("Gets \"it\""),
            schema: RawJson::from_static(r#"{"type":"object"}"#),
            needs_approval: false,
        };
        let mut conversation = Conversation::new("be brief");
        conversation.messages = vec![
            Message::user("hi"),
            Message {
                role: Role::Assistant,
                content: vec![
                    Content::Thinking {
                        text: Text::from_static("unsigned"),
                        signature: None,
                    },
                    Content::Thinking {
                        text: Text::from_static("hm"),
                        signature: Some(Text::from_static("sig")),
                    },
                    Content::RedactedThinking(Text::from_static("opaque")),
                    Content::Text(Text::default()),
                    Content::ToolCall(ToolCall {
                        id: CallId::new("t1"),
                        name: Text::from_static("get"),
                        input: RawJson::from_static("{\"a\": 1}"),
                    }),
                ],
            },
            Message {
                role: Role::User,
                content: vec![Content::ToolResult(ToolResult {
                    id: CallId::new("t1"),
                    output: Text::from_static("boom"),
                    is_error: true,
                    truncated: false,
                })],
            },
            Message::assistant(""),
        ];
        let tools = [tool];
        let request = ModelRequest::new(
            &conversation,
            &tools,
            std::num::NonZeroU32::new(100).expect("non-zero"),
        );
        assert_eq!(
            body(&request, "m"),
            concat!(
                r#"{"model":"m","max_tokens":100,"stream":true,"system":"be brief","messages":["#,
                r#"{"role":"user","content":[{"type":"text","text":"hi"}]},"#,
                r#"{"role":"assistant","content":[{"type":"thinking","thinking":"hm","signature":"sig"},"#,
                r#"{"type":"redacted_thinking","data":"opaque"},"#,
                r#"{"type":"tool_use","id":"t1","name":"get","input":{"a": 1}}]},"#,
                r#"{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"boom","is_error":true}]}],"#,
                r#""tools":[{"name":"get","description":"Gets \"it\"","input_schema":{"type":"object"}}]}"#,
            )
        );
    }
}
