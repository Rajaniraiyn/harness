//! Terminal input decoding: bytes and console records to key events (pure, sans-IO).
//!
//! Time is a [`Duration`](core::time::Duration) since an epoch the caller
//! chooses (the runtime's clock, or the simulator's). The decoder never reads
//! a clock: it reports deadlines and is told when they pass.
//!
//! * [`Decoder`]: bytes → [`Input`]s, non-blocking (see its docs for the
//!   timing rules and the bracketed-paste budget).
//! * [`win32`]: Windows console key records → [`Input`]s, burst → paste.
//! * [`modes`]: the bytes we write to turn protocols on and off, and queries.
#![forbid(unsafe_code)]
#![cfg_attr(not(any(test, kani)), no_std)]

extern crate alloc;

mod decode;
mod decoder;
mod keys;
pub mod modes;
pub mod win32;

#[cfg(test)]
mod tests;
#[cfg(any(test, kani))]
mod verify;

pub use decode::{ESC_TIMEOUT, MAX_PASTE, PASTE_END, SEQ_TIMEOUT, normalize_newlines};
pub use decoder::{Decoder, Step};
pub use keys::{Input, KeyCode, KeyEvent, Mods, Report};
