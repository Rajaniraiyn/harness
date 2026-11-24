//! The `OpenAI` chat-completions provider (also compatible local servers).

use std::{
    borrow::Cow,
    collections::VecDeque,
    fmt,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use net::{Client, Url};

use crate::agent::{
    BoxStream, CallId, Content, Credentials, Delta, Error, ModelRequest, Provider, Role,
    StopReason, Text, Usage,
    http::{self, Decoder, Endpoint, Media},
    json::{Value, Writer},
};

/// Streams model steps from a chat-completions endpoint, including streamed `tool_calls`.
///
/// Works with `OpenAI` and with compatible local servers. The key, if any, is looked up through
/// the [`Credentials`] right before each request.
///
/// On the wire: the output limit is `max_completion_tokens` (the current name; `OpenAI`'s
/// reasoning models reject `max_tokens`); thinking is not sent back; a file is an
/// `image_url` part (PNG, JPEG, GIF, WebP as a data URL), a `file` part (PDF) or, for any
/// other type, a text note saying it was not sent. Servers differ in the details this
/// provider tolerates: reasoning text in `reasoning_content` or `reasoning`, tool call
/// fragments without an `index` (a new `id` or a name begins a call, anything else
/// continues the last), calls without an `id` (one is made up), a `stop` finish after tool calls
/// (it means `tool_calls`), usage and `finish_reason` in different chunks, no usage and no
/// `[DONE]`.
pub struct OpenAi {
    endpoint: Endpoint,
    /// Numbers the ids made up for calls the server left without one: unique over the
    /// provider's life, so no two steps of a turn share one.
    ids: Arc<AtomicU64>,
}

impl OpenAi {
    /// The conventional environment variable holding the API key.
    pub const ENV_VAR: &'static str = "OPENAI_API_KEY";

    /// A provider for `model` at `base`, sending through `client`.
    ///
    /// `credentials` of `None` sends no key, for a keyless local server.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "SPEC §C.6 freezes the signature"
    )]
    #[must_use]
    pub fn new(client: Client, base: Url, credentials: Option<Credentials>, model: &str) -> Self {
        Self {
            ids: Arc::default(),
            endpoint: Endpoint::new(
                client,
                &base,
                "chat/completions",
                "openai",
                model,
                &[],
                credentials.map(|c| (c, "authorization", "Bearer ")),
            ),
        }
    }
}

impl fmt::Debug for OpenAi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAi")
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

impl Provider for OpenAi {
    fn stream(&self, request: ModelRequest<'_>) -> BoxStream<'static, Result<Delta, Error>> {
        let body = body(&request, self.endpoint.model());
        let decoder = Decoder {
            state: State {
                ids: Arc::clone(&self.ids),
                ..State::default()
            },
            event,
            end: |state, out| {
                // A server that never says `[DONE]` still ended a step it finished.
                if let Some(stop) = state.stop() {
                    out.push_back(stop);
                }
            },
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
        .key("max_completion_tokens")
        .uint(request.max_tokens.get().into())
        .key("stream")
        .bool(true)
        .key("stream_options")
        .object()
        .key("include_usage")
        .bool(true)
        .end()
        .key("messages")
        .array();
    if !conversation.system.is_empty() {
        w.object()
            .key("role")
            .str("system")
            .key("content")
            .str(&conversation.system)
            .end();
    }
    for message in &conversation.messages {
        match message.role {
            Role::User => user(&mut w, &message.content),
            Role::Assistant => assistant(&mut w, &message.content),
        }
    }
    w.end();
    if !request.tools.is_empty() {
        w.key("tools").array();
        for tool in request.tools {
            w.object()
                .key("type")
                .str("function")
                .key("function")
                .object()
                .key("name")
                .str(&tool.name)
                .key("description")
                .str(&tool.description)
                .key("parameters")
                .raw(&tool.schema)
                .end()
                .end();
        }
        w.end();
    }
    w.end();
    w.finish()
}

/// A user message: its tool results as `tool` messages (which must directly follow the
/// assistant's calls), then what remains as one `user` message.
fn user(w: &mut Writer, content: &[Content]) {
    for result in content.iter().filter_map(|c| match c {
        Content::ToolResult(result) => Some(result),
        _ => None,
    }) {
        w.object()
            .key("role")
            .str("tool")
            .key("tool_call_id")
            .str(result.id.as_str())
            .key("content")
            .str(&result.output)
            .end();
    }
    let parts: Vec<&Content> = content
        .iter()
        .filter(|c| match c {
            Content::Text(text) => !text.is_empty(),
            Content::File { .. } => true,
            _ => false,
        })
        .collect();
    if parts.is_empty() {
        return;
    }
    w.object().key("role").str("user").key("content");
    if let [Content::Text(text)] = parts.as_slice() {
        w.str(text);
    } else {
        w.array();
        for part in parts {
            write_part(w, part);
        }
        w.end();
    }
    w.end();
}

fn write_part(w: &mut Writer, content: &Content) {
    match content {
        Content::File { path, bytes, media } => {
            let (class, media) = Media::parse(media);
            if class == Media::Other {
                let note = http::file_note(path, &media, bytes.len());
                w.object()
                    .key("type")
                    .str("text")
                    .key("text")
                    .str(&note)
                    .end();
                return;
            }
            let mut url = format!("data:{media};base64,");
            http::base64(bytes, &mut url);
            w.object();
            if class == Media::Image {
                w.key("type")
                    .str("image_url")
                    .key("image_url")
                    .object()
                    .key("url")
                    .str(&url)
                    .end();
            } else {
                let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
                w.key("type")
                    .str("file")
                    .key("file")
                    .object()
                    .key("filename")
                    .str(name)
                    .key("file_data")
                    .str(&url)
                    .end();
            }
            w.end();
        }
        Content::Text(text) => {
            w.object()
                .key("type")
                .str("text")
                .key("text")
                .str(text)
                .end();
        }
        _ => {}
    }
}

/// An assistant message: its text and tool calls; thinking is not sent.
fn assistant(w: &mut Writer, content: &[Content]) {
    let text: String = content
        .iter()
        .filter_map(|c| match c {
            Content::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let mut calls = content.iter().filter_map(|c| match c {
        Content::ToolCall(call) => Some(call),
        _ => None,
    });
    let first = calls.next();
    if text.is_empty() && first.is_none() {
        return;
    }
    w.object().key("role").str("assistant");
    if !text.is_empty() {
        w.key("content").str(&text);
    }
    if let Some(first) = first {
        w.key("tool_calls").array();
        for call in std::iter::once(first).chain(calls) {
            w.object()
                .key("id")
                .str(call.id.as_str())
                .key("type")
                .str("function")
                .key("function")
                .object()
                .key("name")
                .str(&call.name)
                .key("arguments")
                .str(call.input.as_str())
                .end()
                .end();
        }
        w.end();
    }
    w.end();
}

// ---- the response ---------------------------------------------------------------------------

/// What the chunks so far add up to.
#[derive(Debug, Default)]
struct State {
    reason: Option<StopReason>,
    usage: Usage,
    /// The `index` of every tool call begun.
    calls: Vec<u32>,
    /// The id of the call begun last, to tell a fragment that continues it from a new call.
    last_id: String,
    ids: Arc<AtomicU64>,
}

impl State {
    /// The step's stop, once a finish reason has come (taking it).
    fn stop(&mut self) -> Option<Delta> {
        let reason = match self.reason.take()? {
            // Some servers say `stop` after tool calls.
            StopReason::EndTurn if !self.calls.is_empty() => StopReason::ToolUse,
            reason => reason,
        };
        Some(Delta::Stop {
            reason,
            usage: self.usage,
        })
    }
}

fn tokens(usage: Value<'_>, path: &[&str]) -> Option<u32> {
    let n = usage.at(path).and_then(Value::uint)?;
    Some(u32::try_from(n).unwrap_or(u32::MAX))
}

fn text(value: Option<Value<'_>>, make: impl FnOnce(Text) -> Delta, out: &mut VecDeque<Delta>) {
    if let Some(text) = value.and_then(Value::str).filter(|t| !t.is_empty()) {
        out.push_back(make(Text::from(text.into_owned())));
    }
}

/// One server-sent event's data: a chunk, an error, or `[DONE]`.
fn event(state: &mut State, data: &str, out: &mut VecDeque<Delta>) -> Result<(), Error> {
    if data.trim() == "[DONE]" {
        let stop = state
            .stop()
            .ok_or(Error::Decode("stream ended without a finish reason"))?;
        out.push_back(stop);
        return Ok(());
    }
    let json = Value::parse(data).ok_or(Error::Decode("invalid json in chunk"))?;
    if json.get("error").and_then(Value::non_null).is_some() {
        return Err(http::api_error(None, data));
    }
    if let Some(choice) = json.get("choices").and_then(|c| c.items().next()) {
        if let Some(delta) = choice.get("delta") {
            text(delta.get("content"), Delta::Text, out);
            text(
                delta
                    .get("reasoning_content")
                    .or_else(|| delta.get("reasoning")),
                Delta::Thinking,
                out,
            );
            for call in delta.get("tool_calls").into_iter().flat_map(Value::items) {
                tool_call(state, call, out)?;
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::str) {
            state.reason = Some(stop_reason(&reason));
        }
    }
    if let Some(usage) = json.get("usage") {
        let cached = tokens(usage, &["prompt_tokens_details", "cached_tokens"]);
        if let Some(prompt) = tokens(usage, &["prompt_tokens"]) {
            // `prompt_tokens` counts the cached ones; `Usage::input` does not.
            state.usage.input = prompt.saturating_sub(cached.unwrap_or(0));
            state.usage.cache_read = cached.unwrap_or(0);
        }
        if let Some(output) = tokens(usage, &["completion_tokens"]) {
            state.usage.output = output;
        }
    }
    Ok(())
}

/// One entry of a `tool_calls` delta: the first fragment of a call starts it, every fragment
/// may carry a piece of its arguments.
fn tool_call(state: &mut State, call: Value<'_>, out: &mut VecDeque<Delta>) -> Result<(), Error> {
    let function = call.get("function");
    let id = call
        .get("id")
        .and_then(Value::str)
        .filter(|id| !id.is_empty());
    let name = function
        .and_then(|f| f.get("name"))
        .and_then(Value::str)
        .filter(|name| !name.is_empty());
    let malformed = || Error::Decode("malformed chunk");
    let index = match (call.get("index"), state.calls.last()) {
        (Some(index), _) => index
            .uint()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(malformed)?,
        // Without an index, an id other than the last call's, or a name where there is no id,
        // begins a call; anything else continues the last.
        (None, Some(&last)) => match (&id, &name) {
            (Some(id), _) if **id != *state.last_id => {
                u32::try_from(state.calls.len()).map_err(|_| malformed())?
            }
            (None, Some(_)) => u32::try_from(state.calls.len()).map_err(|_| malformed())?,
            _ => last,
        },
        (None, None) => 0,
    };
    if !state.calls.contains(&index) {
        state.calls.push(index);
        let id = id.map_or_else(
            || format!("call_{}", state.ids.fetch_add(1, Ordering::Relaxed)),
            Cow::into_owned,
        );
        state.last_id.clone_from(&id);
        out.push_back(Delta::ToolCallStart {
            index,
            id: CallId::new(id),
            name: Text::from(name.unwrap_or_default().into_owned()),
        });
    }
    // Arguments are a JSON text in a string; a server that sends an object sends the text too.
    let arguments = function.and_then(|f| f.get("arguments")).and_then(|a| {
        a.str()
            .or_else(|| a.raw().starts_with('{').then_some(Cow::Borrowed(a.raw())))
    });
    if let Some(fragment) = arguments.filter(|a| !a.is_empty()) {
        out.push_back(Delta::ToolCallInput {
            index,
            fragment: Text::from(fragment.into_owned()),
        });
    }
    Ok(())
}

fn stop_reason(reason: &str) -> StopReason {
    match reason {
        "stop" => StopReason::EndTurn,
        "tool_calls" | "function_call" => StopReason::ToolUse,
        "length" => StopReason::MaxTokens,
        "content_filter" => StopReason::Refusal,
        other => StopReason::Other(Text::from(other.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{Conversation, Message, RawJson, ToolCall, ToolResult, ToolSpec};

    /// The deltas the events decode to (then the stream's end), or the first error.
    fn decode(events: &[&str]) -> Result<Vec<Delta>, Error> {
        let mut state = State::default();
        let mut out = VecDeque::new();
        for data in events {
            event(&mut state, data, &mut out)?;
        }
        out.extend(state.stop());
        Ok(out.into())
    }

    fn text_delta(s: &str) -> Delta {
        Delta::Text(Text::from(s.to_owned()))
    }

    fn stop(reason: StopReason, usage: Usage) -> Delta {
        Delta::Stop { reason, usage }
    }

    #[test]
    fn text_with_usage_in_its_own_chunk() {
        let deltas = decode(&[
            r#"{"choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":"Hel"},"finish_reason":null}],"usage":null}"#,
            r#"{"choices":[{"index":0,"delta":{"content":"lo é"},"finish_reason":null}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":30,"completion_tokens":5,"prompt_tokens_details":{"cached_tokens":10}}}"#,
            "[DONE]",
        ])
        .expect("decodes");
        assert_eq!(
            deltas,
            [
                text_delta("Hel"),
                text_delta("lo é"),
                stop(
                    StopReason::EndTurn,
                    Usage {
                        input: 20,
                        output: 5,
                        cache_read: 10,
                        cache_write: 0
                    }
                )
            ]
        );
    }

    #[test]
    fn parallel_tool_calls_by_index() {
        let deltas = decode(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"a","arguments":""}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"call_b","type":"function","function":{"name":"b","arguments":"{\"y\""}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"x\":"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"function":{"arguments":":2}"}},{"index":0,"function":{"arguments":"1}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":3,"completion_tokens":4}}"#,
            "[DONE]",
        ])
        .expect("decodes");
        let start = |index, id: &str, name: &str| Delta::ToolCallStart {
            index,
            id: CallId::new(id.to_owned()),
            name: Text::from(name.to_owned()),
        };
        let input = |index, fragment: &str| Delta::ToolCallInput {
            index,
            fragment: Text::from(fragment.to_owned()),
        };
        assert_eq!(
            deltas,
            [
                start(0, "call_a", "a"),
                start(1, "call_b", "b"),
                input(1, "{\"y\""),
                input(0, "{\"x\":"),
                input(1, ":2}"),
                input(0, "1}"),
                stop(
                    StopReason::ToolUse,
                    Usage {
                        input: 3,
                        output: 4,
                        ..Usage::default()
                    }
                ),
            ]
        );
    }

    #[test]
    fn tolerated_server_variations() {
        // No `index`, an object for the arguments, `stop` after a call, reasoning text, no
        // usage and no [DONE]: the stream just ends.
        let deltas = decode(&[
            r#"{"choices":[{"delta":{"reasoning_content":"hm","content":null}}]}"#,
            r#"{"choices":[{"delta":{"reasoning":"er"}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"function":{"name":"a","arguments":{"x":1}}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        ])
        .expect("decodes");
        assert_eq!(
            deltas,
            [
                Delta::Thinking(Text::from_static("hm")),
                Delta::Thinking(Text::from_static("er")),
                Delta::ToolCallStart {
                    index: 0,
                    id: CallId::new("call_0"),
                    name: Text::from_static("a")
                },
                Delta::ToolCallInput {
                    index: 0,
                    fragment: Text::from_static("{\"x\":1}")
                },
                stop(StopReason::ToolUse, Usage::default()),
            ]
        );
        // Cut before any finish reason: no stop at all (the turn reports the cut).
        assert_eq!(
            decode(&[r#"{"choices":[{"delta":{"content":"a"}}]}"#]).expect("decodes"),
            [text_delta("a")]
        );
        assert_eq!(
            decode(&["[DONE]"]),
            Err(Error::Decode("stream ended without a finish reason"))
        );
    }

    #[test]
    fn finish_reasons() {
        for (reason, want) in [
            ("stop", StopReason::EndTurn),
            ("tool_calls", StopReason::ToolUse),
            ("length", StopReason::MaxTokens),
            ("content_filter", StopReason::Refusal),
            ("other", StopReason::Other(Text::from_static("other"))),
        ] {
            assert_eq!(stop_reason(reason), want);
        }
    }

    #[test]
    fn calls_without_ids_get_ids_no_two_steps_share() {
        let ids = Arc::<AtomicU64>::default();
        let step = || {
            let mut state = State {
                ids: Arc::clone(&ids),
                ..State::default()
            };
            let mut out = VecDeque::new();
            let chunk = r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"a","arguments":"{}"}}]}}]}"#;
            event(&mut state, chunk, &mut out).expect("decodes");
            out.into_iter().next()
        };
        let id = |delta| match delta {
            Some(Delta::ToolCallStart { id, .. }) => id,
            other => panic!("no start: {other:?}"),
        };
        assert_ne!(id(step()), id(step()));
    }

    #[test]
    fn index_less_fragments_in_separate_chunks_are_separate_calls() {
        let deltas = decode(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"id":"c1","function":{"name":"a","arguments":"{\"x\":"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"function":{"arguments":"1}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"id":"c1","function":{"arguments":""}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"id":"c2","function":{"name":"b","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"function":{"name":"c","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ])
        .expect("decodes");
        let start = |index, id: &str, name: &str| Delta::ToolCallStart {
            index,
            id: CallId::new(id.to_owned()),
            name: Text::from(name.to_owned()),
        };
        let input = |index, fragment: &str| Delta::ToolCallInput {
            index,
            fragment: Text::from(fragment.to_owned()),
        };
        assert_eq!(
            deltas[..3],
            [start(0, "c1", "a"), input(0, "{\"x\":"), input(0, "1}")]
        );
        assert_eq!(deltas[3..5], [start(1, "c2", "b"), input(1, "{}")]);
        assert!(
            matches!(&deltas[5], Delta::ToolCallStart { index: 2, name, .. } if &**name == "c")
        );
    }

    #[test]
    fn a_null_error_member_is_no_error() {
        let deltas = decode(&[
            r#"{"error":null,"choices":[{"delta":{"content":"hi"},"finish_reason":null}]}"#,
            r#"{"error":null,"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        ])
        .expect("decodes");
        assert_eq!(deltas.len(), 2, "{deltas:?}");
    }

    #[test]
    fn errors() {
        assert_eq!(decode(&["{"]), Err(Error::Decode("invalid json in chunk")));
        assert_eq!(
            decode(&[r#"{"choices":[{"delta":{"tool_calls":[{"index":-1}]}}]}"#]),
            Err(Error::Decode("malformed chunk"))
        );
        assert!(matches!(
            decode(&[r#"{"error":{"message":"The server had an error","type":"server_error"}}"#]),
            Err(Error::Api { ref message, .. }) if &**message == "The server had an error"
        ));
    }

    #[test]
    fn request_body_shape() {
        let tool = ToolSpec {
            name: Text::from_static("get"),
            description: Text::from_static("Gets"),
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
                        text: Text::from_static("hm"),
                        signature: None,
                    },
                    Content::ToolCall(ToolCall {
                        id: CallId::new("c1"),
                        name: Text::from_static("get"),
                        input: RawJson::from_static("{\"a\":1}"),
                    }),
                ],
            },
            Message {
                role: Role::User,
                content: vec![
                    Content::Text(Text::from_static("and")),
                    Content::ToolResult(ToolResult {
                        id: CallId::new("c1"),
                        output: Text::from_static("out"),
                        is_error: false,
                        truncated: false,
                    }),
                ],
            },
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
                r#"{"model":"m","max_completion_tokens":100,"stream":true,"stream_options":{"include_usage":true},"messages":["#,
                r#"{"role":"system","content":"be brief"},"#,
                r#"{"role":"user","content":"hi"},"#,
                r#"{"role":"assistant","tool_calls":[{"id":"c1","type":"function","function":{"name":"get","arguments":"{\"a\":1}"}}]},"#,
                r#"{"role":"tool","tool_call_id":"c1","content":"out"},"#,
                r#"{"role":"user","content":"and"}],"#,
                r#""tools":[{"type":"function","function":{"name":"get","description":"Gets","parameters":{"type":"object"}}}]}"#,
            )
        );
    }
}
