//! An in-crate scripted [`Transport`] for tests: every started exchange is
//! queued for the test to answer through its [`ChunkSender`].

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::NetError;
use crate::transport::{BoxFuture, ChunkSender, Prepared, Transport, WsTransport};

/// Started exchanges, oldest first.
#[derive(Default)]
pub(crate) struct Fake {
    pub(crate) started: Mutex<VecDeque<(Prepared, ChunkSender)>>,
    pub(crate) learns: bool,
    pub(crate) refuse: Mutex<Option<NetError>>,
}

impl Fake {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn learning() -> Arc<Self> {
        Arc::new(Self {
            learns: true,
            ..Self::default()
        })
    }

    /// The oldest started exchange.
    pub(crate) fn take(&self) -> Option<(Prepared, ChunkSender)> {
        crate::util::lock(&self.started).pop_front()
    }
}

impl Transport for Fake {
    fn start(&self, req: Prepared, tx: ChunkSender) -> Result<(), NetError> {
        if let Some(e) = crate::util::lock(&self.refuse).take() {
            return Err(e);
        }
        crate::util::lock(&self.started).push_back((req, tx));
        Ok(())
    }

    fn connect_ws(
        &self,
        _req: Prepared,
    ) -> BoxFuture<'static, Result<Box<dyn WsTransport>, NetError>> {
        Box::pin(async { Err(NetError::Unsupported("fake websockets")) })
    }

    fn learns_alt_svc(&self) -> bool {
        self.learns
    }
}
