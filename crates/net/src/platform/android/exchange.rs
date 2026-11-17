//! Android HTTP entry: UrlRequest (DEX Callbacks) → openConnection fallback.

use std::sync::Arc;

use jni::Env;

use crate::error::NetError;
use crate::options::ClientOptions;

use super::callback::try_url_request;
use super::fallback::try_open_connection;
use super::runtime::clear_exception;
use super::{NativeRequest, TransferHooks};

pub(crate) fn try_exchange(
    env: &mut Env<'_>,
    request: &NativeRequest,
    hooks: &Arc<TransferHooks>,
    options: &ClientOptions,
) -> Result<(), NetError> {
    match try_url_request(env, request, hooks) {
        Ok(()) => Ok(()),
        Err(e) => {
            clear_exception(env);
            // Fallback: HttpEngine/Cronet/URL openConnection (blocking, byte[] body).
            let _ = e;
            try_open_connection(env, request, hooks, options)
        }
    }
}
