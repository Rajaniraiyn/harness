//! Deterministic simulation: virtual world, fault injection, seed runner.
//!
//! A run is `(scenario, seed) → report`. Everything in the world comes from
//! the seed: the scheduler (`rt::sim`, [`rt::sim::Policy::Random`]), virtual
//! time, and the world's own streams ([`rng::Rng::derive`] per component,
//! so one component's faults do not move when another draws more).
//!
//! * [`terminal::SimTerminal`] — an [`os::Terminal`] over a
//!   [`screen::Screen`]; input is a queue the [`typist`] fills (jittered
//!   typing, split escape sequences under the decoder's deadlines,
//!   bracketed pastes, resizes at any input or output byte, job control,
//!   short reads, screen replies fed back).
//! * [`fs::SimFs`] — in-memory [`os::Fs`] with a generated git repository
//!   (valid `.git/index`) and seeded read errors and slow reads.
//! * [`transport::SimTransport`] — a [`net::transport::Transport`] whose
//!   peer is a scripted model server for both protocols (chunk splits
//!   anywhere, latency, stalls, resets, HTTP errors, native deadlines,
//!   backpressure, cancel) with a [`transport::ServerLog`] as ground truth.
//! * [`tool::SimTool`] — a tool whose input says what it will do.
//! * [`scenario`] — sessions generated from a seed; [`oracle`] — the checks;
//!   [`world`] — runs a session against `app::run`.
//! * [`suites`] — lower-level suites without the app (`net`, `paint`).
//! * [`runner`] — scenario names, determinism checks, the regression file;
//!   the `dst` binary drives it.

use std::sync::{Mutex, MutexGuard, PoisonError};

pub mod conn;
pub mod fs;
pub mod hub;
pub mod keys;
pub mod notify;
pub mod oracle;
pub mod rng;
pub mod runner;
pub mod scenario;
pub mod suites;
pub mod terminal;
pub mod tool;
pub mod transport;
pub mod typist;
pub mod world;

pub use fs::SimFs;
pub use terminal::{SimTerminal, TermHandle};
pub use transport::SimTransport;
pub use world::Report;

/// Lock `m`; a panicked task (a failure the run reports) leaves it usable.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
