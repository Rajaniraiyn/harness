//! Spawn worker → [`super::exchange::try_exchange`].

use std::sync::Arc;
use std::thread;

use crate::error::NetError;
use crate::options::ClientOptions;

use super::exchange::try_exchange;
use super::runtime::java_vm;
use super::{NativeRequest, TransferHooks};

pub(crate) fn start(
    request: NativeRequest,
    hooks: Arc<TransferHooks>,
    options: ClientOptions,
) -> Result<(), NetError> {
    let _ = java_vm()?;

    thread::Builder::new()
        .name("net-android-http".into())
        .spawn(move || {
            let vm = match java_vm() {
                Ok(v) => v,
                Err(e) => {
                    hooks.on_failure(e);
                    return;
                }
            };
            let outcome: Result<(), jni::errors::Error> = vm.attach_current_thread(|env| {
                if let Err(e) = try_exchange(env, &request, &hooks, &options) {
                    hooks.on_failure(e);
                }
                Ok(())
            });
            if let Err(e) = outcome {
                hooks.on_failure(NetError::Io(format!("attach: {e}")));
            }
        })
        .map_err(|e| NetError::Io(format!("spawn android http worker: {e}")))?;

    Ok(())
}
