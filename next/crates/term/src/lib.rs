//! term: a pure line editor ([`edit`]) and, with the `tty` feature, the process's one
//! terminal ([`tty`]).
//!
//! [`edit`] has no OS and no runtime dependency: a GUI feeds it [`edit::Event`]s and
//! renders the [`edit::Frame`] data it produces. [`tty::Term`] is the terminal host the
//! CLI uses: raw for its life, a `Stream` of key events, one diffed write per flush.
#![expect(unused_variables, reason = "Phase 0: §C stubs; the work units fill the bodies")]

pub mod edit;

#[cfg(feature = "tty")]
pub mod tty;
