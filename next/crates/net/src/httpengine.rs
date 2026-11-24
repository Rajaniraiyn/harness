//! One HttpEngine (Android) transfer without the JNI: what `UrlRequest.Callback` upcalls do
//! to the exchange, and how the engine's failures and protocol names map onto ours.
//!
//! HttpEngine runs one request's callbacks one at a time on the app's `Executor`, so a
//! [`Session`]'s lock is never contended: it only makes the stage mutable behind the shared
//! reference the upcalls hold. Each upcall stores into the exchange and returns.

use std::{
    mem,
    num::NonZeroUsize,
    sync::{Mutex, MutexGuard, PoisonError},
};

use bytes::Bytes;
use rt::Qos;

use crate::{
    Body, Code, Error, Headers, Kind, Phase, Status, Url, Version,
    exchange::{BodySender, Head, Pushed, Sender},
};

/// The most request-body bytes staged for one upload. HttpEngine pulls an upload on its own
/// executor and cannot wait for a stream, so the body is gathered first; this bounds that
/// memory (and is far below a Java array's limit).
const MAX_UPLOAD: NonZeroUsize = match NonZeroUsize::new(64 << 20) {
    Some(n) => n,
    None => unreachable!(),
};

/// Where a transfer is.
enum Stage {
    /// The head is owed.
    Head(Sender),
    /// The head is delivered; the body is streaming.
    Body(BodySender),
    /// The transfer is over, or the consumer is gone.
    Over,
}

/// The producer half of one request, shared with the Java callback through a lease.
pub(crate) struct Session {
    url: Url,
    stage: Mutex<Stage>,
}

impl Session {
    pub(crate) fn new(url: Url, sender: Sender) -> Self {
        Self {
            url,
            stage: Mutex::new(Stage::Head(sender)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Stage> {
        self.stage.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take(&self) -> Stage {
        mem::replace(&mut *self.lock(), Stage::Over)
    }

    /// `onResponseStarted`: delivers the head, and the body streams on. `false` means cancel
    /// the request (the head was unusable, or was already delivered).
    pub(crate) fn respond(
        &self,
        status: i32,
        protocol: &str,
        headers: Result<Headers, Error>,
    ) -> bool {
        self.deliver(status, protocol, headers, |sender, head| {
            *self.lock() = Stage::Body(sender.head(head));
        })
    }

    /// `onRedirectReceived`: the client owns redirects, so the 3xx is the whole response and
    /// its body ends empty, which its `Content-Length` no longer describes. The caller
    /// cancels the engine's follow.
    pub(crate) fn redirect(
        &self,
        status: i32,
        protocol: &str,
        headers: Result<Headers, Error>,
    ) -> bool {
        self.deliver(status, protocol, headers, |sender, mut head| {
            head.headers.remove("content-length");
            sender.head(head).end();
        })
    }

    fn deliver(
        &self,
        status: i32,
        protocol: &str,
        headers: Result<Headers, Error>,
        send: impl FnOnce(Sender, Head),
    ) -> bool {
        let Stage::Head(sender) = self.take() else {
            return false;
        };
        let head = headers.and_then(|headers| {
            let status = u16::try_from(status)
                .ok()
                .and_then(|code| Status::try_from(code).ok())
                .ok_or(Error::new(Kind::Protocol, "status"))?;
            // HttpEngine decodes every coding it knows and leaves the wire's headers.
            Ok(Head {
                status,
                version: version(protocol),
                url: self.url.clone(),
                headers,
            }
            .decoded())
        });
        match head {
            Ok(head) => {
                send(sender, head);
                true
            }
            Err(error) => {
                sender.fail(error);
                false
            }
        }
    }

    /// `onReadCompleted`: queues the bytes. `true` means read on; `false` means the consumer
    /// is behind (its `Resume` reads on) or gone.
    pub(crate) fn body(&self, bytes: &[u8]) -> bool {
        let stage = self.lock();
        let Stage::Body(body) = &*stage else {
            return false;
        };
        match body.push(bytes) {
            Pushed::Queued => true,
            // A drained queue means no `Resume` will come: keep reading.
            Pushed::Full => !body.stopped(),
            Pushed::Cancelled => false,
        }
    }

    /// `onSucceeded`: the body is complete.
    pub(crate) fn success(&self) {
        if let Stage::Body(body) = self.take() {
            body.end();
        }
    }

    /// `onFailed` with `NetworkException.getErrorCode()` (or `-1`) and the exception message.
    pub(crate) fn failure(&self, code: i32, message: &str) {
        self.fail(|reached| error(code, message, reached));
    }

    /// `onCanceled` without a head the client asked to keep: the consumer is gone, or the
    /// request was cancelled behind its back.
    pub(crate) fn canceled(&self) {
        self.fail(|_| Error::new(Kind::Cancelled, "cancelled"));
    }

    fn fail(&self, error: impl FnOnce(Reached) -> Error) {
        match self.take() {
            Stage::Head(sender) => sender.fail(error(Reached::Nothing)),
            Stage::Body(body) => body.fail(error(Reached::Head)),
            Stage::Over => {}
        }
    }
}

/// How far a transfer got when it failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reached {
    /// No response head was delivered.
    Nothing,
    /// The head was delivered: the body was streaming.
    Head,
}

/// The [`Error`] of an engine failure: `code` is `NetworkException.getErrorCode()`.
pub(crate) fn error(code: i32, message: &str, reached: Reached) -> Error {
    let body = reached == Reached::Head;
    let (kind, ctx) = match code {
        1 => (Kind::Dns, "resolve"),
        // Disconnected, network changed, closed, reset: a body that ends short.
        2 | 3 | 5 | 8 if body => (Kind::Protocol, "connection lost"),
        2 | 3 | 7 | 9 => (Kind::Connect, "connect"),
        4 => (
            Kind::Timeout(if body { Phase::Idle } else { Phase::Head }),
            "timeout",
        ),
        6 => (Kind::Timeout(Phase::Head), "connect timeout"),
        10 => (Kind::Protocol, "quic"),
        _ if is_tls(message) => (Kind::Tls, "tls"),
        _ => (Kind::Io, "HttpEngine"),
    };
    Error::new(kind, ctx).with_code(Code::Android(code))
}

/// The engine reports certificate and handshake failures as `ERROR_OTHER` with the net
/// stack's message.
fn is_tls(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("cert") || message.contains("ssl")
}

/// `UrlResponseInfo.getNegotiatedProtocol()`: `h2`, `h3`, `http/1.1`, QUIC drafts.
fn version(protocol: &str) -> Version {
    match protocol {
        "h2" => Version::Http2,
        p if p.starts_with("h3") || p.starts_with("quic") => Version::Http3,
        _ => Version::Http1,
    }
}

/// `UrlRequest.REQUEST_PRIORITY_*` for a QoS class, as URLSession's `networkServiceType`
/// does (`-1` keeps the engine default, MEDIUM).
pub(crate) const fn priority(qos: Qos) -> i32 {
    match qos {
        Qos::Background => 0,
        Qos::UserInitiated | Qos::Interactive => 4,
        _ => -1,
    }
}

/// The request body as the one buffer HttpEngine's upload provider serves (`None`: no
/// body). A single in-memory chunk is not copied.
///
/// # Errors
///
/// [`Kind::BodyLimit`] over [`MAX_UPLOAD`] bytes (a declared length over it is refused before
/// the body is read), [`Kind::Protocol`] when a declared length is not the bytes the body
/// yields, or the body's own error.
pub(crate) async fn upload(body: Body) -> Result<Option<Bytes>, Error> {
    let declared = body.len();
    let bytes = body.collect(MAX_UPLOAD).await?;
    if declared.is_some_and(|len| len != bytes.len() as u64) {
        return Err(Error::new(Kind::Protocol, "body length"));
    }
    Ok((!bytes.is_empty()).then_some(bytes))
}

#[cfg(test)]
mod tests {
    use std::{
        pin::Pin,
        task::{Context, Poll, Waker},
    };

    use futures_core::Stream;

    use super::*;
    use crate::{Method, Response, exchange};

    fn open() -> (Session, exchange::Pending) {
        let (sender, pending) = exchange::channel(Method::Get, |_| {});
        let url = Url::try_from("http://example.com/").unwrap();
        (Session::new(url, sender), pending)
    }

    fn headers(fields: &[(&str, &str)]) -> Result<Headers, Error> {
        let mut headers = Headers::new();
        for (name, value) in fields {
            headers.append(name, value)?;
        }
        Ok(headers)
    }

    fn head(pending: &mut exchange::Pending) -> Result<Response, Error> {
        let mut cx = Context::from_waker(Waker::noop());
        match Pin::new(pending).poll(&mut cx) {
            Poll::Ready(head) => head,
            Poll::Pending => Err(Error::new(Kind::Io, "the head is not delivered")),
        }
    }

    fn next(body: &mut Body) -> Poll<Option<Result<Bytes, Error>>> {
        Pin::new(body).poll_next(&mut Context::from_waker(Waker::noop()))
    }

    use std::future::Future;

    #[test]
    fn a_response_streams_then_ends() {
        let (session, mut pending) = open();
        assert!(session.respond(200, "h2", headers(&[("content-length", "5")])));
        let mut response = head(&mut pending).unwrap();
        assert_eq!(response.status.get(), 200);
        assert_eq!(response.version, Version::Http2);
        assert_eq!(response.url.host(), "example.com");
        assert!(session.body(b"he"));
        assert!(session.body(b"llo"));
        session.success();
        let mut got = Vec::new();
        while let Poll::Ready(Some(chunk)) = next(&mut response.body) {
            got.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(got, b"hello");
        assert!(matches!(next(&mut response.body), Poll::Ready(None)));
    }

    #[test]
    fn a_decoded_body_loses_its_encoding_and_length() {
        let (session, mut pending) = open();
        let fields = [("content-encoding", "gzip"), ("content-length", "20")];
        session.respond(200, "http/1.1", headers(&fields));
        let response = head(&mut pending).unwrap();
        assert!(response.headers.get("content-encoding").is_none());
        assert!(response.headers.get("content-length").is_none());
        assert_eq!(response.version, Version::Http1);
    }

    #[test]
    fn a_redirect_is_the_whole_response() {
        let (session, mut pending) = open();
        let fields = [("location", "/next"), ("content-length", "9")];
        assert!(session.redirect(302, "h3", headers(&fields)));
        let mut response = head(&mut pending).unwrap();
        assert_eq!(response.status.get(), 302);
        assert_eq!(response.version, Version::Http3);
        assert_eq!(response.headers.get("location"), Some("/next"));
        assert!(response.headers.get("content-length").is_none());
        assert!(matches!(next(&mut response.body), Poll::Ready(None)));
        // The engine's `onCanceled` that follows changes nothing.
        session.canceled();
        assert!(!session.body(b"late"));
    }

    #[test]
    fn a_bad_head_fails_the_request_and_cancels() {
        let (session, mut pending) = open();
        let bad = headers(&[("bad name", "x")]);
        assert!(bad.is_err());
        assert!(!session.respond(200, "h2", bad));
        assert_eq!(head(&mut pending).unwrap_err().kind, Kind::Invalid);

        let (session, mut pending) = open();
        assert!(!session.respond(1000, "h2", headers(&[])));
        assert_eq!(head(&mut pending).unwrap_err().kind, Kind::Protocol);
    }

    #[test]
    fn a_second_head_is_refused() {
        let (session, _pending) = open();
        assert!(session.respond(200, "h2", headers(&[])));
        assert!(!session.respond(200, "h2", headers(&[])));
    }

    #[test]
    fn a_full_queue_stops_reading_until_it_drains() {
        let (session, mut pending) = open();
        session.respond(200, "h2", headers(&[]));
        let mut response = head(&mut pending).unwrap();
        let chunk = vec![7u8; 64 * 1024];
        assert!(session.body(&chunk) && session.body(&chunk) && session.body(&chunk));
        assert!(
            !session.body(&chunk),
            "the fourth chunk fills the window: stop"
        );
        let mut drained = 0;
        while drained < 4 * chunk.len() {
            let Poll::Ready(Some(Ok(bytes))) = next(&mut response.body) else {
                panic!("queued bytes");
            };
            drained += bytes.len();
        }
        assert!(session.body(&chunk), "a drained queue takes more");
    }

    #[test]
    fn a_failure_after_the_head_follows_the_queued_bytes() {
        let (session, mut pending) = open();
        session.respond(200, "h2", headers(&[]));
        let mut response = head(&mut pending).unwrap();
        session.body(b"abc");
        session.failure(8, "reset");
        assert!(matches!(next(&mut response.body), Poll::Ready(Some(Ok(b))) if &*b == b"abc"));
        let Poll::Ready(Some(Err(error))) = next(&mut response.body) else {
            panic!("the failure");
        };
        assert_eq!(error.kind, Kind::Protocol);
        assert_eq!(error.code, Code::Android(8));
    }

    #[test]
    fn a_failure_before_the_head_resolves_the_future() {
        let (session, mut pending) = open();
        session.failure(1, "no such host");
        assert_eq!(head(&mut pending).unwrap_err().kind, Kind::Dns);
        let (session, mut pending) = open();
        session.canceled();
        assert_eq!(head(&mut pending).unwrap_err().kind, Kind::Cancelled);
    }

    #[test]
    fn error_classes() {
        let kind = |code, message, reached| error(code, message, reached).kind;
        let (nothing, head) = (Reached::Nothing, Reached::Head);
        assert_eq!(kind(1, "", nothing), Kind::Dns);
        assert_eq!(kind(7, "", nothing), Kind::Connect);
        assert_eq!(kind(9, "", nothing), Kind::Connect);
        assert_eq!(kind(8, "", nothing), Kind::Io, "no response at all");
        assert_eq!(kind(8, "", head), Kind::Protocol, "a body cut short");
        assert_eq!(kind(4, "", nothing), Kind::Timeout(Phase::Head));
        assert_eq!(kind(4, "", head), Kind::Timeout(Phase::Idle));
        assert_eq!(kind(6, "", nothing), Kind::Timeout(Phase::Head));
        assert_eq!(kind(10, "", nothing), Kind::Protocol);
        assert_eq!(
            kind(11, "net::ERR_CERT_AUTHORITY_INVALID", nothing),
            Kind::Tls
        );
        assert_eq!(kind(-1, "SSL handshake failed", nothing), Kind::Tls);
        assert_eq!(kind(11, "other", nothing), Kind::Io);
        assert_eq!(error(7, "", nothing).code, Code::Android(7));
    }

    #[test]
    fn protocols_and_priorities() {
        assert_eq!(version("h2"), Version::Http2);
        assert_eq!(version("h3"), Version::Http3);
        assert_eq!(version("quic/1+spdy/3"), Version::Http3);
        assert_eq!(version("http/1.1"), Version::Http1);
        assert_eq!(version(""), Version::Http1);
        assert_eq!(priority(Qos::Background), 0);
        assert_eq!(priority(Qos::Interactive), 4);
        assert_eq!(priority(Qos::Default), -1);
    }

    fn block<T>(future: impl Future<Output = T>) -> T {
        let mut future = Box::pin(future);
        let mut cx = Context::from_waker(Waker::noop());
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("a body in memory does not wait"),
        }
    }

    #[test]
    fn an_upload_is_one_buffer_or_none() {
        assert!(block(upload(Body::empty())).unwrap().is_none());
        assert_eq!(&*block(upload(Body::full("abc"))).unwrap().unwrap(), b"abc");
    }

    #[test]
    fn an_upload_over_the_cap_is_refused_before_it_is_read() {
        struct Never;
        impl Stream for Never {
            type Item = Result<Bytes, Error>;
            fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                Poll::Pending
            }
        }
        let body = Body::from_stream(Never, Some(MAX_UPLOAD.get() as u64 + 1));
        assert_eq!(block(upload(body)).unwrap_err().kind, Kind::BodyLimit);
    }

    #[test]
    fn an_upload_shorter_than_declared_is_refused() {
        struct Two(u8);
        impl Stream for Two {
            type Item = Result<Bytes, Error>;
            fn poll_next(
                mut self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<Option<Self::Item>> {
                self.0 += 1;
                Poll::Ready((self.0 <= 2).then(|| Ok(Bytes::from_static(b"ab"))))
            }
        }
        let body = Body::from_stream(Two(0), Some(5));
        assert_eq!(block(upload(body)).unwrap_err().kind, Kind::Protocol);
        let body = Body::from_stream(Two(0), Some(4));
        assert_eq!(&*block(upload(body)).unwrap().unwrap(), b"abab");
    }
}
