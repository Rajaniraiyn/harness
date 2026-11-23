//! WinHTTP: the default Windows stack (async session, status callbacks, h3 by the OS).
//!
//! Filled by U5; until then a compiling stub.

use crate::{BoxFuture, Config, Error, Request, Response, Transport};

/// The WinHTTP transport.
#[derive(Debug)]
pub(crate) struct WinHttp;

/// The stack for `config`; it opens nothing yet.
pub(crate) fn transport(config: &Config) -> Result<WinHttp, Error> {
    let _ = config;
    todo!("U5: WinHTTP transport")
}

impl Transport for WinHttp {
    fn send(&self, request: Request) -> BoxFuture<'static, Result<Response, Error>> {
        let _ = request;
        todo!("U5: WinHTTP transport")
    }
}
