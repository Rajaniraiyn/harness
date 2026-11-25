//! Winsock HTTP/3 on QUIC v1.

mod altsvc;
mod conn;
pub(super) mod crypto;
mod frame;
mod h3;
mod hystart;
mod io;
mod packet;
mod params;
mod qpack;
mod udp;
mod vecmap;

use super::tls::quic as tls;
use crate::{Error, Request, Response};
use std::sync::Arc;

pub(super) use self::{
    altsvc::{Alternative, Cache, Candidate, Claim},
    io::{DialFailure, Session},
    tls::Credential,
};

#[derive(Debug)]
pub(super) enum Attempt {
    Response(Response),
    Fallback(Request),
}

/// Whether the route reused a parked session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ConnectionUse {
    Fresh,
    Parked,
}

pub(super) async fn try_request(
    session: Arc<Session>,
    request: Request,
    connection: ConnectionUse,
) -> Result<Attempt, Error> {
    let Some(body) = request.body.replica() else {
        return session
            .request(request, h3::Replay::Unsent)
            .await
            .map(Attempt::Response);
    };
    let attempt = Request {
        method: request.method,
        url: request.url.clone(),
        headers: request.headers.clone(),
        body,
        timeouts: request.timeouts,
    };
    let replay = if connection == ConnectionUse::Parked && request.method.is_idempotent() {
        h3::Replay::Unanswered
    } else {
        h3::Replay::Unsent
    };
    match session.request(attempt, replay).await {
        Err(error) if error == h3::UNPROCESSED || error == h3::REPLAYABLE_LOSS => {
            Ok(Attempt::Fallback(request))
        }
        result => result.map(Attempt::Response),
    }
}

/// Hostile-input test helpers.
#[cfg(test)]
mod fuzz {
    /// Xorshift64: reproducible pseudo-random input.
    pub(super) struct Rng(pub(super) u64);

    impl Rng {
        pub(super) fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        pub(super) fn below(&mut self, n: u64) -> u64 {
            self.next() % n.max(1)
        }

        /// A varint value biased to the edges parsers get wrong.
        pub(super) fn edge(&mut self) -> u64 {
            const EDGES: [u64; 14] = [
                0,
                1,
                2,
                3,
                4,
                7,
                63,
                64,
                16_383,
                16_384,
                (1 << 30) - 1,
                1 << 30,
                (1 << 62) - 2,
                (1 << 62) - 1,
            ];
            match self.below(4) {
                0 => EDGES[self.below(EDGES.len() as u64) as usize],
                1 => self.below(1 << 62),
                _ => self.below(4096),
            }
        }

        pub(super) fn bytes(&mut self, n: usize) -> Vec<u8> {
            (0..n).map(|_| self.next() as u8).collect()
        }

        /// Up to `max - 1` random bytes.
        pub(super) fn some(&mut self, max: u64) -> Vec<u8> {
            let n = self.below(max) as usize;
            self.bytes(n)
        }
    }
}
