//! What the HTTP providers share: the endpoint and its per-request credential lookup, the
//! error-status mapping, the server-sent event stream driving a provider's decoder, and the
//! file encoding both wire formats use.

use std::{
    borrow::Cow,
    collections::VecDeque,
    fmt,
    pin::Pin,
    task::{Context, Poll},
};

use futures_core::Stream;
use net::{
    Body, Client, Headers, Method, Request, Status, Url,
    sse::{self, Events},
};
use zeroize::Zeroizing;

use crate::agent::{
    ApiKind, BoxFuture, BoxStream, CredentialRequest, Credentials, Delta, Error, Secret, Text,
    echo::Queue, json::Value,
};

/// The most bytes of an error response body that are read for its message.
const ERROR_BODY: usize = 16 << 10;
/// The longest error message kept, in bytes.
const MESSAGE: usize = 512;

/// Where one provider's requests go and how they are signed.
pub(super) struct Endpoint {
    client: Client,
    /// The URL of the API call, or why the base could not take the path.
    url: Result<Url, Error>,
    provider: &'static str,
    model: Text,
    /// Headers every request carries besides the content type.
    headers: &'static [(&'static str, &'static str)],
    login: Option<Login>,
}

/// How a credential reaches the request: `{name}: {scheme}{secret}`, a sensitive header.
#[derive(Clone)]
struct Login {
    credentials: Credentials,
    name: &'static str,
    scheme: &'static str,
}

impl Endpoint {
    /// The call `tail` under `base` for `provider`'s `model`; `credentials` are looked up
    /// per request and sent as `header: {scheme}{secret}` (none: the request is unsigned).
    pub(super) fn new(
        client: Client,
        base: &Url,
        tail: &str,
        provider: &'static str,
        model: &str,
        headers: &'static [(&'static str, &'static str)],
        login: Option<(Credentials, &'static str, &'static str)>,
    ) -> Self {
        // The call goes on the path; a query on the base (a gateway's tenant, say) stays a query.
        let base = base.to_string();
        let (path, query) = base.split_once('?').unzip();
        let mut url = format!("{}/{tail}", path.unwrap_or(&base).trim_end_matches('/'));
        if let Some(query) = query {
            url.push('?');
            url.push_str(query);
        }
        Self {
            client,
            url: url.parse::<Url>().map_err(Error::from),
            provider,
            model: Text::from(model.to_owned()),
            headers,
            login: login.map(|(credentials, name, scheme)| Login {
                credentials,
                name,
                scheme,
            }),
        }
    }

    /// The model every request names.
    pub(super) fn model(&self) -> &str {
        &self.model
    }

    /// Sends `body` and decodes the event stream that answers with `decoder`.
    ///
    /// Nothing happens until the stream is polled: then the credential is looked up (once),
    /// the request sent, and a non-2xx answer ends the stream with its [`Error::Api`].
    pub(super) fn stream<S: Unpin + Send + 'static>(
        &self,
        body: String,
        decoder: Decoder<S>,
    ) -> BoxStream<'static, Result<Delta, Error>> {
        let url = match &self.url {
            Ok(url) => url.clone(),
            Err(e) => return Box::pin(Queue(VecDeque::from([Err(e.clone())]))),
        };
        let lookup = self.login.clone().map(|login| {
            let request = CredentialRequest {
                provider: self.provider,
                endpoint: url.clone(),
                model: self.model.clone(),
            };
            (login, request)
        });
        let request = self.request(url, body);
        let client = self.client.clone();
        Box::pin(Deltas {
            phase: Phase::Open(Box::pin(open(client, request, lookup))),
            secret: None,
            queue: VecDeque::new(),
            decoder,
        })
    }

    fn request(&self, url: Url, body: String) -> Result<Request, Error> {
        let mut request = Request::new(Method::Post, url);
        request.body = Body::from(body);
        request.headers.append("content-type", "application/json")?;
        request.headers.append("accept", "text/event-stream")?;
        for (name, value) in self.headers {
            request.headers.append(name, value)?;
        }
        Ok(request)
    }
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoint")
            .field("provider", &self.provider)
            .field("url", &self.url)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

/// Looks the credential up, sends the request and returns the event stream of its answer.
async fn open(
    client: Client,
    request: Result<Request, Error>,
    lookup: Option<(Login, CredentialRequest)>,
) -> Result<(Events, Option<Secret>), Error> {
    let mut request = request?;
    let mut secret = None;
    if let Some((login, credential)) = lookup {
        let looked_up = login.credentials.lookup(credential).await?;
        login.sign(&mut request.headers, &looked_up)?;
        // Kept (zeroized on drop) to scrub it from whatever the server says back.
        secret = Some(looked_up);
    }
    let mut response = client.send(request).await?;
    if !response.status.is_success() {
        let mut body = Vec::new();
        while body.len() < ERROR_BODY
            && let Some(chunk) = crate::next(&mut response.body).await
        {
            // A failed read ends the message early; the status already says what failed.
            let Ok(chunk) = chunk else { break };
            let room = ERROR_BODY - body.len();
            body.extend_from_slice(&chunk[..chunk.len().min(room)]);
        }
        let error = api_error(Some(response.status), &String::from_utf8_lossy(&body));
        return Err(scrub(error, secret.as_ref()));
    }
    Ok((sse::events(response)?, secret))
}

/// `error` with the credential, if the server echoed it in its message, replaced.
///
/// Only the decoded message is scrubbed: the events themselves stay as sent, so a short key
/// can never rewrite the JSON (or the model's text) around it.
fn scrub(error: Error, secret: Option<&Secret>) -> Error {
    match (error, secret.map(Secret::expose)) {
        (
            Error::Api {
                status,
                kind,
                message,
            },
            Some(key),
        ) if !key.is_empty() && message.find(key).is_some() => Error::Api {
            status,
            kind,
            message: redact(&message, key).into(),
        },
        (error, _) => error,
    }
}

/// `text` with every `key` replaced. Written out because `str::replace` and `str::contains`
/// with a text pattern each link a searcher instance that costs more than these few lines
/// (measured: -2 KB with `args::with_scheme`, the only other text `contains`).
fn redact(text: &str, key: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(key) {
        out.push_str(&rest[..at]);
        out.push_str("<redacted>");
        rest = &rest[at + key.len()..];
    }
    out.push_str(rest);
    out
}

impl Login {
    /// Sets the credential header; the only copies of the value are zeroized on drop.
    fn sign(&self, headers: &mut Headers, secret: &Secret) -> Result<(), Error> {
        let mut value = Zeroizing::new(String::with_capacity(
            self.scheme.len() + secret.expose().len(),
        ));
        value.push_str(self.scheme);
        value.push_str(secret.expose());
        headers
            .insert_sensitive(self.name, &value)
            .map_err(|_| Error::Credentials("not a valid header value"))
    }
}

// ---- the decoded stream ---------------------------------------------------------------------

/// A provider's decoding of its event stream: state, and what an event and the end do to it.
///
/// Both push the deltas they yield on `out`; a [`Delta::Stop`] ends the stream (it is always
/// the last delta). An event whose data is not what the format says is an `Err`.
pub(super) struct Decoder<S> {
    pub(super) state: S,
    pub(super) event: fn(&mut S, &str, &mut VecDeque<Delta>) -> Result<(), Error>,
    pub(super) end: fn(&mut S, &mut VecDeque<Delta>),
}

/// How many events past the stop are read when they are already there.
const DRAIN: usize = 4;

enum Phase {
    Open(BoxFuture<'static, Result<(Events, Option<Secret>), Error>>),
    Read(Events),
    Done,
}

/// The deltas of one response: opens the request, then decodes its events.
struct Deltas<S> {
    phase: Phase,
    /// The credential the request carried, kept to scrub it from an error event.
    secret: Option<Secret>,
    queue: VecDeque<Delta>,
    decoder: Decoder<S>,
}

impl<S: Unpin> Stream for Deltas<S> {
    type Item = Result<Delta, Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        loop {
            if let Some(delta) = this.queue.pop_front() {
                if matches!(delta, Delta::Stop { .. }) {
                    if let Phase::Read(events) = &mut this.phase {
                        // The end of the body is usually in already: reading it lets an h1
                        // connection go back to the pool. Never wait for it; dropping the
                        // events cancels what is left of the transfer.
                        for _ in 0..DRAIN {
                            if !matches!(
                                Pin::new(&mut *events).poll_next(cx),
                                Poll::Ready(Some(Ok(_)))
                            ) {
                                break;
                            }
                        }
                    }
                    this.phase = Phase::Done;
                    this.secret = None;
                }
                return Poll::Ready(Some(Ok(delta)));
            }
            let step = match &mut this.phase {
                Phase::Open(open) => match open.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok((events, secret))) => {
                        this.phase = Phase::Read(events);
                        this.secret = secret;
                        continue;
                    }
                    Poll::Ready(Err(e)) => Err(e),
                },
                Phase::Read(events) => match Pin::new(events).poll_next(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Some(Ok(event))) => {
                        (this.decoder.event)(&mut this.decoder.state, &event.data, &mut this.queue)
                            .map_err(|e| scrub(e, this.secret.as_ref()))
                    }
                    Poll::Ready(Some(Err(e))) => Err(e.into()),
                    Poll::Ready(None) => {
                        (this.decoder.end)(&mut this.decoder.state, &mut this.queue);
                        this.phase = Phase::Done;
                        Ok(())
                    }
                },
                Phase::Done => return Poll::Ready(None),
            };
            if let Err(e) = step {
                this.phase = Phase::Done;
                this.secret = None;
                this.queue.clear();
                return Poll::Ready(Some(Err(e)));
            }
        }
    }
}

// ---- errors ---------------------------------------------------------------------------------

/// What the providers' error `type` strings mean: the class, and the status the API reports
/// the same condition with over HTTP (an error that arrives mid-stream has only the type).
const ERROR_TYPES: [(&str, u16, ApiKind); 8] = [
    ("authentication_error", 401, ApiKind::Auth),
    ("permission_error", 403, ApiKind::Auth),
    ("invalid_request_error", 400, ApiKind::InvalidRequest),
    ("not_found_error", 404, ApiKind::InvalidRequest),
    ("request_too_large", 413, ApiKind::InvalidRequest),
    ("rate_limit_error", 429, ApiKind::RateLimited),
    ("overloaded_error", 529, ApiKind::Overloaded),
    ("api_error", 500, ApiKind::Server),
];

/// The error a response carries in `body`: `{"error": {"type", "message"}}` (Anthropic and
/// `OpenAI`), `{"error": "message"}` and `{"message"}` (some compatible servers), else the
/// text itself.
///
/// `status` is the HTTP status; `None` for an error event inside a successful stream, whose
/// status is then the one its `type` goes with (500 for an unknown type).
pub(super) fn api_error(status: Option<Status>, body: &str) -> Error {
    let json = Value::parse(body);
    let error = json.and_then(|v| v.get("error")).and_then(Value::non_null);
    let detail = |key: &str| {
        error
            .and_then(|e| e.get(key))
            .or_else(|| json.and_then(|v| v.get(key)).filter(|_| error.is_none()))
            .and_then(Value::str)
    };
    let ty = detail("type");
    let known = ty
        .as_deref()
        .and_then(|ty| ERROR_TYPES.iter().find(|(name, ..)| *name == ty));
    let message = match (
        detail("message").or_else(|| error.and_then(Value::str)),
        json,
    ) {
        (Some(message), _) => message,
        (None, Some(_)) => Cow::Borrowed(""),
        (None, None) => Cow::Borrowed(body.trim()),
    };
    let code = status.map_or_else(|| known.map_or(500, |&(_, code, _)| code), Status::get);
    // A status with a class of its own decides; the type refines the generic ones.
    let by_status = kind_of_status(code);
    let kind = match known {
        Some(&(.., kind)) if matches!(by_status, ApiKind::Server | ApiKind::Other) => kind,
        _ => by_status,
    };
    match Status::try_from(code) {
        Ok(status) => Error::Api {
            status,
            kind,
            message: bounded(&message),
        },
        Err(e) => e.into(),
    }
}

fn kind_of_status(code: u16) -> ApiKind {
    match code {
        401 | 403 => ApiKind::Auth,
        429 => ApiKind::RateLimited,
        529 => ApiKind::Overloaded,
        400 | 404 | 413 | 422 => ApiKind::InvalidRequest,
        500..=599 => ApiKind::Server,
        _ => ApiKind::Other,
    }
}

/// `message` cut to [`MESSAGE`] bytes at a character boundary.
fn bounded(message: &str) -> Box<str> {
    let end = (0..=MESSAGE.min(message.len()))
        .rev()
        .find(|&i| message.is_char_boundary(i))
        .unwrap_or(0);
    message[..end].into()
}

// ---- files ----------------------------------------------------------------------------------

/// How the APIs take an attached file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Media {
    /// PNG, JPEG, GIF or WebP.
    Image,
    /// `application/pdf`.
    Pdf,
    /// Anything else: neither API has a part for it.
    Other,
}

impl Media {
    /// The class of a media type and its lower-case `type/subtype`; parameters are ignored.
    pub(super) fn parse(media: &str) -> (Self, String) {
        let essence = media
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let class = match essence.as_str() {
            "image/png" | "image/jpeg" | "image/gif" | "image/webp" => Self::Image,
            "application/pdf" => Self::Pdf,
            _ => Self::Other,
        };
        (class, essence)
    }
}

/// The text standing in for a file the API has no part for: the model learns that it was
/// attached and what it was, never the bytes.
pub(super) fn file_note(path: &str, media: &str, len: usize) -> String {
    format!("[attached file {path} ({media}, {len} bytes) was not sent: no API part for this type]")
}

/// Appends `bytes` to `out` as standard padded base64.
pub(super) fn base64(bytes: &[u8], out: &mut String) {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    out.reserve(bytes.len().div_ceil(3) * 4);
    for group in bytes.chunks(3) {
        let n = group
            .iter()
            .enumerate()
            .fold(0_u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= group.len() {
                char::from(ALPHABET[(n >> (18 - 6 * i) & 63) as usize])
            } else {
                '='
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(bytes: &[u8]) -> String {
        let mut out = String::new();
        base64(bytes, &mut out);
        out
    }

    #[test]
    fn base64_matches_rfc_4648() {
        for (plain, coded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(b64(plain.as_bytes()), coded);
        }
        assert_eq!(b64(&[0xfb, 0xff, 0xfe]), "+//+");
    }

    #[test]
    fn media_classes() {
        let class = |media| Media::parse(media).0;
        assert_eq!(
            Media::parse("image/PNG"),
            (Media::Image, "image/png".into())
        );
        assert_eq!(class("image/webp; q=1"), Media::Image);
        assert_eq!(class("application/pdf"), Media::Pdf);
        assert_eq!(class("image/svg+xml"), Media::Other);
        assert_eq!(class("text/plain"), Media::Other);
    }

    fn api(status: u16, body: &str) -> (u16, ApiKind, String) {
        match api_error(Status::try_from(status).ok(), body) {
            Error::Api {
                status,
                kind,
                message,
            } => (status.get(), kind, message.into()),
            other => panic!("not an api error: {other:?}"),
        }
    }

    #[test]
    fn error_bodies_map_to_kinds() {
        let anthropic = |ty: &str, msg: &str| {
            format!(r#"{{"type":"error","error":{{"type":"{ty}","message":"{msg}"}}}}"#)
        };
        assert_eq!(
            api(401, &anthropic("authentication_error", "invalid x-api-key")),
            (401, ApiKind::Auth, "invalid x-api-key".into())
        );
        assert_eq!(
            api(429, &anthropic("rate_limit_error", "slow down")).1,
            ApiKind::RateLimited
        );
        assert_eq!(
            api(529, &anthropic("overloaded_error", "Overloaded")).1,
            ApiKind::Overloaded
        );
        // The type wins over a status the gateway rewrote.
        assert_eq!(
            api(503, &anthropic("overloaded_error", "busy")).1,
            ApiKind::Overloaded
        );
        assert_eq!(api(500, "{}").1, ApiKind::Server);
        assert_eq!(api(404, "").1, ApiKind::InvalidRequest);
        assert_eq!(api(422, "").1, ApiKind::InvalidRequest);
        assert_eq!(api(413, "").1, ApiKind::InvalidRequest);
        assert_eq!(api(403, "").1, ApiKind::Auth);
        assert_eq!(api(418, "teapot").1, ApiKind::Other);
        assert_eq!(api(418, "teapot").2, "teapot");
    }

    #[test]
    fn message_shapes_and_bounds() {
        let openai = r#"{"error":{"message":"Incorrect API key","type":"invalid_request_error","code":"invalid_api_key"}}"#;
        assert_eq!(
            api(401, openai),
            (401, ApiKind::Auth, "Incorrect API key".into())
        );
        assert_eq!(api(400, r#"{"error":"bad model"}"#).2, "bad model");
        assert_eq!(api(400, r#"{"message":"flat"}"#).2, "flat");
        assert_eq!(api(400, r#"{"error":null,"message":"beside"}"#).2, "beside");
        assert_eq!(
            api(502, "<html>bad gateway</html>").2,
            "<html>bad gateway</html>"
        );
        let long = format!(r#"{{"error":{{"message":"{}"}}}}"#, "é".repeat(400));
        let message = api(400, &long).2;
        assert!(message.len() <= MESSAGE && message.chars().all(|c| c == 'é'));
    }

    #[test]
    fn mid_stream_errors_take_their_status_from_the_type() {
        let event =
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        assert_eq!(
            api_error(None, event),
            api_error(Status::try_from(529).ok(), event)
        );
        assert_eq!(api_error(None, r#"{"error":{"message":"x"}}"#), {
            api_error(Status::try_from(500).ok(), r#"{"error":{"message":"x"}}"#)
        });
    }
}
