//! The other side of the wire, for tests and simulations (feature
//! `testing`): what a model's server would send, and what it was asked.

use alloc::borrow::ToOwned as _;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use json::{Decode, Raw};

pub use crate::catalog::compile::compile;
use crate::{Anthropic, Error, Protocol as _};

/// What the model says, in the pieces it says it in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Script {
    /// Its reasoning.
    pub thinking: Vec<String>,
    /// Its prose.
    pub text: Vec<String>,
    /// Its tool calls: name and input (any text).
    pub calls: Vec<(String, String)>,
    /// It hits the output limit instead of ending by itself.
    pub cut: bool,
    /// Tokens of the prompt that were in the cache; 30 if none are given.
    pub cached: u64,
}

impl Script {
    fn cached(&self) -> u64 {
        match self.cached {
            0 => 30,
            n => n,
        }
    }
}

/// `script` as the events of a streamed reply in `protocol`
/// ([`About::name`](crate::About::name)): each a JSON document.
/// `quote` writes string literals, however it likes to escape them.
pub fn events(
    protocol: &str,
    script: &Script,
    quote: &mut dyn FnMut(&str) -> String,
) -> Vec<String> {
    if protocol == Anthropic.about().name {
        anthropic(script, quote)
    } else {
        openai(script, quote)
    }
}

/// `events` as a response body.
pub fn body(events: &[String]) -> String {
    let data = |e: &String| ["data: ", e, "\n\n"].concat();
    events.iter().map(data).collect()
}

/// The response to a prompt that is only to be kept warm.
pub fn warmed(protocol: &str, cached: u64) -> String {
    if protocol == Anthropic.about().name {
        format!(
            r#"{{"id":"msg_1","type":"message","role":"assistant","model":"sim","content":[],"stop_reason":"max_tokens","usage":{{"input_tokens":12,"cache_read_input_tokens":{cached},"cache_creation_input_tokens":0,"output_tokens":0}}}}"#
        )
    } else {
        format!(
            r#"{{"id":"resp_1","object":"response","model":"sim","status":"completed","output":[],"usage":{{"input_tokens":{},"input_tokens_details":{{"cached_tokens":{cached}}},"output_tokens":0}}}}"#,
            cached + 12
        )
    }
}

/// Cut `s` in two on a character.
fn halves(s: &str) -> [&str; 2] {
    let (a, b) = s.split_at(s.floor_char_boundary(s.len() / 2));
    [a, b]
}

fn anthropic(s: &Script, quote: &mut dyn FnMut(&str) -> String) -> Vec<String> {
    let mut out = Vec::new();
    out.push(format!(
        r#"{{"type":"message_start","message":{{"id":"msg_1","type":"message","role":"assistant","model":"sim","content":[],"stop_reason":null,"usage":{{"input_tokens":12,"cache_read_input_tokens":{},"cache_creation_input_tokens":0,"output_tokens":1}}}}}}"#,
        s.cached()
    ));
    out.push(r#"{"type": "ping"}"#.to_owned());
    let mut index = 0;
    let mut block = |start: &str, deltas: Vec<String>| {
        out.push(format!(
            r#"{{"type":"content_block_start","index":{index},"content_block":{start}}}"#
        ));
        for d in deltas {
            out.push(format!(
                r#"{{"type":"content_block_delta","index":{index},"delta":{d}}}"#
            ));
        }
        out.push(format!(
            r#"{{"type":"content_block_stop","index":{index}}}"#
        ));
        index += 1;
    };
    if !s.thinking.is_empty() {
        let mut deltas: Vec<_> = (s.thinking.iter())
            .map(|t| format!(r#"{{"type":"thinking_delta","thinking":{}}}"#, quote(t)))
            .collect();
        deltas.push(r#"{"type":"signature_delta","signature":"c2lnbmVk"}"#.to_owned());
        block(
            r#"{"type":"thinking","thinking":"","signature":""}"#,
            deltas,
        );
    }
    if !s.text.is_empty() {
        let deltas = (s.text.iter())
            .map(|t| format!(r#"{{"type":"text_delta","text":{}}}"#, quote(t)))
            .collect();
        block(r#"{"type":"text","text":""}"#, deltas);
    }
    for (n, (name, input)) in s.calls.iter().enumerate() {
        let start = format!(
            r#"{{"type":"tool_use","id":"toolu_{n}","name":{},"input":{{}}}}"#,
            quote(name)
        );
        let deltas = halves(input).map(|p| {
            format!(
                r#"{{"type":"input_json_delta","partial_json":{}}}"#,
                quote(p)
            )
        });
        block(&start, deltas.into());
    }
    let stop = match (s.cut, s.calls.is_empty()) {
        (true, _) => "max_tokens",
        (_, true) => "end_turn",
        _ => "tool_use",
    };
    out.push(format!(
        r#"{{"type":"message_delta","delta":{{"stop_reason":"{stop}","stop_sequence":null}},"usage":{{"output_tokens":7}}}}"#
    ));
    out.push(r#"{"type":"message_stop"}"#.to_owned());
    out
}

fn openai(s: &Script, quote: &mut dyn FnMut(&str) -> String) -> Vec<String> {
    let mut out = Vec::new();
    out.push(
        r#"{"type":"response.created","response":{"id":"resp_1","model":"sim","status":"in_progress"}}"#
            .to_owned(),
    );
    let mut index = 0;
    let mut item = |start: &str, delta: &str, pieces: Vec<String>, end: &str| {
        out.push(format!(
            r#"{{"type":"response.output_item.added","output_index":{index},"item":{start}}}"#
        ));
        for p in pieces {
            out.push(format!(
                r#"{{"type":"response.{delta}.delta","output_index":{index},"delta":{p}}}"#
            ));
        }
        out.push(format!(
            r#"{{"type":"response.output_item.done","output_index":{index},"item":{end}}}"#
        ));
        index += 1;
    };
    if !s.thinking.is_empty() {
        let all = quote(&s.thinking.concat());
        item(
            r#"{"id":"rs_1","type":"reasoning","summary":[]}"#,
            "reasoning_summary_text",
            s.thinking.iter().map(|t| quote(t)).collect(),
            &format!(
                r#"{{"id":"rs_1","type":"reasoning","summary":[{{"type":"summary_text","text":{all}}}],"encrypted_content":"b3BhcXVl"}}"#
            ),
        );
    }
    if !s.text.is_empty() {
        let all = quote(&s.text.concat());
        item(
            r#"{"id":"msg_1","type":"message","status":"in_progress","role":"assistant","content":[]}"#,
            "output_text",
            s.text.iter().map(|t| quote(t)).collect(),
            &format!(
                r#"{{"id":"msg_1","type":"message","status":"completed","role":"assistant","content":[{{"type":"output_text","text":{all},"annotations":[]}}]}}"#
            ),
        );
    }
    for (n, (name, input)) in s.calls.iter().enumerate() {
        let call = |arguments: &str, name: &str| {
            format!(
                r#"{{"id":"fc_{n}","type":"function_call","call_id":"call_{n}","name":{name},"arguments":{arguments}}}"#
            )
        };
        let name = quote(name);
        item(
            &call("\"\"", &name),
            "function_call_arguments",
            halves(input).map(&mut *quote).into(),
            &call(&quote(input), &name),
        );
    }
    let cached = s.cached();
    let usage = format!(
        r#""usage":{{"input_tokens":{},"input_tokens_details":{{"cached_tokens":{cached}}},"output_tokens":7}}"#,
        cached + 12
    );
    out.push(if s.cut {
        format!(
            r#"{{"type":"response.incomplete","response":{{"id":"resp_1","incomplete_details":{{"reason":"max_output_tokens"}},{usage}}}}}"#
        )
    } else {
        format!(r#"{{"type":"response.completed","response":{{"id":"resp_1",{usage}}}}}"#)
    });
    out
}

/// What a request asks, whichever protocol it is in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Asked {
    /// The model.
    pub model: String,
    /// How hard it is to think, if that is said.
    pub effort: Option<String>,
    /// It asks for a stream.
    pub stream: bool,
    /// It is only to keep the prompt in the cache.
    pub warm: bool,
    /// The text of each user message.
    pub users: Vec<String>,
    /// The tool results at the very end, after the last reply.
    pub results: Vec<String>,
}

/// Read a request's body.
///
/// # Errors
/// It is no request for a reply.
pub fn asked(body: &str) -> Result<Asked, Error> {
    #[derive(Decode)]
    struct Doc<'a> {
        model: String,
        #[json(default)]
        stream: bool,
        max_tokens: Option<u64>,
        prompt_cache_options: Option<Caches>,
        output_config: Option<Thinks>,
        reasoning: Option<Thinks>,
        messages: Option<Vec<Said<'a>>>,
        input: Option<Vec<Said<'a>>>,
    }
    #[derive(Decode)]
    struct Caches {
        #[json(default)]
        prewarm: bool,
    }
    #[derive(Decode)]
    struct Thinks {
        effort: Option<String>,
    }
    #[derive(Decode)]
    struct Said<'a> {
        role: Option<String>,
        content: Option<Raw<'a>>,
        output: Option<Raw<'a>>,
    }
    let doc: Doc<'_> = json::decode(body)?;
    let mut asked = Asked {
        model: doc.model,
        effort: doc.output_config.or(doc.reasoning).and_then(|t| t.effort),
        stream: doc.stream,
        warm: doc.max_tokens == Some(0) || doc.prompt_cache_options.is_some_and(|o| o.prewarm),
        ..Asked::default()
    };
    let said = doc.messages.or(doc.input);
    for m in said.ok_or_else(|| Error::protocol("no conversation"))? {
        if let Some(output) = m.output {
            asked.results.push(text(output, &mut Vec::new())?);
            continue;
        }
        let mut results = Vec::new();
        let said = m.content.map(|c| text(c, &mut results)).transpose()?;
        if m.role.as_deref() != Some("user") {
            asked.results.clear();
        } else if results.is_empty() {
            asked.results.clear();
            asked.users.extend(said);
        } else {
            asked.results.extend(results);
        }
    }
    Ok(asked)
}

/// The text of a message: a string, or a list of parts. Tool results among
/// them go to `results`.
fn text(content: Raw<'_>, results: &mut Vec<String>) -> Result<String, Error> {
    #[derive(Decode)]
    struct Part<'a> {
        text: Option<String>,
        content: Option<Raw<'a>>,
    }
    if let Ok(text) = content.decode::<String>() {
        return Ok(text);
    }
    let mut out = String::new();
    for part in content.decode::<Vec<Part<'_>>>()? {
        if let Some(text) = part.text {
            out.push_str(&text);
        }
        if let Some(inner) = part.content {
            results.push(text(inner, &mut Vec::new())?);
        }
    }
    Ok(out)
}

/// What a server remembers of one [`socket`](crate::socket).
#[derive(Clone, Debug, Default)]
pub struct Memory {
    /// The last reply's id; empty: there is none.
    id: String,
    /// That and all before it, as items of an `input`.
    items: Vec<String>,
    replies: usize,
}

impl Memory {
    /// The body of the plain request that `message` stands for. `None`: it
    /// follows a reply that is not remembered.
    ///
    /// # Errors
    /// No server would take it.
    pub fn asks(&mut self, message: &str) -> Result<Option<String>, Error> {
        #[derive(Decode)]
        struct Doc<'a> {
            #[json(name = "type")]
            kind: String,
            previous_response_id: Option<String>,
            input: Vec<Raw<'a>>,
            stream: Option<bool>,
        }
        let doc: Doc<'_> = json::decode(message)?;
        let begin = message
            .find(r#""input":["#)
            .filter(|_| message.ends_with("]}"));
        let (Some(begin), "response.create", None) = (begin, &*doc.kind, doc.stream) else {
            return Err(Error::protocol("no such message"));
        };
        // Whatever happens now, only a whole reply is remembered.
        let known = core::mem::take(&mut self.id);
        match &doc.previous_response_id {
            Some(id) if *id != known || known.is_empty() => return Ok(None),
            Some(_) => {}
            None => self.items.clear(),
        }
        self.items
            .extend(doc.input.iter().map(|i| i.text().to_owned()));
        let how = message[..begin]
            .find(r#""model":"#)
            .map(|at| &message[at..begin]);
        let how = how.ok_or_else(|| Error::protocol("no model"))?;
        let items = self.items.join(",");
        Ok(Some(format!(r#"{{"stream":true,{how}"input":[{items}]}}"#)))
    }

    /// It answers with this `event` (of [`events`]), which gets an id of its
    /// own for the reply.
    pub fn says(&mut self, event: &str) -> String {
        #[derive(Decode)]
        #[json(tag = "type")]
        enum Said<'a> {
            #[json(name = "response.output_item.done")]
            Item { item: Raw<'a> },
            #[json(name = "response.created")]
            Begins {},
            #[json(name = "response.completed")]
            Whole {},
            #[json(other)]
            Other,
        }
        match json::decode(event) {
            Ok(Said::Begins {}) => self.replies += 1,
            Ok(Said::Item { item }) => self.items.push(item.text().to_owned()),
            Ok(Said::Whole {}) => self.id = format!("resp_n{}", self.replies),
            _ => {}
        }
        event.replacen(
            r#"{"id":"resp_1""#,
            &format!(r#"{{"id":"resp_n{}""#, self.replies),
            1,
        )
    }
}
