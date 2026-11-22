//! harness: an OS-native harness SDK. Build any agent or harness on it, with any LLM, in a
//! GUI, a TUI, a CLI, a desktop or mobile app, or a service.
//!
//! | Module | What it is |
//! |---|---|
//! | [`rt`] | the OS's own async machinery as std-shaped primitives (waits, timers, work, I/O, QoS, `block_on`) |
//! | [`net`] | HTTP, SSE and WebSocket on the OS stack (WinHTTP, URLSession, libcurl, HttpEngine) |
//! | [`proc`] | async child processes: tree-scoped spawn, streamed pipes, kill on drop |
//! | [`agent`] | conversations, providers, tools and turns |
//!
//! Everything is plain std async: `Send` futures and [`Stream`]s that run on any executor,
//! with cancellation by `Drop`. No library thread, no spawning, no forced UI or vendor.
//! The `harness` binary is one composition of exactly this public surface.

pub use {net, rt};

/// The async-sequence trait every harness stream implements (bodies, SSE events, turns,
/// pipes): `futures_core::Stream`, shaped to become `std::async_iter::AsyncIterator`.
pub use futures_core::Stream;

pub mod agent;
pub mod proc;

/// Awaits the next item of `stream`, or `None` once it has ended.
///
/// The one combinator an embedder needs to drive a [`Stream`] (a turn, SSE events, a pipe)
/// without pulling in `futures-util`. The stream must be [`Unpin`]; pin others first.
pub async fn next<S: Stream + Unpin + ?Sized>(stream: &mut S) -> Option<S::Item> {
    std::future::poll_fn(|cx| std::pin::Pin::new(&mut *stream).poll_next(cx)).await
}
