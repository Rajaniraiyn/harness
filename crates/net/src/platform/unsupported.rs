//! The transport of targets without a backend (proofs, for now).

use crate::NetError;
use crate::transport::{ChunkSender, Prepared, Transport};

/// Every request fails with [`NetError::Unsupported`].
#[derive(Debug)]
#[cfg_attr(
    all(any(target_os = "linux", windows, target_vendor = "apple"), not(kani)),
    expect(dead_code, reason = "this target has a backend")
)]
pub(crate) struct Unsupported;

impl Transport for Unsupported {
    fn start(&self, _req: Prepared, _tx: ChunkSender) -> Result<(), NetError> {
        Err(NetError::Unsupported(
            "no OS network backend on this target (use ClientOptions::transport)",
        ))
    }
}
