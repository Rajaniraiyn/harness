//! The crate's own stack over Winsock (`winsock` feature): TP-I/O sockets, SChannel, h1, WebSocket.
//!
//! Filled by U9a; until then a compiling stub.

// The sans-I/O codecs; the link layer (u9a-link) drives them.
#[cfg_attr(not(test), expect(dead_code, reason = "the link layer (u9a-link) drives it"))]
mod auth;
#[cfg_attr(not(test), expect(dead_code, reason = "the link layer (u9a-link) drives it"))]
mod h1;
#[cfg_attr(not(test), expect(dead_code, reason = "the link layer (u9a-link) drives it"))]
mod inflate;
#[cfg_attr(not(test), expect(dead_code, reason = "the link layer (u9a-link) drives it"))]
mod ws;

use crate::{BoxFuture, Config, Error, Request, Response, Transport};

/// The Winsock transport.
#[derive(Debug)]
pub(crate) struct Winsock;

/// The stack for `config`; it opens nothing yet.
pub(crate) fn transport(config: &Config) -> Result<Winsock, Error> {
    let _ = config;
    todo!("U9a: Winsock transport")
}

impl Transport for Winsock {
    fn send(&self, request: Request) -> BoxFuture<'static, Result<Response, Error>> {
        let _ = request;
        todo!("U9a: Winsock transport")
    }
}
