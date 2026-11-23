//! term: the CLI's line editor ([`edit`], pure) and the process's one terminal ([`tty`]).
//!
//! [`edit`] has no OS and no runtime dependency: it takes [`edit::Event`]s and produces
//! [`edit::Frame`] data. [`tty::Term`] is the terminal host the
//! CLI uses: raw for its life, a `Stream` of key events, one diffed write per flush.
#![cfg_attr(
    windows,
    expect(
        unused_variables,
        reason = "Phase 0: the Windows console stubs (U11) fill their bodies"
    )
)]

pub(crate) mod edit;
pub(crate) mod tty;
