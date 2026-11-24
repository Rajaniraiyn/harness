//! net: the OS's HTTP, SSE and WebSocket stacks behind one small std-async contract.
//!
//! - [`Client`] is the policy layer (redirects, timeouts, declared lengths, credential
//!   stripping) over one [`Transport`]: WinHTTP on Windows (the Winsock stack behind the
//!   `winsock` feature), URLSession on Apple, libcurl on Linux, HttpEngine or libcurl on
//!   Android. Any embedder type can be a [`Transport`] too.
//! - [`Body`] is the one body type, a [`Stream`](futures_core::Stream) of [`Bytes`].
//! - [`sse::Events`] decodes `text/event-stream` over any byte stream; [`ws`] is the one
//!   WebSocket message model.
//!
//! Every future and stream is `Send` and works on any executor. Cancellation is `Drop`.
#![expect(
    unused_variables,
    reason = "Phase 0: §C stubs; the work units fill the bodies"
)]

mod body;
mod client;
mod config;
mod error;
#[cfg_attr(
    not(any(test, all(windows, feature = "winsock"))),
    expect(
        dead_code,
        reason = "the OS transports are rolling out and some omit the batch APIs"
    )
)]
mod exchange;
pub mod headers;
#[cfg(feature = "http")]
mod http;
mod method;
mod os;
mod redirect;
mod request;
mod status;
mod text;
mod transport;
mod url;

#[cfg(any(target_os = "linux", target_os = "android"))]
mod curl;
#[cfg(any(target_os = "android", test))]
mod httpengine;
#[cfg(all(windows, not(feature = "winsock")))]
mod winhttp;
#[cfg(all(windows, feature = "winsock"))]
mod winsock;

pub mod sse;
pub mod ws;

#[cfg(target_os = "android")]
pub mod android;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

use std::{future::Future, pin::Pin};

pub use bytes::Bytes;

#[cfg(windows)]
pub use config::Autologon;
pub use {
    body::Body,
    client::Client,
    config::{Config, Proxy},
    error::{Code, Error, Kind, Phase},
    headers::Headers,
    method::{Method, Version},
    request::{Request, Response, Timeouts},
    status::Status,
    text::Text,
    transport::Transport,
    url::Url,
};

/// A boxed, `Send` future: what [`Transport`] returns.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// A boxed, `Send` stream.
pub type BoxStream<'a, T> = Pin<Box<dyn futures_core::Stream<Item = T> + Send + 'a>>;
