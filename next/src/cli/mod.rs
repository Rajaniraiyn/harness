//! The CLI's own modules: not part of the library.
//!
//! - [`args`]: argv, help and usage errors;
//! - [`app`] and [`chat`]: the interactive session and the piped one, over one [`chat::Chat`];
//! - [`mentions`]: the `@` menu from the git index;
//! - [`ping`]: the HTTP round-trip probe;
//! - [`term`]: the line editor (pure) and the process's one terminal;
//! - [`find`]: the git-index snapshot and fuzzy scorer behind `@` mentions.
//!
//! They use only the library's public items (`harness::rt`, ...), like any embedder.

pub(crate) mod app;
pub(crate) mod args;
pub(crate) mod chat;
pub(crate) mod find;
pub(crate) mod mentions;
pub(crate) mod ping;
pub(crate) mod term;
