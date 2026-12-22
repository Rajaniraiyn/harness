//! Agent turns: the local echo and an OpenAI-compatible endpoint.
//!
//! A [`Turn`] is a boxed future the session polls in its own loop (no task:
//! dropping the turn cancels it, which drops the response body, which
//! cancels the transfer). Text it produces lands in a shared buffer that
//! [`Turn::poll_next`] hands out as it arrives.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use net::HeaderValue;
use net::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};

use crate::completion::{Completion, Event};
use crate::json::{self, Message};

/// Pause between echoed words (exercises the streaming path offline).
pub const ECHO_WORD_DELAY: Duration = Duration::from_millis(20);
/// The largest error body read from a failed request.
const ERROR_BODY_MAX: u64 = 64 << 10;

/// Which agent answers.
#[derive(Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum AgentConfig {
    /// Streams the user's text back word by word (local, no network).
    #[default]
    Echo,
    /// An OpenAI-compatible `/v1/chat/completions` endpoint (SSE streaming).
    Endpoint {
        /// The endpoint URL: a full `…/chat/completions` URL, a `…/v1` base
        /// or a server root (see [`completions_url`]).
        url: String,
        /// The model id sent with each request.
        model: String,
        /// Sent as `Authorization: Bearer …` when set.
        api_key: Option<String>,
    },
}

impl fmt::Debug for AgentConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Echo => f.write_str("Echo"),
            Self::Endpoint {
                url,
                model,
                api_key,
            } => f
                .debug_struct("Endpoint")
                .field("url", url)
                .field("model", model)
                .field("api_key", &api_key.as_ref().map(|_| "<redacted>"))
                .finish(),
        }
    }
}

/// The chat-completions URL for what the user passed: kept when it already
/// ends in `/chat/completions`, `/chat/completions` appended to a `…/v1`
/// base, `/v1/chat/completions` to anything else.
pub fn completions_url(url: &str) -> String {
    let u = url.trim().trim_end_matches('/');
    if u.ends_with("/chat/completions") {
        u.to_owned()
    } else if u.ends_with("/v1") {
        format!("{u}/chat/completions")
    } else {
        format!("{u}/v1/chat/completions")
    }
}

type Shared = Arc<Mutex<String>>;

fn lock(s: &Shared) -> std::sync::MutexGuard<'_, String> {
    s.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What [`Turn::poll_next`] produced.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Next {
    /// More reply text.
    Text(String),
    /// The turn ended: `Err` carries a message to show.
    Done(Result<(), String>),
}

/// The future producing a reply.
type Reply = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

/// One running reply.
pub(crate) struct Turn {
    fut: Option<Reply>,
    result: Option<Result<(), String>>,
    out: Shared,
}

impl fmt::Debug for Turn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Turn")
            .field("running", &self.fut.is_some())
            .finish_non_exhaustive()
    }
}

impl Turn {
    fn new<F>(out: Shared, fut: F) -> Self
    where
        F: Future<Output = Result<(), String>> + Send + 'static,
    {
        Self {
            fut: Some(Box::pin(fut)),
            result: None,
            out,
        }
    }

    /// Text produced so far first, then the end.
    pub(crate) fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Next> {
        if let Some(fut) = &mut self.fut
            && let Poll::Ready(r) = fut.as_mut().poll(cx)
        {
            self.fut = None;
            self.result = Some(r);
        }
        let text = std::mem::take(&mut *lock(&self.out));
        if !text.is_empty() {
            return Poll::Ready(Next::Text(text));
        }
        match self.result.take() {
            Some(r) => Poll::Ready(Next::Done(r)),
            None => Poll::Pending,
        }
    }
}

/// The agent: its configuration, the HTTP client and the conversation.
#[derive(Debug)]
pub(crate) struct Agent {
    config: AgentConfig,
    client: net::Client,
    messages: Vec<Message>,
}

impl Agent {
    pub(crate) fn new(config: AgentConfig, client: net::Client) -> Self {
        Self {
            config,
            client,
            messages: Vec::new(),
        }
    }

    /// The name shown in the banner.
    pub(crate) fn model(&self) -> &str {
        match &self.config {
            AgentConfig::Endpoint { model, .. } if !model.is_empty() => model,
            AgentConfig::Endpoint { .. } => "endpoint",
            AgentConfig::Echo => "echo",
        }
    }

    /// Switch models; `false` for the echo agent (it has none).
    pub(crate) fn set_model(&mut self, name: &str) -> bool {
        match &mut self.config {
            AgentConfig::Endpoint { model, .. } => {
                name.clone_into(model);
                true
            }
            AgentConfig::Echo => false,
        }
    }

    /// Forget the conversation.
    pub(crate) fn clear(&mut self) {
        self.messages.clear();
    }

    /// Start answering `user`.
    pub(crate) fn start(&mut self, user: &str) -> Turn {
        let out = Shared::default();
        match &self.config {
            AgentConfig::Echo => Turn::new(Arc::clone(&out), echo(user.to_owned(), out)),
            AgentConfig::Endpoint {
                url,
                model,
                api_key,
            } => {
                self.messages.push(Message {
                    role: "user",
                    content: user.to_owned(),
                });
                let body = json::request(model, &self.messages);
                let req = request(&completions_url(url), api_key.as_deref(), body);
                let client = self.client.clone();
                Turn::new(Arc::clone(&out), async move {
                    endpoint(&client, req?, &out).await
                })
            }
        }
    }

    /// The turn for `user` ended with `reply` (`ok`: completed). A failed
    /// or cancelled turn leaves no trace in the conversation.
    pub(crate) fn finish(&mut self, reply: String, ok: bool) {
        if !matches!(self.config, AgentConfig::Endpoint { .. }) {
            return;
        }
        if ok {
            self.messages.push(Message {
                role: "assistant",
                content: reply,
            });
        } else if self.messages.last().is_some_and(|m| m.role == "user") {
            self.messages.pop();
        }
    }
}

async fn echo(text: String, out: Shared) -> Result<(), String> {
    for (i, word) in text.trim().split_inclusive(char::is_whitespace).enumerate() {
        if i > 0 {
            rt::sleep(ECHO_WORD_DELAY).await;
        }
        lock(&out).push_str(word);
    }
    Ok(())
}

fn request(url: &str, key: Option<&str>, body: String) -> Result<net::Request, String> {
    let e = |e: net::NetError| e.to_string();
    let mut req = net::Request::post(url)
        .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
        .map_err(e)?
        .header(ACCEPT, HeaderValue::from_static("text/event-stream"))
        .map_err(e)?;
    if let Some(k) = key {
        req = req
            .header(AUTHORIZATION, format!("Bearer {k}").as_str())
            .map_err(e)?;
    }
    Ok(req.body(body.into_bytes()))
}

async fn endpoint(client: &net::Client, req: net::Request, out: &Shared) -> Result<(), String> {
    let resp = client.send(req).await.map_err(|e| e.to_string())?;
    let status = resp.status;
    let json = resp
        .headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str())
        .is_some_and(|v| v.trim_start().starts_with("application/json"));
    if !status.is_success() || json {
        // A plain JSON reply: an error object, or a server that ignored
        // `stream: true` and sent the whole message.
        let body = match resp.bytes_limited(ERROR_BODY_MAX).await {
            Ok(b) => b,
            Err(e) if status.is_success() => return Err(e.to_string()),
            Err(_) => bytes::Bytes::new(),
        };
        let f = json::fields(&body);
        if let Some(e) = f.error {
            return Err(e);
        }
        if !status.is_success() {
            return Err(format!("HTTP {status}"));
        }
        if let Some(t) = f.content {
            lock(out).push_str(&t);
        }
        return Ok(());
    }
    let mut body = resp.body;
    let mut c = Completion::default();
    while let Some(chunk) = body.next_chunk().await {
        c.feed(chunk.map_err(|e| e.to_string())?);
        while let Some(ev) = c.next()? {
            match ev {
                Event::Text(t) => lock(out).push_str(&t),
                Event::Error(e) => return Err(e),
                Event::Done => return Ok(()),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::completions_url;

    #[test]
    fn urls() {
        assert_eq!(
            completions_url("https://api.example.com/v1/chat/completions"),
            "https://api.example.com/v1/chat/completions"
        );
        assert_eq!(
            completions_url("http://localhost:11434/v1/"),
            "http://localhost:11434/v1/chat/completions"
        );
        assert_eq!(
            completions_url(" http://h:8080 "),
            "http://h:8080/v1/chat/completions"
        );
    }
}
