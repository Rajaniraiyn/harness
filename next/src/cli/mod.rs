//! The CLI's own modules: not part of the library.
//!
//! - [`term`]: the line editor (pure) and the process's one terminal;
//! - [`find`]: the git-index snapshot and fuzzy scorer behind `@` mentions.
//!
//! They use only the library's public items (`harness::rt`, ...), like any embedder.
#![expect(
    dead_code,
    unused_imports,
    reason = "Phase 0: the frozen surfaces land before their caller, the CLI (U16)"
)]

pub(crate) mod find;
pub(crate) mod term;
