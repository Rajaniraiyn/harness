use alloc::borrow::ToOwned as _;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
use core::time::Duration;

use json::{Decode, Raw};

use crate::catalog::{self, Facts};
use crate::message::{Message, Tool, Usage};
use crate::price;
use crate::socket::Follows;
use crate::stream::{Draft, Show, Stream};
use crate::{Anthropic, OpenAi};

/// What there is to know of a [`Protocol`] and its inventor's server.
#[derive(Clone, Copy, Debug)]
#[expect(clippy::exhaustive_structs, reason = "a protocol fills in all of it")]
pub struct About {
    /// Its name, kept in each [`Reply`](crate::Reply).
    pub name: &'static str,
    /// The first-party server's base URL; empty if there is none.
    pub home: &'static str,
    /// How long that server keeps a prompt in its cache after a request that
    /// began with it.
    pub keeps: Duration,
    /// How it takes compressed requests: a `Content-Encoding`; empty: it does
    /// not.
    pub packs: &'static str,
    /// Whether it also takes prompts over a [`socket`](crate::socket).
    pub sockets: bool,
    /// The type of the streamed event, and its member, that says what a
    /// whole reply does.
    pub whole: (&'static str, &'static str),
}

/// A wire format. Implementations hold no state: they map data to data.
pub trait Protocol: fmt::Debug + Sync {
    /// What it is.
    fn about(&self) -> &'static About;

    /// The headers every request carries, the key's among them.
    fn headers(&self, to: &Provider, headers: &mut Vec<(&'static str, String)>);

    /// Where prompts go (below the base URL), the body for `prompt`, and
    /// the reply it follows if its server may remember that.
    fn prompt(&self, to: &Provider, prompt: &Prompt<'_>)
    -> (&'static str, String, Option<Follows>);

    /// Take one event of a streamed reply into `draft`, telling `show` what
    /// it adds.
    ///
    /// # Errors
    /// The event reports a failure, or makes no sense where it came.
    fn event(&self, event: &str, draft: &mut Draft, show: Show<'_>) -> Result<(), Error>;

    /// Whether `model` sounds like one of its own: which of several
    /// providers to ask when the user names only the model.
    fn serves(&self, model: &str) -> bool;

    /// Whether that server takes a [`Prompt::warm`] for `model`.
    fn warms(&self, model: &str) -> bool;

    /// Whether its requests ask `model` to think, by the sound of its name.
    fn thinks(&self, model: &str) -> bool;

    /// Where the models are listed (below the base URL), after a page's
    /// [`ModelPage::next`].
    fn models(&self, after: Option<&str>) -> String;

    /// Read one page of that list.
    ///
    /// # Errors
    /// It is no such list.
    fn model_page(&self, page: &str) -> Result<ModelPage, Error>;
}

/// A server to talk to: a protocol, an address and a key. Any number can be
/// in use at once.
#[derive(Clone)]
pub struct Provider {
    /// How it speaks.
    pub protocol: &'static dyn Protocol,
    /// What users call it (`anthropic`).
    pub name: String,
    /// The base URL, without a trailing `/`.
    pub base: String,
    /// The API key; empty sends none (local servers).
    pub key: String,
    /// The key is a bearer token (`Authorization: Bearer`), where the
    /// protocol tells the two apart.
    pub bearer: bool,
    /// How long it keeps a prompt in its cache after a request that began
    /// with it, if known. (What a [reply](Usage::keeps) says comes first.)
    pub keeps: Option<Duration>,
    /// It takes prompts that are only to be kept there ([`Prompt::warm`]),
    /// if the model does.
    pub warms: bool,
    /// How it takes compressed requests ([`Request::packs`]).
    pub packs: &'static str,
    /// It also takes prompts over a [`socket`](crate::socket).
    pub sockets: bool,
}

impl fmt::Debug for Provider {
    /// Without the key.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Provider")
            .field("name", &self.name)
            .field("protocol", &self.protocol)
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

/// An HTTP request, for the embedder to send.
#[derive(Clone, PartialEq, Eq)]
pub struct Request {
    /// The full URL.
    pub url: String,
    /// Header names (lower case) and values.
    pub headers: Vec<(&'static str, String)>,
    /// The body of a `POST`; `None` for a `GET`.
    pub body: Option<String>,
    /// The `Content-Encoding` the server also takes the body in; empty: none.
    pub packs: &'static str,
    /// It may go over a [`socket`](crate::socket) instead, to the same URL.
    pub socket: Option<Option<Follows>>,
}

impl fmt::Debug for Request {
    /// Without header values: one of them is the key.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request")
            .field("url", &self.url)
            .field("body", &self.body)
            .finish_non_exhaustive()
    }
}

/// Everything one model call depends on.
#[derive(Clone, Copy, Debug)]
pub struct Prompt<'a> {
    /// The model's id.
    pub model: &'a str,
    /// Instructions ahead of the conversation (may be empty).
    pub system: &'a str,
    /// Tools on offer.
    pub tools: &'a [Tool],
    /// The conversation.
    pub messages: &'a [Message],
    /// The most tokens to generate.
    pub max_output: u64,
    /// How hard to think (`low`, `medium`, `high`, …); the model's default
    /// if `None`.
    pub effort: Option<&'a str>,
    /// Generate nothing: the prompt is only to be, or to stay, in the
    /// server's cache. The response is for [`Provider::warmed`].
    pub warm: bool,
}

impl<'a> Prompt<'a> {
    /// Output tokens to ask for where the model's own limit is not lower.
    pub const MAX_OUTPUT: u64 = 64_000;

    /// Just a conversation: no instructions, no tools, 64k output tokens.
    pub fn new(model: &'a str, messages: &'a [Message]) -> Self {
        Self {
            model,
            system: "",
            tools: &[],
            messages,
            max_output: Self::MAX_OUTPUT,
            effort: None,
            warm: false,
        }
    }
}

/// A model on offer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Model {
    /// What requests call it.
    pub id: String,
    /// What people call it (may be empty).
    pub name: String,
    /// The most tokens it generates, if known.
    pub max_output: Option<u64>,
    /// The most tokens it reads, if known.
    pub window: Option<u64>,
}

/// Part of a list of models.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelPage {
    /// The models.
    pub models: Vec<Model>,
    /// Pass to [`Provider::models`] for the rest; `None`: this was all.
    pub next: Option<String>,
}

/// A request that failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    /// What went wrong, for people.
    pub message: String,
    /// The same request may well succeed later.
    pub transient: bool,
    /// The server asked to wait this long first.
    pub retry_after: Option<Duration>,
    /// The prompt is longer than the model can read.
    pub too_long: bool,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl core::error::Error for Error {}

impl Error {
    /// The server broke the protocol.
    pub fn protocol(message: &str) -> Self {
        Self {
            message: message.to_owned(),
            transient: false,
            retry_after: None,
            too_long: false,
        }
    }

    /// The transport failed: no response, or a cut one.
    pub fn network(message: String) -> Self {
        Self {
            message,
            transient: true,
            retry_after: None,
            too_long: false,
        }
    }

    /// A response other than 2xx: `status`, what its `retry-after` header
    /// says, and its body.
    pub fn status(status: u16, retry_after: Option<&str>, body: &[u8]) -> Self {
        let body = String::from_utf8_lossy(body);
        let said = said(&body);
        let mut message = alloc::format!("HTTP {status}");
        // A page of HTML helps nobody; a line does.
        let plain = body.trim().lines().next().unwrap_or("");
        let plain = (!plain.starts_with('<') && plain.len() <= 300).then_some(plain);
        if let Some(why) = said.as_deref().or(plain).filter(|w| !w.is_empty()) {
            message.push_str(": ");
            message.push_str(why);
        }
        Self {
            too_long: matches!(status, 400 | 413 | 422) && is_too_long(&body),
            message,
            // Waiting does not fill an account.
            transient: matches!(status, 408 | 409 | 429 | 500..)
                && ![
                    "insufficient_quota",
                    "credit_balance",
                    "spend_limit",
                    "usage_limit",
                ]
                .iter()
                .any(|code| body.contains(code)),
            retry_after: retry_after
                .and_then(|s| s.trim().parse().ok())
                .map(Duration::from_secs),
        }
    }
}

/// Whether an error says that the prompt is longer than the model can read.
/// There is no common code for it, so this is how servers put it.
pub(crate) fn is_too_long(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    [
        "prompt is too long",
        "context_length_exceeded",
        "context length",
        "context window",
        "context size",
        "maximum prompt length",
        "input is too long",
        "input length",
        "too many tokens",
    ]
    .iter()
    .any(|says| error.contains(says))
}

/// An error document's message: `error.message`, a plain `error`, or
/// `message`.
fn said(body: &str) -> Option<String> {
    #[derive(Decode)]
    struct Doc<'a> {
        error: Option<Raw<'a>>,
        message: Option<String>,
    }
    #[derive(Decode)]
    struct Inner {
        message: String,
    }
    let doc: Doc<'_> = json::decode(body).ok()?;
    let inner = doc.error.and_then(|e| {
        let inner = e.decode::<Inner>().map(|i| i.message);
        inner.or_else(|_| e.decode()).ok()
    });
    inner.or(doc.message)
}

impl Provider {
    /// A provider speaking `protocol` at `base` (`https://` is implied, a
    /// trailing `/` dropped).
    pub fn new(protocol: &'static dyn Protocol, base: &str, key: &str) -> Self {
        let base = base.trim().trim_end_matches('/');
        let mut url = String::new();
        if !base.contains("://") {
            url.push_str("https://");
        }
        url.push_str(base);
        let about = protocol.about();
        let first_party = url == about.home;
        Self {
            protocol,
            name: about.name.to_owned(),
            keeps: first_party.then_some(about.keeps),
            warms: first_party,
            packs: if first_party { about.packs } else { "" },
            sockets: first_party && about.sockets,
            base: url,
            key: key.to_owned(),
            bearer: false,
        }
    }

    /// Claude, from Anthropic.
    pub fn anthropic(key: &str) -> Self {
        Self::new(&Anthropic, Anthropic::BASE, key)
    }

    /// Models from OpenAI.
    pub fn openai(key: &str) -> Self {
        Self::new(&OpenAi, OpenAi::BASE, key)
    }

    /// Whether `model` sounds like one of its own. (Another vendor who only
    /// speaks the protocol goes by another name.)
    pub fn serves(&self, model: &str) -> bool {
        self.name == self.protocol.about().name && self.protocol.serves(model)
    }

    /// What is known of `model` here, without asking the server.
    pub fn facts(&self, model: &str) -> Facts {
        catalog::facts(&self.base, model)
    }

    /// Add what is known to what the list of models says of one.
    pub fn fill(&self, model: &mut Model) {
        let facts = self.facts(&model.id);
        model.max_output = model.max_output.or(facts.max_output);
        // (No list tells that it reads less than the two together.)
        let window = model.window.or(facts.window);
        model.window = window.map(|w| facts.input.map_or(w, |input| w.min(input)));
    }

    /// Whether to go on asking for `effort` when `model` takes over: it is
    /// known to take it or, if nothing is known, at least sounds as if it
    /// thinks.
    pub fn takes(&self, model: &str, effort: &str) -> bool {
        match self.facts(model).efforts {
            Some(efforts) => efforts.names().any(|e| e == effort),
            None => self.protocol.thinks(model),
        }
    }

    /// What it costs to read a prompt of so many tokens that is in no cache,
    /// in billionths of a dollar, if known.
    pub fn reading(&self, model: &str, tokens: u64) -> Option<u64> {
        let usage = Usage {
            input: tokens,
            written: tokens,
            ..Usage::default()
        };
        price::cost(&self.base, model, usage)
    }

    /// Whether it is the server of the protocol's inventor: it knows more
    /// than the others, and refuses more.
    pub(crate) fn is_first_party(&self) -> bool {
        self.base == self.protocol.about().home
    }

    /// The request that continues a conversation; its response goes to a
    /// [`stream`](Self::stream).
    pub fn request(&self, prompt: &Prompt<'_>) -> Request {
        let (path, body, follows) = self.protocol.prompt(self, prompt);
        Request {
            socket: (self.sockets && !prompt.warm).then_some(follows),
            ..self.build(path, Some(body))
        }
    }

    /// A decoder for one response body.
    pub fn stream(&self) -> Stream {
        Stream::new(self.protocol, &self.base)
    }

    /// What keeping a prompt warm took, by the response's body.
    ///
    /// # Errors
    /// It did not work.
    pub fn warmed(&self, body: &[u8]) -> Result<Usage, Error> {
        let body = core::str::from_utf8(body).map_err(|_| Error::protocol("not UTF-8"))?;
        let (event, member) = self.protocol.about().whole;
        let mut stream = self.stream();
        let event = alloc::format!(r#"{{"type":"{event}","{member}":{body}}}"#);
        stream.event(&event, &mut |_| {})?;
        Ok(stream.into_reply().usage)
    }

    /// The request for a page of the models on offer, the first one or the
    /// one after `after`.
    pub fn models(&self, after: Option<&str>) -> Request {
        self.build(&self.protocol.models(after), None)
    }

    /// Read that request's response.
    ///
    /// # Errors
    /// The body is no list of models.
    pub fn model_page(&self, body: &[u8]) -> Result<ModelPage, Error> {
        let text = core::str::from_utf8(body)
            .map_err(|_| Error::protocol("the model list is not UTF-8"))?;
        self.protocol.model_page(text)
    }

    fn build(&self, path: &str, body: Option<String>) -> Request {
        let mut headers = Vec::new();
        if body.is_some() {
            headers.push(("content-type", "application/json".to_owned()));
        }
        self.protocol.headers(self, &mut headers);
        Request {
            url: alloc::format!("{}{path}", self.base),
            headers,
            packs: self.packs,
            body,
            socket: None,
        }
    }

    /// `Authorization: Bearer <key>`, unless there is no key.
    pub(crate) fn bearer_header(&self) -> Option<(&'static str, String)> {
        (!self.key.is_empty()).then(|| ("authorization", alloc::format!("Bearer {}", self.key)))
    }
}
