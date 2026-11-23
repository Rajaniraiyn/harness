//! libcurl (Linux): the multi socket API on rt waits and one rt timer under the epoll driver.
//!
//! Filled by U6; until then a compiling stub.

use crate::{BoxFuture, Config, Error, Request, Response, Transport};

/// The libcurl transport.
#[derive(Debug)]
pub(crate) struct Curl;

/// The stack for `config`; it opens nothing yet.
pub(crate) fn transport(config: &Config) -> Result<Curl, Error> {
    let _ = config;
    todo!("U6: libcurl transport")
}

impl Transport for Curl {
    fn send(&self, request: Request) -> BoxFuture<'static, Result<Response, Error>> {
        let _ = request;
        todo!("U6: libcurl transport")
    }
}
